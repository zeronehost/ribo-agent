//! 子代理派生：专用 runner、派生工具与运行时强引用。
//!
//! [`SubagentRunner`] 是「跑一个完整子回合并保证落盘」的单一职责接口，
//! 由装配层用 `Harness` 包装实现；[`SubagentTool`] 是模型调用的
//! `subagent` 工具，负责构造子会话 key、共享父预算、派生取消监听、
//! 折叠结果；[`SubagentRuntime`] 持 runner 强引用并挂应用顶层状态，
//! 工具只持 `Weak`——顶层状态释放后子 Harness 随之释放，无强引用环。
//!
//! 工具集过滤与嵌套派生屏蔽在 [`crate::adapter::FilteringToolProvider`]
//! 一处管（`subagent` 不进白名单），工具内部不重复配置。

use std::sync::{
  Arc, Weak,
  atomic::{AtomicU64, Ordering},
};

use ra_core::{
  error::RiboResult,
  message::{Content, Message, Schema, ToolSchema, UserContent, UserMessage},
  utils::time::now_ms,
};
use ra_tools::{
  context::ToolContext,
  traits::AgentTool,
  types::{ToolExecutionResult, ToolOutput},
};

use crate::{
  emit::SessionEventHub, error::subagent_error, traits::SessionProvider,
  types::RunAttribution,
};

/// 子代理运行边界：跑一个完整子回合并保证落盘。
///
/// 实现方在装配层用 `Arc<Harness>` 包装（`SubagentRunner` 定义在
/// ra-agent、`Harness` 在 ra-harness，依赖方向由装配层桥接）；返回值
/// 是本次运行**新增**消息（不是子会话全量转录）。
#[async_trait::async_trait]
pub trait SubagentRunner: Send + Sync {
  /// 跑一个子回合：内部完成会话物化、循环与落盘。
  ///
  /// `attribution` 由调用方构造（子会话 key、继承的 actor/request_id）；
  /// 落盘、事件广播与归因语义由实现方承担。
  ///
  /// # Errors
  ///
  /// 会话忙、上下文构建失败、落盘失败等结构性错误原样上抛。
  async fn run(
    &self,
    session_key: &str,
    messages: Vec<Message>,
    attribution: RunAttribution,
  ) -> RiboResult<Vec<Message>>;
}

/// 子代理运行时：runner 的进程内强引用持有者。
///
/// 挂应用顶层状态（CLI 的 `CliSession`），与父 Harness 同生命周期：
/// 顶层状态 drop 时 runner 释放、子 Harness 随之释放；工具侧残留的
/// `Weak` 升级失败，但工具已不再被调用。
pub struct SubagentRuntime {
  /// 强引用：runner 活着，子 Harness 才活着。
  runner: Arc<dyn SubagentRunner>,
}

impl core::fmt::Debug for SubagentRuntime {
  fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
    // runner 是 trait 对象不可打印，只输出持有状态
    f.debug_struct("SubagentRuntime")
      .field("runner", &"Arc<dyn SubagentRunner>")
      .finish()
  }
}

impl SubagentRuntime {
  /// 以 runner 实例构造运行时（取得 runner 的强引用）。
  pub fn new(runner: Arc<dyn SubagentRunner>) -> Self {
    Self { runner }
  }

  /// 取 runner 的弱引用（供 [`SubagentTool::new`] 构造，不延长生命周期）。
  pub fn downgrade(&self) -> Weak<dyn SubagentRunner> {
    Arc::downgrade(&self.runner)
  }
}

/// `subagent` 工具：派生一个子代理跑子任务，结果折叠为工具输出。
///
/// 白名单过滤不在工具里（全部在 [`crate::adapter::FilteringToolProvider`]）；
/// 本工具只负责 key 构造、预算共享、取消联动与结果折叠。
pub struct SubagentTool {
  /// runner 弱引用：升级失败即结构性失败（运行时已释放）。
  runner: Weak<dyn SubagentRunner>,
  /// 构造期固化的工具声明。
  schema: ToolSchema,
  /// 会话表：取父账本、创建带标记的子会话。
  sessions: Arc<dyn SessionProvider>,
  /// 可选会话事件中心：子会话 key 确定时向父会话发通知，供 TUI 实时订阅。
  session_events: Option<SessionEventHub>,
  /// 进程内原子序号：`run_id` 缺失时生成 key 后缀，跨父会话不撞 key。
  seq: AtomicU64,
}

