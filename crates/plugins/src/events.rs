//! 插件事件层：脱敏元事件标签、授权种类与宿主侧唯一投影。
//!
//! `on_event` 门禁三件套：
//!
//! - [`PluginEventTag`]：插件可见的脱敏元事件——白名单投影的产物，
//!   **类型上不含**消息正文 / 工具参数 / 工具结果（类型收窄，编译期断绝
//!   payload 泄露）；
//! - [`PluginEventKind`]：Manifest `event_subscribe` 可授权的标签种类
//!   （无字段枚举；serde 对未知字符串直接报错，配置错误装配期即失败，
//!   不进入运行时静默过滤）；
//! - [`project_event`]：payload 离开宿主边界的**唯一出口**——投影收敛在
//!   宿主一处，插件侧不得自行投影。
//!
//! 投影原则：**白名单**。[`project_event`] 用穷尽匹配——6 个不可投影变体
//! 显式 `None` 并注明理由；新增 [`AgentEvent`] 变体时编译失败，强制显式
//! 决策（保持不可见或新增映射），避免「定义方改了、引用方没跟全」的漂移。

use ra_agent::events::AgentEvent;

/// Manifest 可授权的元事件种类（无字段，仅用于白名单匹配）。
///
/// serde 反序列化使用 snake_case（与 [`AgentEvent::type_tag()`] 同值）；
/// **未知字符串直接反序列化失败**（装配期 Fail-Fast）：禁止加
/// `#[serde(other)]` 兜底或降级为 `String` 存储——那会把配置拼写错误
/// 降级成运行时静默过滤。
#[derive(
  Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum PluginEventKind {
  /// 一次运行开始。
  AgentStart,
  /// 每轮开始。
  TurnStart,
  /// 每轮结束（不含本轮消息内容）。
  TurnEnd,
  /// 一次运行结束（不含新增消息）。
  AgentEnd,
  /// 工具开始执行（仅工具名）。
  ToolExecutionStart,
  /// 工具结束（仅工具名与错误标记）。
  ToolExecutionEnd,
}

impl PluginEventKind {
  /// 稳定标签（与 `AgentEvent::type_tag()` / [`PluginEventTag::type_tag`]
  /// 同值），供日志与测试断言。
  pub fn type_tag(self) -> &'static str {
    match self {
      Self::AgentStart => "agent_start",
      Self::TurnStart => "turn_start",
      Self::TurnEnd => "turn_end",
      Self::AgentEnd => "agent_end",
      Self::ToolExecutionStart => "tool_execution_start",
      Self::ToolExecutionEnd => "tool_execution_end",
    }
  }

  /// 该 kind 当前是否有对应的 [`PluginEventTag`] 投影。
  ///
  /// 装配期可达性校验用：当前 6 个 kind 与投影一一对应（恒 `true`）；
  /// 未来新增 kind 而 [`project_event`] 未同步补映射时返回 `false`，
  /// 装配层据此 `tracing::warn!`（而非运行时静默丢弃）。
  pub fn projectable(self) -> bool {
    match self {
      Self::AgentStart
      | Self::TurnStart
      | Self::TurnEnd
      | Self::AgentEnd
      | Self::ToolExecutionStart
      | Self::ToolExecutionEnd => true,
    }
  }
}

/// 插件可见的脱敏元事件标签：只含非敏感字段，绝不携带消息正文、
/// 工具参数、工具结果或摘要内容。
///
/// # WIT 前瞻约束
///
/// - 派生 `serde::Serialize` / `serde::Deserialize`：WIT 阶段宿主→guest
///   传递时可直接复用字段形状编码（`Deserialize` 当前供 mock / 测试构造）；
/// - 字段保持扁平：`bool` + `String` 工具名，不嵌套 struct / Vec /
///   HashMap，不含生命周期引用——可直接映射为 WIT `variant` / `record`；
///   `String` 是唯一必要分配，仅出现在 `ToolExecution*` 变体；
/// - [`Self::type_tag`] 的 snake_case 值与未来 WIT variant 名保持一致。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum PluginEventTag {
  /// 一次运行开始（对应 `AgentEvent::AgentStart`）。
  AgentStart,
  /// 每轮开始（对应 `AgentEvent::TurnStart`）。
  TurnStart,
  /// 每轮结束（对应 `AgentEvent::TurnEnd`；不含 message / tool_results）。
  TurnEnd,
  /// 一次运行结束（对应 `AgentEvent::AgentEnd`；不含 messages）。
  AgentEnd,
  /// 工具开始（对应 `ToolExecutionStart`；仅工具名，不含 args / tool_call_id）。
  ToolExecutionStart {
    /// 被调用的工具名。
    tool_name: String,
  },
  /// 工具结束（对应 `ToolExecutionEnd`；仅工具名与错误标记，不含 result / tool_call_id）。
  ToolExecutionEnd {
    /// 被调用的工具名。
    tool_name: String,
    /// 是否失败。
    is_error: bool,
  },
}

