//! 内存会话容器：转录、串行锁、取消根、注入队列与过期清理。
//!
//! 当前为内存实现，尚无持久化；跨会话并行由
//! [`SessionManager`] 的分片锁保证，同会话串行由 [`Session::run_lock`]
//! 与运行标志 `running` 的 CAS 双检查保证。

use std::sync::{
  Arc, Mutex, RwLock,
  atomic::{AtomicBool, AtomicI64, Ordering},
};

use ra_core::{
  error::RiboResult,
  message::{Content, Message},
  utils::time::now_ms,
};
use ra_provider::ids::ModelRef;

use crate::{
  abort::AbortHandle, queue::PendingMessageQueue, traits::SessionProvider,
  usage::UsageLedger,
};

mod session_types;
pub(crate) use session_types::*;
pub use session_types::{CompactionStats, Session};

mod session_accessors;
pub use session_accessors::SessionManager;
#[allow(unused_imports)]
pub(crate) use session_accessors::*;

mod session_manager;
#[allow(unused_imports)]
pub(crate) use session_manager::*;

mod session_meta;
pub use session_meta::*;

#[cfg(test)]
mod tests {
  use std::{
    sync::{
      Arc,
      atomic::{AtomicI64, Ordering},
    },
    time::Duration,
  };

  use super::*;

  /// 构造固定时间戳的用户消息（转录整体相等断言用）。
  fn fixed_user_message(text: &str) -> Message {
    Message::from(ra_core::message::UserMessage {
      visibility: None,
      content: ra_core::message::UserContent::Text(text.to_string()),
      timestamp: 42,
    })
  }

  #[test]
  fn new_session_starts_empty_and_idle() {
    let session = Session::new("s1");

    assert_eq!(session.key, "s1");
    assert!(session.snapshot().is_empty());
    assert!(!session.is_running());
    assert!(!session.has_queued_messages());
    assert!(session.created_at > 0);
    assert!(session.last_active_at() > 0);
  }

  #[test]
  fn append_empty_slice_leaves_transcript_unchanged() {
    let session = Session::new("s1");

    session.append_messages(&[]);

    assert!(session.snapshot().is_empty());
  }

  #[test]
  fn append_then_snapshot_roundtrips() {
    let session = Session::new("s1");
    let messages = vec![fixed_user_message("a"), fixed_user_message("b")];

    session.append_messages(&messages);

    assert_eq!(session.snapshot(), messages);
  }

  #[test]
  fn replace_messages_resets_transcript() {
    let session = Session::new("s1");
    session.append_messages(&[
      fixed_user_message("old-a"),
      fixed_user_message("old-b"),
    ]);

    session.replace_messages(vec![fixed_user_message("new-a")]);
    assert_eq!(session.snapshot(), vec![fixed_user_message("new-a")]);

    session.append_messages(&[fixed_user_message("new-b")]);
    assert_eq!(
      session.snapshot(),
      vec![fixed_user_message("new-a"), fixed_user_message("new-b")]
    );
  }

  #[test]
  fn message_count_matches_snapshot_len() {
    let session = Session::new("s1");
    assert_eq!(session.message_count(), 0);

    session
      .append_messages(&[fixed_user_message("a"), fixed_user_message("b")]);
    assert_eq!(session.message_count(), 2);
    assert_eq!(session.message_count(), session.snapshot().len());

    session.append_messages(&[]);
    assert_eq!(session.message_count(), 2);
  }

  #[test]
  fn touch_refreshes_last_active() {
    let session = Session::new("s1");
    let before = session.last_active_at();

    std::thread::sleep(Duration::from_millis(5));
    session.touch();

    assert!(session.last_active_at() >= before);
  }

  #[test]
  fn queue_occupancy_reflects_both_queues() {
    let session = Session::new("s1");

    assert!(!session.has_queued_messages());

    session.enqueue_steering(fixed_user_message("s"));
    assert!(session.has_queued_messages());

    session.enqueue_follow_up(fixed_user_message("f"));
    assert!(session.has_queued_messages());

    // 排空 steering 后仍因 follow-up 非空而保持 true
    session
      .steering_queue
      .lock()
      .expect("steering 锁有效")
      .try_drain();
    assert!(session.has_queued_messages());

    session
      .follow_up_queue
      .lock()
      .expect("follow-up 锁有效")
      .try_drain();
    assert!(!session.has_queued_messages());
  }

  #[test]
  fn running_flag_roundtrip() {
    let session = Session::new("s1");

    session.running.store(true, Ordering::Release);
    assert!(session.is_running());

    session.running.store(false, Ordering::Release);
    assert!(!session.is_running());
  }

  #[test]
  fn debug_contains_key_and_message_count() {
    let session = Session::new("s1");
    session.append_messages(&[fixed_user_message("secret-content")]);

    let debug = format!("{session:?}");

    assert!(debug.contains("s1"), "调试输出应含会话键: {debug}");
    assert!(
      debug.contains("messages: 1"),
      "调试输出应含转录条数: {debug}"
    );
    assert!(
      !debug.contains("secret-content"),
      "转录内容不得出现在调试输出"
    );
  }

