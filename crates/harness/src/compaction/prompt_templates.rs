use super::*;

/// 本次压缩的判定原因（可观测性，提示门控）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactionReason {
  /// 压缩未启用。
  Disabled,
  /// 估算未超预算，无需压缩。
  BelowThreshold,
  /// 无安全切点，无法切分。
  NoSplit,
  /// 滞回区间内：上下文增长不显著，复用上次摘要（不调 LLM）。
  HysteresisSuppressed,
  /// 冷却期内：复用上次摘要（不调 LLM）。
  CooldownSuppressed,
  /// 本轮生成了新摘要（增量或全量重建）。
  Summarized,
  /// 摘要链路首次失败且预判可安全保留原文：本轮原样发送。
  SummaryDeferred,
  /// 摘要调用失败（建流 / 流内 Error / 空文本 / 超时），滑窗回退。
  SummaryFailed,
  /// 会话取消：终止信号不视为摘要模型故障，不计数、不降级。
  Cancelled,
}

/// 单次压缩的产出。
///
/// 失败路径（回退滑窗）仍返回完整结构体，只是 `summary = None`。
#[derive(Debug, Clone, PartialEq)]
pub struct CompactionOutcome {
  /// 送入模型的最终消息序列。
  pub messages: Vec<Message>,
  /// 摘要文本；未触发、未配置摘要模型或摘要失败时为 `None`。
  pub summary: Option<String>,
  /// 被移出消息序列的消息条数（未触发为 0）。
  pub truncated: usize,
  /// 判定原因（提示门控）：`Summarized` → 成功提示，
  /// `SummaryFailed` → 失败提示；
  /// 冷却抑制 / 滞回复用不发射提示。
  pub reason: CompactionReason,
  /// 本轮是否执行了全量重建（强制重建可观测）。
  pub rebuild: bool,
  /// 无摘要且实际发生截断 → `system_prompt` 追加 `<compaction-fallback>`。
  pub fallback_hint: bool,
  /// 冷却期复用过期摘要的轮数 N → 追加 `<conversation-summary-outdated>`。
  pub outdated_hint: Option<u32>,
  /// 本轮被摘要替代移出视图的 prefix 估算 token（压缩三态统计"已压缩量"，
  /// 未触发 / 未切分为 0）。
  pub compressed_tokens: usize,
}

impl CompactionOutcome {
  /// 构造「未触发压缩」产出（原样返回消息）。
  pub(crate) fn noop(messages: &[Message], reason: CompactionReason) -> Self {
    Self {
      messages: messages.to_vec(),
      summary: None,
      truncated: 0,
      reason,
      rebuild: false,
      fallback_hint: false,
      outdated_hint: None,
      compressed_tokens: 0,
    }
  }
}

/// 摘要链路默认总截止秒数（`CompactionConfig.summary_timeout_secs` 的缺省值；
/// 分支摘要 `summarize_divergence` 也使用该常量，不读运行时配置）。
pub(crate) const DEFAULT_SUMMARY_TIMEOUT_SECS: u64 = 120;

/// 摘要输入上限自动取值比例（摘要模型窗口的 70%，窗口保护上限之一）。
pub(crate) const SUMMARY_INPUT_WINDOW_RATIO: f64 = 0.7;

/// defer 预判的安全余量 token（覆盖估算误差与 provider 固定开销的一部分）。
pub(crate) const DEFER_SAFETY_MARGIN_TOKENS: usize = 1024;

/// 轮内切分后 recent 以 Assistant 开头（或为空）时补入的合成 User 消息文本。
pub(crate) const SYNTHETIC_USER_TEXT: &str =
  "[earlier context summarized in system prompt; continuing]";

/// 首次 build 的 overhead 基准（约 200 token；模板 + 环境段初始长度）。
pub(crate) const INITIAL_OVERHEAD_TOKENS: usize = 200;

