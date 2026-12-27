//! 主循环的运行时类型：请求上下文、运行配置、结果报告与依赖集合。

use std::sync::{
  Arc, Mutex,
  atomic::{AtomicU64, Ordering},
};

use ra_core::{
  message::{Content, Message},
  utils::time::now_ms,
};
use ra_provider::{gateway::Gateway, ids::ModelId};
use tokio_util::sync::CancellationToken;

use crate::{
  queue::PendingMessageQueue,
  session::Session,
  traits::{ContextProvider, RunPersister, ToolProvider},
  turn_state::TurnFinish,
  usage::{BudgetConfig, UsageLedger},
};

/// 主循环的请求上下文：每轮 LLM 请求前的完整状态。
///
/// 由 [`ContextProvider`] 构建并逐轮演进：
/// `messages` 随助手消息、工具结果回灌与队列注入不断追加。
///
/// 标记 `#[non_exhaustive]`：未来新增状态位（如压缩状态）不再破坏性变更。
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct AgentContext {
  /// 系统提示（多模态，空表示无）。
  pub system_prompt: Vec<Content>,
  /// 对话转录（含 prompt、注入消息、助手消息、工具结果）。
  pub messages: Vec<Message>,
  /// 本轮是否触发了新摘要：`run_agent_loop` 据此发射
  /// `Compaction { failed: false }`。冷却抑制 / 复用摘要为 `false`。
  pub compaction_triggered: bool,
  /// 本轮摘要调用是否失败回退（失败留痕）：据此发射
  /// `Compaction { failed: true }`。与 `compaction_triggered` 互斥，
  /// 二者皆 `false` 表示本轮未执行压缩。
  pub compaction_failed: bool,
}

impl AgentContext {
  /// crate 内构造器：`#[non_exhaustive]` 下外部 crate 无法用字面量构造
  ///（[`ContextProvider`] 的宿主实现走此入口）。
  pub fn new(
    system_prompt: Vec<Content>,
    messages: Vec<Message>,
    compaction_triggered: bool,
    compaction_failed: bool,
  ) -> Self {
    Self {
      system_prompt,
      messages,
      compaction_triggered,
      compaction_failed,
    }
  }
}

/// 进程内回合序号：与时间戳一起构成 `run_id`（不引入 uuid 依赖；
/// 跨重启冲突概率极低，记录层去重由 `partial` / `run_end` 协同承担）。
static RUN_SEQ: AtomicU64 = AtomicU64::new(0);

/// 生成回合唯一标识：`r{时间戳十六进制}-{进程内序号}`。
///
/// 由 [`RunAttribution::new`] 调用；调用方（Harness 门面）在回合入口
/// 生成后透传给循环，与 JSONL 记录、Err 出口 tracing 共用同一 ID。
pub fn generate_run_id() -> String {
  let seq = RUN_SEQ.fetch_add(1, Ordering::Relaxed);
  format!("r{:x}-{seq}", now_ms())
}

/// 回合归因上下文：一次回合的唯一标识与产出归集器。
///
/// 调用方（通常 `ra-harness` 的会话门面）在回合入口生成并经
/// [`LoopConfig::with_attribution`] 传入循环：
///
/// - `run_id` 写入 JSONL 消息记录并进入 Err 出口 tracing，日志与落盘
///   记录可互相关联；
/// - `produced` 归集器由循环在**失败路径**收尾时用 `mem::take` 填充全部
///   产出（成功路径保持为空，调用方直接消费返回值，不做常态复制）；
///   调用方失败兜底路径据此按 `run_id` 精确补写落盘，替代「调用前后
///   快照长度切片」。切片在重入门禁拒绝的调用上会把并发运行方的
///   产出误归属本调用：`session_busy` 已短路，其余错误路径持运行权、
///   切片恰为本回合产出，但该不变式是隐式的；归集器把它变成结构性保证。
#[derive(Clone)]
pub struct RunAttribution {
  /// 本次回合唯一标识。
  pub run_id: String,
  /// 产出归集器：失败路径由 `run_agent_loop` 填充，成功路径保持为空。
  pub produced: Arc<Mutex<Vec<Message>>>,
  /// 会话键（门面入口自动填充；工具钩子 / 审计按会话区分时使用）。
  pub session_key: Option<String>,
  /// 请求主体标识（token 对应的用户；服务层贯通后填充，当前留空）。
  pub actor: Option<String>,
  /// 外部请求标识（HTTP 请求 ID / RPC 命令 ID；同上留空）。
  pub request_id: Option<String>,
}

