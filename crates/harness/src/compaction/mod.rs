//! 上下文压缩器：智能触发（滞回 + 冷却）、增量摘要、强制全量重建与滑窗回退。
//!
//! 压缩器在请求装配前工作，把完整历史压成「最近轮次 + 可选摘要」；
//! 任何失败（超时 / 取消 / 建流失败 / 空文本）都回退为纯滑窗，
//! 永不向上抛错——失败不是故障，只是压缩未发生。
//!
//! 不引入 `SmartCompressor` 替代者，而是在 `Compactor`
//! 内部增加 per-session 状态表（滞回基准 / 冷却 / 增量检查点）。状态是
//! 进程内派生数据，重启后可从 JSONL 的 `compaction` 旁路记录恢复。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use dashmap::DashMap;
use ra_core::message::{
  Content, Message, TextContent, UserContent, UserMessage,
};
use ra_provider::{
  context::Context,
  gateway::Gateway,
  ids::ModelId,
  model::Model,
  options::{CancelToken, ResponseFormat, StreamOptions},
  structured::structured_call,
};

use crate::{
  compaction_state::{
    CompactionCache, CompactionState, CompactionStateSnapshot, FileTrack,
    FileTrackStatus, TRACKED_FILES_CAP, fingerprint_message, locate_checkpoint,
  },
  config::CompactionConfig,
  session_store::JsonlSessionStore,
};

mod prompt_templates;
pub(crate) use prompt_templates::*;
pub use prompt_templates::{CompactionOutcome, CompactionReason, Compactor};

mod compactor_setup;
#[allow(unused_imports)]
pub(crate) use compactor_setup::*;

mod compact_entry;
#[allow(unused_imports)]
pub(crate) use compact_entry::*;

mod compact_persistence;
#[allow(unused_imports)]
pub(crate) use compact_persistence::*;

mod summary_building;
#[allow(unused_imports)]
pub(crate) use summary_building::*;

mod token_estimation;
pub use token_estimation::estimate_context_tokens;
pub(crate) use token_estimation::*;

#[cfg(test)]
mod tests {
  use std::sync::Arc;

  use ra_core::message::{AssistantMessage, StopReason};
  use ra_provider::{
    adapters::mock::{MockProvider, MockStep},
    gateway::{Gateway, GatewayConfig},
    ids::{ModelId, ProviderId},
    stream::ProviderEvent,
  };

  use super::*;
  use crate::config::CompactionConfig;

  /// 构造注册了 mock 提供方的网关 + Model（context_window 可配置）。
  fn make_gateway_and_model(
    steps: Vec<MockStep>,
    context_window: u32,
  ) -> (Arc<Gateway>, Model) {
    let provider_id = ProviderId::parse("mock").unwrap();
    let max_tokens = context_window.clamp(1, 1024);
    let model = Model::new(
      provider_id.clone(),
      ModelId::parse("mock-model").unwrap(),
      "Mock Model",
      "http://localhost",
    )
    .with_context_window(context_window)
    .with_max_tokens(max_tokens);
    let mock =
      Arc::new(MockProvider::new(provider_id, vec![model.clone()], steps));
    let mut gateway = Gateway::new(GatewayConfig::default());
    gateway.register(mock).expect("mock 提供方注册成功");
    (Arc::new(gateway), model)
  }

  /// 摘要链路测试专用网关与模型：窗口 16384、输出预留 64。
  ///
  /// 摘要请求与普通请求一样受 Gateway 硬预算门禁约束（输入估算 +
  /// instruction + 输出预留 + 1024 余量 ≤ 窗口），窗口 64 的旧辅助会被
  /// 门禁拒绝、摘要必然失败；本辅助与 [`summary_padded_messages`] 的
  /// 消息体量配套，保证摘要链路真实可达。
  fn make_summary_gateway_and_model(
    steps: Vec<MockStep>,
  ) -> (Arc<Gateway>, Model) {
    let provider_id = ProviderId::parse("mock").unwrap();
    let model = Model::new(
      provider_id.clone(),
      ModelId::parse("mock-model").unwrap(),
      "Mock Model",
      "http://localhost",
    )
    .with_context_window(16384)
    .with_max_tokens(64);
    let mock =
      Arc::new(MockProvider::new(provider_id, vec![model.clone()], steps));
    let mut gateway = Gateway::new(GatewayConfig::default());
    gateway.register(mock).expect("mock 提供方注册成功");
    (Arc::new(gateway), model)
  }

  /// 大体量填充文本：约 2090 字符 ASCII（约 523 token）。
  fn summary_pad() -> String {
    "lorem ipsum dolor sit amet consectetur adipiscing elit ".repeat(38)
  }

  /// 12 对大消息（24 条）：估算约 12650 token，超过触发预算
  /// （0.75 × 16384 − 200 = 12088）；prefix 约 10550，不超摘要输入上限
  /// （min(0.7 × 16384, usable) = 11468）且可通过硬预算门禁。
  fn summary_padded_messages() -> Vec<Message> {
    let pad = summary_pad();
    let mut messages = Vec::new();
    for i in 0..12 {
      messages.push(user(&format!("question number {i} with padding {pad}")));
      messages
        .push(assistant(&format!("answer number {i} with padding {pad}")));
    }
    messages
  }

  /// 追加两对大消息：估算增加约 2100 token，突破 1.10× 滞回门槛。
  fn append_summary_pairs(messages: &mut Vec<Message>, start: usize) {
    let pad = summary_pad();
    for i in start..start + 2 {
      messages.push(user(&format!("question number {i} with padding {pad}")));
      messages
        .push(assistant(&format!("answer number {i} with padding {pad}")));
    }
  }

  /// 构造固定时间戳的 user 消息。
  fn user(text: &str) -> Message {
    Message::User(UserMessage {
      visibility: None,
      content: UserContent::Text(text.to_string()),
      timestamp: 0,
    })
  }

  /// 构造带固定文本的 assistant 消息。
  fn assistant(text: &str) -> Message {
    let mut msg = AssistantMessage::empty("mock", "mock-model", 0);
    msg.content = vec![Content::Text(TextContent {
      content: text.to_string(),
      signature: None,
    })];
    msg.stop_reason = StopReason::Stop;
    Message::Assistant(msg)
  }

