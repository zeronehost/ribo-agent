//! JSONL 会话存储：追加写、回放、hash 路径与逐键写锁。

use std::{
  collections::{HashMap, HashSet},
  path::PathBuf,
  sync::Arc,
  sync::atomic::{AtomicU64, Ordering},
};

use dashmap::DashMap;
use ra_agent::{
  error::{context_build_error, session_create_failed, session_hash_collision},
  session::{SessionKind, SessionMeta},
};
use ra_core::{error::RiboResult, message::Message, utils::time::now_ms};
use serde::{Deserialize, Serialize};

use crate::compaction_state::CompactionCache;
use tokio::{
  fs::{self, OpenOptions},
  io::AsyncWriteExt,
  sync::Mutex,
};

mod record_types;
pub(crate) use record_types::*;
pub use record_types::{
  JsonlSessionStore, MessageNode, ProjectionBody, ProjectionRecord,
  ReplayDiagnostic, ReplayDiagnosticCode, SessionFile, SessionReplay,
  SessionSnapshot,
};

mod append_records;
#[allow(unused_imports)]
pub(crate) use append_records::*;

mod load_records;
#[allow(unused_imports)]
pub(crate) use load_records::*;

mod session_management;
#[allow(unused_imports)]
pub(crate) use session_management::*;

mod replay_projection;
#[allow(unused_imports)]
pub(crate) use replay_projection::*;

mod record_bodies;
pub(crate) use record_bodies::*;

#[cfg(test)]
mod tests {
  use super::*;
  use ra_agent::error::{SESSION_CREATE_FAILED, SESSION_HASH_COLLISION};
  use ra_core::message::{
    AssistantMessage, Content, Message, TextContent, UserContent,
  };

  /// 构造一条用户文本消息。
  fn user_msg(text: &str) -> Message {
    Message::User(ra_core::message::UserMessage {
      visibility: None,
      content: UserContent::Text(text.to_string()),
      timestamp: 1_000,
    })
  }

  /// 构造一条助手文本消息。
  fn assistant_msg(text: &str) -> Message {
    let mut msg = AssistantMessage::empty("test-provider", "test-model", 1_001);
    msg.content = vec![Content::Text(TextContent {
      content: text.to_string(),
      signature: None,
    })];
    Message::Assistant(msg)
  }

  /// 测试辅助：按 key 取会话文件路径，并按需创建父目录。
  fn session_file(dir: &std::path::Path, key: &str) -> std::path::PathBuf {
    let store = JsonlSessionStore::new(dir);
    let path = store.session_file_path(key).expect("session path");
    if let Some(parent) = path.parent() {
      std::fs::create_dir_all(parent).expect("create session dir");
    }
    path
  }

  /// append 后 load 能完整回放，不重复、首行为 meta。
  #[tokio::test]
  async fn append_then_load_roundtrips_messages() {
    let dir =
      crate::test_util::test_dir("append_then_load_roundtrips_messages");
    let store = JsonlSessionStore::new(dir.clone());
    let msgs = vec![user_msg("hi"), assistant_msg("hello")];

    store.append("s1", "r-test", &msgs).await.unwrap();

    let replay = store.load("s1").await.unwrap();
    assert_eq!(replay.messages, msgs);
    assert!(replay.diagnostics.is_empty());

    // 首行必须是 meta
    let file = session_file(&dir, "s1");
    let content = std::fs::read_to_string(file).unwrap();
    let first_line = content.lines().next().unwrap();
    assert!(first_line.contains("\"type\":\"meta\""));
  }

  /// 破损尾行 + 未知 type 行被跳过并记诊断，不报错。
  #[tokio::test]
  async fn load_tolerates_torn_tail_and_unknown_records() {
    let dir = crate::test_util::test_dir(
      "load_tolerates_torn_tail_and_unknown_records",
    );
    let store = JsonlSessionStore::new(dir.clone());

    // 直接构造完整文件内容（meta + 合法消息 + 未知 type + 截断尾行），
    // 一次性写入，避免「append 后再 std::fs 覆盖」与 tokio 异步关句柄的竞态。
    let valid = user_msg("hi");
    let mut content = String::new();
    content.push_str(
      &serde_json::to_string(&WriteRecord {
        v: RECORD_VERSION,
        body: WriteBody::Meta {
          key: "s1",
          kind: SessionKind::User,
          parent_session_key: None,
          created_at: 1,
        },
      })
      .unwrap(),
    );
    content.push('\n');
    content.push_str(
      &serde_json::to_string(&WriteRecord {
        v: RECORD_VERSION,
        body: WriteBody::Message {
          ts: 2,
          id: "m2-0".to_string(),
          run_id: "r-test",
          parent_id: None,
          message: &valid,
        },
      })
      .unwrap(),
    );
    content.push('\n');
    content.push_str("{\"v\":1,\"type\":\"weird\",\"data\":{}}\n");
    content.push_str("{\"v\":1,\"type\":\"message\",\"ts\":1,\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"text\",\"text\":\"x\"}");

    let file = session_file(&dir, "s1");
    std::fs::write(&file, content).unwrap();

    let replay = store.load("s1").await.unwrap();
    // 合法消息仍回放
    assert_eq!(replay.messages.len(), 1);
    assert_eq!(replay.messages[0], valid);
    // 至少包含 TornTail 与 UnknownRecordType
    let codes: Vec<_> = replay.diagnostics.iter().map(|d| d.code).collect();
    assert!(codes.contains(&ReplayDiagnosticCode::UnknownRecordType));
    assert!(codes.contains(&ReplayDiagnosticCode::TornTail));
  }