impl RunAttribution {
  /// 生成新的归因上下文（`run_id` 进程内唯一，归集器为空）。
  pub fn new() -> Self {
    Self {
      run_id: generate_run_id(),
      produced: Arc::new(Mutex::new(Vec::new())),
      session_key: None,
      actor: None,
      request_id: None,
    }
  }
}

impl Default for RunAttribution {
  fn default() -> Self {
    Self::new()
  }
}

impl core::fmt::Debug for RunAttribution {
  fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
    // 归集器内的消息体可能很大，Debug 只输出 run_id 与条数
    let produced_len = self.produced.lock().map(|p| p.len()).unwrap_or(0);
    f.debug_struct("RunAttribution")
      .field("run_id", &self.run_id)
      .field("produced_len", &produced_len)
      .finish()
  }
}

/// 逐轮落盘的触发策略。
///
/// 触发点位于轮次边界（上一轮 `CheckingCancellation` 判定续跑之后、
/// 本轮 `BuildingRequest` 之前），把截至当前的回合产出增量落盘；
/// 最后一轮的产出由门面在回合收尾补齐。两个阈值二选一满足即触发。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckpointPolicy {
  /// 未落盘差量累计字节阈值（`0` = 关闭字节触发，仅按轮次触发）。
  pub max_bytes: usize,
  /// 自上次落盘以来的轮次阈值（`1` = 每轮落盘，崩溃最多丢当前一轮）。
  pub max_turns: usize,
}

impl CheckpointPolicy {
  /// 默认字节阈值：关闭字节触发。
  ///
  /// 可由配置 `[session]` 段覆盖（经装配层注入 [`BaseAgent`](crate::agent::BaseAgent)）。
  pub const DEFAULT_MAX_BYTES: usize = ra_core::defaults::CHECKPOINT_MAX_BYTES;
  /// 默认轮次阈值：每轮落盘。
  pub const DEFAULT_MAX_TURNS: usize = ra_core::defaults::CHECKPOINT_MAX_TURNS;
}

impl Default for CheckpointPolicy {
  fn default() -> Self {
    Self {
      max_bytes: Self::DEFAULT_MAX_BYTES,
      max_turns: Self::DEFAULT_MAX_TURNS,
    }
  }
}

/// 逐轮落盘的触发边界：策略 + 写盘实现。
///
/// 经 [`LoopConfig::with_checkpoint`] 注入循环；`LoopConfig.checkpoint`
/// 为 `None` 时关闭逐轮落盘（默认），回合仍由门面在收尾全量落盘。
#[derive(Clone)]
pub struct CheckpointSink {
  /// 触发策略。
  pub policy: CheckpointPolicy,
  /// 写盘实现（生产实现包装 `JsonlSessionStore`）。
  pub persister: Arc<dyn RunPersister>,
}

impl core::fmt::Debug for CheckpointSink {
  fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
    // trait 对象不可打印，只输出策略字段
    f.debug_struct("CheckpointSink")
      .field("policy", &self.policy)
      .finish_non_exhaustive()
  }
}

