use super::*;

#[async_trait::async_trait]
impl SessionProvider for SessionManager {
  /// 取/建会话：先快速路径读，未命中再 `entry` 原子插入。
  ///
  /// fast-path 读优化（减少写锁竞争）；并发首建由 DashMap `entry`
  /// 的键级互斥保证只创建一个实例。
  ///
  /// # Errors
  ///
  /// 内存实现不产生错误，恒返回 [`Ok`]。
  async fn get_or_create(&self, key: &str) -> RiboResult<Arc<Session>> {
    // 快速路径：已存在直接返回，避免走 entry 写锁
    if let Some(session) = self.sessions.get(key) {
      return Ok(Arc::clone(session.value()));
    }
    let session = self
      .sessions
      .entry(key.to_string())
      .or_insert_with(|| Arc::new(Session::new(key)))
      .value()
      .clone();
    tracing::info!(session_key = %key, "session ready");
    Ok(session)
  }

  /// 取/建会话并注入共享账本与会话类别。
  ///
  /// 内存命中直接返回既有会话（幂等：不覆盖既有的 kind / usage——
  /// 子代理键撞上用户键时以先创建者为准）；未命中按注入参数创建，
  /// 子代理会话共享父账本、kind 为 `Subagent`。
  ///
  /// # Errors
  ///
  /// 内存实现不产生错误，恒返回 [`Ok`]。
  async fn get_or_create_with_usage(
    &self,
    key: &str,
    usage: Arc<UsageLedger>,
    kind: SessionKind,
    parent_session_key: Option<String>,
  ) -> RiboResult<Arc<Session>> {
    // 内存命中直接返回：不覆盖既有会话的账本与类别
    if let Some(session) = self.sessions.get(key) {
      return Ok(Arc::clone(session.value()));
    }
    let session = self
      .sessions
      .entry(key.to_string())
      .or_insert_with(|| {
        Arc::new(Session::with_usage_kind(
          key,
          usage,
          kind,
          parent_session_key,
        ))
      })
      .value()
      .clone();
    tracing::info!(
      session_key = %key,
      kind = ?kind,
      "session ready with usage and kind"
    );
    Ok(session)
  }

  /// 取会话（不存在返回 `None`）。
  async fn get(&self, key: &str) -> Option<Arc<Session>> {
    self.sessions.get(key).map(|s| Arc::clone(s.value()))
  }

  /// 移除会话；返回是否确有删除。
  async fn remove(&self, key: &str) -> bool {
    let removed = self.sessions.remove(key).is_some();
    if removed {
      tracing::info!(session_key = %key, "session removed");
    }
    removed
  }

  /// 列出现存会话键（无稳定顺序）。
  async fn list(&self) -> Vec<String> {
    self.sessions.iter().map(|e| e.key().clone()).collect()
  }

  /// 列出现存会话键及其元数据（读内存会话的真实类别）。
  ///
  /// 纯内存实现没有落盘时间，`created_at` 传 0 占位；元组 key 与
  /// `SessionMeta.key` 恒相等。
  async fn list_with_meta(&self) -> Vec<(String, SessionMeta)> {
    self
      .sessions
      .iter()
      .map(|entry| {
        let session = entry.value();
        let key = session.key.clone();
        let meta = SessionMeta {
          key: key.clone(),
          kind: session.kind(),
          parent_session_key: session.parent_session_key(),
          created_at: 0,
        };
        (key, meta)
      })
      .collect()
  }

  /// 清理空闲超过 `idle_after` 的会话。
  ///
  /// 两段式：先收集过期键（不持写锁），再逐个移除——`remove` 与
  /// `get_or_create` 在 DashMap 键级互斥下并发安全；运行中的会话
  /// （`is_running`）跳过不清理。
  async fn cleanup_expired(&self, idle_after: std::time::Duration) -> usize {
    let now = now_ms();
    let threshold = idle_after.as_millis() as i64;
    // 第一段：快照式收集过期键，避免边遍历边写
    let expired_keys: Vec<String> = self
      .sessions
      .iter()
      .filter(|entry| {
        let session = entry.value();
        !session.is_running() && now - session.last_active_at() > threshold
      })
      .map(|entry| entry.key().clone())
      .collect();
    // 第二段：逐个移除；remove 与 get_or_create 并发安全（键级互斥）
    let mut removed = 0;
    for key in expired_keys {
      if self.sessions.remove(&key).is_some() {
        tracing::info!(session_key = %key, "expired session removed");
        removed += 1;
      }
    }
    removed
  }
}
