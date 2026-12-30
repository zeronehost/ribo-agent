//! 调试回放：从会话 JSONL 重建循环事件序列。
//!
//! 纯只读诊断：解析记录 → 时间线 → 事件序列，供 `ribo replay` 子命令
//! 逐步推进。不重放模型调用、不写盘、不物化 Session。
//!
//! 重建规则：
//! - 事件由消息序列确定性推导，不依赖真实事件流；
//! - 工具配对键是 `tool_call_id`（并行批的结果完成序与源顺序解耦）；
//! - `compaction` 记录不带 `run_id`，界标按「位于该 run 消息区间内」
//!   近似归属并标注；`run_end` / `partial` 自带 run_id，归属精确；
//! - 旧会话（message 记录无 id）线性回放并标注 legacy。

use std::collections::HashMap;

use ra_agent::error::context_build_error;
use ra_core::{
  error::RiboResult,
  message::{Content, Message, UserContent},
};
use serde::Serialize;

use crate::session_store::JsonlSessionStore;

mod timeline_types;
pub(crate) use timeline_types::*;
pub use timeline_types::{
  Landmark, LandmarkView, ReplayEvent, ReplayTimeline, RunSummary,
  TimelineMessage, ToolCallView, parse_timeline,
};

mod timeline_queries;
#[allow(unused_imports)]
pub(crate) use timeline_queries::*;
pub use timeline_queries::{CompactionDiff, build_events, truncate_chars};

#[cfg(test)]
mod tests {
  use super::*;
  use ra_core::message::{
    AssistantMessage, StopReason, TextContent, ToolCall, ToolResultMessage,
    UserMessage,
  };

  fn test_dir(name: &str) -> std::path::PathBuf {
    crate::test_util::test_dir(name)
  }

  fn user(text: &str) -> Message {
    Message::User(UserMessage {
      visibility: None,
      content: UserContent::Text(text.to_string()),
      timestamp: 0,
    })
  }

  fn assistant_calls(calls: &[(&str, &str)]) -> Message {
    let mut msg = AssistantMessage::empty("mock", "mock-model", 0);
    msg.content = calls
      .iter()
      .map(|(id, tool)| {
        Content::ToolCall(ToolCall {
          id: (*id).to_string(),
          name: (*tool).to_string(),
          arguments: serde_json::json!({ "p": 1 }),
          signature: None,
          namespace: None,
        })
      })
      .collect();
    msg.stop_reason = StopReason::ToolUse;
    Message::Assistant(msg)
  }

  fn tool_result(id: &str, tool: &str, text: &str, is_error: bool) -> Message {
    Message::ToolResult(ToolResultMessage {
      visibility: None,
      tool_call_id: id.to_string(),
      tool_name: tool.to_string(),
      is_error,
      timestamp: 0,
      content: vec![Content::Text(TextContent {
        content: text.to_string(),
        signature: None,
      })],
      details: None,
      usage: None,
      added_tool_names: Vec::new(),
    })
  }

  #[tokio::test]
  async fn replay_reconstructs_run_events() {
    let store =
      JsonlSessionStore::new(test_dir("replay_reconstructs_run_events"));
    store
      .append(
        "s1",
        "r1",
        &[
          user("q1"),
          assistant_calls(&[("c1", "echo")]),
          tool_result("c1", "echo", "ok", false),
        ],
      )
      .await
      .unwrap();
    store.append_run_end("s1", "r1").await.unwrap();

    let timeline = store.load_timeline("s1").unwrap();
    let (selected, legacy) = timeline.select_messages(None);
    assert!(!legacy);
    let events = build_events(&timeline, &selected, Some("r1"));

    let kinds: Vec<&str> = events
      .iter()
      .map(|event| match event {
        ReplayEvent::UserInput { .. } => "user",
        ReplayEvent::MessageEnd { .. } => "message_end",
        ReplayEvent::ToolStart { .. } => "tool_start",
        ReplayEvent::ToolEnd { .. } => "tool_end",
        ReplayEvent::Landmark { .. } => "landmark",
      })
      .collect();
    assert_eq!(
      kinds,
      vec!["user", "message_end", "tool_start", "tool_end", "landmark"],
      "事件顺序与写入顺序一致，run_end 界标收尾"
    );
    // 配对完整：每个 call id 恰有一个 start 与一个 end，无孤儿
    assert!(matches!(
      &events[3],
      ReplayEvent::ToolEnd { call_id, tool, unpaired, is_error, .. }
        if call_id == "c1" && tool == "echo" && !unpaired && !is_error
    ));
  }