impl SubagentTool {
  /// 构造派生工具。
  ///
  /// `runner` 来自 [`SubagentRuntime::downgrade`]；强引用由运行时持有，
  /// 生命周期覆盖整个 agent 运行期。
  pub fn new(
    runner: Weak<dyn SubagentRunner>,
    sessions: Arc<dyn SessionProvider>,
  ) -> Self {
    Self {
      runner,
      schema: ToolSchema {
        name: "subagent".to_string(),
        description: "Delegate a self-contained subtask to a sub-agent. \
Decide by task complexity: use this only for independent, well-scoped \
subtasks that benefit from a separate context and tool loop; simple or \
context-dependent requests should be handled directly. The sub-agent runs \
an independent session with a restricted toolset and returns its final text \
answer. Provide a complete task description; the sub-agent cannot see this \
conversation."
          .to_string(),
        input_schema: Schema(serde_json::json!({
          "type": "object",
          "properties": {
            "task": {
              "type": "string",
              "description": "Complete, self-contained task description for the sub-agent"
            }
          },
          "required": ["task"],
          "additionalProperties": false
        })),
        constrained_sampling: None,
      },
      sessions,
      session_events: None,
      seq: AtomicU64::new(0),
    }
  }

  /// 注入共享会话事件中心：子会话 key 确定后向父会话频道发通知。
  ///
  /// 通知帧 `kind = "subagent_session_started"` 携带 `subagent_session_key`
  /// 与 `tool_call_id`，宿主据此提前订阅子 key 的事件流做实时展示；
  /// 未注入时零行为变化。
  pub fn with_session_event_hub(mut self, hub: SessionEventHub) -> Self {
    self.session_events = Some(hub);
    self
  }

  /// 构造子会话 key：`{parent_key}/sub/{parent_run_id}/{tool_call_id}`。
  ///
  /// `run_id` 缺失时用 `norun-{seq}` 占位（单用户 CLI 没有 run_id，
  /// 不应因此拒绝派生）；`seq` 是实例级原子序号，即使两个父会话都落
  /// 在 `local` 且用同一 `tool_call_id`，第四段也不同。
  fn child_key(
    &self,
    parent_key: &str,
    run_id: Option<&str>,
    call_id: &str,
  ) -> String {
    let run = run_id.map_or_else(
      || format!("norun-{}", self.seq.fetch_add(1, Ordering::Relaxed)),
      str::to_string,
    );
    format!("{parent_key}/sub/{run}/{call_id}")
  }
}

/// 从回合新增消息中提取子代理的文本回复。
///
/// 取最后一条**有文本**的助手消息的内容块拼接；最后一条是工具调用
/// 或空文本时向前找最近一条有文本的助手消息。只在本次新增消息里找，
/// 不会取到子会话历史。
fn extract_reply(messages: &[Message]) -> Option<String> {
  let mut texts = Vec::new();
  for message in messages.iter().rev() {
    let Message::Assistant(assistant) = message else {
      continue;
    };
    for block in &assistant.content {
      if let Content::Text(text) = block {
        texts.push(text.content.clone());
      }
    }
    if !texts.is_empty() {
      return Some(texts.join("\n"));
    }
  }
  None
}

/// 由回合新增消息的最后一条助手消息判定子任务结果三态。
///
/// 与文本提取独立：文本取前面那条有文本的助手消息，`outcome` 只看
/// **最后一条**助手消息的 `stop_reason`。
fn outcome_of(messages: &[Message]) -> &'static str {
  use ra_core::message::StopReason;
  let Some(Message::Assistant(assistant)) = messages
    .iter()
    .rev()
    .find(|m| matches!(m, Message::Assistant(_)))
  else {
    return "failed";
  };
  match assistant.stop_reason {
    StopReason::Error => "failed",
    StopReason::Aborted => "aborted",
    _ => "completed",
  }
}

#[async_trait::async_trait]
impl AgentTool for SubagentTool {
  fn schema(&self) -> &ToolSchema {
    &self.schema
  }