/// 主循环运行配置。
///
/// 队列与取消信号按会话注入：[`LoopConfig::for_session`] 复用会话内聚的
/// 队列与取消根，使外部注入（steer / follow_up）与停止（stop）能
/// 直接影响运行中的循环。
#[derive(Clone)]
pub struct LoopConfig {
  /// 最大迭代轮数（一"轮" = 一次助手响应 + 其工具批），超限返回
  /// `agent.max_iterations` 错误。
  pub max_iterations: usize,
  /// steering 队列：轮间注入（工具批落定后、下次 LLM 调用前排水）。
  pub steering: Arc<Mutex<PendingMessageQueue>>,
  /// follow-up 队列：本应停止时排水，续跑新一轮。
  pub follow_up: Arc<Mutex<PendingMessageQueue>>,
  /// 取消信号（abort 树根，来自会话的取消根 `AbortHandle`）。
  pub signal: CancellationToken,
  /// 回合归因：`run_id` 唯一标识与产出归集器。
  /// `for_session` 生成默认值；上层门面用 [`LoopConfig::with_attribution`]
  /// 覆盖为自己生成的实例，使日志、落盘记录与调用方共享同一 `run_id`。
  pub attribution: RunAttribution,
  /// 逐轮落盘兜底；`None` = 关闭（默认）。
  pub checkpoint: Option<CheckpointSink>,
  /// 预算限额；默认全 0 = 不限额，轮首检查会话累计。
  pub budget: BudgetConfig,
  /// 会话用量账本句柄；由 [`LoopConfig::for_session`] 从会话
  /// 取得同一份 `Arc`，使循环记账与展示端读到同一累计值。
  pub usage: std::sync::Arc<UsageLedger>,
  /// 审批通道：`None` = 非交互模式，before 钩子 `Ask` 维持 fail-closed
  /// 拒绝；交互形态（REPL / TUI / RPC / HTTP）装配时注入，使工具执行
  /// 链能挂起等待人工决策。
  pub approval: Option<Arc<dyn ra_tools::approval::ApprovalChannel>>,
  /// 回合前的显式规划开关。默认关闭；开启后每个回合先
  /// 按 schema 产出结构化计划再进工具循环，失败或超预算自动降级。
  pub planning: bool,
  /// 失败触发的反思阶段开关。默认关闭；开启后连续工具批次失败或
  /// 接近迭代上限时插入一次结构化反思，失败或超预算自动降级。
  pub reflection: bool,
  /// 本会话工具失败经验注入开关。默认关闭；开启后记录脱敏的失败
  /// 摘要，由上下文装配器在请求末尾追加临时经验段（不进转录）。
  pub tool_notes: bool,
  /// 单次生成的最大输出 token 数；`None` 表示沿用提供方默认。
  /// 由装配层从默认模型声明注入，同时用于请求体下发与硬预算输出预留。
  pub max_output_tokens: Option<u64>,
}

impl LoopConfig {
  /// 默认最大迭代轮数。
  ///
  /// 150 轮为经验值：覆盖「读十几个文件 + 分析 + 总结」这类中等任务，
  /// 同时保留循环保护。可由配置 `[session] max_iterations` 覆盖。
  pub const DEFAULT_MAX_ITERATIONS: usize = ra_core::defaults::MAX_ITERATIONS;

  /// 由会话构造配置：复用会话内聚的队列与取消根。
  ///
  /// steering / follow-up 队列与取消令牌均克隆自会话字段，
  /// 保证循环内排水与会话上的注入接口操作同一状态。
  pub fn for_session(session: &Session) -> Self {
    Self {
      max_iterations: Self::DEFAULT_MAX_ITERATIONS,
      steering: session.steering_queue.clone(),
      follow_up: session.follow_up_queue.clone(),
      signal: session.cancel_token(),
      attribution: RunAttribution::new(),
      checkpoint: None,
      budget: BudgetConfig::default(),
      usage: session.usage().clone(),
      // 审批通道由宿主装配层按交互形态注入；缺省无通道
      approval: None,
      // 规划层默认关闭：装配层按 `[session] planning` 注入
      planning: false,
      // 反思与工具失败经验默认关闭：装配层按对应 `[session]` 字段注入
      reflection: false,
      tool_notes: false,
      max_output_tokens: None,
    }
  }

  /// 覆盖最大迭代轮数（builder 风格，消费并返回自身）。
  pub fn with_max_iterations(mut self, max_iterations: usize) -> Self {
    self.max_iterations = max_iterations;
    self
  }