  /// hash 文件名：固定 64 位小写 hex、前两位目录、同键稳定、不同键不同。
  #[test]
  fn session_path_uses_stable_hash_layout() {
    let dir =
      crate::test_util::test_dir("session_path_uses_stable_hash_layout");
    let store = JsonlSessionStore::new(dir);

    let path = store.session_file_path("s1").expect("s1 path");
    let name = path.file_name().unwrap().to_str().unwrap();
    let stem = name.strip_suffix(".jsonl").expect("jsonl 后缀");
    assert_eq!(stem.len(), 64);
    assert!(is_lower_hex(stem, 64));
    let prefix = path
      .parent()
      .unwrap()
      .file_name()
      .unwrap()
      .to_str()
      .unwrap();
    assert_eq!(prefix, &stem[..2]);

    assert_eq!(path, store.session_file_path("s1").expect("稳定路径"));
    assert_ne!(path, store.session_file_path("s2").expect("不同键路径"));
    assert!(store.session_file_path("").is_err());
  }

  /// list_keys 列出键、delete 幂等。
  #[tokio::test]
  async fn delete_is_idempotent_and_list_keys_roundtrip() {
    let dir = crate::test_util::test_dir(
      "delete_is_idempotent_and_list_keys_roundtrip",
    );
    let store = JsonlSessionStore::new(dir.clone());

    store
      .append("s1", "r-test", &[user_msg("a")])
      .await
      .unwrap();
    store
      .append("s2", "r-test", &[user_msg("b")])
      .await
      .unwrap();

    let mut keys = store.list_keys().await.unwrap();
    keys.sort();
    assert_eq!(keys, vec!["s1".to_string(), "s2".to_string()]);

    assert!(store.exists("s1").await);
    store.delete("s1").await.unwrap();
    assert!(!store.exists("s1").await);

    // 二次删除仍成功
    store.delete("s1").await.unwrap();

    let mut keys = store.list_keys().await.unwrap();
    keys.sort();
    assert_eq!(keys, vec!["s2".to_string()]);
  }

  /// 补充：缺失文件返回空回放且无诊断。
  #[tokio::test]
  async fn load_missing_file_returns_empty() {
    let dir = crate::test_util::test_dir("load_missing_file_returns_empty");
    let store = JsonlSessionStore::new(dir.clone());
    let replay = store.load("ghost").await.unwrap();
    assert!(replay.messages.is_empty());
    assert!(replay.diagnostics.is_empty());
  }

  /// 补充：空批次 append 不创建文件。
  #[tokio::test]
  async fn append_empty_batch_creates_no_file() {
    let dir = crate::test_util::test_dir("append_empty_batch_creates_no_file");
    let store = JsonlSessionStore::new(dir.clone());
    store.append("empty", "r-test", &[]).await.unwrap();
    assert!(!store.exists("empty").await);
  }

  /// append_compaction 写入旁路记录，load_compaction 读回四字段，
  /// 且不污染 message 转录（不截断 / 不删除）。
  #[tokio::test]
  async fn compaction_record_roundtrip_does_not_touch_messages() {
    let dir = crate::test_util::test_dir(
      "compaction_record_roundtrip_does_not_touch_messages",
    );
    let store = JsonlSessionStore::new(dir.clone());
    store
      .append("s1", "r-test", &[user_msg("q1"), assistant_msg("a1")])
      .await
      .unwrap();

    let cache = CompactionCache {
      last_summary: "kept decisions".to_string(),
      checkpoint_fingerprint: 12_345,
      summarizer_model: "glm-4.5-flash".to_string(),
      generated_at: 999,
      summary_json: None,
    };
    store.append_compaction("s1", &cache, None).await.unwrap();

    // 记录在原消息之后
    let file = session_file(&dir, "s1");
    let content = std::fs::read_to_string(file).unwrap();
    assert!(content.contains("\"type\":\"compaction\""));
    assert!(content.contains("\"checkpoint\":\"12345\""));

    // 回放：messages 不含摘要记录
    let replay = store.load("s1").await.unwrap();
    assert_eq!(replay.messages.len(), 2);
    assert_eq!(replay.compaction, Some(cache.clone()));
    assert!(replay.diagnostics.is_empty());

    // 专用读取最后一条
    assert_eq!(store.load_compaction("s1").await.unwrap(), Some(cache));
  }

