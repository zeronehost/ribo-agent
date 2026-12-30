//! 长期记忆 Store：文件存储 + 内存索引 + 关键词检索 +
//! 会话日志投影 + 系统提示注入。
//!
//! 三条职责线：存储骨架（`records.jsonl` / `cursor.json`）、
//! 写后投影（回合闭合后提取规则写入）与消费侧注入（检索结果
//! 进系统提示）。核心约定：
//! - Session JSONL 是短期权威源，本 Store 是跨会话长期记忆权威源，单向投影、不回写；
//! - `records.jsonl` 整批原子写，按确定性 id 覆盖；`cursor.json` 存完整
//!   `MemoryCursor { run_id, line }`，读-修改-写由全局锁保护；
//! - `run_id` 只作幂等身份校验，续投 / 排序唯一键是 JSONL 行号；
//! - 注入只进系统提示 custom 段，不进 `ctx.messages`。

use std::{collections::HashMap, path::PathBuf, sync::RwLock};

use async_trait::async_trait;
use dashmap::DashMap;
use ra_core::{
  error::{RiboError, RiboResult},
  message::Message,
  utils::time::now_ms,
};

use crate::system_prompt::escape_xml;
use serde::{Deserialize, Serialize};
use tokio::{
  fs::{self, OpenOptions},
  io::AsyncWriteExt,
  sync::Mutex,
};

pub(crate) mod extractor;
pub(crate) mod llm_extractor;
pub(crate) mod projection;

mod memory_types;
pub(crate) use memory_types::*;
pub use memory_types::{
  FileMemoryStore, LlmExtractor, MAX_QUERY_CHARS, MAX_RECORDS_PER_MESSAGE,
  MemoryConfig, MemoryCursor, MemoryExtractor, MemoryHit, MemoryKind,
  MemoryQuery, MemoryRecord, MemoryScope, MemoryStore, RuleExtractor,
  format_memory_section, memory_ordinal, memory_record_id, project_run,
  truncate_query,
};

mod memory_store;
#[allow(unused_imports)]
pub(crate) use memory_store::*;

#[cfg(test)]
mod tests {
  use super::*;
  use std::sync::Arc;

  fn test_store(caller: &str) -> (PathBuf, FileMemoryStore) {
    let root = crate::test_util::test_dir(caller);
    let store = FileMemoryStore::new(&root).expect("open empty store");
    (root, store)
  }

  fn record(
    id: &str,
    session: &str,
    content: &str,
    tags: &[&str],
    created_at: i64,
  ) -> MemoryRecord {
    MemoryRecord {
      id: id.to_string(),
      ordinal: 0,
      kind: MemoryKind::Semantic,
      session_key: session.to_string(),
      content: content.to_string(),
      tags: tags.iter().map(|tag| (*tag).to_string()).collect(),
      source_run_id: "r-test".to_string(),
      created_at,
      importance: 0.6,
    }
  }