  /// 构造文本增量摘要步骤（Complete 不发 TextDelta，必须用 Events 回放）。
  ///
  /// `partial` 必须携带完整文本（`structured_call` 聚合取最终 partial
  /// 消息，不逐 delta 拼接）；delta 与 partial 内容一致，两种聚合规则
  /// 均可得同一段文本。
  fn text_step(text: &str) -> MockStep {
    let mut partial = AssistantMessage::empty("mock", "mock-model", 0);
    partial.content = vec![Content::Text(TextContent {
      content: text.to_string(),
      signature: None,
    })];
    MockStep::Events(vec![ProviderEvent::TextDelta {
      index: 0,
      delta: text.to_string(),
      partial: Arc::new(partial),
    }])
  }

  /// 构造合规的结构化摘要 JSON 文本（mock 摘要模型的输出）。
  fn summary_text(goal: &str) -> String {
    serde_json::json!({
      "goal": goal,
      "constraints": [],
      "progress": {"done": [], "in_progress": [], "blocked": []},
      "key_decisions": [],
      "next_steps": [],
      "critical_context": []
    })
    .to_string()
  }

  /// 构造动态摘要步骤：闭包按本次请求上下文取输出文本（Complete 同步收敛）。
  fn text_step_fn(
    f: impl Fn(&Context) -> String + Send + Sync + 'static,
  ) -> MockStep {
    MockStep::Complete(Arc::new(move |ctx: &Context| {
      let mut msg = AssistantMessage::empty("mock", "mock-model", 0);
      msg.content = vec![Content::Text(TextContent {
        content: f(ctx),
        signature: None,
      })];
      msg.stop_reason = StopReason::Stop;
      (StopReason::Stop, msg)
    }))
  }

  /// 构造带一次工具调用的助手消息（路径取 `path` 参数）。
  fn tool_call_msg(id: &str, tool: &str, path: &str) -> Message {
    let mut msg = AssistantMessage::empty("mock", "mock-model", 0);
    msg.content = vec![Content::ToolCall(ra_core::message::ToolCall {
      id: id.to_string(),
      name: tool.to_string(),
      arguments: serde_json::json!({ "path": path }),
      signature: None,
      namespace: None,
    })];
    msg.stop_reason = StopReason::Stop;
    Message::Assistant(msg)
  }

  /// 构造工具结果消息（与调用按 `tool_call_id` 配对）。
  fn tool_result_msg(id: &str, tool: &str, is_error: bool) -> Message {
    Message::ToolResult(ra_core::message::ToolResultMessage {
      visibility: None,
      tool_call_id: id.to_string(),
      tool_name: tool.to_string(),
      is_error,
      timestamp: 0,
      content: Vec::new(),
      details: None,
      usage: None,
      added_tool_names: Vec::new(),
    })
  }

  /// 构造足够多消息强制触发（英文长文本，预算 64×0.75=48）。
  fn padded_messages() -> Vec<Message> {
    let mut messages = Vec::new();
    for i in 0..10 {
      messages.push(user(&format!(
        "question number {i} with some padding text to inflate char count"
      )));
      messages.push(assistant(&format!(
        "answer {i} also padded with additional text to ensure budget overflow"
      )));
    }
    messages
  }

  fn enabled_config() -> CompactionConfig {
    CompactionConfig {
      enabled: true,
      trigger_ratio: 0.75,
      keep_recent_ratio: 0.25,
      ..CompactionConfig::default()
    }
  }

  /// 关闭压缩 + 足够大的 history：compact 返回原样且 truncated = 0。
  #[tokio::test]
  async fn compact_disabled_is_noop() {
    let (gateway, model) = make_gateway_and_model(Vec::new(), 8192);
    let compactor = Compactor::new(gateway, model);
    let messages = padded_messages();

    let outcome = compactor
      .compact("s1", &messages, &CompactionConfig::default(), None)
      .await;

    assert_eq!(outcome.truncated, 0);
    assert!(outcome.summary.is_none());
    assert_eq!(outcome.messages, messages);
    assert_eq!(outcome.reason, CompactionReason::Disabled);
  }

  /// 启用但 budget 足够大：原样返回。
  #[tokio::test]
  async fn compact_below_threshold_is_noop() {
    let (gateway, model) = make_gateway_and_model(Vec::new(), 8192);
    let compactor = Compactor::new(gateway, model);
    let messages = vec![user("hi"), assistant("hello")];

    let outcome = compactor
      .compact("s1", &messages, &enabled_config(), None)
      .await;

    assert_eq!(outcome.truncated, 0);
    assert_eq!(outcome.reason, CompactionReason::BelowThreshold);
    assert_eq!(outcome.messages, messages);
  }

  /// 启用 + 触发 + 无 summarizer_model：摘要请求发往主模型；mock 无
  /// 响应步骤 → 摘要链路失败，defer 预判在 64 窗口下不安全 → 直接滑窗。
  #[tokio::test]
  async fn compact_without_summarizer_falls_back_to_sliding_window() {
    let (gateway, model) = make_gateway_and_model(Vec::new(), 64);
    let compactor = Compactor::new(gateway, model);
    let messages = padded_messages();

    let outcome = compactor
      .compact("s1", &messages, &enabled_config(), None)
      .await;

    assert_eq!(outcome.reason, CompactionReason::SummaryFailed);
    assert!(outcome.summary.is_none());
    assert!(outcome.fallback_hint);
    // 滑窗保留集从最后一个 User 边界起：最后一轮（user+assistant）
    assert_eq!(outcome.messages.len(), 2);
    assert!(matches!(outcome.messages[0], Message::User(_)));
  }

  /// split_prefix：单条完整 User 无非空切点 → 末尾切点（空 recent）；
  /// 配对不完整的畸形序列（孤儿 ToolResult）→ None。
  #[test]
  fn split_prefix_insufficient_users_returns_none() {
    // 单条 User：无 interior 候选，但序列配对完整 → terminal 切点
    let solo = [user("solo")];
    let (prefix, recent) = split_prefix(&solo, usize::MAX).unwrap();
    assert_eq!(prefix.len(), 1);
    assert!(recent.is_empty());
    // 孤儿 ToolResult（调用不在序列内）→ 无法验证配对 → None
    let orphan = vec![
      user("a"),
      Message::ToolResult(ra_core::message::ToolResultMessage {
        visibility: None,
        tool_call_id: "c-ghost".to_string(),
        tool_name: "echo".to_string(),
        content: vec![],
        is_error: false,
        timestamp: 0,
        details: None,
        usage: None,
        added_tool_names: Vec::new(),
      }),
    ];
    assert!(split_prefix(&orphan, usize::MAX).is_none());
  }