impl PluginEventTag {
  /// 稳定标签（与 `AgentEvent::type_tag()` 同值），供 Manifest 授权与日志。
  pub fn type_tag(&self) -> &'static str {
    match self {
      Self::AgentStart => "agent_start",
      Self::TurnStart => "turn_start",
      Self::TurnEnd => "turn_end",
      Self::AgentEnd => "agent_end",
      Self::ToolExecutionStart { .. } => "tool_execution_start",
      Self::ToolExecutionEnd { .. } => "tool_execution_end",
    }
  }

  /// 对应的白名单种类（分发器据此查订阅授权）。
  pub fn kind(&self) -> PluginEventKind {
    match self {
      Self::AgentStart => PluginEventKind::AgentStart,
      Self::TurnStart => PluginEventKind::TurnStart,
      Self::TurnEnd => PluginEventKind::TurnEnd,
      Self::AgentEnd => PluginEventKind::AgentEnd,
      Self::ToolExecutionStart { .. } => PluginEventKind::ToolExecutionStart,
      Self::ToolExecutionEnd { .. } => PluginEventKind::ToolExecutionEnd,
    }
  }
}

/// 把宿主事件投影为插件可见标签；不可暴露的事件返回 `None`。
///
/// 这是 payload 离开宿主边界的唯一出口，禁止插件侧自行投影。
pub fn project_event(event: &AgentEvent) -> Option<PluginEventTag> {
  match event {
    // —— 白名单：纯元事件 / 仅脱敏字段的变体 ——
    AgentEvent::AgentStart => Some(PluginEventTag::AgentStart),
    AgentEvent::TurnStart => Some(PluginEventTag::TurnStart),
    // TurnEnd 携带本轮助手消息与工具结果（含正文），只放行元事件
    AgentEvent::TurnEnd { .. } => Some(PluginEventTag::TurnEnd),
    // AgentEnd 携带本次新增消息（含正文），只放行元事件
    AgentEvent::AgentEnd { .. } => Some(PluginEventTag::AgentEnd),
    // ToolExecutionStart 携带 args 与 tool_call_id，只放行工具名
    AgentEvent::ToolExecutionStart { tool_name, .. } => {
      Some(PluginEventTag::ToolExecutionStart {
        tool_name: tool_name.clone(),
      })
    }
    // ToolExecutionEnd 携带 result 与 tool_call_id，只放行工具名 + 错误标记
    AgentEvent::ToolExecutionEnd {
      tool_name,
      is_error,
      ..
    } => Some(PluginEventTag::ToolExecutionEnd {
      tool_name: tool_name.clone(),
      is_error: *is_error,
    }),
    // —— 永不外发（含 payload 或语义属显示层）——
    // TurnStateChanged 仅供 TUI 显示与诊断，不进入插件事件白名单
    AgentEvent::TurnStateChanged(_) => None,
    // Compaction 的 failed 标记属显示层语义，暂不授权
    AgentEvent::Compaction { .. } => None,
    // MessageStart / MessageEnd 携带完整消息（正文）
    AgentEvent::MessageStart { .. } | AgentEvent::MessageEnd { .. } => None,
    // MessageUpdate 携带助手消息聚合快照（正文）
    AgentEvent::MessageUpdate { .. } => None,
    // ToolExecutionUpdate 当前不发射，且不暴露部分结果
    AgentEvent::ToolExecutionUpdate { .. } => None,
  }
}

#[cfg(test)]
mod tests {
  use std::sync::Arc;
  use std::time::Instant;

  use ra_agent::turn_state::{TurnPhase, TurnProgress, TurnSnapshot};
  use ra_core::message::{
    AssistantMessage, Content, Message, StopReason, TextContent, ToolCall,
    ToolResultMessage, UserContent, UserMessage,
  };
  use ra_tools::types::ToolExecutionResult;