  fn query(text: &str) -> MemoryQuery<'_> {
    MemoryQuery {
      text,
      kinds: &[],
      session_scope: MemoryScope::All,
      limit: 10,
      min_score: 0.0,
    }
  }

  #[test]
  fn ordinal_derivation_rejects_overflow() {
    assert_eq!(memory_ordinal(2, 0).expect("valid ordinal"), 2000);
    assert_eq!(memory_ordinal(2, 7).expect("valid ordinal"), 2007);
    assert!(memory_ordinal(0, MAX_RECORDS_PER_MESSAGE).is_err());
  }

  /// 时间衰减可把零命中记录的评分压成负值，钳制后必须非负。
  #[test]
  fn score_record_clamps_negative_results_to_zero() {
    let now = now_ms() / 1000;
    // 查询词与内容 / 标签零重叠，保证 keyword_hit 与 tag_hit 均为 0
    let tokens = query_tokens("quantum physics");

    // 40 天旧记录 + importance = 0：修复前得 -0.1，钳制后为 0
    let mut stale =
      record("m1", "s1", "cooking recipes", &[], now - 40 * 86400);
    stale.importance = 0.0;
    assert_eq!(score_record(&stale, &tokens, now), 0.0);

    // 边界：importance 0.5 * 0.2 恰好抵消满龄衰减 0.1，原式即为 0，不受钳制影响
    let mut balanced =
      record("m2", "s1", "cooking recipes", &[], now - 30 * 86400);
    balanced.importance = 0.5;
    assert_eq!(score_record(&balanced, &tokens, now), 0.0);

    // 接近 0 的极小正值：importance 0.51 → 约 0.002，保留正值不被钳掉
    let mut barely =
      record("m3", "s1", "cooking recipes", &[], now - 30 * 86400);
    barely.importance = 0.51;
    let score = score_record(&barely, &tokens, now);
    assert!(score > 0.0 && score < 0.01, "score = {score}");
  }

  /// 正常命中场景的评分在钳制前后保持一致。
  #[test]
  fn score_record_keeps_normal_scoring_unaffected() {
    let now = now_ms() / 1000;
    let tokens = query_tokens("music");

    // 全关键词命中 + 全标签命中 + 新记录：0.5 + 0.3 + 0.12 = 0.92
    let fresh = record("m1", "s1", "i love music", &["music"], now);
    let score = score_record(&fresh, &tokens, now);
    assert!((score - 0.92).abs() < 1e-6, "score = {score}");

    // 部分命中 + 半龄衰减：查询含两个 token，haystack（含标签文本）
    // 只命中 "music" → keyword_hit 0.5、tag_hit 1.0
    // → 0.25 + 0.3 + 0.12 - 0.05 = 0.62
    let mid_tokens = query_tokens("music jazz");
    let mid =
      record("m2", "s1", "cooking recipes", &["music"], now - 15 * 86400);
    let score = score_record(&mid, &mid_tokens, now);
    assert!((score - 0.62).abs() < 1e-6, "score = {score}");
  }

  #[test]
  fn truncate_query_respects_char_boundary() {
    let long = "你".repeat(MAX_QUERY_CHARS + 50);
    assert_eq!(truncate_query(&long).chars().count(), MAX_QUERY_CHARS);
    let short = "咖啡";
    assert_eq!(truncate_query(short), short);
    assert_eq!(truncate_query(""), "");
  }

  #[test]
  fn format_memory_section_escapes_and_truncates() {
    let hit = |content: &str, kind: MemoryKind| MemoryHit {
      record: MemoryRecord {
        kind,
        content: content.to_string(),
        ..record("m1", "s1", content, &[], 100)
      },
      score: 1.0,
    };
    let hits = vec![
      hit("我喜欢<咖啡> & 茶", MemoryKind::Semantic),
      hit("episodic 事实", MemoryKind::Episodic),
    ];
    let section = format_memory_section(&hits, 0).expect("section");
    assert!(section.starts_with("<long-term-memory>\n"));
    assert!(section.ends_with("\n</long-term-memory>"));
    assert!(section.contains("[semantic] 我喜欢&lt;咖啡&gt; &amp; 茶"));
    assert!(section.contains("[episodic] episodic 事实"));

    // max_chars 截断：预算 15 字符只够第一条的前缀，第二条被丢弃
    let tiny = format_memory_section(&hits, 15).expect("truncated");
    assert!(tiny.starts_with("<long-term-memory>\n"));
    assert!(tiny.ends_with("</long-term-memory>"));
    assert!(tiny.contains("[semantic]"));
    assert!(!tiny.contains("[episodic]"), "超出预算的后续条目应被截断");

    // 空命中 → 无段
    assert!(format_memory_section(&[], 1024).is_none());
  }

  #[test]
  fn memory_record_id_is_deterministic_with_separator() {
    let first = memory_record_id("sess-a", "r-1", 2000);
    let second = memory_record_id("sess-a", "r-1", 2000);
    assert_eq!(first, second);
    assert_eq!(first.len(), 16);
    assert_ne!(first, memory_record_id("sess-a", "r-1", 2001));
  }

  #[test]
  fn config_defaults_to_disabled() {
    let config = MemoryConfig::default();
    assert!(!config.enabled);
    assert_eq!(config.max_items, 5);
    assert_eq!(config.max_chars, 1024);
    assert!((config.min_score - 0.3).abs() < f32::EPSILON);
  }

  #[tokio::test]
  async fn upsert_same_id_replaces_and_survives_reload() {
    let (root, store) = test_store("memory_upsert_replace");
    store
      .upsert(vec![record("m1", "s1", "old preference", &["old"], 100)])
      .await
      .expect("first upsert");
    store
      .upsert(vec![record("m1", "s1", "new preference", &["new"], 200)])
      .await
      .expect("second upsert");

    let hits = store.search(&query("preference")).await.expect("search");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].record.content, "new preference");

    let reloaded = FileMemoryStore::new(&root).expect("reload");
    let hits = reloaded.search(&query("preference")).await.expect("search");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].record.content, "new preference");
  }

  #[tokio::test]
  async fn failed_batch_keeps_index_and_disk_consistent() {
    let (root, store) = test_store("memory_failed_batch");
    store
      .upsert(vec![record("m1", "s1", "kept", &["kept"], 100)])
      .await
      .expect("first upsert");
    store.set_fail_writes(true);
    let err = store
      .upsert(vec![record("m2", "s1", "dropped", &["dropped"], 200)])
      .await
      .expect_err("write must fail");
    assert_eq!(err.code(), "io_failed");

    store.set_fail_writes(false);
    let hits = store.search(&query("kept")).await.expect("search");
    assert_eq!(hits.len(), 1);
    // min_score = 0 时零关键词命中的记录仍会因 importance 拿到正分，
    // 因此这里不能断言结果为空，只断言失败批次的那条记录没有进入索引。
    let hits = store.search(&query("dropped")).await.expect("search");
    assert!(
      hits.iter().all(|hit| hit.record.content != "dropped"),
      "failed batch must not enter the in-memory index"
    );

    let reloaded = FileMemoryStore::new(&root).expect("reload");
    let hits = reloaded.search(&query("dropped")).await.expect("search");
    assert!(
      hits.iter().all(|hit| hit.record.content != "dropped"),
      "failed batch must not reach disk"
    );
  }

  #[tokio::test]
  async fn torn_record_line_is_skipped_on_load() {
    let root = crate::test_util::test_dir("memory_torn_line");
    std::fs::create_dir_all(&root).expect("create root");
    let valid = record("m1", "s1", "valid memory", &["valid"], 100);
    let mut text = serde_json::to_string(&valid).expect("serialize");
    text.push('\n');
    text.push_str("{\"id\":\"broken\"");
    std::fs::write(root.join("records.jsonl"), text).expect("write jsonl");

    let store = FileMemoryStore::new(&root).expect("load with torn tail");
    let hits = store.search(&query("valid")).await.expect("search");
    assert_eq!(hits.len(), 1);
  }

  #[tokio::test]
  async fn cursor_roundtrip_and_legacy_default_line() {
    let (root, store) = test_store("memory_cursor_roundtrip");
    store.mark_projected("s1", "r1", 12).await.expect("mark s1");
    store.mark_projected("s2", "r2", 20).await.expect("mark s2");
    let reloaded = FileMemoryStore::new(&root).expect("reload cursor");
    assert_eq!(
      reloaded.last_projected("s1").await.expect("last s1"),
      Some(MemoryCursor {
        run_id: "r1".to_string(),
        line: 12
      })
    );
    assert_eq!(
      reloaded.last_projected("s2").await.expect("last s2"),
      Some(MemoryCursor {
        run_id: "r2".to_string(),
        line: 20
      })
    );

    std::fs::write(root.join("cursor.json"), r#"{"s3":{"run_id":"r-old"}}"#)
      .expect("write legacy cursor");
    let legacy = FileMemoryStore::new(&root).expect("reload legacy cursor");
    let cursor = legacy
      .last_projected("s3")
      .await
      .expect("last s3")
      .expect("cursor exists");
    assert_eq!(cursor.run_id, "r-old");
    assert_eq!(cursor.line, 0);
  }

  #[tokio::test]
  async fn concurrent_cursor_writes_do_not_lose_updates() {
    let (_, store) = test_store("memory_cursor_concurrent");
    let store = Arc::new(store);
    let first = store.clone();
    let second = store.clone();
    let a =
      tokio::spawn(async move { first.mark_projected("s1", "r1", 1).await });
    let b =
      tokio::spawn(async move { second.mark_projected("s2", "r2", 2).await });
    a.await.expect("join a").expect("mark a");
    b.await.expect("join b").expect("mark b");

    assert_eq!(
      store
        .last_projected("s1")
        .await
        .expect("last s1")
        .expect("cursor s1")
        .line,
      1
    );
    assert_eq!(
      store
        .last_projected("s2")
        .await
        .expect("last s2")
        .expect("cursor s2")
        .line,
      2
    );
  }

  #[tokio::test]
  async fn search_scores_keywords_and_breaks_ties_stably() {
    let (_, store) = test_store("memory_search_scoring");
    let now = now_ms() / 1000;
    store
      .upsert(vec![
        record("m1", "s1", "我喜欢音乐", &["音乐"], now),
        record("m2", "s1", "无关内容", &[], now),
        record("m3", "s2", "我喜欢音乐", &["音乐"], now - 86400),
      ])
      .await
      .expect("upsert");

    let hits = store.search(&query("我喜欢音乐")).await.expect("search");
    assert_eq!(hits.len(), 3);
    assert_eq!(hits[0].record.id, "m1");
    assert_eq!(hits[1].record.id, "m3");
    assert_eq!(hits[2].record.id, "m2");

    let scoped = MemoryQuery {
      text: "我喜欢音乐",
      kinds: &[MemoryKind::Semantic],
      session_scope: MemoryScope::Only("s1"),
      limit: 1,
      min_score: 0.5,
    };
    let hits = store.search(&scoped).await.expect("scoped search");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].record.id, "m1");
  }

  #[tokio::test]
  async fn empty_query_short_circuits() {
    let (_, store) = test_store("memory_empty_query");
    store
      .upsert(vec![record("m1", "s1", "kept", &["kept"], 100)])
      .await
      .expect("upsert");
    assert!(store.search(&query("  ")).await.expect("search").is_empty());
  }
}
