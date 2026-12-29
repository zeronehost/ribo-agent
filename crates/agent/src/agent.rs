//! `BaseAgent` 门面：组装依赖、重入拒绝与注入 / 取消入口。
//!
//! 持有 [`LoopDeps`]（LLM + 工具 + 上下文边界）、会话表与广播出口；
//! 对上层暴露 prompt / steer / follow_up / stop / subscribe。
//! 同会话重入拒绝由会话的 `running` CAS 门禁承担（见 `agent_loop.rs`）。

use std::sync::Arc;

use ra_core::{error::RiboResult, message::Message};
use tokio::sync::broadcast;

use crate::{
  agent_loop::{run_agent_loop, run_agent_loop_continue},
  emit::{BroadcastEmitter, DualEmitter, SessionEventHub},
  error::session_not_found,
  events::AgentEvent,
  session_meta::SessionKind,
  traits::{Agent, AgentEmitter, SessionProvider, user_text_message},
  types::{CheckpointSink, LoopConfig, LoopDeps, RunAttribution},
  usage::{BudgetConfig, UsageSnapshot},
};

/// 默认 Agent 实现：组装 Gateway + ToolProvider + ContextProvider +
/// SessionManager + 事件广播。
pub struct BaseAgent {
  deps: LoopDeps,
  sessions: Arc<dyn SessionProvider>,
  emitter: BroadcastEmitter,
  /// 会话级事件中心：服务模式按会话订阅隔离事件流。
  session_events: SessionEventHub,
  /// 单回合最大迭代轮数（由配置注入，默认取 LoopConfig::DEFAULT_MAX_ITERATIONS）。
  max_iterations: usize,
  /// 软阈值 checkpoint 兜底；由装配层注入，`None` = 关闭（默认）。
  checkpoint: Option<CheckpointSink>,
  /// 预算限额；由装配层从 `[budget]` 注入，默认不限额。
  budget: BudgetConfig,
  /// 回合前显式规划开关；由装配层从 `[session] planning` 注入，默认关闭。
  planning: bool,
  /// 失败触发的反思阶段开关；由装配层从 `[session] reflection` 注入。
  reflection: bool,
  /// 本会话工具失败经验注入开关；由装配层从 `[session] tool_notes` 注入。
  tool_notes: bool,
  /// 单次生成的最大输出 token 数；由装配层从默认模型声明注入。
  max_output_tokens: Option<u64>,
  /// 审批通道；由装配层按交互形态注入，`None` = 非交互（Ask fail-closed）。
  approval: Option<Arc<dyn ra_tools::approval::ApprovalChannel>>,
}

impl BaseAgent {
  /// 组装门面；广播缓冲区固定 1024（满载覆盖最旧、不反压循环）。
  pub fn new(deps: LoopDeps, sessions: Arc<dyn SessionProvider>) -> Self {
    let (emitter, _) = BroadcastEmitter::new(1024);
    Self {
      deps,
      sessions,
      emitter,
      session_events: SessionEventHub::new(1024),
      max_iterations: LoopConfig::DEFAULT_MAX_ITERATIONS,
      checkpoint: None,
      budget: BudgetConfig::default(),
      planning: false,
      reflection: false,
      tool_notes: false,
      max_output_tokens: None,
      approval: None,
    }
  }

  /// 覆盖单回合最大迭代轮数（builder 风格，消费并返回自身）。
  ///
  /// 由装配层从配置 `[session] max_iterations` 注入；未调用时保持默认。
  pub fn with_max_iterations(mut self, max_iterations: usize) -> Self {
    self.max_iterations = max_iterations;
    self
  }

  /// 启用软阈值 checkpoint 兜底（builder 风格，消费并返回自身）。
  ///
  /// 由装配层（通常 `Harness::new`）注入 `JsonlSessionStore` 适配的
  /// 写盘实现与策略；未调用时兜底关闭，保持回合级批量写主路径。
  pub fn with_checkpoint(mut self, sink: CheckpointSink) -> Self {
    self.checkpoint = Some(sink);
    self
  }

  /// 注入预算限额（builder 风格，消费并返回自身）。
  ///
  /// 由装配层从 `[budget]` 段构造；未调用时全 0 = 不限额。
  pub fn with_budget(mut self, budget: BudgetConfig) -> Self {
    self.budget = budget;
    self
  }

