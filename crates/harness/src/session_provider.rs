//! 持久化会话 Provider：内存表 + JSONL 冷启动回放。
//!
//! 运行期读写全部命中内存（[`SessionManager`]）；仅 `get_or_create` 未命中时
//! 做一次磁盘回放；删除 / 清理时联动删除 JSONL 文件与回放锁条目。

use std::{
  collections::{BTreeMap, BTreeSet},
  sync::Arc,
  time::Duration,
};

use async_trait::async_trait;
use dashmap::DashMap;
use ra_agent::{
  session::{CompactionStats, Session, SessionManager},
  session_meta::{SessionKind, SessionMeta},
  traits::SessionProvider,
};
use ra_core::{error::RiboResult, message::Message};
use tokio::sync::Mutex;

use crate::session_store::JsonlSessionStore;

/// 会话上下文统计估算器（冷启动回放后填充压缩三态统计）。
///
/// 冷启动时尚未经过 `ContextProvider::build`，会话内没有压缩三态统计
/// （侧栏显示「—」）。由宿主（[`crate::context::HarnessContext`]）按当前
/// 转录做一次「不压缩」估算并写回会话，使 TUI 侧栏与 CLI `/status` 在
/// 首次对话前即可显示。
pub trait SessionStatsEstimator: Send + Sync {
  /// 按给定转录估算压缩三态（压缩前消息估算 / 已压缩 / 当前）。
  ///
  /// 冷启动场景下不发生压缩：`compressed_tokens` 为 0；`current_tokens`
  /// 为 0（本次进程尚未发起请求，窗口未被占用）——首次装配后由真实请求
  /// 视图覆写。
  fn estimate_stats(&self, messages: &[Message]) -> CompactionStats;
}

/// 组合式持久化会话 Provider：内存表 + JSONL 冷启动回放。
///
/// - 运行期读写全部命中内存（`SessionManager`）；
/// - 仅 `get_or_create` 未命中时做一次磁盘回放；
/// - 删除 / 清理时联动删除 JSONL。
pub struct PersistentSessionProvider {
  /// 内存会话表。
  inner: SessionManager,
  /// JSONL 存储。
  store: Arc<JsonlSessionStore>,
  /// 逐键冷启动回放互斥（避免并发首次访问重复回放、重复双写消息）。
  init_locks: DashMap<String, Arc<Mutex<()>>>,
  /// 可选的统计估算器：冷启动回放后写入压缩三态统计。
  stats_estimator: Option<Arc<dyn SessionStatsEstimator>>,
}

impl PersistentSessionProvider {
  /// 以存储实例创建 Provider（内存表为空）。
  pub fn new(store: Arc<JsonlSessionStore>) -> Self {
    Self {
      inner: SessionManager::new(),
      store,
      init_locks: DashMap::new(),
      stats_estimator: None,
    }
  }

  /// 绑定统计估算器（builder 风格消费并返回自身）。
  ///
  /// 冷启动回放完成后按当前转录估算压缩三态并写回会话；未绑定时
  /// 会话内无三态统计（显示端显示「—」）。
  pub fn with_stats_estimator(
    mut self,
    estimator: Arc<dyn SessionStatsEstimator>,
  ) -> Self {
    self.stats_estimator = Some(estimator);
    self
  }

  /// 取（必要时创建）某键的回放锁，返回克隆的 `Arc` 以便跨 await 使用。
  fn init_lock(&self, key: &str) -> Arc<Mutex<()>> {
    self
      .init_locks
      .entry(key.to_string())
      .or_insert_with(|| Arc::new(Mutex::new(())))
      .clone()
  }
}