  /// 首轮（无 message）直接写摘要记录时自动补 meta 首行。
  #[tokio::test]
  async fn compaction_record_first_creates_meta_line() {
    let dir =
      crate::test_util::test_dir("compaction_record_first_creates_meta_line");
    let store = JsonlSessionStore::new(dir.clone());
    let cache = CompactionCache {
      last_summary: "s".to_string(),
      checkpoint_fingerprint: 1,
      summarizer_model: "m".to_string(),
      generated_at: 2,
      summary_json: None,
    };
    store.append_compaction("solo", &cache, None).await.unwrap();

    let content = std::fs::read_to_string(session_file(&dir, "solo")).unwrap();
    let meta_count = content
      .lines()
      .filter(|l| l.contains("\"type\":\"meta\""))
      .count();
    assert_eq!(meta_count, 1);
    assert_eq!(store.load_compaction("solo").await.unwrap(), Some(cache));
  }

  /// 损坏的 compaction 记录记 StaleCompaction 诊断，不中断回放。
  #[tokio::test]
  async fn load_marks_stale_compaction_record() {
    let dir = crate::test_util::test_dir("load_marks_stale_compaction_record");
    let store = JsonlSessionStore::new(dir.clone());
    let mut content = String::new();
    content.push_str(
      "{\"v\":1,\"type\":\"meta\",\"key\":\"s1\",\"created_at\":1}\n",
    );
    content.push_str("{\"v\":1,\"type\":\"compaction\",\"summary\":\"s\",\"checkpoint\":\"not-a-number\",\"model\":\"m\",\"ts\":2}\n");
    content.push_str("{\"v\":1,\"type\":\"message\",\"ts\":3,\"message\":{\"role\":\"user\",\"content\":\"hi\",\"timestamp\":0}}\n");
    std::fs::write(session_file(&dir, "s1"), content).unwrap();

    let replay = store.load("s1").await.unwrap();
    assert_eq!(replay.messages.len(), 1);
    assert!(replay.compaction.is_none());
    assert!(
      replay
        .diagnostics
        .iter()
        .any(|d| d.code == ReplayDiagnosticCode::StaleCompaction)
    );
  }

  /// 补充：多次 append 只产生一行 meta。
  #[tokio::test]
  async fn append_uses_single_meta_line() {
    let dir = crate::test_util::test_dir("append_uses_single_meta_line");
    let store = JsonlSessionStore::new(dir.clone());
    store.append("s1", "r1", &[user_msg("a")]).await.unwrap();
    store
      .append("s1", "r2", &[assistant_msg("b")])
      .await
      .unwrap();

    let file = session_file(&dir, "s1");
    let content = std::fs::read_to_string(file).unwrap();
    let meta_count = content
      .lines()
      .filter(|l| l.contains("\"type\":\"meta\""))
      .count();
    assert_eq!(meta_count, 1);

    // 回放两条消息
    let replay = store.load("s1").await.unwrap();
    assert_eq!(replay.messages.len(), 2);
  }

  #[tokio::test]
  async fn message_records_carry_id_and_parent_id() {
    let dir =
      crate::test_util::test_dir("message_records_carry_id_and_parent_id");
    let store = JsonlSessionStore::new(dir.clone());
    store.append("s1", "r1", &[user_msg("a")]).await.unwrap();
    store
      .append("s1", "r2", &[assistant_msg("b")])
      .await
      .unwrap();

    let content = std::fs::read_to_string(session_file(&dir, "s1")).unwrap();
    let mut ids = Vec::new();
    let mut run_ids = Vec::new();
    for line in content.lines() {
      if !line.contains("\"type\":\"message\"") {
        continue;
      }
      let value: serde_json::Value = serde_json::from_str(line).unwrap();
      let id = value
        .get("id")
        .and_then(serde_json::Value::as_str)
        .expect("message record must carry id")
        .to_string();
      assert!(!id.is_empty());
      assert_eq!(
        value.get("parent_id"),
        Some(&serde_json::Value::Null),
        "Phase 1 恒为线性尾部"
      );
      let run_id = value
        .get("run_id")
        .and_then(serde_json::Value::as_str)
        .expect("message record must carry run_id")
        .to_string();
      ids.push(id);
      run_ids.push(run_id);
    }
    assert_eq!(ids.len(), 2);
    assert_ne!(ids[0], ids[1], "进程内 seq 递增，id 不应重复");
    assert_eq!(
      run_ids,
      vec!["r1".to_string(), "r2".to_string()],
      "每条记录的 run_id 与其所属 append 批次一致"
    );
  }