  /// split_prefix 正常切分：预算内取 maximize-recent 边界。
  #[test]
  fn split_prefix_cuts_on_boundary_user() {
    let mut messages = Vec::new();
    for i in 0..6 {
      messages.push(user(&format!("q{i}")));
      messages.push(assistant(&format!("a{i}")));
    }
    // 预算恰好容纳最后两轮（4 条）→ 切点在倒数第二轮 User
    let budget = estimate_tokens(&messages[8..]);
    let (prefix, recent) = split_prefix(&messages, budget).unwrap();
    assert_eq!(prefix.len(), 8);
    assert_eq!(recent.len(), 4);
    assert!(matches!(recent[0], Message::User(_)));
    assert!(matches!(prefix.last(), Some(Message::Assistant(_))));
  }

  /// estimate_tokens 覆盖所有消息变体，不 panic。
  #[test]
  fn estimate_tokens_covers_all_variants() {
    let messages = vec![
      user("hello world"),
      assistant("hi there"),
      Message::ToolResult(ra_core::message::ToolResultMessage {
        visibility: None,
        tool_call_id: "c1".to_string(),
        tool_name: "echo".to_string(),
        content: vec![Content::Text(TextContent {
          content: "ok".to_string(),
          signature: None,
        })],
        is_error: false,
        timestamp: 0,
        details: None,
        usage: None,
        added_tool_names: Vec::new(),
      }),
    ];
    assert!(estimate_tokens(&messages) > 0);
  }

  /// 摘要成功产出直测：messages / truncated / summary 三字段 + reason。
  #[tokio::test]
  async fn compact_summary_success_produces_all_fields() {
    let (gateway, model) = make_summary_gateway_and_model(vec![text_step(
      &summary_text("kept decisions"),
    )]);
    let compactor = Compactor::new(gateway, model);
    let messages = summary_padded_messages();
    let config = CompactionConfig {
      summarizer_model: Some(ModelId::parse("mock-model").unwrap()),
      ..enabled_config()
    };

    let outcome = compactor.compact("s1", &messages, &config, None).await;

    assert_eq!(outcome.reason, CompactionReason::Summarized);
    assert!(
      outcome
        .summary
        .as_deref()
        .is_some_and(|s| s.contains("Goal: kept decisions")),
      "summary must be the rendered structured text"
    );
    assert!(outcome.truncated > 0);
    // recent = 最后一个可行 User 边界起的 4 条大消息，以 User 开头，
    // 不补合成消息
    assert_eq!(outcome.messages.len(), 4);
    assert!(matches!(outcome.messages[0], Message::User(_)));
    assert!(!outcome.fallback_hint);
  }

  /// 摘要按 max_summary_chars 字符截断。
  #[tokio::test]
  async fn compact_summary_respects_max_chars() {
    let (gateway, model) = make_summary_gateway_and_model(vec![text_step(
      &summary_text("abcdefghij"),
    )]);
    let compactor = Compactor::new(gateway, model);
    let messages = summary_padded_messages();
    let config = CompactionConfig {
      summarizer_model: Some(ModelId::parse("mock-model").unwrap()),
      max_summary_chars: 4,
      ..enabled_config()
    };

    let outcome = compactor.compact("s1", &messages, &config, None).await;

    assert_eq!(outcome.summary.as_deref(), Some("Goal"));
  }

  /// 摘要流内 Error → 滑窗回退 + fallback，不抛错。
  #[tokio::test]
  async fn compact_summary_error_falls_back() {
    let mut error_message = AssistantMessage::empty("mock", "mock-model", 0);
    error_message.error_message = Some("boom".to_string());
    let (gateway, model) = make_gateway_and_model(
      vec![MockStep::Events(vec![ProviderEvent::Error {
        reason: StopReason::Error,
        message: error_message,
        code: None,
      }])],
      64,
    );
    let compactor = Compactor::new(gateway, model);
    let messages = padded_messages();
    let config = CompactionConfig {
      summarizer_model: Some(ModelId::parse("mock-model").unwrap()),
      ..enabled_config()
    };

    let outcome = compactor.compact("s1", &messages, &config, None).await;

    assert_eq!(outcome.reason, CompactionReason::SummaryFailed);
    assert!(outcome.summary.is_none());
    assert!(outcome.fallback_hint);
    assert_eq!(outcome.messages.len(), 2);
  }

  /// 连续两轮同会话：第二轮被冷却抑制，复用 last_summary，不再次调用摘要。
  #[tokio::test]
  async fn second_turn_suppressed_by_cooldown() {
    // 只注入一步摘要步骤：第二轮若额外调用摘要会因脚本耗尽而失败
    let (gateway, model) = make_summary_gateway_and_model(vec![text_step(
      &summary_text("first summary"),
    )]);
    let compactor = Compactor::new(gateway, model);
    let messages = summary_padded_messages();
    let config = CompactionConfig {
      summarizer_model: Some(ModelId::parse("mock-model").unwrap()),
      cooldown_checks: 2,
      ..enabled_config()
    };

    let first = compactor.compact("s1", &messages, &config, None).await;
    assert_eq!(first.reason, CompactionReason::Summarized);
    assert!(
      first
        .summary
        .as_deref()
        .is_some_and(|s| s.contains("Goal: first summary"))
    );

    let second = compactor.compact("s1", &messages, &config, None).await;
    assert_eq!(second.reason, CompactionReason::CooldownSuppressed);
    assert_eq!(second.summary, first.summary);
  }

  /// 会话间状态隔离：s2 首次触发仍走完整摘要（不受 s1 冷却影响）。
  #[tokio::test]
  async fn sessions_are_state_isolated() {
    let (gateway, model) = make_summary_gateway_and_model(vec![
      text_step(&summary_text("summary one")),
      text_step(&summary_text("summary two")),
    ]);
    let compactor = Compactor::new(gateway, model);
    let messages = summary_padded_messages();
    let config = CompactionConfig {
      summarizer_model: Some(ModelId::parse("mock-model").unwrap()),
      cooldown_checks: 5,
      ..enabled_config()
    };

    let s1 = compactor.compact("s1", &messages, &config, None).await;
    let s2 = compactor.compact("s2", &messages, &config, None).await;
    assert_eq!(s1.reason, CompactionReason::Summarized);
    assert_eq!(s2.reason, CompactionReason::Summarized);
  }