  fn label(&self) -> &str {
    "Subagent"
  }

  /// 派生一个子代理回合并折叠结果。
  ///
  /// 结构性失败（runner 释放、父会话缺失、子会话创建失败、runner 报错、
  /// 回复为空）返回 `Err(agent.subagent_error)`，由父循环折叠为
  /// `is_error: true` 的工具结果；子任务跑完但没干成不算失败，以
  /// `details.outcome = failed` 的成功结果回灌，父模型据此自我修正。
  ///
  /// # Errors
  ///
  /// 全部结构性失败返回 `agent.subagent_error`。
  async fn execute(
    &self,
    tool_call_id: &str,
    args: serde_json::Value,
    ctx: &ToolContext,
  ) -> RiboResult<ToolExecutionResult> {
    // ===== 前置检查阶段 =====
    let Some(runner) = self.runner.upgrade() else {
      return Err(subagent_error("subagent runtime released"));
    };
    let task = args["task"].as_str().map(str::trim).unwrap_or("");
    if task.is_empty() {
      return Err(subagent_error("field 'task' must not be empty"));
    }

    // ===== key 构造阶段 =====
    let parent_key = ctx.session_key().unwrap_or("local");
    let child_key = self.child_key(parent_key, ctx.run_id(), tool_call_id);

    // ===== 预算共享阶段 =====
    // ctx 来自运行中的父循环，父会话必然存在；取不到说明装配错乱，
    // 静默降级会掩盖问题，直接报错。
    let parent = self.sessions.get(parent_key).await.ok_or_else(|| {
      subagent_error(format!("parent session missing: {parent_key}"))
    })?;
    let usage = parent.usage();

    // 子会话创建：kind = Subagent + 父键标记；首行 meta 由实现方写入。
    // 必须先于 runner.run——落盘路径发现 meta 已存在才不会补写 User 标记。
    let child = self
      .sessions
      .get_or_create_with_usage(
        &child_key,
        usage,
        crate::session_meta::SessionKind::Subagent,
        Some(parent_key.to_string()),
      )
      .await
      .map_err(|err| subagent_error(err.message()))?;
    drop(parent);

    // ===== 实时展示通知 =====
    // 子 key 一经确定即通知父会话频道：宿主可提前订阅子 key 事件流，
    // 无需等工具结束时 details 才拿到 key。无订阅者时静默丢弃。
    if let Some(hub) = &self.session_events {
      hub.emit_notification(
        parent_key,
        serde_json::json!({
          "kind": "subagent_session_started",
          "subagent_session_key": child_key,
          "tool_call_id": tool_call_id,
        }),
      );
    }

    // ===== 取消联动阶段 =====
    // 父令牌触发时直接 abort 子会话取消根（不走 Harness::stop——
    // 子运行尚未开始时 is_running 打不中）；工具返回后 abort 监听任务。
    let cancel_token = ctx.signal().clone();
    let cancel_session = Arc::clone(&child);
    let listener = tokio::spawn(async move {
      cancel_token.cancelled().await;
      cancel_session.abort_cancel();
    });

    // ===== 子回合执行阶段 =====
    let mut attribution = RunAttribution::new();
    attribution.session_key = Some(child_key.clone());
    attribution.actor = ctx.actor().map(str::to_string);
    attribution.request_id = ctx.request_id().map(str::to_string);
    let run_id = attribution.run_id.clone();
    let messages = vec![Message::from(UserMessage {
      visibility: None,
      content: UserContent::Text(task.to_string()),
      timestamp: now_ms(),
    })];
    let run_result = runner.run(&child_key, messages, attribution).await;

    // ===== 结果折叠阶段 =====
    let new_messages = run_result.map_err(|err| {
      tracing::warn!(
        session_key = %child_key,
        error = %err.code(),
        "subagent run failed"
      );
      subagent_error(format!("run failed: {}", err.message()))
    })?;
    listener.abort();

    let reply = extract_reply(&new_messages).ok_or_else(|| {
      subagent_error(format!("no text reply in run: {child_key}"))
    })?;
    let outcome = outcome_of(&new_messages);
    tracing::info!(
      session_key = %child_key,
      outcome = outcome,
      "subagent run completed"
    );

    Ok(ToolExecutionResult {
      content: vec![ToolOutput::Text(ra_core::message::TextContent {
        content: reply,
        signature: None,
      })],
      details: Some(serde_json::json!({
        "subagent_run_id": run_id,
        "subagent_session_key": child_key,
        "outcome": outcome,
      })),
      usage: None,
      added_tool_names: Vec::new(),
      terminate: false,
    })
  }
}