  #[tokio::test]
  async fn parallel_tool_results_paired_by_call_id() {
    let store = JsonlSessionStore::new(test_dir(
      "parallel_tool_results_paired_by_call_id",
    ));
    store
      .append(
        "s1",
        "r1",
        &[
          user("q1"),
          assistant_calls(&[("c1", "alpha"), ("c2", "beta")]),
          // 完成序与源顺序解耦：c2 先落盘
          tool_result("c2", "beta", "b-ok", false),
          tool_result("c1", "alpha", "a-ok", false),
        ],
      )
      .await
      .unwrap();

    let timeline = store.load_timeline("s1").unwrap();
    let (selected, _) = timeline.select_messages(None);
    let events = build_events(&timeline, &selected, None);

    let ends: Vec<(&str, &str, bool)> = events
      .iter()
      .filter_map(|event| match event {
        ReplayEvent::ToolEnd {
          call_id,
          tool,
          unpaired,
          ..
        } => Some((call_id.as_str(), tool.as_str(), *unpaired)),
        _ => None,
      })
      .collect();
    assert_eq!(
      ends,
      vec![("c2", "beta", false), ("c1", "alpha", false)],
      "按 id 配对还原正确对应，不按消息顺序"
    );
  }

  #[tokio::test]
  async fn replay_filters_by_run_id() {
    let store = JsonlSessionStore::new(test_dir("replay_filters_by_run_id"));
    store.append("s1", "r1", &[user("u1")]).await.unwrap();
    store.append_run_end("s1", "r1").await.unwrap();
    store.append("s1", "r2", &[user("u2")]).await.unwrap();
    store.append_run_end("s1", "r2").await.unwrap();

    let timeline = store.load_timeline("s1").unwrap();
    let runs = timeline.list_runs();
    assert_eq!(runs.len(), 2);
    assert!(runs.iter().all(|run| run.closed));

    let (selected, _) = timeline.select_messages(None);
    let events_r1 = build_events(&timeline, &selected, Some("r1"));
    let texts_r1: Vec<&str> = events_r1
      .iter()
      .filter_map(|event| match event {
        ReplayEvent::UserInput { text, .. } => Some(text.as_str()),
        _ => None,
      })
      .collect();
    assert_eq!(texts_r1, vec!["u1"], "r1 只含自己的消息");
    assert!(
      !events_r1.iter().any(|event| matches!(
        event,
        ReplayEvent::Landmark {
          kind: LandmarkView::RunEnd { run_id },
          ..
        } if run_id == "r2"
      )),
      "r1 不串 r2 的闭合标记"
    );
    let events_r2 = build_events(&timeline, &selected, Some("r2"));
    assert!(
      events_r2.iter().any(|event| matches!(
        event,
        ReplayEvent::Landmark {
          kind: LandmarkView::RunEnd { run_id },
          approximate: false,
          ..
        } if run_id == "r2"
      )),
      "r2 的 run_end 精确归属（approximate=false）"
    );
  }

  #[tokio::test]
  async fn replay_boundary_landmarks_attributed() {
    let store =
      JsonlSessionStore::new(test_dir("replay_boundary_landmarks_attributed"));
    store
      .append("s1", "r1", &[user("u1"), assistant_calls(&[])])
      .await
      .unwrap();
    store.append_run_end("s1", "r1").await.unwrap();
    // compaction 写在 r1 结束之后、r2 请求之前（真实落盘顺序）
    let cache = crate::compaction_state::CompactionCache {
      last_summary: "s".to_string(),
      checkpoint_fingerprint: 7,
      summarizer_model: "m".to_string(),
      generated_at: 99,
      summary_json: None,
    };
    store.append_compaction("s1", &cache, None).await.unwrap();
    store.append("s1", "r2", &[user("u2")]).await.unwrap();

    let timeline = store.load_timeline("s1").unwrap();
    let (selected, _) = timeline.select_messages(None);
    let events_r2 = build_events(&timeline, &selected, Some("r2"));
    let compaction_attributed = events_r2.iter().any(|event| {
      matches!(
        event,
        ReplayEvent::Landmark {
          kind: LandmarkView::Compaction { .. },
          approximate: true,
          ..
        }
      )
    });
    assert!(
      compaction_attributed,
      "compaction 紧邻 r2 之前 → 归属 r2 且标注 approximate"
    );
    let events_r1 = build_events(&timeline, &selected, Some("r1"));
    assert!(
      !events_r1.iter().any(|event| matches!(
        event,
        ReplayEvent::Landmark {
          kind: LandmarkView::Compaction { .. },
          ..
        }
      )),
      "compaction 不归属 r1（它服务于 r2 的请求装配）"
    );
  }