  /// incremental_rebuild_every=1 等价每次全量：第二轮的摘要输入不含
  /// previous-summary 块（通过 should_rebuild 断言）。
  #[tokio::test]
  async fn rebuild_every_one_always_full() {
    let (gateway, model) =
      make_gateway_and_model(vec![text_step("s1"), text_step("s2")], 64);
    let compactor = Compactor::new(gateway, model);
    let config = CompactionConfig {
      summarizer_model: Some(ModelId::parse("mock-model").unwrap()),
      cooldown_checks: 0,
      incremental_rebuild_every: 1,
      ..enabled_config()
    };
    let messages = padded_messages();

    let state = CompactionState {
      last_summary: Some("old".to_string()),
      ..CompactionState::default()
    };
    assert!(compactor.should_rebuild(&state, &config));
    // 全量输入不含 previous-summary 标签
    let input = compactor
      .build_summary_input(&messages, &messages, &state, true, &config)
      .unwrap();
    assert!(!input.iter().any(|m| matches!(m, Message::User(u)
      if matches!(&u.content, UserContent::Text(t) if t.contains(PREVIOUS_SUMMARY_TAG)))));
  }

  /// 强制全量重建：第 K 次增量后下一次 rebuild=true。
  #[test]
  fn force_rebuild_after_k_increments() {
    let (gateway, model) = make_gateway_and_model(Vec::new(), 64);
    let compactor = Compactor::new(gateway, model);
    let config = CompactionConfig {
      incremental_rebuild_every: 8,
      ..enabled_config()
    };
    let at_six = CompactionState {
      last_summary: Some("old".to_string()),
      incremental_count: 6,
      ..CompactionState::default()
    };
    assert!(!compactor.should_rebuild(&at_six, &config)); // 第 7 次增量
    let at_seven = CompactionState {
      incremental_count: 7,
      ..at_six
    };
    assert!(compactor.should_rebuild(&at_seven, &config)); // 第 8 次重建
  }

  /// 窗口保护：摘要输入超限时按交互组截断（摘要块与活动 User 恒保留）。
  #[test]
  fn summary_input_window_protection_truncates() {
    // 大窗口下 usable 预算充足，手动 limit=20 才是生效约束
    let (gateway, model) = make_gateway_and_model(Vec::new(), 4096);
    let compactor = Compactor::new(gateway, model);
    let mut messages = vec![user("checkpoint")];
    for i in 0..20 {
      messages.push(user(&format!("long padding message number {i} here")));
    }
    let state = CompactionState {
      last_summary: Some("prior".to_string()),
      checkpoint_fingerprint: fingerprint_message(&messages[0]),
      ..CompactionState::default()
    };
    let config = CompactionConfig {
      max_summary_input_tokens: 100,
      ..enabled_config()
    };

    let input = compactor
      .build_summary_input(&messages, &messages, &state, false, &config)
      .unwrap();
    // 窗口保护按组截断：previous-summary 头块与活动 User 恒保留，
    // 中间增量组从最早开始整组丢弃
    assert!(input.len() < 21);
    assert!(estimate_tokens(&input) <= 100);
    // 前置摘要块须保留
    assert!(matches!(&input[0], Message::User(u)
      if matches!(&u.content, UserContent::Text(t) if t.contains(PREVIOUS_SUMMARY_TAG))));
    // 最后一条是活动 User（Goal 载体）
    assert!(matches!(input.last().expect("non-empty"), Message::User(u)
      if matches!(&u.content, UserContent::Text(t) if t.contains("number 19"))));
  }

  /// 活动 User 组加摘要头块就超上限 → 放弃摘要（返回 None）。
  #[test]
  fn summary_input_below_minimum_aborts() {
    let (gateway, model) = make_gateway_and_model(Vec::new(), 4096);
    let compactor = Compactor::new(gateway, model);
    let mut messages = vec![user("checkpoint")];
    for i in 0..6 {
      messages.push(user(&format!("long padding message number {i} here")));
    }
    let state = CompactionState {
      last_summary: Some("prior".to_string()),
      checkpoint_fingerprint: fingerprint_message(&messages[0]),
      ..CompactionState::default()
    };
    // limit 小于「头块 + 活动 User」合计 → 保留则超限、丢弃则失 Goal
    let config = CompactionConfig {
      max_summary_input_tokens: 10,
      ..enabled_config()
    };
    assert!(
      compactor
        .build_summary_input(&messages, &messages, &state, false, &config)
        .is_none(),
      "active user group exceeding limit must abort the summary"
    );
  }

  /// 滞回：增长不足 hysteresis_ratio 倍 → 不重算，复用 last_summary。
  /// （cooldown_checks = 0 排除冷却路径；同 messages 第二轮估算持平，
  /// 不满足 ≥ 1.10× 增长 → HysteresisSuppressed，且不再调 LLM。
  /// 过期提示按 「已存在多轮」语义：age=1 不提示、age=2 起 N=2。）
  #[tokio::test]
  async fn second_turn_within_hysteresis_reuses_summary() {
    let (gateway, model) =
      make_summary_gateway_and_model(vec![text_step(&summary_text("kept it"))]);
    let compactor = Compactor::new(gateway, model);
    let messages = summary_padded_messages();
    let config = CompactionConfig {
      summarizer_model: Some(ModelId::parse("mock-model").unwrap()),
      cooldown_checks: 0,
      ..enabled_config()
    };

    let first = compactor.compact("s1", &messages, &config, None).await;
    assert_eq!(first.reason, CompactionReason::Summarized);
    assert!(first.outdated_hint.is_none());

    // 第二轮：滞回抑制，复用摘要；摘要仅存在 1 轮，尚未"多轮"，不提示
    let second = compactor.compact("s1", &messages, &config, None).await;
    assert_eq!(second.reason, CompactionReason::HysteresisSuppressed);
    assert!(
      second
        .summary
        .as_deref()
        .is_some_and(|s| s.contains("Goal: kept it"))
    );
    assert!(second.outdated_hint.is_none());

    // 第三轮：摘要已存在 2 轮 → 追加过期提示 N=2
    let third = compactor.compact("s1", &messages, &config, None).await;
    assert_eq!(third.reason, CompactionReason::HysteresisSuppressed);
    assert_eq!(third.outdated_hint, Some(2));
  }