  /// 开启回合前显式规划（builder 风格，消费并返回自身）。
  ///
  /// 由装配层从 `[session] planning` 注入；未调用时默认关闭，规划
  /// 阶段整体短路。
  pub fn with_planning(mut self, planning: bool) -> Self {
    self.planning = planning;
    self
  }

  /// 开启失败触发的反思阶段（builder 风格，消费并返回自身）。
  ///
  /// 由装配层从 `[session] reflection` 注入；未调用时默认关闭。
  pub fn with_reflection(mut self, reflection: bool) -> Self {
    self.reflection = reflection;
    self
  }

  /// 开启本会话工具失败经验注入（builder 风格，消费并返回自身）。
  ///
  /// 由装配层从 `[session] tool_notes` 注入；未调用时默认关闭。
  pub fn with_tool_notes(mut self, tool_notes: bool) -> Self {
    self.tool_notes = tool_notes;
    self
  }

  /// 注入单次生成的最大输出 token 数（builder 风格，消费并返回自身）。
  ///
  /// 由装配层从默认模型的 `max_tokens` 注入；`None` 时沿用提供方默认。
  pub fn with_max_output_tokens(mut self, max_tokens: Option<u64>) -> Self {
    self.max_output_tokens = max_tokens;
    self
  }

  /// 注入审批通道（builder 风格，消费并返回自身）。
  ///
  /// 由装配层按交互形态注入；未调用时 `None` = 非交互模式，工具执行
  /// 链遇 `Ask` 维持 fail-closed 拒绝（历史行为）。
  pub fn with_approval(
    mut self,
    approval: Arc<dyn ra_tools::approval::ApprovalChannel>,
  ) -> Self {
    self.approval = Some(approval);
    self
  }

  /// 注入 webhook egress 出口（builder 风格，消费并返回自身）。
  ///
  /// 由装配层从 `[webhooks]` 配置构造（端点为空时传 `None`——零开销）。
  /// 出口挂在会话事件中心上，`AgentStart` / `AgentEnd` 经旁路队列
  /// 异步投递，CLI 与 serve 两条运行路径都生效。
  pub fn with_webhook_egress(
    mut self,
    egress: Option<crate::webhook::WebhookEgress>,
  ) -> Self {
    self.session_events.set_webhook_egress(egress);
    self
  }

  /// 注入共享的会话事件中心（builder 风格，消费并返回自身）。
  ///
  /// 子代理门面与本门面共享同一 `SessionEventHub`：按会话 key 分频道，
  /// 子会话事件进子 key 频道，订阅方用子 key 即可收到，父会话频道
  /// 不受影响。未调用时门面自建独立中心（既有行为不变）。
  pub fn with_session_event_hub(mut self, hub: SessionEventHub) -> Self {
    self.session_events = hub;
    self
  }

  /// 公共 `LoopConfig` 装配入口：`prompt_messages` 与 `continue_run` 共用。
  ///
  /// 子代理会话强制关闭 `planning` / `reflection` / `tool_notes`：反思与
  /// 修订计划都按普通助手消息落库并进 `LoopReport.new_messages`，而被
  /// `extract_reply` 取为最终答案的正是最后一条有文本的助手消息；关闭
  /// 三开关可覆盖装配层注入值，保证子任务结果不被计划 / 反思文本覆盖。
  fn loop_config(
    &self,
    session: &crate::session::Session,
    attribution: RunAttribution,
  ) -> LoopConfig {
    let subagent = session.kind() == SessionKind::Subagent;
    let mut config = LoopConfig::for_session(session)
      .with_attribution(attribution)
      .with_max_iterations(self.max_iterations)
      .with_budget(self.budget.clone())
      .with_planning(!subagent && self.planning)
      .with_reflection(!subagent && self.reflection)
      .with_tool_notes(!subagent && self.tool_notes)
      .with_max_output_tokens(self.max_output_tokens);
    if let Some(sink) = &self.checkpoint {
      config = config.with_checkpoint(sink.clone());
    }
    if let Some(channel) = &self.approval {
      config = config.with_approval(channel.clone());
    }
    config
  }

  /// 订阅指定会话的事件流（broadcast 扇出，多订阅方各自持副本）。
  ///
  /// 与全局 [`subscribe`](Self::subscribe) 的区别：只投递该会话键的事件，
  /// 供多用户服务模式隔离使用。首次订阅时 lazily 建通道。
  pub fn subscribe_session(
    &self,
    session_key: &str,
  ) -> broadcast::Receiver<AgentEvent> {
    self.session_events.subscribe(session_key)
  }