  #[test]
  fn model_override_roundtrip_and_clear() {
    let session = Session::new("s1");
    assert!(session.model_override().is_none());

    let model_ref = (
      ra_provider::ids::ProviderId::parse("mock").expect("合法 provider id"),
      ra_provider::ids::ModelId::parse("m2").expect("合法 model id"),
    );
    session.set_model_override(Some(model_ref.clone()));
    assert_eq!(session.model_override(), Some(model_ref));

    session.set_model_override(None);
    assert!(session.model_override().is_none());
  }

  #[tokio::test]
  async fn get_or_create_is_idempotent() {
    let manager = SessionManager::default();
    assert!(manager.list().await.is_empty());

    let first = manager
      .get_or_create("s1")
      .await
      .expect("内存实现不产生错误");
    let second = manager
      .get_or_create("s1")
      .await
      .expect("内存实现不产生错误");

    assert!(Arc::ptr_eq(&first, &second));
    assert_eq!(first.key, "s1");
  }

  #[tokio::test]
  async fn get_returns_existing_session_only() {
    let manager = SessionManager::new();

    assert!(manager.get("ghost").await.is_none());
    manager.get_or_create("s1").await.expect("创建应成功");
    assert!(manager.get("s1").await.is_some());
  }

  #[tokio::test]
  async fn remove_reports_actual_deletion() {
    let manager = SessionManager::new();
    manager.get_or_create("s1").await.expect("创建应成功");

    assert!(manager.remove("s1").await);
    assert!(!manager.remove("s1").await);
    assert!(manager.get("s1").await.is_none());
  }

  #[tokio::test]
  async fn list_returns_all_keys() {
    let manager = SessionManager::new();
    for key in ["s1", "s2", "s3"] {
      manager.get_or_create(key).await.expect("创建应成功");
    }

    let mut keys = manager.list().await;
    keys.sort();

    assert_eq!(keys, vec!["s1", "s2", "s3"]);
  }

  #[tokio::test]
  async fn cleanup_expired_only_removes_idle_inactive_sessions() {
    let manager = SessionManager::new();

    // 准备：expired 与 running 同批创建，随后一同闲置超限
    manager.get_or_create("expired").await.expect("创建应成功");
    let running = manager.get_or_create("running").await.expect("创建应成功");
    running.running.store(true, Ordering::Release);
    tokio::time::sleep(Duration::from_millis(30)).await;

    manager.get_or_create("fresh").await.expect("创建应成功");

    let removed = manager.cleanup_expired(Duration::from_millis(10)).await;

    assert_eq!(removed, 1);
    assert!(manager.get("expired").await.is_none());
    assert!(manager.get("fresh").await.is_some());
    assert!(manager.get("running").await.is_some());
  }

  #[test]
  fn last_active_reads_back_written_value() {
    let session = Session::new("s1");
    let probe = AtomicI64::new(session.last_active_at());

    session.touch();
    probe.store(session.last_active_at(), Ordering::Release);

    assert_eq!(
      session.last_active_at(),
      probe.load(Ordering::Acquire),
      "读写接口应观测同一原子字段"
    );
  }

  #[test]
  fn with_usage_kind_shares_injected_ledger() {
    let user = Session::new("s1");
    assert_eq!(user.kind(), SessionKind::User);
    assert_eq!(user.parent_session_key(), None);

    let ledger = Arc::new(UsageLedger::new());
    let child = Session::with_usage_kind(
      "p/sub/run/call",
      Arc::clone(&ledger),
      SessionKind::Subagent,
      Some("p".to_string()),
    );
    assert_eq!(child.kind(), SessionKind::Subagent);
    assert_eq!(child.parent_session_key().as_deref(), Some("p"));
    assert!(Arc::ptr_eq(&child.usage(), &ledger), "应共享注入的账本");
    assert!(!Arc::ptr_eq(&user.usage(), &ledger), "独立账本不应共享");
  }

  #[tokio::test]
  async fn manager_get_or_create_with_usage_shares_ledger() {
    let manager = SessionManager::new();
    let ledger = Arc::new(UsageLedger::new());

    let child = manager
      .get_or_create_with_usage(
        "p/sub/run_1/call_1",
        Arc::clone(&ledger),
        SessionKind::Subagent,
        Some("p".to_string()),
      )
      .await
      .expect("内存实现不产生错误");

    assert!(Arc::ptr_eq(&child.usage(), &ledger));
    assert_eq!(child.kind(), SessionKind::Subagent);
    assert_eq!(child.parent_session_key().as_deref(), Some("p"));

    // 幂等：同键再次取（换一个账本参数）返回既有实例
    let again = manager
      .get_or_create_with_usage(
        "p/sub/run_1/call_1",
        Arc::new(UsageLedger::new()),
        SessionKind::User,
        None,
      )
      .await
      .expect("内存实现不产生错误");
    assert!(Arc::ptr_eq(&child, &again));
    assert_eq!(again.kind(), SessionKind::Subagent);
  }