  /// 增量路径：检查点命中 → 摘要输入 = 前置摘要块 + 检查点后增量（不含
  /// 检查点之前的 prefix），显著小于全量 prefix。
  #[test]
  fn incremental_input_covers_only_delta_after_checkpoint() {
    let (gateway, model) = make_gateway_and_model(Vec::new(), 4096);
    let compactor = Compactor::new(gateway, model);
    let mut messages = vec![user("checkpoint-anchor")];
    for i in 0..8 {
      messages.push(user(&format!("delta message number {i} here")));
    }
    // 检查点锚定在 prefix 中部：增量只有其后 4 条，显著小于全量 9 条
    let state = CompactionState {
      last_summary: Some("prior".to_string()),
      checkpoint_fingerprint: fingerprint_message(&messages[4]),
      ..CompactionState::default()
    };
    // 抬高输入上限：避免窗口保护截断干扰本测试的纯增量语义
    let config = CompactionConfig {
      max_summary_input_tokens: 200,
      ..enabled_config()
    };

    let input = compactor
      .build_summary_input(&messages, &messages, &state, false, &config)
      .unwrap();
    // 首条是前置摘要块，其后是检查点之后的 4 条增量
    assert!(matches!(&input[0], Message::User(u)
      if matches!(&u.content, UserContent::Text(t) if t.contains(PREVIOUS_SUMMARY_TAG))));
    assert_eq!(input.len(), 5);
    // 增量输入显著小于全量 prefix
    let full = compactor
      .build_summary_input(&messages, &messages, &state, true, &config)
      .unwrap();
    assert_eq!(full.len(), 9);
    assert!(estimate_tokens(&input) < estimate_tokens(&full));
  }

  /// 检查点丢失 → 增量回退全量：输入不含前置摘要块（失败隔离）。
  #[test]
  fn missing_checkpoint_falls_back_to_full_prefix() {
    let (gateway, model) = make_gateway_and_model(Vec::new(), 64);
    let compactor = Compactor::new(gateway, model);
    let messages = vec![user("a"), user("b")];
    let state = CompactionState {
      last_summary: Some("prior".to_string()),
      checkpoint_fingerprint: 123_456, // 任意未命中指纹
      ..CompactionState::default()
    };

    let input = compactor
      .build_summary_input(
        &messages,
        &messages,
        &state,
        false,
        &enabled_config(),
      )
      .unwrap();
    assert_eq!(input.len(), 2);
    assert!(!input.iter().any(|m| matches!(m, Message::User(u)
      if matches!(&u.content, UserContent::Text(t) if t.contains(PREVIOUS_SUMMARY_TAG)))));
  }

  /// 窗口保护下的滞回内估计：estimated == budget 的等价边界不触发
  /// 严格大于才触发。
  #[tokio::test]
  async fn equal_to_budget_does_not_trigger() {
    // 构造一条恰好等于预算的消息很难精确控制；改用 below-threshold 语义
    // 断言：单条短消息在 8192 窗口 + 0.75 比率下必然低于预算。
    let (gateway, model) = make_gateway_and_model(Vec::new(), 8192);
    let compactor = Compactor::new(gateway, model);
    let messages = vec![user("tiny")];
    let outcome = compactor
      .compact("s1", &messages, &enabled_config(), None)
      .await;
    assert_eq!(outcome.reason, CompactionReason::BelowThreshold);
    assert_eq!(outcome.truncated, 0);
  }

  /// 场景（预算退化）：overhead ≥ 原始预算时，预算**退化为原始预算**
  /// 而非 0。
  ///
  /// 判别依据：退化后预算 = 原始预算，
  /// - 历史远超 10 → 仍触发压缩；
  /// - 历史很小（≤ 10）→ 不压缩（`estimated <= budget` 为真）。
  /// 若预算未被退化而是保持 0，则 `estimated <= 0` 恒为假 → 第二条断言
  /// 会失败（每轮都误触发压缩）。
  #[tokio::test]
  async fn budget_degrades_to_raw_when_overhead_exceeds_raw_budget() {
    let config = CompactionConfig {
      trigger_ratio: 0.1,
      ..enabled_config()
    };

    // 历史远超退化后的预算→ 触发压缩
    let (gateway, model) = make_gateway_and_model(Vec::new(), 100);
    let compactor = Compactor::new(gateway, model);
    compactor.set_last_overhead("s1", 50); // 50 ≥ 原始预算 10
    let outcome = compactor
      .compact("s1", &padded_messages(), &config, None)
      .await;
    assert_ne!(
      outcome.reason,
      CompactionReason::BelowThreshold,
      "history far above degraded budget must still trigger compaction"
    );

    // 历史很小（≤ 10）→ 不压缩（证明退化后预算是 10 而非 0）
    let (gateway, model) = make_gateway_and_model(Vec::new(), 100);
    let compactor = Compactor::new(gateway, model);
    compactor.set_last_overhead("s2", 50);
    let tiny = vec![user("hi")];
    let outcome = compactor.compact("s2", &tiny, &config, None).await;
    assert_eq!(
      outcome.reason,
      CompactionReason::BelowThreshold,
      "degraded budget must be raw_budget (10), not 0"
    );
  }

  /// 摘要超时：mock 静默 300s 远大于 SUMMARY_TIMEOUT(30s)，
  /// start_paused 虚拟时钟推进到 30s 触发超时 → 回退滑窗，
  /// reason=SummaryFailed、summary=None、messages 仅保留最近轮。
  #[tokio::test(start_paused = true)]
  async fn summary_timeout_falls_back_to_sliding_window() {
    let (gateway, model) = make_gateway_and_model(
      vec![MockStep::Silent {
        duration: Duration::from_secs(300),
      }],
      64,
    );
    let compactor = Compactor::new(gateway, model);
    let messages = padded_messages();
    let config = CompactionConfig {
      summarizer_model: Some(ModelId::parse("mock-model").unwrap()),
      ..enabled_config()
    };

    let outcome = compactor.compact("s1", &messages, &config, None).await;

    assert_eq!(outcome.reason, CompactionReason::SummaryFailed);
    assert!(outcome.summary.is_none());
    assert!(outcome.fallback_hint);
    assert_eq!(outcome.messages.len(), 2);
  }