#[async_trait]
impl SessionProvider for PersistentSessionProvider {
  /// 取会话，不存在则从 JSONL 回放创建。
  ///
  /// 运行期命中内存即零 IO；冷启动走逐键回放锁，保证并发首次访问
  /// 只回放一次、不产生重复消息。
  ///
  /// # Errors
  ///
  /// 回放失败返回 `agent.context_build_error`（继承自 [`JsonlSessionStore::load`]）；
  /// 内存创建失败返回 `agent.session_create_failed`（内存实现恒 `Ok`）。
  async fn get_or_create(&self, key: &str) -> RiboResult<Arc<Session>> {
    // 快速路径（运行期零 IO）
    if let Some(session) = self.inner.get(key).await {
      return Ok(session);
    }

    // 逐键串行化冷启动
    // 先在引用结束前克隆 Arc，避免跨 await 持有 DashMap Ref
    let lock = self.init_lock(key);
    let _guard = lock.lock().await;

    // 锁内二次检查（并发首次访问只回放一次）
    if let Some(session) = self.inner.get(key).await {
      return Ok(session);
    }

    // 回放并物化内存会话
    let replay = self.store.load(key).await?;
    let session = self.inner.get_or_create(key).await?;
    session.append_messages(&replay.messages);

    // 物化即落首行 meta：`created_at` 取会话创建时刻，而非首次消息
    // 落盘时刻（此前用户会话的 meta 随首次 append 写入，created_at
    // 被推迟到落盘点）。已有 meta 的会话（冷启动回放、子代理路径先
    // 写的 kind 标记）幂等跳过，既有标记不被覆盖；写失败只告警——
    // 转录落盘路径仍有 create_session 兜底，不因 meta 写入失败阻断
    // 会话可用性。
    let meta = SessionMeta {
      key: key.to_string(),
      kind: SessionKind::User,
      parent_session_key: None,
      created_at: session.created_at,
    };
    if let Err(err) = self.store.ensure_meta(key, &meta).await {
      tracing::warn!(
        session_key = %key,
        error = %err.message(),
        "session meta ensure failed at materialization; append path will retry"
      );
    } else {
      tracing::info!(
        session_key = %key,
        created_at = session.created_at,
        "session meta ensured at materialization"
      );
    }

    // 按首行 meta 恢复会话类别（子代理标记跨重启保持；meta 读取失败
    // 只告警，回放容忍——类别缺失按 User，不影响消息回放）
    match self.store.session_meta(key).await {
      Ok(Some(meta)) => session.set_kind(meta.kind, meta.parent_session_key),
      Ok(None) => {}
      Err(err) => {
        tracing::warn!(
          session_key = %key,
          error = %err.message(),
          "session meta read failed during replay; kind falls back to user"
        );
      }
    }

    // 冷启动统计：回放完成后按当前转录估算压缩三态（不压缩）并写回会话，
    // 使首次对话前显示端也有上下文数值（此前恒为「—」）。
    if let Some(estimator) = &self.stats_estimator {
      let stats = estimator.estimate_stats(&replay.messages);
      session.set_compaction_stats(stats);
      tracing::info!(
        session_key = %key,
        total = stats.total_tokens,
        compressed = stats.compressed_tokens,
        current = stats.current_tokens,
        "cold start compaction stats backfilled"
      );
    }

    if !replay.diagnostics.is_empty() {
      tracing::warn!(
        session_key = %key,
        messages = replay.messages.len(),
        diagnostics = replay.diagnostics.len(),
        "cold start replay completed with diagnostics"
      );
    } else {
      tracing::info!(
        session_key = %key,
        messages = replay.messages.len(),
        "session materialized from jsonl"
      );
    }
    Ok(session)
  }

  /// 取会话（不存在返回 `None`），**不触发回放**（纯读语义）。
  async fn get(&self, key: &str) -> Option<Arc<Session>> {
    self.inner.get(key).await
  }