/// 结构化摘要的 JSON Schema（六字段模板；`structured_call` 据此校验）。
///
/// 用函数而非常量：`json!` 展开含运行时构造，不能进 `const`。
pub(crate) fn summary_schema() -> serde_json::Value {
  serde_json::json!({
    "type": "object",
    "required": [
      "goal",
      "constraints",
      "progress",
      "key_decisions",
      "next_steps",
      "critical_context"
    ],
    "properties": {
      "goal":             { "type": "string" },
      "constraints":      { "type": "array", "items": { "type": "string" } },
      "progress":         { "type": "object",
                            "required": ["done", "in_progress", "blocked"],
                            "properties": {
                              "done":        { "type": "array", "items": { "type": "string" } },
                              "in_progress": { "type": "array", "items": { "type": "string" } },
                              "blocked":     { "type": "array", "items": { "type": "string" } } } },
      "key_decisions":    { "type": "array", "items": { "type": "string" } },
      "next_steps":       { "type": "array", "items": { "type": "string" } },
      "critical_context": { "type": "array", "items": { "type": "string" } }
    }
  })
}

/// 全量摘要指令：用英文避免中英混排（与模型指令语言一致）。
///
/// schema 由 `ResponseFormat` 硬约束，指令只描述字段语义与取舍。
pub(crate) const FULL_SUMMARY_INSTRUCTION: &str = "\
Summarize the earlier part of this conversation for a coding agent as a JSON object \
with exactly these fields: goal (string), constraints (array of strings), \
progress (object with done / in_progress / blocked arrays of strings), \
key_decisions (array of strings), next_steps (array of strings), \
critical_context (array of strings). \
Keep: user intents, decisions, file paths, function/type names, and unresolved problems. \
Drop: chit-chat, duplicated tool output, and already-applied patches.";

/// 增量摘要指令：上次摘要以 JSON 随输入下发，模型输出完整更新后的结构。
pub(crate) const INCREMENTAL_SUMMARY_INSTRUCTION: &str = "\
Update the following structured summary based on the new messages. \
The first user message contains the previous summary as JSON; \
output the complete updated JSON object with the same fields \
(goal, constraints, progress, key_decisions, next_steps, critical_context). \
Merge new facts into the existing structure; do not drop still-relevant entries.";

/// 增量摘要时，上次摘要前置文本块的包裹标签。
pub(crate) const PREVIOUS_SUMMARY_TAG: &str = "previous-summary";

/// 分支摘要指令：输入是回滚放弃的分叉段，模板与全量摘要
/// 同一 schema，只改取材侧重（尝试过什么、为何放弃）。
pub(crate) const BRANCH_SUMMARY_INSTRUCTION: &str = "\
Summarize the abandoned branch of this conversation for a coding agent as a JSON object \
with exactly these fields: goal (string), constraints (array of strings), \
progress (object with done / in_progress / blocked arrays of strings), \
key_decisions (array of strings), next_steps (array of strings), \
critical_context (array of strings). \
These messages are being abandoned by a rollback. \
Keep: what was attempted, why it is being abandoned, and anything worth remembering \
(file paths, decisions, dead ends). \
Drop: chit-chat, duplicated tool output, and already-applied patches.";

/// 上下文压缩器。
///
/// 持有网关、主模型（提供 `context_window` 预算）、per-session 状态表，
/// 以及可选的 JSONL 存储（摘要记录写入与重启恢复）。摘要失败先降级
/// （defer / 主模型回退），连续失败才滑窗；取消不视为摘要模型故障。
/// `Compactor` 经 `Arc` 共享，`compact(&self)` 可并发调用。
pub struct Compactor {
  /// LLM 网关（承载并发准入、熔断、重试）。
  pub(crate) gateway: Arc<Gateway>,
  /// 主模型（提供 `context_window` 与默认路由）。
  pub(crate) model: Model,
  /// effective summarizer 的模型窗口（装配期按配置解析传入）。
  ///
  /// `summarizer_model = None` 或同 id 时与主模型窗口一致；显式指定
  /// 小窗口模型时此值更小，摘要输入上限随之收紧。
  pub(crate) summarizer_context_window: u32,
  /// effective summarizer 的输出上限（摘要请求 `max_tokens`，用于输入预算预留）。
  pub(crate) summarizer_max_tokens: u32,
  /// per-session 压缩状态表（内部可变性，DashMap 天然并发安全）。
  pub(crate) states: DashMap<String, CompactionState>,
  /// 可选 JSONL 存储：写入摘要旁路记录 + 重启恢复。
  pub(crate) store: Option<Arc<JsonlSessionStore>>,
}
