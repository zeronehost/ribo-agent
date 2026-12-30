use super::*;

impl GrantsHandle {
  /// 构造句柄。
  pub fn new(path: PathBuf, audit: Option<Arc<AuditLogger>>) -> Self {
    Self {
      path,
      audit,
      lock: Arc::new(Mutex::new(())),
    }
  }

  /// 评估 + 消费（锁内执行；oneshot 命中即删，session 命中保留）。
  pub(crate) fn evaluate_and_consume(
    &self,
    tool: &str,
    session_key: Option<&str>,
    now: i64,
  ) -> Option<Grant> {
    let _guard = self.lock.lock().expect("grant lock");
    Grants::evaluate_and_consume(&self.path, tool, session_key, now)
  }

  /// 进程内添加授权（审批批准即席授权时调用；锁内 add + save）。
  ///
  /// session scope 的 `session_key` 必须是 Harness 层规范化键：HTTP
  /// 为 `{actor}/{key}`、CLI 单用户为裸 key。写 `grant_change` 审计
  /// （reason 标注 inprocess 来源）。
  ///
  /// # Errors
  ///
  /// 落盘失败 → `config.grants_write_failed`（本次调用仍按审批回执
  /// 放行，授权不生效——失败只 warn + 审计计数）。
  pub fn add_grant_inprocess(
    &self,
    spec: &ra_tools::approval::GrantSpec,
    session_key: &str,
  ) -> RiboResult<Grant> {
    let _guard = self.lock.lock().expect("grant lock");
    let mut grants = Grants::load_quiet(&self.path);
    let (scope, expires_at) = match &spec.kind {
      ra_tools::approval::GrantSpecKind::Oneshot => (GrantScope::Oneshot, None),
      ra_tools::approval::GrantSpecKind::Session => (GrantScope::Session, None),
      ra_tools::approval::GrantSpecKind::Ttl { secs } => (
        GrantScope::Ttl,
        Some(Grant::unix_now() + (*secs).min(i64::MAX as u64) as i64),
      ),
    };
    let record = grants.add(GrantInput {
      tool: spec.tool.clone(),
      scope,
      expires_at,
      session_key: Some(session_key.to_string()),
      note: spec.note.clone(),
    });
    grants.save(&self.path)?;
    tracing::info!(
      grant_id = %record.id,
      tool = %record.tool,
      scope = record.scope.as_str(),
      session_key = %session_key,
      "in-process grant added");
    if let Some(audit) = &self.audit {
      let mut rec =
        AuditRecord::now(AuditKind::GrantChange, &record.tool, "grant_change");
      rec.session = Some(session_key.to_string());
      rec.decision = "added_inprocess".to_string();
      rec.reason = Some(format!("grant {}", record.id));
      audit.log(rec);
    }
    Ok(record)
  }

  /// 启动清理：删除全部 session scope 记录（残留的进程内存态投影，
  /// 重启无意义）并逐条写 `grant_change` 审计。
  ///
  /// 装配层在注册 GrantHook 前调用；返回清理条数。
  pub fn cleanup_startup_session_grants(&self) -> usize {
    let _guard = self.lock.lock().expect("grant lock");
    let mut grants = Grants::load_quiet(&self.path);
    let stale: Vec<Grant> = grants
      .list()
      .into_iter()
      .filter(|g| g.scope == GrantScope::Session)
      .collect();
    let count = stale.len();
    for grant in &stale {
      grants.revoke(&grant.id);
      if let Some(audit) = &self.audit {
        let mut rec =
          AuditRecord::now(AuditKind::GrantChange, &grant.tool, "grant_change");
        rec.session = grant.session_key.clone();
        rec.decision = "removed_stale_session".to_string();
        rec.reason = Some(format!("grant {}", grant.id));
        audit.log(rec);
      }
    }
    if count > 0 {
      if let Err(err) = grants.save(&self.path) {
        tracing::warn!(error = %err.message(), "startup session grant cleanup save failed");
      }
      tracing::info!(
        removed = count,
        "stale session grants cleaned on startup"
      );
    }
    count
  }
}