  /// 取/建会话并注入共享账本与会话类别（子代理派生入口）。
  ///
  /// 磁盘路径先确保首行 meta 为指定形态（子会话 `kind = subagent` /
  /// `parent_session_key`），再走 [`Self::get_or_create`] 冷启动回放
  /// （meta 已存在则跳过创建，标记不被覆盖）；随后把父账本与类别注入
  /// 内存会话，使子任务消耗计入父预算。内存命中直接返回既有会话
  /// （幂等，不覆盖既有 kind / usage）。
  ///
  /// # Errors
  ///
  /// meta 写入或回放失败原样上抛（`agent.session_create_failed` /
  /// `agent.session_hash_collision` / `agent.context_build_error`）。
  async fn get_or_create_with_usage(
    &self,
    key: &str,
    usage: Arc<ra_agent::usage::UsageLedger>,
    kind: SessionKind,
    parent_session_key: Option<String>,
  ) -> RiboResult<Arc<Session>> {
    // 内存命中直接返回：不覆盖既有会话的账本与类别
    if let Some(session) = self.inner.get(key).await {
      return Ok(session);
    }
    // 先落首行 meta（子会话标记），再回放——落盘路径发现 meta 已存在
    // 才不会用默认 User 补写，subagent 标记不被覆盖
    let meta = SessionMeta {
      key: key.to_string(),
      kind,
      parent_session_key: parent_session_key.clone(),
      created_at: ra_core::utils::time::now_ms(),
    };
    self.store.ensure_meta(key, &meta).await?;
    let session = self.get_or_create(key).await?;
    // 注入共享账本与类别（仅新建路径到达此处；回放会话按 meta 恢复
    // 类别，账本仍需注入父实例）
    session.set_usage(usage);
    session.set_kind(kind, parent_session_key);
    tracing::info!(
      session_key = %key,
      kind = ?kind,
      "session ready with usage and kind"
    );
    Ok(session)
  }

  /// 移除会话：内存 + 磁盘 + 回放锁联动；返回是否确有删除。
  async fn remove(&self, key: &str) -> bool {
    // 内存移除
    let removed_memory = self.inner.remove(key).await;

    // 磁盘删除（失败只告警，不回滚内存移除）
    let existed_on_disk = self.store.exists(key).await;
    if let Err(err) = self.store.delete(key).await {
      tracing::warn!(session_key = %key, error = %err, "delete session file failed");
    }

    // 回收回放锁条目
    // 与并发 get_or_create 的竞态：若回放已在进行，等待者释放后最多重建一次
    // 空会话（此刻文件已删），不会产生重复消息；属可接受边缘场景
    self.init_locks.remove(key);

    let removed = removed_memory || existed_on_disk;
    if removed {
      tracing::info!(session_key = %key, "session removed");
    }
    removed
  }

  /// 列出现存会话键（内存 ∪ 磁盘，已排序）。
  ///
  /// 并集与元数据合成都在 [`list_with_meta`](Self::list_with_meta) 里做，
  /// 这里只取 key，避免两套列举逻辑漂移。
  async fn list(&self) -> Vec<String> {
    self
      .list_with_meta()
      .await
      .into_iter()
      .map(|(key, _)| key)
      .collect()
  }

  /// 列出现存会话键及元数据，元组 key 与 `SessionMeta.key` 恒相等。
  ///
  /// 磁盘 key 读首行 meta；内存有、磁盘无的 key（刚创建尚未落盘）
  /// 读内存会话的真实类别（子代理会话 kind 为 Subagent），落盘时间
  /// 传 0 占位。
  async fn list_with_meta(&self) -> Vec<(String, SessionMeta)> {
    let mut entries: BTreeMap<String, SessionMeta> = BTreeMap::new();

    match self.store.list_session_files().await {
      Ok(files) => {
        for file in files {
          entries.insert(file.key.clone(), file.meta);
        }
      }
      Err(err) => tracing::warn!(error = %err, "list session files failed"),
    }

    for key in self.inner.list().await {
      // 内存有、磁盘无的 key：读内存真实类别（子代理标记即时可见，
      // 不必等首次落盘）；磁盘已有记录的 key 不覆盖（以首行 meta 为准）
      let Some(session) = self.inner.get(&key).await else {
        continue;
      };
      entries.entry(key.clone()).or_insert_with(|| SessionMeta {
        key,
        kind: session.kind(),
        parent_session_key: session.parent_session_key(),
        created_at: 0,
      });
    }

    entries.into_iter().collect()
  }