  /// 覆盖回合归因上下文（builder 风格，消费并返回自身）。
  ///
  /// 上层门面在回合入口生成 [`RunAttribution`] 后由此注入，使循环
  /// tracing、失败补写与 JSONL 记录共用调用方的 `run_id`。
  pub fn with_attribution(mut self, attribution: RunAttribution) -> Self {
    self.attribution = attribution;
    self
  }

  /// 启用软阈值 checkpoint 兜底（builder 风格，消费并返回自身）。
  ///
  /// 由门面在装配时注入（`BaseAgent::with_checkpoint` 透传）；不注入
  /// 时兜底关闭，保持「回合级批量写」的默认主路径。
  pub fn with_checkpoint(mut self, sink: CheckpointSink) -> Self {
    self.checkpoint = Some(sink);
    self
  }

  /// 注入预算限额（builder 风格，消费并返回自身）。
  ///
  /// 由装配层从 `[budget]` 段构造；未注入时全 0 = 不限额，保持旧行为。
  pub fn with_budget(mut self, budget: BudgetConfig) -> Self {
    self.budget = budget;
    self
  }

  /// 开启回合前显式规划（builder 风格，消费并返回自身）。
  ///
  /// 由装配层按 `[session] planning` 注入；默认关闭，关闭时规划阶段
  /// 整体短路，行为与未引入本字段前完全一致。
  pub fn with_planning(mut self, planning: bool) -> Self {
    self.planning = planning;
    self
  }

  /// 开启失败触发的反思阶段（builder 风格，消费并返回自身）。
  ///
  /// 由装配层按 `[session] reflection` 注入；默认关闭。关闭时反思阶段
  /// 整体短路，行为与未引入本字段前完全一致。
  pub fn with_reflection(mut self, reflection: bool) -> Self {
    self.reflection = reflection;
    self
  }

  /// 开启本会话工具失败经验注入（builder 风格，消费并返回自身）。
  ///
  /// 由装配层按 `[session] tool_notes` 注入；默认关闭。关闭时不记录
  /// 笔记、上下文不追加经验段。
  pub fn with_tool_notes(mut self, tool_notes: bool) -> Self {
    self.tool_notes = tool_notes;
    self
  }

  /// 注入单次生成的最大输出 token 数（builder 风格，消费并返回自身）。
  ///
  /// 由装配层从默认模型的 `max_tokens` 注入；`None` 时沿用提供方默认，
  /// 行为与未引入本字段前完全一致。
  pub fn with_max_output_tokens(mut self, max_tokens: Option<u64>) -> Self {
    self.max_output_tokens = max_tokens;
    self
  }

  /// 注入审批通道（builder 风格，消费并返回自身）。
  ///
  /// 交互形态装配时调用；非交互模式（print / json）不注入，工具执行
  /// 链遇 `Ask` 时维持 fail-closed 拒绝。
  pub fn with_approval(
    mut self,
    approval: Arc<dyn ra_tools::approval::ApprovalChannel>,
  ) -> Self {
    self.approval = Some(approval);
    self
  }
}

impl core::fmt::Debug for LoopConfig {
  fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
    // 审批通道为 trait 对象不可打印，只输出通道有无与确定性字段
    f.debug_struct("LoopConfig")
      .field("max_iterations", &self.max_iterations)
      .field("signal_cancelled", &self.signal.is_cancelled())
      .field("run_id", &self.attribution.run_id)
      .field("has_checkpoint", &self.checkpoint.is_some())
      .field("has_approval", &self.approval.is_some())
      .finish()
  }
}

/// 一次运行结束的原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoopOutcome {
  /// 正常完成：助手消息给出 Stop / ToolUse 尽头 / Length(无工具) 等
  /// 非错误停止。
  Completed,
  /// 被取消：终止助手消息为 `StopReason::Aborted` 或取消信号触发。
  Aborted,
  /// 失败：终止助手消息为 `StopReason::Error`。
  Failed,
}