  /// 取会话级事件中心的共享克隆（DashMap 经 `Arc` 共享）。
  ///
  /// 供宿主层构造审批通道等投影发射方：克隆体与本体的通知投递、
  /// 订阅指向同一组会话通道。
  pub fn session_event_hub(&self) -> SessionEventHub {
    self.session_events.clone()
  }

  /// 订阅指定会话的宿主投影帧流（审批通知等；与事件流独立）。
  pub fn subscribe_session_notifications(
    &self,
    session_key: &str,
  ) -> broadcast::Receiver<serde_json::Value> {
    self.session_events.subscribe_notifications(session_key)
  }

  /// 按会话模型 override 解析本回合生效的 [`LoopDeps`]。
  ///
  /// `BaseAgent.deps` 是运行期一次性构建（构造时注入、prompt 时
  /// 直传引用），不存在每回合重建点，因此这里走「每回合克隆并修补
  /// `model` 字段」路径：override 存在时以 `deps.clone()` 起底、替换
  /// 模型，否则原样复用。provider 维度由 Gateway 目录按模型解析，
  /// override 只改 `ModelId`。
  fn effective_deps(&self, session: &crate::session::Session) -> LoopDeps {
    match session.model_override() {
      Some((_, model)) => {
        let mut deps = self.deps.clone();
        deps.model = model;
        deps
      }
      None => self.deps.clone(),
    }
  }

  /// 读取会话用量快照（`/usage` 等展示入口）；会话不存在返回 `None`。
  pub async fn usage_snapshot(
    &self,
    session_key: &str,
  ) -> Option<UsageSnapshot> {
    self
      .sessions
      .get(session_key)
      .await
      .map(|session| session.usage().snapshot())
  }

  /// 提交一批消息并驱动循环跑完，返回本次新增消息。
  ///
  /// `attribution` 由调用方生成：`run_id` 进入
  /// 循环 tracing 与 JSONL 记录；失败路径循环把产出移入归集器，调用方
  /// 据此精确补写落盘。
  ///
  /// # Errors
  ///
  /// 会话创建失败、会话忙（重入拒绝）、上下文构建失败或迭代超限时
  /// 返回 `agent.*` 域错误。
  pub async fn prompt_messages(
    &self,
    session_key: &str,
    msgs: Vec<Message>,
    attribution: RunAttribution,
  ) -> RiboResult<Vec<Message>> {
    let session = self.sessions.get_or_create(session_key).await?;

    // 会话键进归因（调用方未显式设置时）：工具钩子与审计按会话区分
    let mut attribution = attribution;
    if attribution.session_key.is_none() {
      attribution.session_key = Some(session_key.to_string());
    }

    let config = self.loop_config(&session, attribution);

    let emitter: Arc<dyn AgentEmitter> = Arc::new(DualEmitter::new(
      self.emitter.clone(),
      self.session_events.clone(),
      session_key,
    ));
    let report = run_agent_loop(
      &self.effective_deps(&session),
      &session,
      msgs,
      &config,
      emitter,
    )
    .await?;
    Ok(report.new_messages)
  }

  /// 续跑入口（无新 prompt）：会话不存在时返回 `agent.session_not_found`。
  ///
  /// 归因语义同 [`BaseAgent::prompt_messages`]。
  ///
  /// # Errors
  ///
  /// 同 [`BaseAgent::prompt_messages`]；另加会话不存在错误。
  pub async fn continue_run(
    &self,
    session_key: &str,
    attribution: RunAttribution,
  ) -> RiboResult<Vec<Message>> {
    let session = self
      .sessions
      .get(session_key)
      .await
      .ok_or_else(|| session_not_found(session_key))?;
    let mut attribution = attribution;
    if attribution.session_key.is_none() {
      attribution.session_key = Some(session_key.to_string());
    }
    let config = self.loop_config(&session, attribution);
    let emitter: Arc<dyn AgentEmitter> = Arc::new(DualEmitter::new(
      self.emitter.clone(),
      self.session_events.clone(),
      session_key,
    ));
    let report = run_agent_loop_continue(
      &self.effective_deps(&session),
      &session,
      &config,
      emitter,
    )
    .await?;
    Ok(report.new_messages)
  }