  /// 清理空闲超过 `idle_after` 的非活动会话，并联动删除磁盘文件。
  ///
  /// 两段式：先 `inner.cleanup_expired`，再以快照差集删文件 + 回收回放锁。
  /// 运行中的会话由 `SessionManager` 跳过；磁盘孤儿文件不在本方法职责内。
  async fn cleanup_expired(&self, idle_after: Duration) -> usize {
    // 清理前快照（用于磁盘差集）
    let before: BTreeSet<String> =
      self.inner.list().await.into_iter().collect();

    // 内存清理（运行中会话由 SessionManager 跳过）
    let cleaned = self.inner.cleanup_expired(idle_after).await;

    // 差集 = 真正被清理的键 → 删文件 + 回收锁
    if cleaned > 0 {
      let after: BTreeSet<String> =
        self.inner.list().await.into_iter().collect();
      for key in before.difference(&after) {
        // 删除前在冷启动锁内复查内存：另一线程可能刚 get_or_create 重建了会话
        let lock = self.init_lock(key);
        let _guard = lock.lock().await;
        if self.inner.get(key).await.is_some() {
          tracing::info!(session_key = %key, "skip cleanup: session recreated");
          continue;
        }
        if let Err(err) = self.store.delete(key).await {
          tracing::warn!(
            session_key = %key,
            error = %err,
            "cleanup delete session file failed"
          );
        }
        self.init_locks.remove(key);
      }
    }
    cleaned
  }
}

#[cfg(test)]
mod tests {
  use std::{sync::Arc, time::Duration};

  use ra_agent::{session_meta::SessionKind, traits::SessionProvider};
  use ra_core::message::{
    AssistantMessage, Content, Message, TextContent, UserContent,
  };

  use super::*;
  use crate::session_store::JsonlSessionStore;

  /// 构造一条用户文本消息（固定时间戳便于整体相等断言）。
  fn user_msg(text: &str) -> Message {
    Message::User(ra_core::message::UserMessage {
      visibility: None,
      content: UserContent::Text(text.to_string()),
      timestamp: 1_000,
    })
  }

  /// 构造一条助手文本消息（固定时间戳便于整体相等断言）。
  fn assistant_msg(text: &str) -> Message {
    let mut msg = AssistantMessage::empty("mock", "mock-model", 1_001);
    msg.content = vec![Content::Text(TextContent {
      content: text.to_string(),
      signature: None,
    })];
    Message::Assistant(msg)
  }

  /// 预写 JSONL → 新 Provider get_or_create 回放成功，内存快照与文件一致。
  #[tokio::test]
  async fn cold_start_materializes_messages() {
    let dir = crate::test_util::test_dir("cold_start_materializes_messages");
    let store = Arc::new(JsonlSessionStore::new(dir));

    // 预写两条消息到磁盘
    let msgs = vec![user_msg("hi"), assistant_msg("hello")];
    store.append("s1", "r-test", &msgs).await.unwrap();

    // 新建 Provider（内存为空），get_or_create 应回放
    let provider = PersistentSessionProvider::new(store);
    let session = provider.get_or_create("s1").await.unwrap();

    assert_eq!(session.snapshot(), msgs);
  }

  /// 并发 8 路同名 get_or_create 只回放一次，快照长度等于文件消息数。
  #[tokio::test]
  async fn concurrent_get_or_create_replays_once() {
    let dir =
      crate::test_util::test_dir("concurrent_get_or_create_replays_once");
    let store = Arc::new(JsonlSessionStore::new(dir));

    let msgs = vec![user_msg("a"), assistant_msg("b")];
    store.append("s1", "r-test", &msgs).await.unwrap();

    let provider = Arc::new(PersistentSessionProvider::new(store));

    // 8 路并发首次访问
    let handles: Vec<_> = (0..8)
      .map(|_| {
        let provider = provider.clone();
        tokio::spawn(async move { provider.get_or_create("s1").await.unwrap() })
      })
      .collect();

    // 手动 await 所有 JoinHandle，避免引入 futures 依赖
    let mut sessions = Vec::with_capacity(handles.len());
    for handle in handles {
      sessions.push(handle.await.unwrap());
    }

    // 全部返回同一 Arc 实例
    let first = &sessions[0];
    for session in &sessions {
      assert!(Arc::ptr_eq(first, session));
    }

    // 快照长度等于文件消息数（无重复）
    assert_eq!(first.snapshot().len(), msgs.len());
  }