  #[tokio::test]
  async fn manager_list_with_meta_reads_real_kind() {
    let manager = SessionManager::new();
    manager.get_or_create("s1").await.expect("创建用户会话");
    let ledger = Arc::new(UsageLedger::new());
    manager
      .get_or_create_with_usage(
        "s1/sub/run_1/call_1",
        ledger,
        SessionKind::Subagent,
        Some("s1".to_string()),
      )
      .await
      .expect("创建子代理会话");

    let mut entries = manager.list_with_meta().await;
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].0, "s1");
    assert_eq!(entries[0].1, SessionMeta::user("s1".to_string(), 0));
    assert_eq!(entries[1].0, "s1/sub/run_1/call_1");
    assert_eq!(entries[1].1.kind, SessionKind::Subagent);
    assert_eq!(
      entries[1].1.parent_session_key.as_deref(),
      Some("s1"),
      "meta 父键应与内存会话一致"
    );
    assert_eq!(entries[1].0, entries[1].1.key);
  }

  #[test]
  fn tool_notes_dedup_clear_and_capacity() {
    let session = Session::new("notes");
    session.record_tool_failure("fs.write", "path missing");
    session.record_tool_failure("fs.write", "path missing");
    session.record_tool_failure("fs.edit", "old not found");
    let summary = session.tool_notes_summary();
    assert!(summary.contains("本会话工具失败经验"));
    assert!(summary.contains("`fs.write`：path missing（已失败 2 次）"));
    assert!(summary.contains("`fs.edit`：old not found（已失败 1 次）"));

    session.clear_tool_notes("fs.write");
    let summary = session.tool_notes_summary();
    assert!(!summary.contains("fs.write"));
    assert!(summary.contains("fs.edit"));

    for i in 0..25 {
      session.record_tool_failure("echo", &format!("err-{i}"));
    }
    let summary = session.tool_notes_summary();
    assert!(!summary.contains("err-0"), "最旧条目应被淘汰");
    assert!(summary.contains("err-24"));
    let lines = summary
      .lines()
      .filter(|line| line.starts_with("- "))
      .count();
    assert_eq!(lines, ToolNotes::MAX_ENTRIES, "容量应为 20 条");
    assert!(session.snapshot().is_empty(), "笔记不进转录");
    assert!(
      !format!("{session:?}").contains("err-24"),
      "Debug 不打印笔记"
    );
  }

  #[test]
  fn tool_notes_redact_and_truncate_summary() {
    let session = Session::new("notes-redact");
    let raw = format!(
      "api_key=sk-abcdefghijklmnopqrstuvwxyz Bearer exampletoken123456 {}",
      "x".repeat(300)
    );
    session.record_tool_failure("fs.read", &raw);
    let summary = session.tool_notes_summary();
    assert!(!summary.contains("sk-abcdefghijklmnopqrstuvwxyz"));
    assert!(!summary.contains("exampletoken123456"));
    assert!(summary.contains("api_key=[REDACTED]"));
    assert!(summary.contains("Bearer [REDACTED]"));
    let detail = summary
      .lines()
      .find(|line| line.starts_with("- `fs.read`"))
      .expect("笔记条目");
    let after_colon = detail.split_once("：").expect("分隔符").1;
    let body = after_colon.split_once("（已失败").expect("计数后缀").0;
    assert!(
      body.chars().count() <= ToolNotes::MAX_SUMMARY_CHARS,
      "摘要应截断到 120 字符"
    );
  }

  #[test]
  fn record_request_view_updates_current_only() {
    use ra_core::message::{TextContent, UserContent, UserMessage};

    let session = Session::new("stats-view");
    let system_prompt = vec![Content::Text(TextContent {
      content: "b".repeat(40),
      signature: None,
    })];
    let messages = vec![Message::User(UserMessage {
      visibility: None,
      content: UserContent::Text("a".repeat(400)),
      timestamp: 0,
    })];
    let expected_current =
      ra_core::message::estimate_prompt_tokens(&system_prompt)
        + ra_core::message::estimate_context_tokens(&messages);
    assert_eq!(expected_current, 10 + 100 + 4);

    session.record_request_view(&system_prompt, &messages);
    let initial = session.compaction_stats().expect("统计应新建");
    assert_eq!(initial.total_tokens, 0);
    assert_eq!(initial.compressed_tokens, 0);
    assert_eq!(initial.current_tokens, expected_current);

    session.set_compaction_stats(CompactionStats {
      total_tokens: 999,
      compressed_tokens: 333,
      current_tokens: 1,
    });
    session.record_request_view(&system_prompt, &messages);
    let updated = session.compaction_stats().expect("统计仍在");
    assert_eq!(updated.total_tokens, 999);
    assert_eq!(updated.compressed_tokens, 333);
    assert_eq!(updated.current_tokens, expected_current);
  }
}