  /// 向运行中会话插队一条 steering 消息；会话不存在或无活动运行时
  /// 返回 `false`（不排队）。
  pub async fn steer(&self, session_key: &str, message: Message) -> bool {
    let Some(session) = self.sessions.get(session_key).await else {
      return false;
    };
    // 仅活动运行可插队：空闲会话应走 follow_up（下次运行语义）
    if !session.is_running() {
      return false;
    }
    session.enqueue_steering(message);
    tracing::info!(session_key = %session_key, "steering message enqueued");
    true
  }

  /// 排入 follow-up：本次运行停止后驱动续跑；会话不存在则创建。
  ///
  /// # Panics
  ///
  /// 会话创建失败时 panic（内存实现不会发生；若未来引入持久化实现
  /// 再改为错误返回）。
  pub async fn follow_up(&self, session_key: &str, message: Message) {
    let session = self
      .sessions
      .get_or_create(session_key)
      .await
      .expect("get_or_create cannot fail for in-memory provider");
    session.enqueue_follow_up(message);
    tracing::info!(session_key = %session_key, "follow-up message enqueued");
  }

  /// 会话的注入队列是否仍有待处理消息。
  pub async fn has_queued_messages(&self, session_key: &str) -> bool {
    self
      .sessions
      .get(session_key)
      .await
      .is_some_and(|s| s.has_queued_messages())
  }

  /// 请求取消指定会话的当前运行；会话不存在或无活动运行时返回 `false`。
  ///
  /// 仅触发会话取消根（abort 树级联到 LLM 流与工具执行），
  /// 不直接 kill 任务；取消不是错误路径，循环以 `Aborted` 收敛。
  pub async fn stop(&self, session_key: &str) -> bool {
    let Some(session) = self.sessions.get(session_key).await else {
      return false;
    };
    if !session.is_running() {
      return false;
    }
    session.abort_cancel();
    tracing::info!(session_key = %session_key, "abort requested for active run");
    true
  }
}

#[async_trait::async_trait]
impl Agent for BaseAgent {
  async fn prompt(
    &self,
    session_key: &str,
    text: &str,
  ) -> RiboResult<Vec<Message>> {
    // trait 入口无外部归因：就地生成默认归因（run_id 仍进日志与记录）
    self
      .prompt_messages(
        session_key,
        vec![user_text_message(text)],
        RunAttribution::new(),
      )
      .await
  }

  async fn stop(&self, session_key: &str) -> bool {
    BaseAgent::stop(self, session_key).await
  }

  async fn has_active_tasks(&self, session_key: &str) -> bool {
    self
      .sessions
      .get(session_key)
      .await
      .is_some_and(|s| s.is_running())
  }

  fn subscribe(&self) -> broadcast::Receiver<AgentEvent> {
    self.emitter.subscribe()
  }
}

#[cfg(test)]
mod tests {
  use std::sync::Arc;

  use ra_core::{
    error::Severity,
    message::{Message, StopReason},
  };
  use ra_provider::adapters::mock::MockStep;

  use super::*;
  use crate::{
    error::{CONTEXT_BUILD_ERROR, SESSION_BUSY, SESSION_NOT_FOUND},
    session::SessionManager,
    test_support::*,
  };

  /// 构造挂载 mock 网关与工具桩的 BaseAgent，附会话表句柄。
  fn test_agent(
    steps: Vec<MockStep>,
    tools: MockTools,
  ) -> (BaseAgent, Arc<SessionManager>) {
    let sessions = Arc::new(SessionManager::new());
    let deps = make_deps(mock_gateway(steps), Arc::new(tools));
    (BaseAgent::new(deps, sessions.clone()), sessions)
  }

  // 场景：prompt 正常完成。
  // 预期：返回本次新增消息（用户输入 + 助手回复），会话运行状态复位。
  #[tokio::test]
  async fn prompt_returns_new_messages() {
    let (agent, sessions) = test_agent(
      vec![complete_step(StopReason::Stop, text_assistant("reply"))],
      MockTools::new(ToolBehavior::Ok),
    );

    let messages = agent.prompt("s1", "hi").await.expect("正常完成");

    assert_eq!(messages.len(), 2);
    assert!(matches!(&messages[0], Message::User(_)));
    assert!(matches!(&messages[1], Message::Assistant(_)));

    let session = sessions.get("s1").await.expect("会话已创建");
    assert_eq!(session.snapshot(), messages);
    assert!(!session.is_running());
  }