  /// 物化后 remove 删除内存、文件与回放锁；再次 get_or_create 为空会话。
  #[tokio::test]
  async fn remove_deletes_memory_file_and_lock() {
    let dir = crate::test_util::test_dir("remove_deletes_memory_file_and_lock");
    let store = Arc::new(JsonlSessionStore::new(dir));

    store
      .append("s1", "r-test", &[user_msg("hi")])
      .await
      .unwrap();

    let provider = PersistentSessionProvider::new(store.clone());
    // 先物化（建立内存会话 + 回放锁）
    provider.get_or_create("s1").await.unwrap();

    assert!(provider.remove("s1").await);
    assert!(!store.exists("s1").await);

    // 再次 get_or_create：磁盘已空 → 空会话
    let session = provider.get_or_create("s1").await.unwrap();
    assert!(session.snapshot().is_empty());
  }

  /// list 合并内存与磁盘；cleanup_expired 联动删文件。
  #[tokio::test]
  async fn list_unions_memory_and_disk_and_cleanup_deletes_files() {
    let dir = crate::test_util::test_dir(
      "list_unions_memory_and_disk_and_cleanup_deletes_files",
    );
    let store = Arc::new(JsonlSessionStore::new(dir));

    // 磁盘一键（内存未物化）
    store
      .append("disk-only", "r-test", &[user_msg("d")])
      .await
      .unwrap();

    let provider = PersistentSessionProvider::new(store.clone());
    // 内存一键（也落盘）
    provider.get_or_create("mem-and-disk").await.unwrap();
    store
      .append("mem-and-disk", "r-test", &[user_msg("m")])
      .await
      .unwrap();

    let keys = provider.list().await;
    assert_eq!(
      keys,
      vec!["disk-only".to_string(), "mem-and-disk".to_string()]
    );

    // idle_after 极小：非活动会话全部过期 → 清理后文件同步删除
    tokio::time::sleep(Duration::from_millis(10)).await;
    let cleaned = provider.cleanup_expired(Duration::from_millis(1)).await;
    assert_eq!(cleaned, 1); // 仅 mem-and-disk 在内存中被清理

    assert!(!store.exists("mem-and-disk").await);
    // disk-only 是磁盘孤儿，不在内存，cleanup 不处理（由 list 暴露）
    assert!(store.exists("disk-only").await);
  }

  // 场景：list_with_meta 合并磁盘与内存。物化即写 meta 后，get_or_create
  // 过的键都会落盘；内存独有键仅在 meta 写失败等边缘场景出现。
  // 预期：磁盘 key 的 meta 来自首行（created_at 为物化时刻），
  // 元组 key 与 meta.key 一致；list() 只取 key。
  #[tokio::test]
  async fn list_with_meta_merges_disk_and_memory_keys() {
    let dir =
      crate::test_util::test_dir("list_with_meta_merges_disk_and_memory_keys");
    let store = Arc::new(JsonlSessionStore::new(dir));
    store
      .append("disk-only", "r-test", &[user_msg("d")])
      .await
      .unwrap();

    let provider = PersistentSessionProvider::new(store);
    provider.get_or_create("memory-only").await.unwrap();

    let entries = provider.list_with_meta().await;
    assert_eq!(entries.len(), 2);
    let by_key: BTreeMap<String, SessionMeta> = entries.into_iter().collect();
    assert_eq!(by_key["disk-only"].key, "disk-only");
    assert_eq!(by_key["disk-only"].kind, SessionKind::User);
    // 物化即写 meta：created_at 为会话创建时刻，不再是 0 占位
    let memory_only = &by_key["memory-only"];
    assert_eq!(memory_only.key, "memory-only");
    assert_eq!(memory_only.kind, SessionKind::User);
    assert!(memory_only.created_at > 0, "created_at 应为物化时刻");
    assert_eq!(
      provider.list().await,
      vec!["disk-only".to_string(), "memory-only".to_string()]
    );
  }