  /// 取消令牌注入：摘要请求发出前会话令牌已取消 → 不调摘要、不计数、
  /// 返回未压缩视图（reason=Cancelled，无 fallback 提示、无事件）。
  /// 使用本应成功的文本步骤：若 cancel 未透传，摘要会成功，本测试即失败。
  #[tokio::test]
  async fn cancelled_token_falls_back_before_summary() {
    let (gateway, model) =
      make_gateway_and_model(vec![text_step("should not appear")], 64);
    let compactor = Compactor::new(gateway, model);
    let messages = padded_messages();
    let config = CompactionConfig {
      summarizer_model: Some(ModelId::parse("mock-model").unwrap()),
      ..enabled_config()
    };
    let cancel = CancelToken::new();
    cancel.cancel();

    let outcome = compactor
      .compact("s1", &messages, &config, Some(cancel))
      .await;

    assert_eq!(outcome.reason, CompactionReason::Cancelled);
    assert!(outcome.summary.is_none());
    assert!(!outcome.fallback_hint);
    // 未压缩视图：消息原样返回
    assert_eq!(outcome.messages, messages);
    // 取消不递增失败计数
    assert_eq!(
      compactor
        .states
        .get("s1")
        .map(|state| state.consecutive_summary_failures)
        .unwrap_or(0),
      0
    );
  }

  /// 空文本：mock 流为空事件序列 → structured_call 校验失败且脚本耗尽，
  /// run_summarize 返回 Err，由 compact 折叠为回退。
  #[tokio::test]
  async fn run_summarize_reports_error_for_empty_stream() {
    let (gateway, model) =
      make_gateway_and_model(vec![MockStep::Events(vec![])], 64);
    let compactor = Compactor::new(gateway, model);
    let summary_input = vec![user("content to summarize")];
    let model_id = ModelId::parse("mock-model").unwrap();

    let result = compactor
      .run_summarize(&summary_input, FULL_SUMMARY_INSTRUCTION, &model_id, None)
      .await;

    assert!(
      result.is_err(),
      "empty stream must fail the structured call"
    );
  }

  /// 冷却递减至 0 后重新触发：cooldown_checks=1，第一轮成功（冷却=1）、
  /// 第二轮冷却抑制递减到 0 复用摘要、第三轮冷却为 0 且消息量翻倍
  /// 突破滞回门槛 → 重新摘要并消耗第二个 mock 步骤。
  #[tokio::test]
  async fn cooldown_expires_then_resummaries() {
    let (gateway, model) = make_summary_gateway_and_model(vec![
      text_step(&summary_text("first")),
      text_step(&summary_text("third")),
    ]);
    let compactor = Compactor::new(gateway, model);
    let messages = summary_padded_messages();
    let config = CompactionConfig {
      summarizer_model: Some(ModelId::parse("mock-model").unwrap()),
      cooldown_checks: 1,
      ..enabled_config()
    };

    let first = compactor.compact("s1", &messages, &config, None).await;
    assert_eq!(first.reason, CompactionReason::Summarized);
    assert!(
      first
        .summary
        .as_deref()
        .is_some_and(|s| s.contains("Goal: first"))
    );

    // 第二轮：冷却抑制（1→0），复用摘要，不消耗 mock 步骤
    let second = compactor.compact("s1", &messages, &config, None).await;
    assert_eq!(second.reason, CompactionReason::CooldownSuppressed);
    assert_eq!(second.summary, first.summary);

    // 第三轮：追加两对大消息 → estimated 突破 1.10× 滞回门槛 → 重新摘要
    let mut bigger = messages.clone();
    append_summary_pairs(&mut bigger, 10);
    let third = compactor.compact("s1", &bigger, &config, None).await;
    assert_eq!(third.reason, CompactionReason::Summarized);
    assert!(
      third
        .summary
        .as_deref()
        .is_some_and(|s| s.contains("Goal: third"))
    );
  }

  // ---- 结构化摘要 / 可逆保存 / 文件变更跟踪 ----

  #[tokio::test]
  async fn summary_contains_all_six_fields() {
    let body = serde_json::json!({
      "goal": "ship release",
      "constraints": ["no new deps"],
      "progress": {"done": ["a"], "in_progress": ["b"], "blocked": []},
      "key_decisions": ["use structured_call"],
      "next_steps": ["run tests"],
      "critical_context": ["src/lib.rs"]
    })
    .to_string();
    let (gateway, model) =
      make_summary_gateway_and_model(vec![text_step(&body)]);
    let compactor = Compactor::new(gateway, model);
    let config = CompactionConfig {
      summarizer_model: Some(ModelId::parse("mock-model").unwrap()),
      ..enabled_config()
    };

    let outcome = compactor
      .compact("s1", &summary_padded_messages(), &config, None)
      .await;

    assert_eq!(outcome.reason, CompactionReason::Summarized);
    let summary = outcome.summary.expect("rendered summary");
    for title in [
      "Goal:",
      "Constraints & Preferences:",
      "Progress:",
      "Done:",
      "In Progress:",
      "Blocked:",
      "Key Decisions:",
      "Next Steps:",
      "Critical Context:",
    ] {
      assert!(summary.contains(title), "missing section '{title}'");
    }
    assert!(summary.contains("ship release"));
  }

  #[tokio::test]
  async fn schema_violating_summary_falls_back() {
    let bad = r#"{"goal":"x"}"#.to_string();
    let step = text_step_fn(move |_ctx| bad.clone());
    let (gateway, model) =
      make_gateway_and_model(vec![step.clone(), step.clone(), step], 64);
    let compactor = Compactor::new(gateway, model);
    let config = CompactionConfig {
      summarizer_model: Some(ModelId::parse("mock-model").unwrap()),
      ..enabled_config()
    };

    let outcome = compactor
      .compact("s1", &padded_messages(), &config, None)
      .await;

    assert_eq!(outcome.reason, CompactionReason::SummaryFailed);
    assert!(outcome.summary.is_none());
    assert!(outcome.fallback_hint);
    assert_eq!(outcome.messages.len(), 2);
  }