  // 场景：subscribe 订阅生命周期事件。
  // 预期：一次运行收到 agent_start..agent_end 全序列（过滤状态事件），
  // 恰好一个终态事件。
  #[tokio::test]
  async fn subscribe_receives_lifecycle_events() {
    let (agent, _sessions) = test_agent(
      vec![complete_step(StopReason::Stop, text_assistant("reply"))],
      MockTools::new(ToolBehavior::Ok),
    );
    let mut rx = agent.subscribe();

    agent.prompt("s1", "hi").await.expect("正常完成");

    let mut tags = Vec::new();
    loop {
      match rx.try_recv() {
        Ok(event) => {
          let terminal = event.is_terminal();
          // 状态事件与生命周期事件同流共存，此处只收集生命周期序。
          if !matches!(event, AgentEvent::TurnStateChanged(_)) {
            tags.push(event.type_tag());
          }
          if terminal {
            break;
          }
        }
        Err(broadcast::error::TryRecvError::Empty) => break,
        Err(other) => panic!("订阅端不应出错: {other:?}"),
      }
    }
    assert_eq!(
      tags,
      vec![
        "agent_start",
        "turn_start",
        "message_start",
        "message_end",
        "message_start",
        "message_end",
        "turn_end",
        "agent_end",
      ]
    );
  }

  // 场景：continue_run 会话不存在。
  // 预期：返回 agent.session_not_found（Warning 级）。
  #[tokio::test]
  async fn continue_run_missing_session_is_not_found() {
    let (agent, _sessions) =
      test_agent(Vec::new(), MockTools::new(ToolBehavior::Ok));

    let err = agent
      .continue_run("ghost", RunAttribution::new())
      .await
      .expect_err("会话不存在应报错");

    assert_eq!(err.code(), SESSION_NOT_FOUND);
    assert_eq!(err.severity(), &Severity::Warning);
  }

  // 场景：continue_run 空转录（会话已存在但无消息）。
  // 预期：返回 agent.context_build_error，运行状态复位。
  #[tokio::test]
  async fn continue_run_empty_transcript_fails_context_build() {
    let (agent, sessions) =
      test_agent(Vec::new(), MockTools::new(ToolBehavior::Ok));
    let session = sessions.get_or_create("s1").await.expect("预建会话");

    let err = agent
      .continue_run("s1", RunAttribution::new())
      .await
      .expect_err("空转录不可续跑");

    assert_eq!(err.code(), CONTEXT_BUILD_ERROR);
    assert!(!session.is_running());
  }

  // 场景：continue_run 转录尾条为助手消息（续跑前置不满足）。
  // 预期：返回 agent.context_build_error，运行状态复位。
  #[tokio::test]
  async fn continue_run_ending_with_assistant_fails_context_build() {
    let (agent, sessions) =
      test_agent(Vec::new(), MockTools::new(ToolBehavior::Ok));
    let session = sessions.get_or_create("s1").await.expect("预建会话");
    session.append_messages(&[Message::from(text_assistant("done"))]);

    let err = agent
      .continue_run("s1", RunAttribution::new())
      .await
      .expect_err("尾条为助手消息不可续跑");

    assert_eq!(err.code(), CONTEXT_BUILD_ERROR);
    assert!(!session.is_running());
  }

  // 场景：steer 会话不存在。
  // 预期：返回 false（不排队）。
  #[tokio::test]
  async fn steer_missing_session_returns_false() {
    let (agent, _sessions) =
      test_agent(Vec::new(), MockTools::new(ToolBehavior::Ok));

    let queued = agent.steer("ghost", user_text_message("inject")).await;

    assert!(!queued);
  }

  // 场景：steer 会话存在但无活动运行。
  // 预期：返回 false（空闲会话应走 follow-up 语义），队列保持为空。
  #[tokio::test]
  async fn steer_idle_session_returns_false() {
    let (agent, sessions) =
      test_agent(Vec::new(), MockTools::new(ToolBehavior::Ok));
    sessions.get_or_create("s1").await.expect("预建会话");

    let queued = agent.steer("s1", user_text_message("inject")).await;

    assert!(!queued);
    assert!(!agent.has_queued_messages("s1").await);
  }