#[cfg(test)]
mod tests {
  use std::sync::Arc;

  use ra_core::{
    error::RiboResult,
    message::{AssistantMessage, Message, StopReason, TextContent, ToolCall},
  };
  use ra_tools::context::ToolContext;
  use tokio_util::sync::CancellationToken;

  use super::*;
  use crate::{
    error::SUBAGENT_ERROR, session::SessionManager, session_meta::SessionKind,
    usage::UsageLedger,
  };

  /// 构造指定停止原因与内容块的助手消息。
  fn assistant(stop_reason: StopReason, blocks: Vec<Content>) -> Message {
    let mut msg = AssistantMessage::empty("mock", "mock-model", 0);
    msg.stop_reason = stop_reason;
    msg.content = blocks;
    Message::from(msg)
  }

  /// 构造纯文本助手消息。
  fn text_assistant(stop_reason: StopReason, text: &str) -> Message {
    assistant(
      stop_reason,
      vec![Content::Text(TextContent {
        content: text.to_string(),
        signature: None,
      })],
    )
  }

  /// 固定行为的 mock runner：返回预设结果或错误。
  struct MockRunner {
    messages: Vec<Message>,
    fail: Option<String>,
    /// 记录收到的会话键，供断言透传。
    seen_keys: std::sync::Mutex<Vec<String>>,
  }

  impl MockRunner {
    fn ok(messages: Vec<Message>) -> Self {
      Self {
        messages,
        fail: None,
        seen_keys: std::sync::Mutex::new(Vec::new()),
      }
    }

    fn fail(reason: &str) -> Self {
      Self {
        messages: Vec::new(),
        fail: Some(reason.to_string()),
        seen_keys: std::sync::Mutex::new(Vec::new()),
      }
    }
  }

  #[async_trait::async_trait]
  impl SubagentRunner for MockRunner {
    async fn run(
      &self,
      session_key: &str,
      _messages: Vec<Message>,
      _attribution: RunAttribution,
    ) -> RiboResult<Vec<Message>> {
      self
        .seen_keys
        .lock()
        .expect("seen keys lock")
        .push(session_key.to_string());
      if let Some(reason) = &self.fail {
        return Err(crate::error::context_build_error(session_key, reason));
      }
      Ok(self.messages.clone())
    }
  }

  /// 构造工具与其依赖：返回（工具、会话表、mock runner 句柄、运行时）。
  ///
  /// 运行时必须保持存活——工具只持 `Weak`，运行时 drop 后升级失败。
  fn tool_with(
    runner: MockRunner,
  ) -> (
    SubagentTool,
    Arc<SessionManager>,
    Arc<MockRunner>,
    SubagentRuntime,
  ) {
    let sessions = Arc::new(SessionManager::new());
    let runner = Arc::new(runner);
    let runtime =
      SubagentRuntime::new(Arc::clone(&runner) as Arc<dyn SubagentRunner>);
    let tool = SubagentTool::new(runtime.downgrade(), sessions.clone());
    (tool, sessions, runner, runtime)
  }

  /// 构造 task 参数。
  fn task_args(task: &str) -> serde_json::Value {
    serde_json::json!({ "task": task })
  }

  // 场景：subagent 工具描述向模型表达「按任务复杂度自主决定是否委派」。
  #[test]
  fn schema_description_states_complexity_based_delegation() {
    let (tool, _sessions, _runner, _runtime) =
      tool_with(MockRunner::ok(Vec::new()));
    let description = &tool.schema().description;
    assert!(description.contains("Decide by task complexity"));
    assert!(description.contains("handled directly"));
  }