  #[tokio::test]
  async fn torn_tail_is_physically_truncated_and_self_heals() {
    let dir = crate::test_util::test_dir(
      "torn_tail_is_physically_truncated_and_self_heals",
    );
    let store = JsonlSessionStore::new(dir.clone());
    let valid = user_msg("hi");

    let mut content = String::new();
    content.push_str(
      &serde_json::to_string(&WriteRecord {
        v: RECORD_VERSION,
        body: WriteBody::Meta {
          key: "s1",
          kind: SessionKind::User,
          parent_session_key: None,
          created_at: 1,
        },
      })
      .unwrap(),
    );
    content.push('\n');
    content.push_str(
      &serde_json::to_string(&WriteRecord {
        v: RECORD_VERSION,
        body: WriteBody::Message {
          ts: 2,
          id: "m2-0".to_string(),
          run_id: "r-test",
          parent_id: None,
          message: &valid,
        },
      })
      .unwrap(),
    );
    content.push('\n');
    // 半行：无换行结尾
    content.push_str("{\"v\":1,\"type\":\"message\",\"ts\":3,\"mess");
    std::fs::write(session_file(&dir, "s1"), &content).unwrap();

    let replay = store.load("s1").await.unwrap();
    assert_eq!(replay.messages, vec![valid.clone()]);
    assert!(
      replay
        .diagnostics
        .iter()
        .any(|d| d.code == ReplayDiagnosticCode::TornTail)
    );

    // 文件已截断：半行（ts=3，合法记录为 ts=2，以此区分）不再存在，且以换行结尾
    let truncated = std::fs::read_to_string(session_file(&dir, "s1")).unwrap();
    assert!(!truncated.contains("\"ts\":3"));
    assert!(truncated.ends_with('\n'));
    assert!(truncated.len() < content.len());

    // 截断后可继续追加，回放干净
    store
      .append("s1", "r-test", &[user_msg("next")])
      .await
      .unwrap();
    let replay = store.load("s1").await.unwrap();
    assert_eq!(replay.messages.len(), 2);
    assert!(replay.diagnostics.is_empty());
  }

  #[tokio::test]
  async fn torn_tail_only_line_truncates_to_empty() {
    let dir =
      crate::test_util::test_dir("torn_tail_only_line_truncates_to_empty");
    let store = JsonlSessionStore::new(dir.clone());
    std::fs::write(
      session_file(&dir, "solo"),
      "{\"v\":1,\"type\":\"meta\",\"key\":\"sol",
    )
    .unwrap();

    let replay = store.load("solo").await.unwrap();
    assert!(replay.messages.is_empty());
    assert!(
      replay
        .diagnostics
        .iter()
        .any(|d| d.code == ReplayDiagnosticCode::TornTail)
    );
    assert_eq!(
      std::fs::metadata(session_file(&dir, "solo")).unwrap().len(),
      0
    );

    // 清空后的文件可正常重建
    store
      .append("solo", "r-test", &[user_msg("fresh")])
      .await
      .unwrap();
    let replay = store.load("solo").await.unwrap();
    assert_eq!(replay.messages.len(), 1);
    assert!(replay.diagnostics.is_empty());
  }

  #[tokio::test]
  async fn corrupt_middle_line_is_not_truncated() {
    let dir =
      crate::test_util::test_dir("corrupt_middle_line_is_not_truncated");
    let store = JsonlSessionStore::new(dir.clone());
    let valid = user_msg("ok");
    let mut content = String::new();
    content.push_str(
      &serde_json::to_string(&WriteRecord {
        v: RECORD_VERSION,
        body: WriteBody::Meta {
          key: "s1",
          kind: SessionKind::User,
          parent_session_key: None,
          created_at: 1,
        },
      })
      .unwrap(),
    );
    content.push('\n');
    content.push_str("not-json-at-all\n");
    content.push_str(
      &serde_json::to_string(&WriteRecord {
        v: RECORD_VERSION,
        body: WriteBody::Message {
          ts: 2,
          id: "m2-0".to_string(),
          run_id: "r-test",
          parent_id: None,
          message: &valid,
        },
      })
      .unwrap(),
    );
    content.push('\n');
    std::fs::write(session_file(&dir, "s1"), &content).unwrap();

    let replay = store.load("s1").await.unwrap();
    assert_eq!(replay.messages, vec![valid]);
    assert!(
      replay
        .diagnostics
        .iter()
        .any(|d| d.code == ReplayDiagnosticCode::CorruptLine)
    );
    assert_eq!(
      std::fs::read_to_string(session_file(&dir, "s1")).unwrap(),
      content,
      "CorruptLine 不应改动文件"
    );
  }