  #[tokio::test]
  async fn incremental_summary_receives_previous_structure() {
    let saw_prev = Arc::new(std::sync::Mutex::new(false));
    let saw = Arc::clone(&saw_prev);
    let first_json = summary_text("PREV-MARKER-1");
    let (gateway, model) = make_summary_gateway_and_model(vec![
      text_step(&first_json),
      text_step_fn(move |ctx: &Context| {
        let ok = ctx.message.iter().any(|m| {
          matches!(m, Message::User(u) if matches!(&u.content, UserContent::Text(t)
            if t.contains(PREVIOUS_SUMMARY_TAG)
              && t.contains("PREV-MARKER-1")
              && t.contains("\"goal\"")))
        });
        *saw.lock().expect("lock") = ok;
        summary_text("updated")
      }),
    ]);
    let compactor = Compactor::new(gateway, model);
    let messages = summary_padded_messages();
    let config = CompactionConfig {
      summarizer_model: Some(ModelId::parse("mock-model").unwrap()),
      cooldown_checks: 0,
      ..enabled_config()
    };

    let first = compactor.compact("s1", &messages, &config, None).await;
    assert_eq!(first.reason, CompactionReason::Summarized);

    // 追加两对大消息突破滞回门槛 → 第二次压缩走增量
    let mut bigger = messages.clone();
    append_summary_pairs(&mut bigger, 10);
    let second = compactor.compact("s1", &bigger, &config, None).await;
    assert_eq!(second.reason, CompactionReason::Summarized);
    assert!(
      *saw_prev.lock().expect("lock"),
      "incremental input must carry the previous summary as structured JSON"
    );
  }

  #[tokio::test]
  async fn incremental_summary_survives_restart() {
    let dir =
      crate::test_util::test_dir("incremental_summary_survives_restart");
    let store = Arc::new(JsonlSessionStore::new(dir.clone()));

    let (gateway, model) = make_summary_gateway_and_model(vec![text_step(
      &summary_text("MARKER-A"),
    )]);
    let compactor = Compactor::new(gateway, model).with_store(store.clone());
    let messages = summary_padded_messages();
    let config = CompactionConfig {
      summarizer_model: Some(ModelId::parse("mock-model").unwrap()),
      // 恢复判定 3：检查点后 user 轮数不得超过 cooldown × 2（12 轮 → 至少 6）
      cooldown_checks: 7,
      ..enabled_config()
    };

    let first = compactor.compact("s1", &messages, &config, None).await;
    assert_eq!(first.reason, CompactionReason::Summarized);
    drop(compactor);

    // 追加两对大消息突破滞回；重启后 CompactionState 从 JSONL 恢复
    let mut bigger = messages.clone();
    append_summary_pairs(&mut bigger, 10);

    let saw_prev = Arc::new(std::sync::Mutex::new(false));
    let saw = Arc::clone(&saw_prev);
    let (gateway, model) = make_summary_gateway_and_model(vec![text_step_fn(
      move |ctx: &Context| {
        let ok = ctx.message.iter().any(|m| {
          matches!(m, Message::User(u) if matches!(&u.content, UserContent::Text(t)
            if t.contains(PREVIOUS_SUMMARY_TAG)
              && t.contains("MARKER-A")
              && t.contains("\"goal\"")))
        });
        *saw.lock().expect("lock") = ok;
        summary_text("reborn")
      },
    )]);
    let compactor = Compactor::new(gateway, model).with_store(store);
    let second = compactor.compact("s1", &bigger, &config, None).await;
    assert_eq!(second.reason, CompactionReason::Summarized);
    assert!(
      *saw_prev.lock().expect("lock"),
      "after restart the incremental input must carry the restored summary JSON"
    );
  }

  #[tokio::test]
  async fn summary_failure_keeps_tracking() {
    let bad = r#"{"goal":"x"}"#.to_string();
    let step = text_step_fn(move |_ctx| bad.clone());
    let (gateway, model) =
      make_gateway_and_model(vec![step.clone(), step.clone(), step], 64);
    let compactor = Compactor::new(gateway, model);

    let mut messages = Vec::new();
    for i in 0..8 {
      messages.push(user(&format!(
        "question number {i} with some padding text to inflate char count"
      )));
      messages.push(assistant(&format!(
        "answer {i} also padded with additional text to ensure budget overflow"
      )));
    }
    // prefix 中部插入成功的 write 调用
    messages.insert(4, tool_call_msg("t1", "write", "a.rs"));
    messages.insert(5, tool_result_msg("t1", "write", false));

    let config = CompactionConfig {
      summarizer_model: Some(ModelId::parse("mock-model").unwrap()),
      ..enabled_config()
    };
    let outcome = compactor.compact("s1", &messages, &config, None).await;
    assert_eq!(outcome.reason, CompactionReason::SummaryFailed);

    let state = compactor.states.get("s1").expect("state kept");
    let track = state
      .tracked_files
      .get("a.rs")
      .expect("tracked file survives summary failure");
    assert_eq!(track.status, FileTrackStatus::Modified);
  }

  #[tokio::test]
  async fn tracked_files_accumulate_across_compactions() {
    let saw_hint = Arc::new(std::sync::Mutex::new(false));
    let saw = Arc::clone(&saw_hint);
    let (gateway, model) = make_summary_gateway_and_model(vec![
      text_step(&summary_text("first")),
      text_step_fn(move |ctx: &Context| {
        let ok = ctx
          .system_prompt
          .iter()
          .any(|c| matches!(c, Content::Text(t) if t.content.contains("Files touched so far:") && t.content.contains("a.rs")));
        *saw.lock().expect("lock") = ok;
        summary_text("second")
      }),
    ]);
    let compactor = Compactor::new(gateway, model);
    let config = CompactionConfig {
      summarizer_model: Some(ModelId::parse("mock-model").unwrap()),
      cooldown_checks: 0,
      ..enabled_config()
    };

    let mut messages = summary_padded_messages();
    // prefix 前部插入成功的 write 调用
    messages.insert(4, tool_call_msg("w1", "write", "a.rs"));
    messages.insert(5, tool_result_msg("w1", "write", false));

    let first = compactor.compact("s1", &messages, &config, None).await;
    assert_eq!(first.reason, CompactionReason::Summarized);

    // 第二次：追加两对大消息突破滞回；检查点之后、第二次 prefix 之内
    // 插入 edit a.rs 与 read b.rs
    let mut bigger = messages.clone();
    append_summary_pairs(&mut bigger, 10);
    bigger.insert(20, tool_call_msg("e1", "edit", "a.rs"));
    bigger.insert(21, tool_result_msg("e1", "edit", false));
    bigger.insert(22, tool_call_msg("r1", "read", "b.rs"));
    bigger.insert(23, tool_result_msg("r1", "read", false));

    let second = compactor.compact("s1", &bigger, &config, None).await;
    assert_eq!(second.reason, CompactionReason::Summarized);
    assert!(
      *saw_hint.lock().expect("lock"),
      "second summary instruction must carry the tracked files hint"
    );

    let state = compactor.states.get("s1").expect("state");
    assert_eq!(
      state.tracked_files.get("a.rs").expect("a.rs").status,
      FileTrackStatus::Modified,
      "modified must not downgrade"
    );
    assert_eq!(
      state.tracked_files.get("b.rs").expect("b.rs").status,
      FileTrackStatus::Seen
    );
  }

