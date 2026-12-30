//! OpenAI Responses API（`POST /responses`）流式解析：事件分派 + 事件聚合。
//!
//! 与 Chat Completions 的关键差异：
//!
//! 1. 每个 SSE 帧都带 `event:` 名（如 `response.output_text.delta`），
//!    `data:` 为对应 JSON 载荷；分派以事件名为准（缺省时回退 JSON `type`）；
//! 2. 没有 `[DONE]` 哨兵，正常终结事件是 `response.completed` /
//!    `response.incomplete`；`response.failed` 与 `error` 为错误终结；
//! 3. 工具调用是顶层 `function_call` item，参数增量事件为
//!    `response.function_call_arguments.delta`；
//! 4. 推理摘要增量事件为 `response.reasoning_summary_text.delta` /
//!    `response.reasoning_text.delta`。
//!
//! 传输层（[`SseFrame`] / [`SseParser`]）与错误码映射复用小节
//! [`crate::adapters::openai::sse`]，避免同一线格式二次实现。

use std::collections::{HashMap, HashSet};

use ra_core::message::{StopReason, Usage};

use super::super::sse::map_provider_error;
use crate::{
  adapters::parse_task,
  ids::{ModelId, ProviderId},
  options::CancelToken,
  stream::{LineFlow, ProviderEventStreamProducer, SseFrame, StreamAggregator},
};

mod wire_events;
pub(crate) use wire_events::*;

mod delta_parsing;
pub(crate) use delta_parsing::*;

#[cfg(test)]
mod tests {
  use super::*;
  use crate::stream::ProviderEvent;
  use crate::test_support::collect_events;

  // 测试辅助

  // 构造带 event 名的 SSE 帧（Responses 线格式总是带事件名）。
  fn frame(kind: &str, data: serde_json::Value) -> SseFrame {
    SseFrame {
      event: Some(kind.to_string()),
      data: data.to_string(),
    }
  }

  #[tokio::test]
  async fn text_delta_then_completed_emits_full_sequence() {
    let (producer, mut stream) = ProviderEventStreamProducer::build();
    let mut producer = Some(producer);
    let mut agg = crate::test_support::aggregator("openai", "gpt-4o");
    let mut state = ResponsesState::default();
    if let Some(p) = producer.as_ref() {
      let start = ProviderEvent::Start {
        partial: agg.snapshot(),
      };
      assert!(p.push(start));
    }

    let flow = dispatch_frame(
      &frame(
        "response.output_text.delta",
        serde_json::json!({ "delta": "hello" }),
      ),
      &mut agg,
      &mut producer,
      &mut state,
    );
    assert!(matches!(flow, LineFlow::Continue));

    let flow = dispatch_frame(
      &frame(
        "response.completed",
        serde_json::json!({ "response": { "id": "resp_1", "model": "gpt-4o" } }),
      ),
      &mut agg,
      &mut producer,
      &mut state,
    );
    assert!(matches!(flow, LineFlow::Terminated));

    let events = collect_events(&mut stream).await;
    assert!(
      events
        .iter()
        .any(|e| matches!(e, ProviderEvent::TextStart { .. }))
    );
    assert!(events.iter().any(|e| matches!(
      e,
      ProviderEvent::TextDelta { delta, .. } if delta == "hello"
    )));
    match events.last().expect("terminal event") {
      ProviderEvent::Done { reason, message } => {
        assert_eq!(*reason, StopReason::Stop);
        assert!(matches!(
          message.content.first(),
          Some(ra_core::message::Content::Text(t)) if t.content == "hello"
        ));
      }
      other => panic!("expected Done, got {other:?}"),
    }
  }