  #[tokio::test]
  async fn closed_run_ignores_partial_snapshot() {
    let dir = crate::test_util::test_dir("closed_run_ignores_partial_snapshot");
    let store = JsonlSessionStore::new(dir.clone());
    store
      .append_partial("s1", "r1", &[user_msg("q"), assistant_msg("partial")])
      .await
      .unwrap();
    store
      .append("s1", "r1", &[user_msg("q"), assistant_msg("done")])
      .await
      .unwrap();
    store.append_run_end("s1", "r1").await.unwrap();

    let replay = store.load("s1").await.unwrap();
    assert_eq!(
      replay.messages,
      vec![user_msg("q"), assistant_msg("done")],
      "闭合回合以 message 记录为权威，快照忽略"
    );
    assert!(replay.diagnostics.is_empty());
  }

  #[tokio::test]
  async fn interrupted_run_recovers_from_partial() {
    let dir =
      crate::test_util::test_dir("interrupted_run_recovers_from_partial");
    let store = JsonlSessionStore::new(dir.clone());
    store
      .append_partial(
        "s1",
        "r1",
        &[user_msg("q"), assistant_msg("mid"), assistant_msg("long")],
      )
      .await
      .unwrap();

    let replay = store.load("s1").await.unwrap();
    assert_eq!(
      replay.messages,
      vec![user_msg("q"), assistant_msg("mid"), assistant_msg("long")],
      "中断回合以兜底快照恢复"
    );
    assert!(
      replay
        .diagnostics
        .iter()
        .any(|d| d.code == ReplayDiagnosticCode::InterruptedRunRecovered)
    );
  }

  #[tokio::test]
  async fn unclosed_run_with_messages_ignores_snapshot() {
    let dir =
      crate::test_util::test_dir("unclosed_run_with_messages_ignores_snapshot");
    let store = JsonlSessionStore::new(dir.clone());
    store
      .append_partial("s1", "r1", &[user_msg("q"), assistant_msg("partial")])
      .await
      .unwrap();
    store
      .append("s1", "r1", &[user_msg("q"), assistant_msg("done")])
      .await
      .unwrap();

    let replay = store.load("s1").await.unwrap();
    assert_eq!(
      replay.messages,
      vec![user_msg("q"), assistant_msg("done")],
      "已有 message 记录的未闭合回合以 message 为权威"
    );
    assert!(replay.diagnostics.is_empty());
  }

  #[tokio::test]
  async fn run_end_only_file_replays_empty() {
    let dir = crate::test_util::test_dir("run_end_only_file_replays_empty");
    let store = JsonlSessionStore::new(dir.clone());
    store.append_run_end("solo", "r1").await.unwrap();

    let content = std::fs::read_to_string(session_file(&dir, "solo")).unwrap();
    let meta_count = content
      .lines()
      .filter(|l| l.contains("\"type\":\"meta\""))
      .count();
    assert_eq!(meta_count, 1, "闭合标记首建文件应补 meta 首行");

    let replay = store.load("solo").await.unwrap();
    assert!(replay.messages.is_empty());
    assert!(replay.diagnostics.is_empty());
  }

  #[tokio::test]
  async fn recovered_run_keeps_order_before_later_appends() {
    let dir = crate::test_util::test_dir(
      "recovered_run_keeps_order_before_later_appends",
    );
    let store = JsonlSessionStore::new(dir.clone());
    store
      .append_partial("s1", "r1", &[user_msg("q"), assistant_msg("mid")])
      .await
      .unwrap();
    store
      .append("s1", "r2", &[user_msg("next"), assistant_msg("after")])
      .await
      .unwrap();
    store.append_run_end("s1", "r2").await.unwrap();

    let replay = store.load("s1").await.unwrap();
    assert_eq!(
      replay.messages,
      vec![
        user_msg("q"),
        assistant_msg("mid"),
        user_msg("next"),
        assistant_msg("after")
      ],
      "恢复消息按快照行号插入，先于后续回合的 message 记录"
    );
    assert!(
      replay
        .diagnostics
        .iter()
        .any(|d| d.code == ReplayDiagnosticCode::InterruptedRunRecovered)
    );
  }