  use super::*;

  /// 构造一条带「敏感」标记文本的用户消息（脱敏断言样本）。
  fn sample_user_message() -> Message {
    Message::from(UserMessage {
      visibility: None,
      content: UserContent::Text("secret-user-payload".to_string()),
      timestamp: 42,
    })
  }

  /// 构造一条单工具调用的助手消息样本。
  fn sample_assistant_message() -> AssistantMessage {
    let mut message = AssistantMessage::empty("mock", "mock-model", 0);
    message.content = vec![Content::ToolCall(ToolCall {
      id: "c1".to_string(),
      name: "echo".to_string(),
      arguments: serde_json::json!({}),
      signature: None,
      namespace: None,
    })];
    message.stop_reason = StopReason::ToolUse;
    message
  }

  /// 构造一条带「敏感」标记结果的工具结果消息样本。
  fn sample_tool_result() -> ToolResultMessage {
    ToolResultMessage {
      visibility: None,
      tool_call_id: "c1".to_string(),
      tool_name: "echo".to_string(),
      is_error: false,
      timestamp: 42,
      content: vec![Content::Text(TextContent {
        content: "secret-result-payload".to_string(),
        signature: None,
      })],
      details: None,
      usage: None,
      added_tool_names: Vec::new(),
    }
  }

  fn sample_turn_snapshot() -> TurnSnapshot {
    let now = Instant::now();
    TurnSnapshot {
      turn: 1,
      phase: TurnPhase::BuildingRequest,
      last_phase: None,
      progress: TurnProgress::default(),
      started_at: now,
      phase_started_at: now,
    }
  }

  /// 按生命周期顺序构造全部 12 个变体样本（与 ra-agent 事件测试同款）。
  fn all_variants() -> Vec<AgentEvent> {
    let user_message = sample_user_message();
    vec![
      AgentEvent::Compaction { failed: false },
      AgentEvent::AgentStart,
      AgentEvent::TurnStart,
      AgentEvent::TurnStateChanged(sample_turn_snapshot()),
      AgentEvent::MessageStart {
        message: user_message.clone(),
      },
      AgentEvent::MessageUpdate {
        partial: Arc::new(sample_assistant_message()),
      },
      AgentEvent::MessageEnd {
        message: user_message,
      },
      AgentEvent::ToolExecutionStart {
        tool_call_id: "c1".to_string(),
        tool_name: "echo".to_string(),
        args: serde_json::json!({ "secret": "args-payload" }),
      },
      AgentEvent::ToolExecutionUpdate {
        tool_call_id: "c1".to_string(),
        tool_name: "echo".to_string(),
        args: serde_json::json!({}),
        partial_result: Arc::new(ToolExecutionResult::default()),
      },
      AgentEvent::ToolExecutionEnd {
        tool_call_id: "c1".to_string(),
        tool_name: "echo".to_string(),
        result: Arc::new(ToolExecutionResult::default()),
        is_error: false,
      },
      AgentEvent::TurnEnd {
        message: Box::new(Message::ToolResult(sample_tool_result())),
        tool_results: vec![sample_tool_result()],
      },
      AgentEvent::AgentEnd {
        messages: Vec::new(),
        outcome: ra_agent::types::LoopOutcome::Completed,
      },
    ]
  }

  /// 场景：project_event 穷尽覆盖 12 个变体。
  /// 预期：6 个白名单变体投影成功且标签一致；6 个 payload / 显示层变体返回 None。
  #[test]
  fn project_event_covers_all_variants() {
    let expected: [Option<&str>; 12] = [
      None,                         // Compaction（failed 属显示层）
      Some("agent_start"),          // AgentStart
      Some("turn_start"),           // TurnStart
      None,                         // TurnStateChanged（显示层快照）
      None,                         // MessageStart（含正文）
      None,                         // MessageUpdate（含正文快照）
      None,                         // MessageEnd（含正文）
      Some("tool_execution_start"), // ToolExecutionStart
      None, // ToolExecutionUpdate（不发射 / 不暴露部分结果）
      Some("tool_execution_end"), // ToolExecutionEnd
      Some("turn_end"), // TurnEnd
      Some("agent_end"), // AgentEnd
    ];
    let events = all_variants();

    assert_eq!(events.len(), expected.len(), "样本应覆盖全部 12 个变体");
    for (event, expected) in events.iter().zip(expected) {
      let projected = project_event(event);
      match (expected, projected) {
        (None, None) => {}
        (Some(tag), Some(projected)) => {
          assert_eq!(projected.type_tag(), tag);
          assert_eq!(projected.kind().type_tag(), tag);
        }
        (expected, projected) => {
          panic!(
            "变体 {} 投影结果不符：expected {expected:?}, got {projected:?}",
            event.type_tag()
          );
        }
      }
    }
  }