  // 场景：stop 会话不存在或无活动运行。
  // 预期：均返回 false，取消根不被触发。
  #[tokio::test]
  async fn stop_returns_false_without_active_run() {
    let (agent, sessions) =
      test_agent(Vec::new(), MockTools::new(ToolBehavior::Ok));

    assert!(!agent.stop("ghost").await);

    let session = sessions.get_or_create("s1").await.expect("预建会话");
    assert!(!agent.stop("s1").await);
    assert!(!session.cancel_is_aborted());
  }

  // 场景：follow_up 会话不存在时创建并入队。
  // 预期：has_queued_messages 观测到待处理消息。
  #[tokio::test]
  async fn follow_up_queues_message_and_creates_session() {
    let (agent, _sessions) =
      test_agent(Vec::new(), MockTools::new(ToolBehavior::Ok));

    agent.follow_up("s1", user_text_message("next")).await;

    assert!(agent.has_queued_messages("s1").await);
  }

  // 场景：continue_run 正常续跑（转录尾条非助手消息）。
  // 预期：返回续跑产出的助手回复，运行状态复位。
  #[tokio::test]
  async fn continue_run_completes_from_existing_transcript() {
    let (agent, sessions) = test_agent(
      vec![complete_step(StopReason::Stop, text_assistant("resumed"))],
      MockTools::new(ToolBehavior::Ok),
    );
    // 预置转录：尾条为 User（满足续跑前置校验）
    let session = sessions.get_or_create("s1").await.expect("会话就绪");
    session.append_messages(&[user_text_message("earlier")]);

    let messages = agent
      .continue_run("s1", RunAttribution::new())
      .await
      .expect("续跑应正常完成");

    assert_eq!(messages.len(), 1);
    let Message::Assistant(assistant) = &messages[0] else {
      panic!("新增消息应为助手回复，实际 {:?}", messages[0])
    };
    assert_eq!(assistant.stop_reason, StopReason::Stop);
    assert!(!agent.has_active_tasks("s1").await);
  }

  // 场景：steer 向运行中会话插队。
  // 预期：返回 true，消息进入 steering 队列（has_queued_messages 为真）。
  #[tokio::test]
  async fn steer_enqueues_for_running_session() {
    let (agent, sessions) =
      test_agent(Vec::new(), MockTools::new(ToolBehavior::Ok));
    let session = sessions.get_or_create("s1").await.expect("会话就绪");
    // 手动置位运行标志，模拟活动运行中的会话
    session
      .running
      .store(true, std::sync::atomic::Ordering::Release);

    assert!(agent.steer("s1", user_text_message("inject")).await);
    assert!(session.has_queued_messages());
  }

  // 场景：Agent trait 的 stop / has_active_tasks 委托固有方法。
  // 预期：经 trait 对象调用，无会话时 stop 返回 false、无活动任务。
  #[tokio::test]
  async fn agent_trait_stop_delegates_to_inherent_method() {
    let (agent, _sessions) =
      test_agent(Vec::new(), MockTools::new(ToolBehavior::Ok));
    let trait_object: Arc<dyn Agent> = Arc::new(agent);

    assert!(!trait_object.stop("missing").await);
    assert!(!trait_object.has_active_tasks("missing").await);
  }

  // 场景：effective_deps 按会话 override 解析本回合模型。
  // 预期：无 override 时 model 保持装配默认 mock-model；写入
  // override 后 model 被替换为新值，gateway / tools 字段不变。
  #[test]
  fn effective_deps_resolves_session_model_override() {
    let (agent, _sessions) =
      test_agent(Vec::new(), MockTools::new(ToolBehavior::Ok));
    let session = crate::session::Session::new("s1");

    assert_eq!(agent.effective_deps(&session).model.as_str(), "mock-model");

    let model_ref = (
      ra_provider::ids::ProviderId::parse("mock").expect("合法 provider id"),
      ra_provider::ids::ModelId::parse("m2").expect("合法 model id"),
    );
    session.set_model_override(Some(model_ref));
    assert_eq!(agent.effective_deps(&session).model.as_str(), "m2");
  }