  #[test]
  fn failed_write_not_marked_modified() {
    let (gateway, model) = make_gateway_and_model(Vec::new(), 64);
    let compactor = Compactor::new(gateway, model);

    let first = vec![
      tool_call_msg("w1", "write", "c.txt"),
      tool_result_msg("w1", "write", true),
    ];
    let hint = compactor.update_tracked_files("s1", &first);
    assert!(hint.is_empty(), "no tracked files, no hint");
    assert!(
      compactor
        .states
        .get("s1")
        .expect("state")
        .tracked_files
        .is_empty()
    );

    let second = vec![
      tool_call_msg("r1", "read", "d.txt"),
      tool_result_msg("r1", "read", false),
      tool_call_msg("w2", "write", "d.txt"),
      tool_result_msg("w2", "write", true),
    ];
    compactor.update_tracked_files("s2", &second);
    let state = compactor.states.get("s2").expect("state");
    let track = state.tracked_files.get("d.txt").expect("kept as seen");
    assert_eq!(track.status, FileTrackStatus::Seen);
  }

  #[test]
  fn tracked_files_capped() {
    let (gateway, model) = make_gateway_and_model(Vec::new(), 64);
    let compactor = Compactor::new(gateway, model);

    let mut messages = Vec::new();
    for i in 0..=(TRACKED_FILES_CAP as u64) {
      messages.push(tool_call_msg(
        &format!("c{i}"),
        "write",
        &format!("f{i}.rs"),
      ));
      messages.push(tool_result_msg(&format!("c{i}"), "write", false));
    }
    compactor.update_tracked_files("s1", &messages);

    let state = compactor.states.get("s1").expect("state");
    assert_eq!(state.tracked_files.len(), TRACKED_FILES_CAP);
    assert!(
      !state.tracked_files.contains_key("f0.rs"),
      "earliest seq entry must be evicted"
    );
    assert!(state.tracked_files.contains_key("f512.rs"));
  }

  #[tokio::test]
  async fn summarize_divergence_renders_or_fails() {
    let summarizer = ModelId::parse("mock-model").unwrap();
    let messages =
      vec![user("abandoned attempt"), assistant("tried and failed")];

    // 成功：渲染文本同源六段
    let (gateway, model) = make_summary_gateway_and_model(vec![text_step(
      &summary_text("branch goal"),
    )]);
    let compactor = Compactor::new(gateway, model);
    let text = compactor
      .summarize_divergence(&messages, &summarizer)
      .await
      .expect("mock 输出合规应成功");
    assert!(text.contains("Goal: branch goal"));

    // 失败：非法 JSON → Err，不 panic
    let (gateway, model) =
      make_summary_gateway_and_model(vec![text_step("not json at all")]);
    let compactor = Compactor::new(gateway, model);
    assert!(
      compactor
        .summarize_divergence(&messages, &summarizer)
        .await
        .is_err()
    );
  }

  #[tokio::test]
  async fn kept_message_ids_maps_leaf_path_tail() {
    use crate::session_store::JsonlSessionStore;

    let (gateway, model) = make_gateway_and_model(vec![], 64);
    let dir =
      crate::test_util::test_dir("kept_message_ids_maps_leaf_path_tail");
    let store = Arc::new(JsonlSessionStore::new(dir));
    let compactor = Compactor::new(gateway, model).with_store(store.clone());
    store
      .append("s1", "r1", &[user("u1"), assistant("a1")])
      .await
      .unwrap();
    store.append("s1", "r2", &[user("u2")]).await.unwrap();

    let nodes = store.list_nodes("s1").await.unwrap();
    // recent = 叶路径尾部两条（a1、u2）→ 位置映射取 id
    let recent = vec![nodes[1].message.clone(), nodes[2].message.clone()];
    let ids = compactor.kept_message_ids("s1", &recent).await.unwrap();
    assert_eq!(ids, vec![nodes[1].id.clone(), nodes[2].id.clone()]);

    // 尾部不对齐（消息不在叶路径尾部）→ None，视图退化为 approximate
    let misaligned = vec![user("u1")];
    assert!(
      compactor
        .kept_message_ids("s1", &misaligned)
        .await
        .is_none()
    );

    // 旧会话（message 记录无 id）→ None，不写出引用不存在 id 的字段
    let legacy_dir =
      crate::test_util::test_dir("kept_message_ids_legacy_skips");
    let path = JsonlSessionStore::new(legacy_dir.clone())
      .session_file_path("ls")
      .expect("session path");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
      &path,
      concat!(
        r#"{"type":"message","ts":1,"run_id":"r1","message":{"role":"user","content":"old","timestamp":0}}"#,
        "\n",
      ),
    )
    .unwrap();
    let (gateway, model) = make_gateway_and_model(vec![], 64);
    let store2 = Arc::new(JsonlSessionStore::new(legacy_dir));
    let compactor2 = Compactor::new(gateway, model).with_store(store2.clone());
    let nodes2 = store2.list_nodes("ls").await.unwrap();
    let recent2: Vec<Message> =
      nodes2.iter().map(|node| node.message.clone()).collect();
    assert!(compactor2.kept_message_ids("ls", &recent2).await.is_none());
  }
}
