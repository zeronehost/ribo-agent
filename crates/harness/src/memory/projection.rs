//! 日志投影管线（33 号 §6）：从会话 JSONL 提取闭合回合写入长期记忆 Store。
//!
//! 单向投影、不回写会话日志；续投排序唯一键是 JSONL 物理行号，
//! `run_id` 只作幂等身份校验。

use std::collections::HashMap;

use ra_core::{error::RiboResult, message::Message};

use crate::session_store::{JsonlSessionStore, ProjectionBody};

use super::{
  CODE_INVALID, MAX_RECORDS_PER_MESSAGE, MemoryExtractor, MemoryStore,
  memory_record_id, plain_error,
};

/// 单个 `run_id` 的聚合中间态。
#[derive(Default)]
struct RunProjection {
  /// 权威 `message` 行：(行号, ts 毫秒, 消息)。
  messages: Vec<(usize, i64, Message)>,
  /// 最后一条 `partial` 快照（无 `message` 时才参与投影）。
  partial: Option<(usize, i64, Vec<Message>)>,
  /// 所有 `run_end` 行的行号；只取最大者推进水位。
  run_end_lines: Vec<usize>,
}

/// 扫描会话 JSONL，把水位之后所有已闭合的回合投影到记忆 Store。
///
/// 幂等：记录 id 由 `session_key \0 run_id \0 ordinal` 确定性生成，`upsert`
/// 整批原子覆盖；水位只在 `upsert` 成功后推进，崩溃窗口最多重投一次。
/// 半行 / 损坏行由 [`JsonlSessionStore::load_projection`] 跳过并告警。
pub async fn project_run(
  session_key: &str,
  session_store: &JsonlSessionStore,
  memory_store: &dyn MemoryStore,
  extractor: &dyn MemoryExtractor,
) -> RiboResult<()> {
  let records = session_store.load_projection(session_key).await?;
  let max_line = records.last().map_or(0, |record| record.line);
  let cursor = memory_store.last_projected(session_key).await?;
  let from_line = match &cursor {
    Some(existing) if existing.line > 0 && existing.line <= max_line => {
      existing.line
    }
    Some(existing) => {
      tracing::warn!(
        session_key = %session_key,
        cursor_line = existing.line,
        max_line,
        "projection cursor out of range; rescanning from start"
      );
      0
    }
    None => 0,
  };

  let mut runs: HashMap<String, RunProjection> = HashMap::new();
  for record in records.iter().filter(|record| record.line > from_line) {
    let entry = runs.entry(record.run_id.clone()).or_default();
    match &record.body {
      ProjectionBody::Message { ts, message } => {
        entry
          .messages
          .push((record.line, *ts, message.as_ref().clone()));
      }
      ProjectionBody::Partial { ts, messages } => {
        // 回放口径：同一个 run 只取最后一条 partial 快照。
        entry.partial = Some((record.line, *ts, messages.clone()));
      }
      ProjectionBody::RunEnd { .. } => {
        entry.run_end_lines.push(record.line);
      }
    }
  }

  let mut closed: Vec<(String, usize)> = runs
    .iter()
    .filter_map(|(run_id, projection)| {
      projection
        .run_end_lines
        .iter()
        .max()
        .copied()
        .map(|line| (run_id.clone(), line))
    })
    .collect();
  // 行号是唯一排序键；run_id 仅用于同分时稳定排序（不决定先后语义）。
  closed.sort_by(|left, right| {
    left.1.cmp(&right.1).then_with(|| left.0.cmp(&right.0))
  });

  for (run_id, run_end_line) in closed {
    // 幂等身份校验：同一 run 的重复 run_end 不再投影。
    if cursor
      .as_ref()
      .is_some_and(|existing| existing.run_id == run_id)
    {
      continue;
    }
    let projection = &runs[&run_id];
    let mut ordered: Vec<(usize, i64, Message)> =
      if projection.messages.is_empty() {
        projection
          .partial
          .iter()
          .flat_map(|(line, ts, messages)| {
            messages
              .iter()
              .map(move |message| (*line, *ts, message.clone()))
          })
          .collect()
      } else {
        projection.messages.clone()
      };
    // ts 升序，同 ts 按行号 tie-break（与 §4.2 ordinal 定义一致）。
    ordered.sort_by(|left, right| {
      left.1.cmp(&right.1).then_with(|| left.0.cmp(&right.0))
    });
    let message_values: Vec<Message> = ordered
      .iter()
      .map(|(_, _, message)| message.clone())
      .collect();

    let mut records = extractor
      .extract(session_key, &run_id, &message_values)
      .await?;
    for record in &mut records {
      let message_index = record.ordinal / MAX_RECORDS_PER_MESSAGE;
      let Some((_, ts, _)) = ordered.get(message_index) else {
        return Err(plain_error(
          CODE_INVALID,
          format!(
            "memory ordinal {} out of range for run {run_id}",
            record.ordinal
          ),
        ));
      };
      // 提取器填 0 占位；投影器用来源消息 ts 覆盖（毫秒 → Unix 秒）。
      record.created_at = ts.div_euclid(1000);
      // 幂等 id 由投影器统一生成，防御第三方提取器写错。
      record.id = memory_record_id(session_key, &run_id, record.ordinal);
      record.session_key = session_key.to_string();
      record.source_run_id = run_id.clone();
    }
    memory_store.upsert(records).await?;
    memory_store
      .mark_projected(session_key, &run_id, run_end_line)
      .await?;
  }
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::{
    memory::{
      FileMemoryStore, MemoryKind, MemoryQuery, MemoryRecord, MemoryScope,
      RuleExtractor,
    },
    session_store::SessionKeyCodec,
  };
  use async_trait::async_trait;
  use ra_agent::traits::user_text_message;
  use ra_core::error::RiboError;
  use std::{
    io::Write,
    path::{Path, PathBuf},
    sync::Arc,
  };

  fn test_root(caller: &str) -> PathBuf {
    crate::test_util::test_dir(caller)
  }

  async fn setup(
    root: &Path,
  ) -> (Arc<JsonlSessionStore>, Arc<FileMemoryStore>) {
    let session_store = Arc::new(JsonlSessionStore::new(root.join("sessions")));
    let memory_store = Arc::new(
      FileMemoryStore::new(root.join("memory")).expect("memory store"),
    );
    (session_store, memory_store)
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

  #[tokio::test]
  async fn project_run_extracts_closed_run_and_backfills_timestamp() {
    let root = test_root("memory_proj_closed");
    let (session_store, memory_store) = setup(&root).await;
    session_store
      .append("s1", "r-1", &[user_text_message("我喜欢咖啡")])
      .await
      .expect("append");
    session_store
      .append_run_end("s1", "r-1")
      .await
      .expect("run end");

    project_run(
      "s1",
      session_store.as_ref(),
      memory_store.as_ref(),
      &RuleExtractor,
    )
    .await
    .expect("project");

    let hits = memory_store.search(&query("咖啡")).await.expect("search");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].record.source_run_id, "r-1");
    assert_eq!(hits[0].record.content, "我喜欢咖啡");
    assert!(hits[0].record.created_at > 0);
    let cursor = memory_store
      .last_projected("s1")
      .await
      .expect("cursor")
      .expect("cursor exists");
    assert_eq!(cursor.run_id, "r-1");
    assert!(cursor.line > 0);
  }

  #[tokio::test]
  async fn reproject_after_restart_is_idempotent() {
    let root = test_root("memory_proj_idempotent");
    let (session_store, memory_store) = setup(&root).await;
    session_store
      .append(
        "s1",
        "r-1",
        &[user_text_message("无关内容"), user_text_message("我喜欢茶")],
      )
      .await
      .expect("append");
    session_store
      .append_run_end("s1", "r-1")
      .await
      .expect("run end");

    project_run(
      "s1",
      session_store.as_ref(),
      memory_store.as_ref(),
      &RuleExtractor,
    )
    .await
    .expect("project");
    let reloaded =
      Arc::new(FileMemoryStore::new(root.join("memory")).expect("reload"));
    project_run(
      "s1",
      session_store.as_ref(),
      reloaded.as_ref(),
      &RuleExtractor,
    )
    .await
    .expect("reproject");

    let hits = reloaded.search(&query("茶")).await.expect("search");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].record.ordinal, 1000);
  }

  #[tokio::test]
  async fn torn_run_end_line_skips_projection_until_repaired() {
    let root = test_root("memory_proj_torn");
    let (session_store, memory_store) = setup(&root).await;
    session_store
      .append("s1", "r-2", &[user_text_message("记住带伞")])
      .await
      .expect("append");
    let encoded = SessionKeyCodec::encode("s1").expect("encode");
    let path = root.join("sessions").join(format!("{encoded}.jsonl"));
    {
      let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .expect("open session file");
      file
        .write_all(b"{\"type\":\"run_end\"")
        .expect("write torn run_end");
    }

    project_run(
      "s1",
      session_store.as_ref(),
      memory_store.as_ref(),
      &RuleExtractor,
    )
    .await
    .expect("project with torn tail");
    assert!(
      memory_store
        .last_projected("s1")
        .await
        .expect("cursor")
        .is_none()
    );

    {
      let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .expect("open session file");
      file
        .write_all(b",\"run_id\":\"r-2\"}\n")
        .expect("complete run_end");
    }
    project_run(
      "s1",
      session_store.as_ref(),
      memory_store.as_ref(),
      &RuleExtractor,
    )
    .await
    .expect("reproject");
    let hits = memory_store.search(&query("带伞")).await.expect("search");
    assert_eq!(hits.len(), 1);

    // 再投影一次不产生副本
    project_run(
      "s1",
      session_store.as_ref(),
      memory_store.as_ref(),
      &RuleExtractor,
    )
    .await
    .expect("third project");
    let hits = memory_store.search(&query("带伞")).await.expect("search");
    assert_eq!(hits.len(), 1);
  }

  #[tokio::test]
  async fn ordinal_out_of_range_fails_without_advancing_cursor() {
    struct BadExtractor;

    #[async_trait]
    impl MemoryExtractor for BadExtractor {
      async fn extract(
        &self,
        _session_key: &str,
        _run_id: &str,
        _messages: &[Message],
      ) -> RiboResult<Vec<MemoryRecord>> {
        Ok(vec![MemoryRecord {
          id: "bad".to_string(),
          ordinal: MAX_RECORDS_PER_MESSAGE * 100 + 1,
          kind: MemoryKind::Semantic,
          session_key: "s1".to_string(),
          content: "越界记录".to_string(),
          tags: Vec::new(),
          source_run_id: "r-1".to_string(),
          created_at: 0,
          importance: 0.6,
        }])
      }
    }

    let root = test_root("memory_proj_ordinal");
    let (session_store, memory_store) = setup(&root).await;
    session_store
      .append("s1", "r-1", &[user_text_message("我喜欢咖啡")])
      .await
      .expect("append");
    session_store
      .append_run_end("s1", "r-1")
      .await
      .expect("run end");

    let err = project_run(
      "s1",
      session_store.as_ref(),
      memory_store.as_ref(),
      &BadExtractor,
    )
    .await
    .expect_err("ordinal overflow must fail");
    assert_eq!(err.code(), CODE_INVALID);
    assert!(
      memory_store
        .last_projected("s1")
        .await
        .expect("cursor")
        .is_none()
    );
    let hits = memory_store.search(&query("越界")).await.expect("search");
    assert!(hits.is_empty());
  }

  #[tokio::test]
  async fn partial_only_run_is_projected() {
    let root = test_root("memory_proj_partial");
    let (session_store, memory_store) = setup(&root).await;
    session_store
      .append_partial("s1", "r-3", &[user_text_message("我叫小兰")])
      .await
      .expect("partial");
    session_store
      .append_run_end("s1", "r-3")
      .await
      .expect("run end");

    project_run(
      "s1",
      session_store.as_ref(),
      memory_store.as_ref(),
      &RuleExtractor,
    )
    .await
    .expect("project");
    let hits = memory_store.search(&query("小兰")).await.expect("search");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].record.kind, MemoryKind::Episodic);
  }

  #[tokio::test]
  async fn extractor_failure_leaves_cursor_unchanged() {
    struct FailingExtractor;

    #[async_trait]
    impl MemoryExtractor for FailingExtractor {
      async fn extract(
        &self,
        _session_key: &str,
        _run_id: &str,
        _messages: &[Message],
      ) -> RiboResult<Vec<MemoryRecord>> {
        Err(RiboError::new("memory", "extract_failed", "boom"))
      }
    }

    let root = test_root("memory_proj_failure");
    let (session_store, memory_store) = setup(&root).await;
    session_store
      .append("s1", "r-1", &[user_text_message("我喜欢咖啡")])
      .await
      .expect("append");
    session_store
      .append_run_end("s1", "r-1")
      .await
      .expect("run end");

    assert!(
      project_run(
        "s1",
        session_store.as_ref(),
        memory_store.as_ref(),
        &FailingExtractor
      )
      .await
      .is_err()
    );
    assert!(
      memory_store
        .last_projected("s1")
        .await
        .expect("cursor")
        .is_none()
    );

    // 失败不影响后续成功投影
    project_run(
      "s1",
      session_store.as_ref(),
      memory_store.as_ref(),
      &RuleExtractor,
    )
    .await
    .expect("retry");
    let hits = memory_store.search(&query("咖啡")).await.expect("search");
    assert_eq!(hits.len(), 1);
  }
}
