//! 无头驱动模式：`print` / `json` / `rpc` 三种不进 TUI 的入口。
//!
//! 三种模式共用装配好的 [`CliSession`]，只在这里驱动 Harness 并格式化输出。
//! stdout 是协议通道，日志仍走文件；所有输出经单一 writer 任务串行写出，
//! 避免事件与回执交错。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use ra_agent::events::AgentEvent;
use ra_core::error::RiboError;
use ra_core::message::{Content, Message};
use ra_harness::Harness;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Stdout, stdout};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::config::assemble::CliSession;

mod headless_output;
pub(crate) use headless_output::*;
pub use headless_output::{run_json, run_print, run_rpc};

mod rpc_handlers;
pub(crate) use rpc_handlers::*;

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn parse_request_reads_all_command_shapes() {
    let cases = [
      (
        r#"{"type":"prompt","id":"c-1","session":"work","text":"hi","parent_id":null}"#,
        "prompt",
      ),
      (r#"{"type":"abort","id":"c-2","session":"work"}"#, "abort"),
      (r#"{"type":"list_sessions","id":"c-3"}"#, "list_sessions"),
      (r#"{"type":"status","id":"c-4","session":"work"}"#, "status"),
      (
        r#"{"type":"set_model","id":"c-5","session":"work","provider":"openai","model":"gpt-4o"}"#,
        "set_model",
      ),
    ];
    for (line, expected) in cases {
      let request = parse_request(line).expect("valid request");
      assert_eq!(request.kind, expected);
      assert!(request.id.is_some(), "{expected} 应带 id");
    }
  }

  #[test]
  fn parse_request_rejects_malformed_lines() {
    for line in [
      "not json",
      r#"{"type":123}"#,
      r#"{"type":"prompt","id":{}}"#,
    ] {
      let err = parse_request(line).expect_err("invalid request");
      assert_eq!(err.code(), "rpc.bad_request");
    }
  }

  #[test]
  fn final_text_uses_last_assistant_text_blocks() {
    use ra_core::message::{
      AssistantMessage, StopReason, UserContent, UserMessage,
    };
    let mut assistant = AssistantMessage::empty("mock", "model", 1);
    assistant.stop_reason = StopReason::Stop;
    assistant.content = vec![
      Content::Text(ra_core::message::TextContent {
        content: "alpha".to_string(),
        signature: None,
      }),
      Content::Text(ra_core::message::TextContent {
        content: "beta".to_string(),
        signature: None,
      }),
    ];
    let messages = vec![
      Message::from(UserMessage {
        visibility: None,
        content: UserContent::Text("question".to_string()),
        timestamp: 1,
      }),
      Message::Assistant(assistant),
    ];
    assert_eq!(final_text(&messages), "alpha\nbeta");
  }

  #[tokio::test]
  async fn finish_run_maps_cancel_flag_to_cancelled_result() {
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    let out = Output { tx };
    let events = tokio::spawn(async {});
    let run: JoinHandle<Result<Vec<Message>, RiboError>> =
      tokio::spawn(async { Ok(Vec::new()) });
    let cancelled = AtomicBool::new(true);

    finish_run("c-1", &cancelled, events, run, &out).await;

    let line = rx.recv().await.expect("result 已写出");
    let value: Value = serde_json::from_str(&line).expect("合法 JSON");
    assert_eq!(value["type"], "result");
    assert_eq!(value["id"], "c-1");
    assert_eq!(value["ok"], false);
    assert_eq!(value["code"], "provider.cancelled");
  }

  #[tokio::test]
  async fn finish_run_maps_clean_run_to_ok_result() {
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    let out = Output { tx };
    let events = tokio::spawn(async {});
    let run: JoinHandle<Result<Vec<Message>, RiboError>> =
      tokio::spawn(async { Ok(Vec::new()) });
    let cancelled = AtomicBool::new(false);

    finish_run("c-2", &cancelled, events, run, &out).await;

    let line = rx.recv().await.expect("result 已写出");
    let value: Value = serde_json::from_str(&line).expect("合法 JSON");
    assert_eq!(value["ok"], true);
    assert!(value.get("code").is_none(), "成功时不应带 code");
  }

  #[test]
  fn rpc_approval_outcome_parses_answer() {
    let chosen: RpcRequest = serde_json::from_value(serde_json::json!({
      "type": "approve",
      "request_id": "req-1",
      "action": "answer",
      "selected": "方案 B"
    }))
    .expect("request");
    assert!(matches!(
      rpc_approval_outcome(&chosen),
      Some(ra_tools::approval::ApprovalOutcome::Answer(answer))
        if answer.selected.as_deref() == Some("方案 B")
          && answer.text == "方案 B"
    ));

    let custom: RpcRequest = serde_json::from_value(serde_json::json!({
      "type": "approve",
      "request_id": "req-1",
      "action": "answer",
      "answer": "保留旧接口"
    }))
    .expect("request");
    assert!(matches!(
      rpc_approval_outcome(&custom),
      Some(ra_tools::approval::ApprovalOutcome::Answer(answer))
        if answer.selected.is_none() && answer.text == "保留旧接口"
    ));

    let empty: RpcRequest = serde_json::from_value(serde_json::json!({
      "type": "approve",
      "request_id": "req-1",
      "action": "answer"
    }))
    .expect("request");
    assert!(rpc_approval_outcome(&empty).is_none());
  }
}