  // 场景：投影产物脱敏——序列化后的标签不含任何 payload 字符串。
  // 预期：白名单 6 变体的投影经 serde_json 序列化后不含正文 / 参数 / 结果文本。
  #[test]
  fn projected_tags_carry_no_payload() {
    for event in all_variants() {
      let Some(tag) = project_event(&event) else {
        continue;
      };
      let json = serde_json::to_string(&tag).expect("tag must serialize");
      for secret in [
        "secret-user-payload",
        "secret-result-payload",
        "args-payload",
      ] {
        assert!(
          !json.contains(secret),
          "变体 {} 的投影泄露 payload `{secret}`: {json}",
          event.type_tag()
        );
      }
    }
  }

  // 场景：投影仅携带声明的脱敏字段。
  // 预期：ToolExecutionStart 只含工具名；ToolExecutionEnd 只含工具名 + is_error。
  #[test]
  fn projected_tags_only_carry_sanitized_fields() {
    let events = all_variants();
    let start = events
      .iter()
      .find(|e| matches!(e, AgentEvent::ToolExecutionStart { .. }))
      .and_then(project_event)
      .expect("ToolExecutionStart must project");
    assert_eq!(
      start,
      PluginEventTag::ToolExecutionStart {
        tool_name: "echo".to_string(),
      }
    );

    let end = events
      .iter()
      .find(|e| matches!(e, AgentEvent::ToolExecutionEnd { .. }))
      .and_then(project_event)
      .expect("ToolExecutionEnd must project");
    assert_eq!(
      end,
      PluginEventTag::ToolExecutionEnd {
        tool_name: "echo".to_string(),
        is_error: false,
      }
    );
  }

  // 场景：PluginEventKind serde 严格解析。
  // 预期：snake_case 解析成功；未知字符串直接报错（Fail-Fast，不静默）。
  #[test]
  fn plugin_event_kind_serde_is_strict() {
    let kind: PluginEventKind =
      serde_json::from_str("\"turn_start\"").expect("valid kind");
    assert_eq!(kind, PluginEventKind::TurnStart);

    let err = serde_json::from_str::<PluginEventKind>("\"turn_starts\"")
      .expect_err("unknown variant must fail");
    assert!(err.to_string().contains("unknown variant"), "got: {err}");

    // 序列化对称（WIT 前瞻 / 诊断日志）
    assert_eq!(
      serde_json::to_string(&PluginEventKind::ToolExecutionEnd)
        .expect("kind serialize"),
      "\"tool_execution_end\""
    );
  }

  // 场景：PluginEventTag serde round-trip。
  // 预期：标签序列化后可无损还原（WIT 阶段 ABI 编码复用同一形状）。
  #[test]
  fn plugin_event_tag_serde_round_trip() {
    let tags = vec![
      PluginEventTag::AgentStart,
      PluginEventTag::TurnStart,
      PluginEventTag::TurnEnd,
      PluginEventTag::AgentEnd,
      PluginEventTag::ToolExecutionStart {
        tool_name: "echo".to_string(),
      },
      PluginEventTag::ToolExecutionEnd {
        tool_name: "echo".to_string(),
        is_error: true,
      },
    ];
    for tag in tags {
      let json = serde_json::to_string(&tag).expect("serialize");
      let back: PluginEventTag =
        serde_json::from_str(&json).expect("deserialize");
      assert_eq!(back, tag, "round-trip mismatch for {json}");
    }
  }

  // 场景：全部 kind 当前均可投影（装配期可达性校验的基线）。
  #[test]
  fn all_kinds_are_projectable() {
    for kind in [
      PluginEventKind::AgentStart,
      PluginEventKind::TurnStart,
      PluginEventKind::TurnEnd,
      PluginEventKind::AgentEnd,
      PluginEventKind::ToolExecutionStart,
      PluginEventKind::ToolExecutionEnd,
    ] {
      assert!(kind.projectable(), "kind {} 应可投影", kind.type_tag());
    }
  }
}