impl LoopOutcome {
  /// 序列化层的 snake_case 拼写（`completed` / `aborted` / `failed`）。
  ///
  /// 仅供事件 JSON 化（`events_json`）与 webhook payload 等**序列化层**
  /// 使用；Rust 侧代码比较 outcome 一律用枚举变体，不比较字符串。
  pub fn as_str(&self) -> &'static str {
    match self {
      Self::Completed => "completed",
      Self::Aborted => "aborted",
      Self::Failed => "failed",
    }
  }
}

/// 一次运行的产出报告。
#[derive(Debug, Clone)]
pub struct LoopReport {
  /// 结束原因。
  pub outcome: LoopOutcome,
  /// 本次运行新增的消息（prompt + 注入 + 助手 + 工具结果），转录序。
  pub new_messages: Vec<Message>,
  /// 回合阶段诊断（转换历史 / 运行级指标与总计）；错误路径为 `None`。
  pub turn: Option<TurnFinish>,
  /// 本回合实际执行的反思次数（上限单回合 2 次）。
  pub reflections: usize,
}

/// 循环依赖集合：LLM 边界、工具边界与上下文构建边界。
///
/// 手工实现 [`Debug`]：trait 对象字段（`Arc<dyn ToolProvider>` 等）
/// 不可打印，只输出模型标识等确定性字段，避免泄露依赖内部状态。
#[derive(Clone)]
pub struct LoopDeps {
  /// LLM 网关（内含并发准入 / 熔断 / 重试 / 降级，不装箱为 Provider）。
  pub gateway: Arc<Gateway>,
  /// 本轮请求的模型。
  pub model: ModelId,
  /// 工具边界（ra-tools `ToolManager` 经 `ToolManagerAdapter` 注入）。
  pub tools: Arc<dyn ToolProvider>,
  /// 上下文构建边界（当前为直通实现，见 `PassthroughContextProvider`）。
  pub context_provider: Arc<dyn ContextProvider>,
}

impl core::fmt::Debug for LoopDeps {
  fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
    // trait 对象不可打印，只输出模型标识等确定性字段
    f.debug_struct("LoopDeps")
      .field("model", &self.model.as_str())
      .finish_non_exhaustive()
  }
}

#[cfg(test)]
mod tests {
  use std::sync::Arc;

  use super::*;
  use crate::{session::Session, test_support::*};

  // 场景：AgentContext 默认值。
  // 预期：系统提示与转录均为空（Clone/Default 派生语义正确）。
  #[test]
  fn agent_context_default_is_empty() {
    let context = AgentContext::default();

    assert!(context.system_prompt.is_empty());
    assert!(context.messages.is_empty());
    assert!(!context.compaction_triggered);
    assert!(!context.compaction_failed);
  }

  // 场景：LoopConfig::for_session 复用会话内聚的队列与取消根。
  // 预期：默认 150 轮；steering 队列与会话共享（会话入队后 config 侧可观测）；
  // abort 会话取消根后 config 信号同步触发。
  #[test]
  fn for_session_shares_queues_and_signal() {
    let session = Session::new("s1");
    let config = LoopConfig::for_session(&session);

    assert_eq!(config.max_iterations, LoopConfig::DEFAULT_MAX_ITERATIONS);
    assert_eq!(LoopConfig::DEFAULT_MAX_ITERATIONS, 150);

    // 队列共享：会话入队后 config 侧锁内可见（非克隆副本）
    session.enqueue_steering(crate::traits::user_text_message("inject"));
    assert_eq!(config.steering.lock().expect("steering 锁有效").len(), 1);

    // 信号联动：会话取消根触发后 config 信号同步取消
    assert!(!config.signal.is_cancelled());
    session.abort_cancel();
    assert!(config.signal.is_cancelled());
  }

  // 场景：with_max_iterations builder 覆盖默认轮数。
  // 预期：消费并返回自身，新值生效且不影响其他字段。
  #[test]
  fn with_max_iterations_overrides_limit() {
    let session = Session::new("s1");
    let config = LoopConfig::for_session(&session).with_max_iterations(1);

    assert_eq!(config.max_iterations, 1);
  }