  #[tokio::test]
  async fn function_call_item_aggregates_tool_call() {
    let (producer, mut stream) = ProviderEventStreamProducer::build();
    let mut producer = Some(producer);
    let mut agg = crate::test_support::aggregator("openai", "gpt-4o");
    let mut state = ResponsesState::default();
    if let Some(p) = producer.as_ref() {
      let start = ProviderEvent::Start {
        partial: agg.snapshot(),
      };
      assert!(p.push(start));
    }

    dispatch_frame(
      &frame(
        "response.output_item.added",
        serde_json::json!({
          "output_index": 0,
          "item": {
            "type": "function_call",
            "id": "fc_1",
            "call_id": "call_1",
            "name": "lookup"
          }
        }),
      ),
      &mut agg,
      &mut producer,
      &mut state,
    );
    dispatch_frame(
      &frame(
        "response.function_call_arguments.delta",
        serde_json::json!({
          "output_index": 0,
          "item_id": "fc_1",
          "delta": "{\"q\":\"rust\"}"
        }),
      ),
      &mut agg,
      &mut producer,
      &mut state,
    );
    let flow = dispatch_frame(
      &frame(
        "response.completed",
        serde_json::json!({ "response": { "usage": { "input_tokens": 10, "output_tokens": 5 } } }),
      ),
      &mut agg,
      &mut producer,
      &mut state,
    );
    assert!(matches!(flow, LineFlow::Terminated));

    let events = collect_events(&mut stream).await;
    assert!(
      events
        .iter()
        .any(|e| matches!(e, ProviderEvent::ToolCallStart { .. }))
    );
    assert!(events.iter().any(|e| matches!(
      e,
      ProviderEvent::ToolCallDelta { delta, .. } if delta == "{\"q\":\"rust\"}"
    )));
    match events.last().expect("terminal event") {
      ProviderEvent::Done { reason, message } => {
        assert_eq!(*reason, StopReason::ToolUse);
        assert_eq!(message.usage.input, 10);
        assert_eq!(message.usage.output, 5);
        assert!(matches!(
          message.content.first(),
          Some(ra_core::message::Content::ToolCall(call))
            if call.id == "call_1"
              && call.name == "lookup"
              && call.arguments == serde_json::json!({ "q": "rust" })
        ));
      }
      other => panic!("expected Done, got {other:?}"),
    }
  }

  #[tokio::test]
  async fn failed_event_terminates_with_mapped_error() {
    let (producer, mut stream) = ProviderEventStreamProducer::build();
    let mut producer = Some(producer);
    let mut agg = crate::test_support::aggregator("openai", "gpt-4o");
    let mut state = ResponsesState::default();

    let flow = dispatch_frame(
      &frame(
        "response.failed",
        serde_json::json!({
          "response": {
            "error": {
              "code": "rate_limit_exceeded",
              "message": "too many requests"
            }
          }
        }),
      ),
      &mut agg,
      &mut producer,
      &mut state,
    );
    assert!(matches!(flow, LineFlow::Terminated));

    let events = collect_events(&mut stream).await;
    match events.last().expect("terminal event") {
      ProviderEvent::Error { code, message, .. } => {
        assert_eq!(*code, Some(crate::error::RATE_LIMITED));
        assert_eq!(message.error_message.as_deref(), Some("too many requests"));
      }
      other => panic!("expected Error, got {other:?}"),
    }
  }

  #[tokio::test]
  async fn eof_without_completed_is_truncated() {
    let (producer, mut stream) = ProviderEventStreamProducer::build();
    let mut producer = Some(producer);
    let mut agg = crate::test_support::aggregator("openai", "gpt-4o");
    let mut state = ResponsesState::default();
    if let Some(p) = producer.as_ref() {
      let start = ProviderEvent::Start {
        partial: agg.snapshot(),
      };
      assert!(p.push(start));
    }

    dispatch_frame(
      &frame(
        "response.output_text.delta",
        serde_json::json!({ "delta": "partial" }),
      ),
      &mut agg,
      &mut producer,
      &mut state,
    );
    // 模拟读流结束：没有 completed → finalize 走截断路径
    agg.finalize(&mut producer);

    let events = collect_events(&mut stream).await;
    match events.last().expect("terminal event") {
      ProviderEvent::Error { code, .. } => {
        assert_eq!(*code, Some(crate::error::STREAM_INTERRUPTED));
      }
      other => panic!("expected truncation Error, got {other:?}"),
    }
  }
}