  #[tokio::test]
  async fn branch_write_active_leaf_and_load_leaf() {
    let dir =
      crate::test_util::test_dir("branch_write_active_leaf_and_load_leaf");
    let store = JsonlSessionStore::new(dir.clone());
    store
      .append("s1", "r1", &[user_msg("u1"), assistant_msg("a1")])
      .await
      .unwrap();
    store.append_run_end("s1", "r1").await.unwrap();

    let nodes = store.list_nodes("s1").await.unwrap();
    assert_eq!(nodes.len(), 2);
    assert!(nodes[0].parent_id.is_none(), "根节点无父");
    assert_eq!(
      nodes[1].parent_id.as_deref(),
      Some(nodes[0].id.as_str()),
      "线性批内消息应链式衔接"
    );
    let leaves = store.list_leaves("s1").await.unwrap();
    assert_eq!(leaves, vec![nodes[1].id.clone()]);

    // 从 u1（而非当前叶 a1）分支：新批挂到 u1，批内链式衔接
    store
      .append_with_parent(
        "s1",
        "r2",
        Some(&nodes[0].id),
        &[user_msg("u2"), assistant_msg("a2")],
      )
      .await
      .unwrap();
    store.append_run_end("s1", "r2").await.unwrap();

    let active = store.load("s1").await.unwrap();
    assert_eq!(
      active.messages,
      vec![user_msg("u1"), user_msg("u2"), assistant_msg("a2")],
      "默认回放应沿活跃叶回溯，旁路分支 a1 不进入当前转录"
    );
    assert!(active.diagnostics.is_empty());

    let old = store.load_leaf("s1", &nodes[1].id).await.unwrap();
    assert_eq!(
      old.messages,
      vec![user_msg("u1"), assistant_msg("a1")],
      "历史叶仍可完整回溯"
    );
    let all_leaves = store.list_leaves("s1").await.unwrap();
    assert_eq!(all_leaves.len(), 2, "a1 与 a2 均为叶节点");
  }

  #[tokio::test]
  async fn load_leaf_unknown_id_returns_error() {
    let dir = crate::test_util::test_dir("load_leaf_unknown_id_returns_error");
    let store = JsonlSessionStore::new(dir);
    store.append("s1", "r1", &[user_msg("hi")]).await.unwrap();

    let err = store
      .load_leaf("s1", "missing-leaf")
      .await
      .expect_err("未知叶应报错");
    assert!(err.to_string().contains("leaf id not found"));
  }

  #[tokio::test]
  async fn dangling_parent_is_diagnosed_and_treated_as_root() {
    let dir = crate::test_util::test_dir(
      "dangling_parent_is_diagnosed_and_treated_as_root",
    );
    let store = JsonlSessionStore::new(dir);
    store
      .append_with_parent("s1", "r1", Some("ghost"), &[user_msg("orphan")])
      .await
      .unwrap();

    let replay = store.load("s1").await.unwrap();
    assert_eq!(replay.messages, vec![user_msg("orphan")]);
    assert!(
      replay
        .diagnostics
        .iter()
        .any(|d| d.code == ReplayDiagnosticCode::DanglingParent)
    );
  }

  #[tokio::test]
  async fn legacy_records_without_ids_form_linear_chain() {
    let dir = crate::test_util::test_dir(
      "legacy_records_without_ids_form_linear_chain",
    );
    let store = JsonlSessionStore::new(dir.clone());
    let mut content = serde_json::to_string(&WriteRecord {
      v: RECORD_VERSION,
      body: WriteBody::Meta {
        key: "s1",
        kind: SessionKind::User,
        parent_session_key: None,
        created_at: 1,
      },
    })
    .unwrap();
    content.push('\n');
    for text in ["a", "b"] {
      let record = serde_json::json!({
        "v": RECORD_VERSION,
        "type": "message",
        "ts": 2,
        "run_id": "r1",
        "message": user_msg(text),
      });
      content.push_str(&record.to_string());
      content.push('\n');
    }
    std::fs::write(session_file(&dir, "s1"), content).unwrap();

    let replay = store.load("s1").await.unwrap();
    assert_eq!(replay.messages, vec![user_msg("a"), user_msg("b")]);
    let nodes = store.list_nodes("s1").await.unwrap();
    assert_eq!(nodes[0].id, "legacy-2");
    assert_eq!(nodes[1].id, "legacy-3");
    assert_eq!(nodes[1].parent_id.as_deref(), Some("legacy-2"));
  }