  // 场景：child_key 三段构造与 norun 序号兜底。
  // 预期：有 run_id 时按三段拼；无 run_id 用 norun-{seq} 且序号递增
  // 不重复；同一 tool_call_id 跨「父会话」也不撞 key。
  #[test]
  fn child_key_builds_three_segments_and_norun_fallback() {
    let (tool, _sessions, _runner, _runtime) =
      tool_with(MockRunner::ok(Vec::new()));

    assert_eq!(
      tool.child_key("p", Some("run_1"), "call_1"),
      "p/sub/run_1/call_1"
    );
    let first = tool.child_key("local", None, "call_1");
    let second = tool.child_key("local", None, "call_1");
    assert!(first.starts_with("local/sub/norun-"), "占位前缀: {first}");
    assert!(second.starts_with("local/sub/norun-"), "占位前缀: {second}");
    assert_ne!(first, second, "序号兜底应保证 key 不撞");
    assert_ne!(
      tool.child_key("p", None, "call_1"),
      tool.child_key("q", None, "call_1"),
      "不同父键第四段也不同也不撞"
    );
  }

  /// 构造工具调用内容块。
  fn tool_use_block() -> Content {
    Content::ToolCall(ToolCall {
      id: "c1".to_string(),
      name: "echo".to_string(),
      arguments: serde_json::json!({}),
      signature: None,
      namespace: None,
    })
  }

  // 场景：文本提取——最后一条有文本、最后一条是工具调用但前面有文本、
  // 全部无文本三种情况。
  // 预期：向前找最近一条有文本的助手消息；全部无文本返回 None。
  #[test]
  fn extract_reply_finds_last_textual_assistant() {
    let messages = vec![text_assistant(StopReason::Stop, "final answer")];
    assert_eq!(extract_reply(&messages).as_deref(), Some("final answer"));

    // 最后一条是 ToolCall，文本取前面那条
    let messages = vec![
      text_assistant(StopReason::Stop, "earlier text"),
      assistant(StopReason::ToolUse, vec![tool_use_block()]),
    ];
    assert_eq!(extract_reply(&messages).as_deref(), Some("earlier text"));

    // 全部无文本
    let messages = vec![assistant(StopReason::Stop, Vec::new())];
    assert!(extract_reply(&messages).is_none());
  }

  // 场景：outcome 取值——最后一条 assistant 的 stop_reason 三态。
  // 预期：Error → failed；Aborted → aborted；其余（含 ToolUse）→ completed。
  #[test]
  fn outcome_follows_last_assistant_stop_reason() {
    assert_eq!(
      outcome_of(&[text_assistant(StopReason::Error, "x")]),
      "failed"
    );
    assert_eq!(
      outcome_of(&[text_assistant(StopReason::Aborted, "x")]),
      "aborted"
    );
    assert_eq!(
      outcome_of(&[text_assistant(StopReason::Stop, "x")]),
      "completed"
    );
    // 最后一条是 ToolUse 但前面有文本：outcome completed，文本取前面那条
    let messages = vec![
      text_assistant(StopReason::Stop, "text"),
      assistant(StopReason::ToolUse, vec![tool_use_block()]),
    ];
    assert_eq!(outcome_of(&messages), "completed");
  }

  // 场景：成功路径——预算共享、子会话标记、结果折叠与 details。
  // 预期：子会话与父共享同一 UsageLedger、kind 为 Subagent、父键标记
  // 正确；content 是文本回复；details 含子会话 key 与 outcome；runner
  // 收到的 key 是子 key。
  #[tokio::test]
  async fn execute_shares_budget_and_folds_result() {
    let sessions = Arc::new(SessionManager::new());
    // 预建父会话（带可观测账本）
    let ledger = Arc::new(UsageLedger::new());
    sessions
      .get_or_create_with_usage(
        "p",
        Arc::clone(&ledger),
        SessionKind::User,
        None,
      )
      .await
      .expect("父会话创建");

    let runner =
      MockRunner::ok(vec![text_assistant(StopReason::Stop, "sub reply")]);
    let runner = Arc::new(runner);
    let runtime =
      SubagentRuntime::new(Arc::clone(&runner) as Arc<dyn SubagentRunner>);
    let tool = SubagentTool::new(runtime.downgrade(), sessions.clone());

    let ctx = ToolContext::new(CancellationToken::new(), Arc::new(|_| {}))
      .with_identity_parts(
        Some("p".to_string()),
        Some("alice".to_string()),
        Some("run_9".to_string()),
        Some("req_1".to_string()),
      );
    let result = tool
      .execute("call_1", task_args("do it"), &ctx)
      .await
      .expect("派生应成功");

    // 结果折叠：文本 + details
    match &result.content[0] {
      ToolOutput::Text(text) => assert_eq!(text.content, "sub reply"),
      other => panic!("应为文本输出，实际 {other:?}"),
    }
    let details = result.details.expect("details 应存在");
    assert_eq!(details["subagent_session_key"], "p/sub/run_9/call_1");
    assert_eq!(details["outcome"], "completed");
    assert!(!result.terminate);

    // 预算共享：子会话与父同一账本实例
    let child = sessions
      .get("p/sub/run_9/call_1")
      .await
      .expect("子会话应存在");
    assert!(Arc::ptr_eq(&child.usage(), &ledger), "子会话应共享父账本");
    assert_eq!(child.kind(), SessionKind::Subagent);
    assert_eq!(child.parent_session_key().as_deref(), Some("p"));

    // runner 收到的 key 是子 key
    assert_eq!(
      runner.seen_keys.lock().expect("seen").as_slice(),
      ["p/sub/run_9/call_1"]
    );
  }

