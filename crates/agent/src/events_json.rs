//! 事件 JSON 化：把观察型 [`AgentEvent`] 映射为外部可消费的 JSON。
//!
//! 不给事件枚举强加 `Serialize`：载荷里的 `TurnSnapshot` / 工具结果含
//! 运行时状态（Instant 等），手写映射只暴露对外有意义的字段，保留
//! `type_tag()` 作为 `type` 字段。服务模式 SSE 与无头模式共用本模块，
//! 会话键 / 请求 ID 等 envelope 字段由调用方附加。

use serde_json::{Value, json};

use crate::events::AgentEvent;

/// 把一个事件映射为 JSON 对象。
///
/// `type` 字段与 [`AgentEvent::type_tag`] 一致；消息载荷复用 `Message`
/// 的 serde 派生；工具结果只暴露名称、调用 ID 与错误标记等稳定字段，
/// 不序列化运行时瞬时状态。
pub fn event_to_json(event: &AgentEvent) -> Value {
  match event {
    AgentEvent::Compaction { failed } => {
      json!({ "type": "compaction", "failed": failed })
    }
    AgentEvent::AgentStart => json!({ "type": "agent_start" }),
    AgentEvent::TurnStart => json!({ "type": "turn_start" }),
    AgentEvent::TurnStateChanged(snapshot) => json!({
      "type": "turn_state_changed",
      "turn": snapshot.turn,
      "phase": format!("{:?}", snapshot.phase),
      "last_phase": snapshot.last_phase.map(|p| format!("{p:?}")),
    }),
    AgentEvent::MessageStart { message } => json!({
      "type": "message_start",
      "message": message,
    }),
    AgentEvent::MessageUpdate { partial } => json!({
      "type": "message_update",
      "partial": &**partial,
    }),
    AgentEvent::MessageEnd { message } => json!({
      "type": "message_end",
      "message": message,
    }),
    AgentEvent::ToolExecutionStart {
      tool_call_id,
      tool_name,
      args,
    } => json!({
      "type": "tool_execution_start",
      "tool_call_id": tool_call_id,
      "tool_name": tool_name,
      "args": args,
    }),
    AgentEvent::ToolExecutionUpdate {
      tool_call_id,
      tool_name,
      args,
      partial_result,
    } => json!({
      "type": "tool_execution_update",
      "tool_call_id": tool_call_id,
      "tool_name": tool_name,
      "args": args,
      "content": partial_result
        .content
        .iter()
        .cloned()
        .map(ra_core::message::Content::from)
        .collect::<Vec<_>>(),
    }),
    AgentEvent::ToolExecutionEnd {
      tool_call_id,
      tool_name,
      result,
      is_error,
    } => json!({
      "type": "tool_execution_end",
      "tool_call_id": tool_call_id,
      "tool_name": tool_name,
      "is_error": is_error,
      "content": result
        .content
        .iter()
        .cloned()
        .map(ra_core::message::Content::from)
        .collect::<Vec<_>>(),
      "details": result.details,
    }),
    AgentEvent::TurnEnd {
      message,
      tool_results,
    } => json!({
      "type": "turn_end",
      "message": message,
      "tool_results": tool_results,
    }),
    AgentEvent::AgentEnd { messages, outcome } => json!({
      "type": "agent_end",
      "messages": messages,
      "outcome": outcome.as_str(),
    }),
  }
}

#[cfg(test)]
mod tests {
  use ra_core::message::{Message, UserContent, UserMessage};

  use super::*;

  fn user_message() -> Message {
    Message::from(UserMessage {
      visibility: None,
      content: UserContent::Text("hi".to_string()),
      timestamp: 42,
    })
  }

  // 场景：每个变体的 JSON type 字段与 type_tag 一致。
  // 预期：穷举全部 12 个变体，映射不遗漏且与既有标签兼容。
  #[test]
  fn json_type_matches_type_tag_for_all_variants() {
    let result = ra_tools::types::ToolExecutionResult {
      content: Vec::new(),
      details: None,
      usage: None,
      added_tool_names: Vec::new(),
      terminate: false,
    };
    let events = vec![
      AgentEvent::Compaction { failed: false },
      AgentEvent::AgentStart,
      AgentEvent::TurnStart,
      AgentEvent::TurnStateChanged(crate::turn_state::TurnSnapshot {
        turn: 1,
        phase: crate::turn_state::TurnPhase::BuildingRequest,
        last_phase: None,
        progress: crate::turn_state::TurnProgress::default(),
        started_at: std::time::Instant::now(),
        phase_started_at: std::time::Instant::now(),
      }),
      AgentEvent::MessageStart {
        message: user_message(),
      },
      AgentEvent::MessageUpdate {
        partial: std::sync::Arc::new(
          ra_core::message::AssistantMessage::empty("mock", "model", 42),
        ),
      },
      AgentEvent::MessageEnd {
        message: user_message(),
      },
      AgentEvent::ToolExecutionStart {
        tool_call_id: "c1".to_string(),
        tool_name: "echo".to_string(),
        args: serde_json::json!({}),
      },
      AgentEvent::ToolExecutionUpdate {
        tool_call_id: "c1".to_string(),
        tool_name: "echo".to_string(),
        args: serde_json::json!({}),
        partial_result: std::sync::Arc::new(result.clone()),
      },
      AgentEvent::ToolExecutionEnd {
        tool_call_id: "c1".to_string(),
        tool_name: "echo".to_string(),
        result: std::sync::Arc::new(result),
        is_error: false,
      },
      AgentEvent::TurnEnd {
        message: Box::new(user_message()),
        tool_results: Vec::new(),
      },
      AgentEvent::AgentEnd {
        messages: vec![user_message()],
        outcome: crate::types::LoopOutcome::Completed,
      },
    ];
    for event in events {
      let value = event_to_json(&event);
      assert_eq!(
        value["type"].as_str(),
        Some(event.type_tag()),
        "type mismatch for {}",
        event.type_tag()
      );
    }
  }

  // 场景：消息事件携带完整消息载荷。
  // 预期：JSON 中 message 字段可被反序列化回 Message。
  #[test]
  fn message_event_payload_roundtrips() {
    let event = AgentEvent::MessageStart {
      message: user_message(),
    };
    let value = event_to_json(&event);
    let decoded: Message = serde_json::from_value(value["message"].clone())
      .expect("message payload should deserialize");
    assert_eq!(decoded, user_message());
  }

  // 场景：AgentEnd 的 outcome 字段输出序列化层 snake_case。
  // 预期：completed / failed 分别映射为对应字符串（webhook 与 headless
  // JSON 消费者据此区分成败）。
  #[test]
  fn agent_end_outcome_serializes_snake_case() {
    for (outcome, expected) in [
      (crate::types::LoopOutcome::Completed, "completed"),
      (crate::types::LoopOutcome::Aborted, "aborted"),
      (crate::types::LoopOutcome::Failed, "failed"),
    ] {
      let value = event_to_json(&AgentEvent::AgentEnd {
        messages: Vec::new(),
        outcome,
      });
      assert_eq!(value["outcome"].as_str(), Some(expected));
    }
  }
}