  // 场景：BaseAgent 级重入拒绝与 stop 取消（挂起工具 + 信号收敛）。
  // 预期：工具挂起期间第二次 prompt 返回 agent.session_busy；stop 触发后
  // 首次运行以 Ok（Aborted 收敛）返回，运行标志复位。
  #[tokio::test]
  async fn reentry_rejected_then_stop_aborts_first_run() {
    let (agent, _sessions) = test_agent(
      vec![complete_step(
        StopReason::ToolUse,
        assistant_with_tool_calls(vec![tool_call(
          "c1",
          "echo",
          serde_json::json!({ "text": "hi" }),
        )]),
      )],
      MockTools::new(ToolBehavior::Hang),
    );
    let agent = Arc::new(agent);

    // 首次运行进入工具挂起
    let first = {
      let agent = agent.clone();
      tokio::spawn(async move { agent.prompt("s1", "hi").await })
    };
    while !agent.has_active_tasks("s1").await {
      tokio::task::yield_now().await;
    }

    // 重入被 CAS 门禁拒绝
    let err = agent
      .prompt("s1", "second")
      .await
      .expect_err("重入应被拒绝");
    assert_eq!(err.code(), SESSION_BUSY);

    // stop 触发取消，首次运行以中止收敛
    assert!(agent.stop("s1").await);
    let messages = first
      .await
      .expect("任务不应 panic")
      .expect("中止路径应正常返回");
    assert!(!messages.is_empty());
    assert!(!agent.has_active_tasks("s1").await);

    // 运行结束后广播出口仍可正常订阅（emitter 生命周期独立于单次运行）
    let mut rx = agent.subscribe();
    agent
      .prompt("s1", "after stop")
      .await
      .expect("再次运行正常");
    assert!(matches!(rx.try_recv(), Ok(AgentEvent::AgentStart)));
  }

  // 场景：子会话强制关闭 planning / reflection / tool_notes，
  // prompt_messages 与 continue_run 两条入口共用同一 LoopConfig 装配函数。
  // 预期：子会话三个开关恒为 false，回合只产出最终答案（不被计划 /
  // 反思文本覆盖）；用户会话仍保留装配层注入的三个开关。
  #[tokio::test]
  async fn subagent_disables_reasoning_flags_on_both_entries() {
    let sessions = Arc::new(SessionManager::new());
    let deps = make_deps(
      mock_gateway(vec![
        complete_step(StopReason::Stop, text_assistant("final answer")),
        complete_step(StopReason::Stop, text_assistant("second answer")),
      ]),
      Arc::new(MockTools::new(ToolBehavior::Ok)),
    );
    let agent = BaseAgent::new(deps, sessions.clone())
      .with_planning(true)
      .with_reflection(true)
      .with_tool_notes(true);

    let sub = sessions
      .get_or_create_with_usage(
        "parent/sub/1",
        Arc::new(crate::usage::UsageLedger::new()),
        SessionKind::Subagent,
        Some("parent".to_string()),
      )
      .await
      .expect("创建子会话");
    let sub_cfg = agent.loop_config(&sub, RunAttribution::new());
    assert!(
      !sub_cfg.planning && !sub_cfg.reflection && !sub_cfg.tool_notes,
      "子会话三开关应强制关闭"
    );
    let user = sessions
      .get_or_create("parent")
      .await
      .expect("创建用户会话");
    let user_cfg = agent.loop_config(&user, RunAttribution::new());
    assert!(
      user_cfg.planning && user_cfg.reflection && user_cfg.tool_notes,
      "用户会话应保留装配层开关"
    );

    let first = agent
      .prompt_messages(
        "parent/sub/1",
        vec![crate::traits::user_text_message("任务")],
        RunAttribution::new(),
      )
      .await
      .expect("prompt_messages 成功");
    assert_eq!(first.len(), 2, "子会话不应产出计划或反思消息");
    assert_eq!(assistant_reply_text(&first), "final answer");

    sub.append_messages(&[crate::traits::user_text_message("继续")]);
    let second = agent
      .continue_run("parent/sub/1", RunAttribution::new())
      .await
      .expect("continue_run 成功");
    assert_eq!(assistant_reply_text(&second), "second answer");
  }

  /// 取最后一条有文本的助手消息正文（与 `extract_reply` 同口径）。
  fn assistant_reply_text(messages: &[Message]) -> String {
    for message in messages.iter().rev() {
      if let Message::Assistant(assistant) = message {
        let text: String = assistant
          .content
          .iter()
          .filter_map(|block| match block {
            ra_core::message::Content::Text(text) => {
              Some(text.content.as_str())
            }
            _ => None,
          })
          .collect();
        if !text.is_empty() {
          return text;
        }
      }
    }
    String::new()
  }
}