  // 场景：with_attribution 覆盖默认归因。
  // 预期：run_id 与归集器替换为调用方实例；for_session 默认生成的
  // run_id 非空且进程内唯一。
  #[test]
  fn with_attribution_overrides_default() {
    let session = Session::new("s1");
    let config = LoopConfig::for_session(&session);
    assert!(!config.attribution.run_id.is_empty());
    assert!(
      config
        .attribution
        .produced
        .lock()
        .expect("归集器锁有效")
        .is_empty()
    );

    let override_attribution = RunAttribution::new();
    let config = config.with_attribution(override_attribution.clone());
    assert_eq!(config.attribution.run_id, override_attribution.run_id);
    assert!(
      Arc::ptr_eq(&config.attribution.produced, &override_attribution.produced),
      "归集器应为调用方实例本身（同一 Arc）"
    );
  }

  // 场景：RunAttribution::new 进程内 run_id 唯一。
  // 预期：连续生成的 run_id 互不相同。
  #[test]
  fn run_attribution_generates_unique_run_ids() {
    let a = RunAttribution::new();
    let b = RunAttribution::new();
    assert_ne!(a.run_id, b.run_id);
    assert!(a.run_id.starts_with('r'));
  }

  // 场景：CheckpointPolicy 默认值与 LoopConfig 默认关闭。
  // 预期：默认字节触发关闭（0）、每轮落盘（1）；for_session 无 checkpoint；
  // with_checkpoint 后启用。
  #[test]
  fn checkpoint_policy_defaults_and_loop_config_wiring() {
    let policy = CheckpointPolicy::default();
    assert_eq!(policy.max_bytes, CheckpointPolicy::DEFAULT_MAX_BYTES);
    assert_eq!(CheckpointPolicy::DEFAULT_MAX_BYTES, 0);
    assert_eq!(policy.max_turns, CheckpointPolicy::DEFAULT_MAX_TURNS);
    assert_eq!(CheckpointPolicy::DEFAULT_MAX_TURNS, 1);

    let session = Session::new("s1");
    let config = LoopConfig::for_session(&session);
    assert!(
      config.checkpoint.is_none(),
      "默认关闭逐轮落盘，保持回合级批量写主路径"
    );
  }

  // 场景：LoopOutcome 三变体的相等性。
  // 预期：同变体相等、异变体不等（收敛判定依赖 PartialEq）。
  #[test]
  fn loop_outcome_variants_compare() {
    assert_eq!(LoopOutcome::Completed, LoopOutcome::Completed);
    assert_eq!(LoopOutcome::Aborted, LoopOutcome::Aborted);
    assert_eq!(LoopOutcome::Failed, LoopOutcome::Failed);
    assert_ne!(LoopOutcome::Completed, LoopOutcome::Aborted);
    assert_ne!(LoopOutcome::Aborted, LoopOutcome::Failed);
    assert_ne!(LoopOutcome::Completed, LoopOutcome::Failed);
  }

  // 场景：LoopDeps 手工 Debug 输出（trait 对象字段不可打印）。
  // 预期：输出含结构名与模型标识，不含 trait 对象内部状态。
  #[test]
  fn loop_deps_debug_contains_model_id() {
    let deps = make_deps(
      mock_gateway(Vec::new()),
      Arc::new(MockTools::new(ToolBehavior::Ok)),
    );
    let debug = format!("{deps:?}");

    assert!(debug.contains("LoopDeps"), "调试输出应含结构名: {debug}");
    assert!(
      debug.contains("mock-model"),
      "调试输出应含模型标识: {debug}"
    );
  }

  // 场景：LoopReport 构造与 Clone（AgentEnd 载荷复用）。
  // 预期：字段原样携带，克隆体与原件相等。
  #[test]
  fn loop_report_clones_with_messages() {
    let report = LoopReport {
      outcome: LoopOutcome::Completed,
      new_messages: vec![crate::traits::user_text_message("hi")],
      turn: None,
      reflections: 1,
    };
    let clone = report.clone();

    assert_eq!(clone.outcome, LoopOutcome::Completed);
    assert_eq!(clone.new_messages, report.new_messages);
    assert!(clone.turn.is_none());
    assert_eq!(clone.reflections, 1);
  }
}