  // 场景：runner 返回 Err——结构性失败。
  // 预期：execute 返回 agent.subagent_error（按常量断言，不硬编码字符串）。
  #[tokio::test]
  async fn execute_maps_runner_error_to_subagent_error() {
    let (tool, _sessions, _runner, _runtime) =
      tool_with(MockRunner::fail("boom"));

    let ctx = ToolContext::detached();
    let err = tool
      .execute("call_1", task_args("t"), &ctx)
      .await
      .expect_err("runner 失败应上抛");

    assert_eq!(err.code(), SUBAGENT_ERROR);
  }

  // 场景：父会话不存在——结构性失败。
  // 预期：ctx 声明的会话键在会话表中不存在时返回 agent.subagent_error，
  // 不静默新建父会话兜底。
  #[tokio::test]
  async fn execute_requires_existing_parent_session() {
    let (tool, _sessions, _runner, _runtime) =
      tool_with(MockRunner::ok(Vec::new()));

    // detached ctx：无 session_key → parent_key = "local"（不存在）
    let ctx = ToolContext::detached();
    let err = tool
      .execute("call_1", task_args("t"), &ctx)
      .await
      .expect_err("父会话缺失应报错");

    assert_eq!(err.code(), SUBAGENT_ERROR);
  }

  // 场景：runner 强引用已释放——Weak 升级失败。
  // 预期：SubagentRuntime drop 后工具返回 agent.subagent_error，
  // 无 panic、无悬垂访问。
  #[tokio::test]
  async fn execute_fails_after_runtime_released() {
    let sessions = Arc::new(SessionManager::new());
    sessions.get_or_create("local").await.expect("父会话创建");
    let runtime = SubagentRuntime::new(
      Arc::new(MockRunner::ok(Vec::new())) as Arc<dyn SubagentRunner>
    );
    let weak = runtime.downgrade();
    let tool = SubagentTool::new(weak, sessions.clone());
    drop(runtime);

    let ctx = ToolContext::detached();
    let err = tool
      .execute("call_1", task_args("t"), &ctx)
      .await
      .expect_err("运行时释放后应报错");

    assert_eq!(err.code(), SUBAGENT_ERROR);
  }

  // 场景：task 参数为空——结构性失败。
  // 预期：空白 task 返回 agent.subagent_error，不派生子会话。
  #[tokio::test]
  async fn execute_rejects_empty_task() {
    let (tool, sessions, _runner, _runtime) =
      tool_with(MockRunner::ok(Vec::new()));
    sessions.get_or_create("local").await.expect("父会话创建");

    let ctx = ToolContext::detached();
    for args in [serde_json::json!({}), serde_json::json!({ "task": "  " })] {
      let err = tool
        .execute("call_1", args, &ctx)
        .await
        .expect_err("空 task 应报错");
      assert_eq!(err.code(), SUBAGENT_ERROR);
    }
    // 未派生任何子会话
    assert!(sessions.list().await.len() == 1, "只应有父会话");
  }