  #[tokio::test]
  async fn snapshot_roundtrip_survives_restart_without_diagnostics() {
    let dir = crate::test_util::test_dir(
      "snapshot_roundtrip_survives_restart_without_diagnostics",
    );
    let store = JsonlSessionStore::new(dir.clone());
    store.append("s1", "r1", &[user_msg("hi")]).await.unwrap();

    let nodes = store.list_nodes("s1").await.unwrap();
    store
      .append_snapshot("s1", "before-edit", &nodes[0].id)
      .await
      .unwrap();

    // 重启：新实例同目录
    let store2 = JsonlSessionStore::new(dir);
    let snapshots = store2.list_snapshots("s1").await.unwrap();
    assert_eq!(snapshots.len(), 1);
    assert_eq!(snapshots[0].name, "before-edit");
    assert_eq!(snapshots[0].node_id, nodes[0].id);
    assert_eq!(snapshots[0].run_id, SNAPSHOT_RUN_ID);

    // 回放不受快照行影响：无未知类型诊断，消息照常
    let replay = store2.load("s1").await.unwrap();
    assert_eq!(replay.messages, vec![user_msg("hi")]);
    assert!(replay.diagnostics.is_empty());
  }

  #[tokio::test]
  async fn snapshots_empty_for_unknown_key_and_duplicates_preserved() {
    let dir = crate::test_util::test_dir(
      "snapshots_empty_for_unknown_key_and_duplicates_preserved",
    );
    let store = JsonlSessionStore::new(dir);
    assert!(store.list_snapshots("ghost").await.unwrap().is_empty());

    store.append("s1", "r1", &[user_msg("hi")]).await.unwrap();
    let nodes = store.list_nodes("s1").await.unwrap();
    store
      .append_snapshot("s1", "same-name", &nodes[0].id)
      .await
      .unwrap();
    store
      .append_snapshot("s1", "same-name", &nodes[0].id)
      .await
      .unwrap();

    let snapshots = store.list_snapshots("s1").await.unwrap();
    assert_eq!(snapshots.len(), 2);
    assert_eq!(snapshots[0].line + 1, snapshots[1].line);
  }

  /// 测试辅助：按 key 写一行原始文本到会话文件。
  fn write_raw_session(dir: &std::path::Path, key: &str, content: &str) {
    std::fs::write(session_file(dir, key), content)
      .expect("write raw session file");
  }

  /// 测试辅助：渲染一行 meta 文本。
  fn meta_line(key: &str, created_at: i64) -> String {
    serde_json::to_string(&WriteRecord {
      v: RECORD_VERSION,
      body: WriteBody::Meta {
        key,
        kind: SessionKind::User,
        parent_session_key: None,
        created_at,
      },
    })
    .expect("serialize meta")
  }

  #[tokio::test]
  async fn read_meta_distinguishes_missing_and_corrupt() {
    let dir =
      crate::test_util::test_dir("read_meta_distinguishes_missing_and_corrupt");

    let missing = session_file(&dir, "missing");
    assert!(
      JsonlSessionStore::read_meta(&missing)
        .await
        .unwrap()
        .is_none()
    );

    write_raw_session(&dir, "not-meta", "{\"v\":1,\"type\":\"message\"}\n");
    let not_meta = session_file(&dir, "not-meta");
    assert!(
      JsonlSessionStore::read_meta(&not_meta)
        .await
        .unwrap()
        .is_none()
    );

    write_raw_session(
      &dir,
      "corrupt",
      "{\"v\":1,\"type\":\"meta\",\"key\":\"corrupt\",\n",
    );
    let corrupt = session_file(&dir, "corrupt");
    assert!(JsonlSessionStore::read_meta(&corrupt).await.is_err());

    write_raw_session(
      &dir,
      "legacy",
      "{\"v\":1,\"type\":\"meta\",\"key\":\"legacy\"}\n",
    );
    let legacy = session_file(&dir, "legacy");
    let meta = JsonlSessionStore::read_meta(&legacy)
      .await
      .unwrap()
      .expect("legacy meta");
    assert_eq!(meta.key, "legacy");
    assert_eq!(meta.kind, SessionKind::User);
    assert_eq!(meta.parent_session_key, None);
    assert_eq!(meta.created_at, 0);
  }

  #[tokio::test]
  async fn read_meta_parses_all_fields_and_ignores_v() {
    let dir =
      crate::test_util::test_dir("read_meta_parses_all_fields_and_ignores_v");
    let line = r#"{"v":1,"type":"meta","key":"s1","kind":"subagent","parent_session_key":"parent","created_at":1234}"#;
    write_raw_session(&dir, "s1", &format!("{line}\n"));

    let path = session_file(&dir, "s1");
    let meta = JsonlSessionStore::read_meta(&path)
      .await
      .unwrap()
      .expect("meta");
    assert_eq!(meta.key, "s1");
    assert_eq!(meta.kind, SessionKind::Subagent);
    assert_eq!(meta.parent_session_key.as_deref(), Some("parent"));
    assert_eq!(meta.created_at, 1234);
  }