  #[test]
  fn replay_legacy_session_is_linear() {
    let content = concat!(
      r#"{"type":"meta","key":"legacy","created_at":0}"#,
      "\n",
      r#"{"type":"message","ts":1,"run_id":"r1","message":{"role":"user","content":"old","timestamp":0}}"#,
      "\n",
      r#"{"type":"message","ts":2,"run_id":"r1","message":{"role":"user","content":"old2","timestamp":0}}"#,
      "\n",
      r#"{"type":"run_end","run_id":"r1","created_at":3}"#,
      "\n",
    );
    let timeline = parse_timeline(content);
    assert!(timeline.legacy);
    let (selected, linear) = timeline.select_messages(None);
    assert!(linear, "旧会话按文件序线性处理");
    assert_eq!(selected.len(), 2);
    assert_eq!(selected[0].id, "legacy-2");
    let events = build_events(&timeline, &selected, None);
    assert_eq!(events.len(), 3, "两条 user + run_end 界标");
  }

  #[tokio::test]
  async fn compaction_view_matches_summary_record() {
    let store = JsonlSessionStore::new(test_dir(
      "compaction_view_matches_summary_record",
    ));
    store
      .append("s1", "r1", &[user("old-1"), user("old-2")])
      .await
      .unwrap();
    store.append("s1", "r2", &[user("recent")]).await.unwrap();

    let timeline = store.load_timeline("s1").unwrap();
    // 精确视图：保留集 = 近期那条消息的节点 id
    let recent_id = timeline.messages.last().unwrap().id.clone();
    let cache = crate::compaction_state::CompactionCache {
      last_summary: "summary text".to_string(),
      checkpoint_fingerprint: 3,
      summarizer_model: "m".to_string(),
      generated_at: 10,
      summary_json: None,
    };
    let (selected, _) = timeline.select_messages(None);
    store
      .append_compaction("s1", &cache, Some(&[recent_id]))
      .await
      .unwrap();
    let timeline2 = store.load_timeline("s1").unwrap();
    let diff = timeline2.compaction_diff(&selected).unwrap();
    assert!(diff.exact, "记录带 kept_message_ids → 精确重建");
    assert_eq!(diff.summary, "summary text");
    assert_eq!(diff.kept.len(), 1);
    assert_eq!(diff.removed, 2, "界标之前 2 条被移出");

    // 近似视图：旧记录无 kept_message_ids → 界标之后的消息近似重建
    let store2 = JsonlSessionStore::new(test_dir(
      "compaction_view_matches_summary_record_approx",
    ));
    store2
      .append("s2", "r1", &[user("old-1"), user("old-2")])
      .await
      .unwrap();
    store2.append_compaction("s2", &cache, None).await.unwrap();
    store2.append("s2", "r2", &[user("recent")]).await.unwrap();
    let timeline3 = store2.load_timeline("s2").unwrap();
    let (selected3, _) = timeline3.select_messages(None);
    let diff3 = timeline3.compaction_diff(&selected3).unwrap();
    assert!(!diff3.exact, "无 kept_message_ids → approximate");
    assert_eq!(diff3.kept.len(), 1, "界标之后的消息近似为保留集");
  }

  #[tokio::test]
  async fn replay_is_read_only() {
    let dir = test_dir("replay_is_read_only");
    let store = JsonlSessionStore::new(dir.clone());
    store
      .append("s1", "r1", &[user("q"), assistant_calls(&[("c1", "echo")])])
      .await
      .unwrap();
    store
      .append("s1", "r1", &[tool_result("c1", "echo", "ok", false)])
      .await
      .unwrap();
    store.append_run_end("s1", "r1").await.unwrap();

    let path = store.session_file_path("s1").expect("session path");
    let before = std::fs::read_to_string(&path).unwrap();

    let timeline = store.load_timeline("s1").unwrap();
    let (selected, _) = timeline.select_messages(None);
    let _events = build_events(&timeline, &selected, None);
    let _diff = timeline.compaction_diff(&selected);

    let after = std::fs::read_to_string(&path).unwrap();
    assert_eq!(before, after, "回放前后文件内容不变");
  }

  /// 会话不存在时返回空时间线（调用方决定报错规则）。
  #[tokio::test]
  async fn missing_session_yields_empty_timeline() {
    let store =
      JsonlSessionStore::new(test_dir("missing_session_yields_empty_timeline"));
    let timeline = store.load_timeline("nope").unwrap();
    assert!(timeline.messages.is_empty());
    assert!(timeline.landmarks.is_empty());
    assert!(!timeline.legacy);
  }
}