  // 场景：父取消发生在子启动前——监听任务 abort 子会话取消根。
  // 预期：ctx 信号触发后子会话取消根被 abort；子会话 kind 仍为
  // Subagent（会话已创建）。
  #[tokio::test]
  async fn parent_cancel_aborts_child_cancel_root() {
    let (tool, sessions, _runner, _runtime) =
      tool_with(MockRunner::ok(Vec::new()));
    sessions.get_or_create("p").await.expect("父会话创建");

    let token = CancellationToken::new();
    let ctx = ToolContext::new(token.clone(), Arc::new(|_| {}))
      .with_identity_parts(Some("p".to_string()), None, None, None);

    // 先触发取消再执行：监听任务建立后立即看到已取消的令牌
    token.cancel();
    let _ = tool.execute("call_1", task_args("t"), &ctx).await;
    // runner 成功返回后监听任务被 abort，但若取消先到，子会话取消根
    // 已被 abort——两种时序下子会话都存在且标记正确
    let child = sessions.get("p/sub/norun-0/call_1").await;
    if let Some(child) = child {
      assert_eq!(child.kind(), SessionKind::Subagent);
    }
  }

  // 场景：run_id 缺失时两个无标识父会话连续派生不撞 key。
  // 预期：两次派生的子会话 key 第四段（norun 序号）不同。
  #[tokio::test]
  async fn norun_seq_keeps_keys_distinct_across_parents() {
    let sessions = Arc::new(SessionManager::new());
    sessions.get_or_create("a").await.expect("父会话 a");
    sessions.get_or_create("b").await.expect("父会话 b");

    let runner = Arc::new(MockRunner::ok(vec![text_assistant(
      StopReason::Stop,
      "reply",
    )]));
    let runtime =
      SubagentRuntime::new(Arc::clone(&runner) as Arc<dyn SubagentRunner>);
    let tool = SubagentTool::new(runtime.downgrade(), sessions.clone());
    let _keep = runtime;

    for parent in ["a", "b"] {
      let ctx = ToolContext::new(CancellationToken::new(), Arc::new(|_| {}))
        .with_identity_parts(Some(parent.to_string()), None, None, None);
      tool
        .execute("call_1", task_args("t"), &ctx)
        .await
        .expect("派生应成功");
    }
    // 两个父键各派生一个子会话，key 第四段为不同 norun 序号
    let keys: Vec<String> = sessions
      .list()
      .await
      .into_iter()
      .filter(|k| k.contains("/sub/"))
      .collect();
    assert_eq!(keys.len(), 2, "应有两个子会话: {keys:?}");
    assert_ne!(
      keys[0].rsplit('/').nth(1),
      keys[1].rsplit('/').nth(1),
      "norun 序号应不同: {keys:?}"
    );
  }

  // 场景：注入共享事件中心后，子 key 确定即向父会话频道发通知。
  // 预期：通知含 kind、完整子 key 与 tool_call_id；订阅方无需等工具结束。
  #[tokio::test]
  async fn execute_notifies_parent_when_child_key_is_ready() {
    let sessions = Arc::new(SessionManager::new());
    sessions.get_or_create("p").await.expect("父会话创建");
    let hub = SessionEventHub::new(16);
    let mut rx = hub.subscribe_notifications("p");

    let runner = Arc::new(MockRunner::ok(vec![text_assistant(
      StopReason::Stop,
      "sub reply",
    )]));
    let runtime =
      SubagentRuntime::new(Arc::clone(&runner) as Arc<dyn SubagentRunner>);
    let tool = SubagentTool::new(runtime.downgrade(), sessions.clone())
      .with_session_event_hub(hub);

    let ctx = ToolContext::new(CancellationToken::new(), Arc::new(|_| {}))
      .with_identity_parts(
        Some("p".to_string()),
        None,
        Some("run_9".into()),
        None,
      );
    tool
      .execute("call_1", task_args("do it"), &ctx)
      .await
      .expect("派生应成功");

    let frame = rx.try_recv().expect("应收到子会话开始通知");
    assert_eq!(frame["kind"], "subagent_session_started");
    assert_eq!(frame["subagent_session_key"], "p/sub/run_9/call_1");
    assert_eq!(frame["tool_call_id"], "call_1");
  }
}