  #[tokio::test]
  async fn create_session_existing_file_branches() {
    let dir =
      crate::test_util::test_dir("create_session_existing_file_branches");
    let store = JsonlSessionStore::new(dir.clone());

    store.append("s1", "r1", &[user_msg("hi")]).await.unwrap();
    store
      .create_session("s1", &SessionMeta::user("s1".to_string(), 999))
      .await
      .expect("key 一致应幂等成功");
    let path = session_file(&dir, "s1");
    let content = std::fs::read_to_string(&path).unwrap();
    assert_eq!(content.lines().count(), 2, "幂等不应重写文件");

    let err = store
      .create_session("s1", &SessionMeta::user("other".to_string(), 1))
      .await
      .expect_err("key 不一致应失败");
    assert_eq!(err.code(), SESSION_CREATE_FAILED);

    // 目标文件首行 meta 的 key 不是请求 key：真 hash 碰撞
    write_raw_session(&dir, "s1", &format!("{}\n", meta_line("s2", 1)));
    let err = store
      .create_session("s1", &SessionMeta::user("s1".to_string(), 2))
      .await
      .expect_err("hash 碰撞应失败");
    assert_eq!(err.code(), SESSION_HASH_COLLISION);

    // 首行是 meta 但 JSON 不完整：meta 损坏
    write_raw_session(
      &dir,
      "s1",
      "{\"v\":1,\"type\":\"meta\",\"key\":\"s1\",\n",
    );
    let err = store
      .create_session("s1", &SessionMeta::user("s1".to_string(), 2))
      .await
      .expect_err("meta 损坏应失败");
    assert_eq!(err.code(), SESSION_CREATE_FAILED);
    assert_ne!(err.code(), SESSION_HASH_COLLISION);
  }

  #[tokio::test]
  async fn list_session_files_only_scans_new_layout() {
    let dir =
      crate::test_util::test_dir("list_session_files_only_scans_new_layout");
    let store = JsonlSessionStore::new(dir.clone());
    store.append("s1", "r1", &[user_msg("hi")]).await.unwrap();

    std::fs::write(dir.join("old.jsonl"), format!("{}\n", meta_line("old", 1)))
      .expect("write legacy root file");
    let wrong_dir = dir.join("zz").join(format!("{}.jsonl", "a".repeat(64)));
    std::fs::create_dir_all(wrong_dir.parent().unwrap()).unwrap();
    std::fs::write(&wrong_dir, format!("{}\n", meta_line("wrong-dir", 1)))
      .unwrap();
    let bad_name = dir.join("ab").join("short.jsonl");
    std::fs::create_dir_all(bad_name.parent().unwrap()).unwrap();
    std::fs::write(&bad_name, format!("{}\n", meta_line("bad-name", 1)))
      .unwrap();
    write_raw_session(&dir, "corrupt", "{\"v\":1,\"type\":\"meta\",\n");

    let files = store.list_session_files().await.unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].key, "s1");
    assert_eq!(files[0].key, files[0].meta.key);
    assert_eq!(store.list_keys().await.unwrap(), vec!["s1".to_string()]);
  }

  #[tokio::test]
  async fn all_write_paths_use_hash_layout() {
    let dir = crate::test_util::test_dir("all_write_paths_use_hash_layout");
    let store = JsonlSessionStore::new(dir);
    let cache = CompactionCache {
      last_summary: "summary".to_string(),
      checkpoint_fingerprint: 1,
      summarizer_model: "mock".to_string(),
      generated_at: 2,
      summary_json: None,
    };

    store.append("s1", "r1", &[user_msg("hi")]).await.unwrap();
    store.append_compaction("s1", &cache, None).await.unwrap();
    store
      .append_partial("s1", "r1", &[user_msg("p")])
      .await
      .unwrap();
    store.append_run_end("s1", "r1").await.unwrap();
    store.append_snapshot("s1", "snap", "m1-0").await.unwrap();

    assert!(store.session_file_path("s1").unwrap().exists());
    assert!(store.load("s1").await.is_ok());
    assert!(store.list_snapshots("s1").await.is_ok());
    assert!(store.load_compaction("s1").await.is_ok());
    assert!(store.load_projection("s1").await.is_ok());
    assert!(store.list_nodes("s1").await.is_ok());
    assert!(store.exists("s1").await);
  }
}