  // 场景：cleanup 删除前复查内存，另一线程刚重建的会话不被删。
  // 预期：清理进入差集删除时阻塞在 init_lock；锁内重建内存会话后，
  // 清理复查发现会话已存在，跳过删除。
  #[tokio::test]
  async fn cleanup_does_not_delete_recreated_session() {
    let dir =
      crate::test_util::test_dir("cleanup_does_not_delete_recreated_session");
    let store = Arc::new(JsonlSessionStore::new(dir));
    store
      .append("s1", "r-test", &[user_msg("hi")])
      .await
      .unwrap();

    let provider = Arc::new(PersistentSessionProvider::new(store.clone()));
    provider.get_or_create("s1").await.unwrap();
    tokio::time::sleep(Duration::from_millis(10)).await;

    // 占住 s1 的冷启动锁，让清理在删除前的复查处阻塞
    let lock = provider.init_lock("s1");
    let guard = lock.lock().await;
    let cleanup_provider = provider.clone();
    let handle = tokio::spawn(async move {
      cleanup_provider
        .cleanup_expired(Duration::from_millis(1))
        .await
    });

    // 等清理进入差集删除，再在锁外重建内存会话
    tokio::time::sleep(Duration::from_millis(30)).await;
    provider.inner.get_or_create("s1").await.unwrap();
    drop(guard);

    assert_eq!(handle.await.unwrap(), 1);
    assert!(store.exists("s1").await, "刚重建的会话文件不应被清理删除");
  }

  /// 补充：get 纯读语义，新 Provider 对磁盘已有文件返回 None。
  #[tokio::test]
  async fn get_does_not_replay() {
    let dir = crate::test_util::test_dir("get_does_not_replay");
    let store = Arc::new(JsonlSessionStore::new(dir));
    store
      .append("s1", "r-test", &[user_msg("hi")])
      .await
      .unwrap();

    let provider = PersistentSessionProvider::new(store);
    // get 不触发回放，内存未命中 → None
    assert!(provider.get("s1").await.is_none());
  }

  // 场景：物化即写首行 meta，created_at 取会话创建时刻。
  // 预期：get_or_create 后磁盘 meta 已存在且 created_at 与内存会话
  // created_at 相等；首次消息落盘（晚于物化）不改变该值——created_at
  // 不再被推迟到落盘时刻。
  #[tokio::test]
  async fn meta_written_at_materialization_with_session_created_at() {
    let dir = crate::test_util::test_dir(
      "meta_written_at_materialization_with_session_created_at",
    );
    let store = Arc::new(JsonlSessionStore::new(dir));
    let provider = PersistentSessionProvider::new(store.clone());

    let session = provider.get_or_create("s1").await.unwrap();
    let created_at = session.created_at;

    let meta = store
      .session_meta("s1")
      .await
      .unwrap()
      .expect("物化即应写首行 meta");
    assert_eq!(meta.created_at, created_at, "created_at 应为会话创建时刻");

    // 首次消息落盘：meta 幂等跳过，created_at 不被推迟
    store
      .append("s1", "r-test", &[user_msg("hi")])
      .await
      .unwrap();
    let meta = store.session_meta("s1").await.unwrap().unwrap();
    assert_eq!(meta.created_at, created_at);
  }

  /// 绑定统计估算器 → 冷启动回放后写入压缩三态统计
  /// （此前冷启动会话内无统计，显示端恒为「—」）。
  #[tokio::test]
  async fn cold_start_writes_stats_from_estimator() {
    let dir =
      crate::test_util::test_dir("cold_start_writes_stats_from_estimator");
    let store = Arc::new(JsonlSessionStore::new(dir));
    store
      .append("s1", "r-test", &[user_msg("hi"), assistant_msg("hello")])
      .await
      .unwrap();

    /// 固定估算器：按消息条数给出可断言的三态。
    struct Fixed;
    impl SessionStatsEstimator for Fixed {
      fn estimate_stats(&self, messages: &[Message]) -> CompactionStats {
        CompactionStats {
          total_tokens: messages.len(),
          compressed_tokens: 0,
          current_tokens: messages.len() + 10,
        }
      }
    }

    let provider = PersistentSessionProvider::new(store)
      .with_stats_estimator(Arc::new(Fixed));
    let session = provider.get_or_create("s1").await.unwrap();

    let stats = session
      .compaction_stats()
      .expect("cold start must write stats");
    assert_eq!(stats.total_tokens, 2);
    assert_eq!(stats.compressed_tokens, 0);
    assert_eq!(stats.current_tokens, 12);
  }
}
