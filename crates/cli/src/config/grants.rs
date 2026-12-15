//! 临时 / 限时工具授权 `grants.toml` 的读写与评估钩子。
//!
//! 授权把某工具的默认审批要求降为放行，供宿主按需调用。
//! 存储沿用 [`super::trust`] 的读写范式（toml_edit 保留注释、原子
//! 保存），但**独立文件** `grants.toml`，不污染项目代码信任语义。
//!
//! scope 枚举三种：
//! - `oneshot`：命中一次即删除，第二次调用重新走审批；
//! - `ttl`：到期惰性失效，`session_key` 可选限定会话维度命中；
//! - `session`：随会话失效，`session_key` 必填。启动时清理全部残留
//!   记录、会话关闭时按键清理（见 [`GrantsHandle`]），授权落盘仍走
//!   本文件——`ribo grants list` 可见、重启即失效。
//!
//! 评估点：钩子链**最前**（装配层保证注册顺序）。命中改判
//! `Allow` 后**按链继续传递，不短路后续 before 钩子**——grant 的语义
//! 是把默认审批要求降为 Allow，用户钩子的显式 `Deny` / `Ask` 仍然
//! 优先。`GrantHook` 每次评估重读文件：跨进程（REPL / server 与
//! `ribo grants` CLI 并存）的添加与撤销即时可见。
//!
//! 已知边界：oneshot 的读-判-删只在**进程内**互斥
//! （[`GrantHook`] 内部锁）；跨进程不做文件锁，REPL 与 server 并存时
//! 同一 oneshot grant 存在双命中窗口，当前接受。

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use ra_core::error::{RiboError, RiboResult};
use ra_tools::{
  context::ToolContext,
  hook::{BeforeDecision, ToolHook},
  types::ToolExecutionResult,
};
use toml_edit::{DocumentMut, Item, Table, Value};

use crate::audit::{AuditKind, AuditLogger, AuditRecord, args_digest};

/// 授权记录 schema 版本。
pub const SCHEMA_VERSION: i64 = 1;
/// 授权文件名（`<global 根>/grants.toml`，独立于 trust 语义）。
pub const GRANTS_FILE_NAME: &str = "grants.toml";
const DOMAIN: &str = "config";

fn grants_error(code: &'static str, message: impl Into<String>) -> RiboError {
  RiboError::new(DOMAIN, code, message)
}

/// 授权范围：`oneshot` / `ttl` / `session`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrantScope {
  /// 一次性：命中即消费。
  Oneshot,
  /// 限时：到期惰性失效。
  Ttl,
  /// 会话级：随会话关闭失效（重启由启动清理兜底），命中不消费。
  Session,
}

impl GrantScope {
  fn as_str(self) -> &'static str {
    match self {
      Self::Oneshot => "oneshot",
      Self::Ttl => "ttl",
      Self::Session => "session",
    }
  }

  fn parse(raw: &str) -> Option<Self> {
    match raw {
      "oneshot" => Some(Self::Oneshot),
      "ttl" => Some(Self::Ttl),
      "session" => Some(Self::Session),
      _ => None,
    }
  }
}

/// 授权条目（读视图）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Grant {
  /// 授权 id（`g-<时间十六进制>`，创建时分配）。
  pub id: String,
  /// 精确工具名（不做参数谓词模式授权）。
  pub tool: String,
  /// 范围。
  pub scope: GrantScope,
  /// 过期时间（Unix 秒；仅 ttl）。
  pub expires_at: Option<i64>,
  /// 会话限定（ttl 可选限定会话维度命中；session 必填——Harness 层
  /// 规范化键：HTTP 为 `{actor}/{key}`、CLI 单用户为裸 key）。
  pub session_key: Option<String>,
  /// 创建时间（Unix 秒）。
  pub created_at: i64,
  /// 审批人备注。
  pub note: Option<String>,
}

impl Grant {
  /// 当前时间（Unix 秒）。
  fn unix_now() -> i64 {
    jiff::Timestamp::now().as_second()
  }

  /// 是否命中指定调用（工具精确匹配 + 会话过滤 + 未过期）。
  ///
  /// session scope 要求条目与调用的会话键精确一致（规范化键）；无
  /// 过期判定（随会话失效）。
  fn matches(&self, tool: &str, session_key: Option<&str>, now: i64) -> bool {
    if self.tool != tool {
      return false;
    }
    if let Some(limit) = &self.session_key
      && session_key != Some(limit.as_str())
    {
      return false;
    }
    if self.scope == GrantScope::Ttl
      && let Some(expires_at) = self.expires_at
      && now >= expires_at
    {
      return false;
    }
    true
  }
}

/// `grants.toml` 的读写句柄（toml_edit 范式，注释保留、原子保存）。
#[derive(Debug, Clone)]
pub struct Grants {
  doc: DocumentMut,
}

impl Grants {
  /// 创建空记录（含 `version = 1`）。
  pub fn empty() -> Self {
    let mut doc = DocumentMut::new();
    doc.insert("version", Item::Value(Value::from(SCHEMA_VERSION)));
    Self { doc }
  }

  /// 从路径读取；不存在返回空记录。
  ///
  /// # Errors
  ///
  /// 存在但解析失败 → `config.grants_invalid`。
  pub fn load(path: &Path) -> RiboResult<Self> {
    if !path.exists() {
      return Ok(Self::empty());
    }
    let text = std::fs::read_to_string(path).map_err(|e| {
      grants_error(
        "grants_unreadable",
        format!("grants file {} unreadable: {e}", path.display()),
      )
    })?;
    let doc = text.parse::<DocumentMut>().map_err(|e| {
      grants_error(
        "grants_invalid",
        format!("grants file {} invalid TOML: {e}", path.display()),
      )
    })?;
    Ok(Self { doc })
  }

  /// 静默读取：文件缺失 / 损坏返回空记录（评估路径上不打断工具调用；
  /// 损坏只 warn，修复靠 `grants list` 的显式读取报错）。
  fn load_quiet(path: &Path) -> Self {
    match Self::load(path) {
      Ok(g) => g,
      Err(err) => {
        tracing::warn!(error = %err.message(), "grants file unreadable; treating as empty");
        Self::empty()
      }
    }
  }

  /// 写入到路径（原子写，保留注释）。
  ///
  /// # Errors
  ///
  /// IO 失败 → `config.grants_write_failed`。
  pub fn save(&self, path: &Path) -> RiboResult<()> {
    let mut name = path
      .file_name()
      .map(|n| n.to_os_string())
      .unwrap_or_else(|| "grants.toml".into());
    name.push(".tmp");
    let temp = path.with_file_name(name);
    std::fs::write(&temp, self.doc.to_string()).map_err(|e| {
      grants_error(
        "grants_write_failed",
        format!("cannot write temp grants file: {e}"),
      )
    })?;
    std::fs::rename(&temp, path).map_err(|e| {
      let _ = std::fs::remove_file(&temp);
      grants_error(
        "grants_write_failed",
        format!("cannot commit grants file: {e}"),
      )
    })?;
    Ok(())
  }

  /// 列出全部授权条目（按 id 字典序）。
  pub fn list(&self) -> Vec<Grant> {
    let mut grants: Vec<_> = self
      .grants_array()
      .map(|arr| arr.iter().filter_map(parse_grant_table).collect::<Vec<_>>())
      .unwrap_or_default();
    grants.sort_by(|a, b| a.id.cmp(&b.id));
    grants
  }

  /// 追加授权条目（id 生成：`g-` + 纳秒时间十六进制）。
  pub fn add(&mut self, grant: GrantInput) -> Grant {
    let id = format!(
      "g-{}",
      std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_nanos()
    );
    let now = Grant::unix_now();
    let record = Grant {
      id: id.clone(),
      tool: grant.tool,
      scope: grant.scope,
      expires_at: grant.expires_at,
      session_key: grant.session_key,
      created_at: now,
      note: grant.note,
    };
    let array = self.ensure_grants_array();
    let mut table = Table::new();
    table.set_implicit(false);
    insert_string(&mut table, "id", &record.id);
    insert_string(&mut table, "tool", &record.tool);
    insert_string(&mut table, "scope", record.scope.as_str());
    if let Some(expires_at) = record.expires_at {
      insert_int(&mut table, "expires_at", expires_at);
    }
    if let Some(session) = &record.session_key {
      insert_string(&mut table, "session_key", session);
    }
    insert_int(&mut table, "created_at", record.created_at);
    if let Some(note) = &record.note {
      insert_string(&mut table, "note", note);
    }
    array.push(table);
    record
  }

  /// 撤销授权（整条移除；返回是否存在）。
  pub fn revoke(&mut self, id: &str) -> bool {
    self
      .grants_array_mut()
      .map(|arr| {
        let index = arr.iter().position(|item| {
          item
            .get("id")
            .and_then(Item::as_value)
            .and_then(Value::as_str)
            .is_some_and(|v| v == id)
        });
        match index {
          Some(i) => {
            arr.remove(i);
            true
          }
          None => false,
        }
      })
      .unwrap_or(false)
  }

  /// 评估 + 消费：返回命中的授权；oneshot 命中即从记录中删除。
  ///
  /// 惰性失效：过期条目不命中，记录保留至 `grants list/revoke` 清理。
  pub fn evaluate_and_consume(
    path: &Path,
    tool: &str,
    session_key: Option<&str>,
    now: i64,
  ) -> Option<Grant> {
    let mut grants = Self::load_quiet(path);
    let hit = grants
      .list()
      .into_iter()
      .find(|g| g.matches(tool, session_key, now))?;
    if hit.scope == GrantScope::Oneshot {
      grants.revoke(&hit.id);
      if let Err(err) = grants.save(path) {
        tracing::warn!(error = %err.message(), "oneshot grant consume save failed");
        return None;
      }
    }
    Some(hit)
  }

  fn ensure_grants_array(&mut self) -> &mut toml_edit::ArrayOfTables {
    if self
      .doc
      .get("grants")
      .and_then(Item::as_array_of_tables)
      .is_none()
    {
      self.doc.insert(
        "grants",
        Item::ArrayOfTables(toml_edit::ArrayOfTables::new()),
      );
    }
    self
      .doc
      .get_mut("grants")
      .and_then(Item::as_array_of_tables_mut)
      .expect("grants array ensured")
  }

  fn grants_array(&self) -> Option<&toml_edit::ArrayOfTables> {
    self.doc.get("grants")?.as_array_of_tables()
  }

  fn grants_array_mut(&mut self) -> Option<&mut toml_edit::ArrayOfTables> {
    self.doc.get_mut("grants")?.as_array_of_tables_mut()
  }
}

/// 新授权输入（id / created_at 由 [`Grants::add`] 生成）。
#[derive(Debug, Clone)]
pub struct GrantInput {
  /// 精确工具名。
  pub tool: String,
  /// 范围。
  pub scope: GrantScope,
  /// 过期时间（Unix 秒；仅 ttl）。
  pub expires_at: Option<i64>,
  /// 会话限定（仅 ttl）。
  pub session_key: Option<String>,
  /// 备注。
  pub note: Option<String>,
}

/// 解析单个 `[[grants]]` 表；字段缺失或 scope 未知 → 跳过该条。
fn parse_grant_table(table: &Table) -> Option<Grant> {
  let id = get_string(table, "id")?;
  let tool = get_string(table, "tool")?;
  let scope_raw = get_string(table, "scope")?;
  let scope = GrantScope::parse(&scope_raw)?;
  let expires_at = table
    .get("expires_at")
    .and_then(Item::as_value)
    .and_then(Value::as_integer);
  let created_at = table
    .get("created_at")
    .and_then(Item::as_value)
    .and_then(Value::as_integer)
    .unwrap_or(0);
  Some(Grant {
    id,
    tool,
    scope,
    expires_at,
    session_key: get_string(table, "session_key"),
    created_at,
    note: get_string(table, "note"),
  })
}

fn get_string(table: &Table, key: &str) -> Option<String> {
  table
    .get(key)
    .and_then(Item::as_value)
    .and_then(Value::as_str)
    .map(str::to_owned)
}

fn insert_string(table: &mut Table, key: &str, value: &str) {
  let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
  insert_raw(table, key, &format!("\"{escaped}\""));
}

fn insert_int(table: &mut Table, key: &str, value: i64) {
  insert_raw(table, key, &value.to_string());
}

fn insert_raw(table: &mut Table, key: &str, raw: &str) {
  if let Ok(value) = raw.parse::<Value>() {
    table.insert(key, Item::Value(value));
  }
}

/// 授权评估钩子：注册在钩子链**最前**（装配层保证）。
///
/// 命中（工具精确匹配 + 会话过滤 + 未过期）→ 消费（oneshot）→
/// 写 `grant_allow` 审计 → 返回 `Allow`；未命中返回 `Allow`（原链
/// 语义不变，manager 会为本钩子记 allow 审计）。两个分支都不短路
/// 后续 before 钩子——用户钩子的显式 `Deny` / `Ask` 仍然优先。
pub struct GrantHook {
  /// 进程内授权句柄（评估锁与进程内添加共用一把锁）。
  handle: GrantsHandle,
}

impl GrantHook {
  /// 构造钩子；`audit` 为审计句柄（Global 域未启用时 `None`，
  /// 授权仍可用，只是不留痕）。
  pub fn new(path: PathBuf, audit: Option<Arc<AuditLogger>>) -> Self {
    Self {
      handle: GrantsHandle::new(path, audit),
    }
  }
}

#[async_trait::async_trait]
impl ToolHook for GrantHook {
  async fn before_tool_call(
    &self,
    call: &ra_core::message::ToolCall,
    ctx: &ToolContext,
  ) -> BeforeDecision {
    let hit = self.handle.evaluate_and_consume(
      call.name.as_str(),
      ctx.session_key(),
      Grant::unix_now(),
    );
    if let Some(grant) = hit
      && let Some(audit) = &self.handle.audit
    {
      let mut record = AuditRecord::now(
        AuditKind::HookDecision,
        call.name.as_str(),
        "grant_allow",
      );
      record.actor = ctx.actor().map(str::to_owned);
      record.session = ctx.session_key().map(str::to_owned);
      record.run_id = ctx.run_id().map(str::to_owned);
      record.request_id = ctx.request_id().map(str::to_owned);
      record.reason = Some(format!("grant {}", grant.id));
      record.args_digest = Some(args_digest(&call.arguments));
      audit.log(record);
    }
    // 命中与否都放行本钩子；链继续，用户钩子决策优先。
    BeforeDecision::Allow { args: None }
  }

  async fn after_tool_call(
    &self,
    _call: &ra_core::message::ToolCall,
    _result: &ToolExecutionResult,
    _ctx: &ToolContext,
  ) -> ra_tools::hook::AfterDecision {
    ra_tools::hook::AfterDecision::Passthrough
  }
}

/// 进程内授权句柄：评估（GrantHook）与进程内添加 / 清理共用一把锁。
///
/// 添加、评估、删除三操作在进程内串行（并发互斥）；跨进程
/// 不做文件锁——`ribo grants` CLI 与 REPL 并存的边界见模块文档。
#[derive(Clone)]
pub struct GrantsHandle {
  path: PathBuf,
  audit: Option<Arc<AuditLogger>>,
  lock: Arc<Mutex<()>>,
}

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
  fn evaluate_and_consume(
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

  /// 会话关闭清理：删除 `session_key` 精确匹配的 session 记录并写
  /// `grant_change` 审计（HTTP 多用户按规范化键精确匹配，只清理本
  /// 用户命名空间）。返回清理条数。
  pub fn remove_session_grants(&self, session_key: &str) -> usize {
    let _guard = self.lock.lock().expect("grant lock");
    let mut grants = Grants::load_quiet(&self.path);
    let stale: Vec<Grant> = grants
      .list()
      .into_iter()
      .filter(|g| {
        g.scope == GrantScope::Session
          && g.session_key.as_deref() == Some(session_key)
      })
      .collect();
    let count = stale.len();
    for grant in &stale {
      grants.revoke(&grant.id);
      if let Some(audit) = &self.audit {
        let mut rec =
          AuditRecord::now(AuditKind::GrantChange, &grant.tool, "grant_change");
        rec.session = grant.session_key.clone();
        rec.decision = "removed_session_close".to_string();
        rec.reason = Some(format!("grant {}", grant.id));
        audit.log(rec);
      }
    }
    if count > 0 {
      if let Err(err) = grants.save(&self.path) {
        tracing::warn!(error = %err.message(), "session close grant cleanup save failed");
      }
      tracing::info!(session_key = %session_key, removed = count, "session grants cleaned on close");
    }
    count
  }
}

#[cfg(test)]
mod tests {
  use std::path::PathBuf;
  use std::sync::Arc;

  use ra_core::message::{Schema, TextContent, ToolCall, ToolSchema};
  use ra_tools::{
    context::ToolContext,
    hook::{AfterDecision, BeforeDecision, ToolHook},
    manager::{ToolManager, ToolManagerConfig},
    types::ToolOutput,
  };
  use serde_json::json;

  use super::*;

  /// 唯一临时目录（纯 std，Drop 清理）。
  struct TempDir(PathBuf);

  impl TempDir {
    fn new(tag: &str) -> Self {
      let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
      let dir = std::env::temp_dir().join(format!(
        "ra-cli-grants-{tag}-{}-{nanos}",
        std::process::id()
      ));
      std::fs::create_dir_all(&dir).expect("create temp dir");
      Self(dir)
    }

    fn path(&self) -> &Path {
      &self.0
    }
  }

  impl Drop for TempDir {
    fn drop(&mut self) {
      let _ = std::fs::remove_dir_all(&self.0);
    }
  }

  fn oneshot_grant(tool: &str) -> GrantInput {
    GrantInput {
      tool: tool.to_string(),
      scope: GrantScope::Oneshot,
      expires_at: None,
      session_key: None,
      note: None,
    }
  }

  fn ttl_grant(tool: &str, ttl_secs: i64, session: Option<&str>) -> GrantInput {
    GrantInput {
      tool: tool.to_string(),
      scope: GrantScope::Ttl,
      expires_at: Some(Grant::unix_now() + ttl_secs),
      session_key: session.map(str::to_owned),
      note: None,
    }
  }

  fn write_grants(dir: &TempDir, grants: &[GrantInput]) -> PathBuf {
    let path = dir.path().join("grants.toml");
    let mut store = Grants::empty();
    for g in grants {
      store.add(g.clone());
    }
    store.save(&path).expect("save grants");
    path
  }

  fn hook(path: PathBuf) -> GrantHook {
    GrantHook::new(path, None)
  }

  fn call(name: &str, args: serde_json::Value) -> ToolCall {
    ToolCall {
      id: "c1".into(),
      name: name.to_string(),
      arguments: args,
      signature: None,
      namespace: None,
    }
  }

  fn ctx_with_session(key: Option<&str>) -> ToolContext {
    let ctx = ToolContext::detached();
    ctx.with_identity_parts(key.map(str::to_owned), None, None, None)
  }

  // 场景：oneshot 授权第一次命中即消费。
  // 预期：第一次评估命中并从文件删除；第二次评估不再命中。
  #[tokio::test]
  async fn oneshot_grant_second_call_not_matched() {
    let dir = TempDir::new("oneshot");
    let path = write_grants(&dir, &[oneshot_grant("fs.write")]);
    let hook = hook(path.clone());

    let first = hook
      .before_tool_call(&call("fs.write", json!({})), &ToolContext::detached())
      .await;
    assert!(
      matches!(first, BeforeDecision::Allow { args: None }),
      "第一次应命中放行"
    );
    let store = Grants::load(&path).expect("load");
    assert_eq!(store.list().len(), 0, "oneshot 命中后应删除");

    let second = hook
      .before_tool_call(&call("fs.write", json!({})), &ToolContext::detached())
      .await;
    assert!(matches!(second, BeforeDecision::Allow { .. }));
    // 第二次放行不是因为 grant（文件已空），链上由用户钩子决策。
  }

  // 场景：并发两个同工具调用 + 单个 oneshot grant。
  // 预期：至多一个命中（评估互斥断言）。
  #[tokio::test]
  async fn oneshot_grant_concurrent_single_hit() {
    let dir = TempDir::new("concurrent");
    let path = write_grants(&dir, &[oneshot_grant("fs.write")]);
    let hook = Arc::new(hook(path.clone()));

    let a = Arc::clone(&hook);
    let b = Arc::clone(&hook);
    let hook_a = call("fs.write", json!({}));
    let ctx_a = ToolContext::detached();
    let hook_b = call("fs.write", json!({}));
    let ctx_b = ToolContext::detached();
    let (ra, rb) = tokio::join!(
      a.before_tool_call(&hook_a, &ctx_a),
      b.before_tool_call(&hook_b, &ctx_b)
    );
    let store = Grants::load(&path).expect("load");
    assert_eq!(store.list().len(), 0, "文件里应只剩 0 条（至多一次消费）");
    let _ = (ra, rb);
  }

  // 场景：ttl 授权过期后不命中（惰性失效）。
  #[tokio::test]
  async fn ttl_grant_expires() {
    let dir = TempDir::new("ttl-exp");
    let path = write_grants(&dir, &[ttl_grant("fs.write", 60, None)]);
    let hook = hook(path.clone());
    let decision = hook
      .before_tool_call(&call("fs.write", json!({})), &ToolContext::detached())
      .await;
    assert!(matches!(decision, BeforeDecision::Allow { .. }));

    // 直接把 expires_at 拨到过去再评估。
    let mut store = Grants::load(&path).expect("load");
    let mut expired = store.list();
    assert_eq!(expired.len(), 1);
    let mut g = expired.remove(0);
    g.expires_at = Some(Grant::unix_now() - 1);
    store.revoke(&g.id);
    store.add(GrantInput {
      tool: g.tool.clone(),
      scope: g.scope,
      expires_at: g.expires_at,
      session_key: g.session_key.clone(),
      note: g.note.clone(),
    });
    store.save(&path).expect("save");

    let hits =
      Grants::evaluate_and_consume(&path, "fs.write", None, Grant::unix_now());
    assert!(hits.is_none(), "过期授权不应命中");
  }

  // 场景：ttl 的 session_key 限定（另一会话键不命中）。
  #[tokio::test]
  async fn ttl_grant_scoped_to_key() {
    let dir = TempDir::new("ttl-session");
    let path = write_grants(&dir, &[ttl_grant("fs.write", 3600, Some("work"))]);
    let hook = hook(path.clone());

    let other = hook
      .before_tool_call(
        &call("fs.write", json!({})),
        &ctx_with_session(Some("personal")),
      )
      .await;
    assert!(
      matches!(other, BeforeDecision::Allow { args: None }),
      "放行语义不变，但不应消费 grant"
    );
    let hit = hook
      .before_tool_call(
        &call("fs.write", json!({})),
        &ctx_with_session(Some("work")),
      )
      .await;
    assert!(matches!(hit, BeforeDecision::Allow { .. }));
    let store = Grants::load(&path).expect("load");
    assert_eq!(store.list().len(), 1, "ttl 命中不消费，记录保留");
  }

  // 场景：revoke 后同一调用不再命中。
  #[test]
  fn grants_revoke_removes_effect() {
    let dir = TempDir::new("revoke");
    let path = write_grants(&dir, &[ttl_grant("fs.write", 3600, None)]);
    let store = Grants::load(&path).expect("load");
    let id = store.list()[0].id.clone();
    let mut store = Grants::load(&path).expect("load");
    assert!(store.revoke(&id));
    store.save(&path).expect("save");

    let hit =
      Grants::evaluate_and_consume(&path, "fs.write", None, Grant::unix_now());
    assert!(hit.is_none());
  }

  // 场景：grant 命中不短路用户钩子——用户显式 Deny 仍然拒绝。
  // 预期：GrantHook 注册在前、Deny 钩子在后，执行被拒（tool.denied）。
  #[tokio::test]
  async fn grant_hook_does_not_override_user_deny() {
    use ra_tools::error as tools_error;

    let dir = TempDir::new("deny-wins");
    let path = write_grants(&dir, &[oneshot_grant("counting")]);
    let manager = ToolManager::with_config(ToolManagerConfig::default());
    // 顺序契约：GrantHook 在链首，用户钩子在后。
    manager.register_hook(Arc::new(hook(path)));
    manager.register_hook(Arc::new(DenyHook));
    manager
      .register(Arc::new(CountingTool))
      .expect("register counting tool");

    let err = manager
      .execute(
        &call("counting", json!({ "x": "1" })),
        &ToolContext::detached(),
      )
      .await
      .expect_err("用户 Deny 应优先于 grant");
    assert_eq!(err.code(), tools_error::DENIED);
  }

  /// 恒 Deny 的用户钩子（链上第二个）。
  struct DenyHook;

  #[async_trait::async_trait]
  impl ToolHook for DenyHook {
    async fn before_tool_call(
      &self,
      _call: &ToolCall,
      _ctx: &ToolContext,
    ) -> BeforeDecision {
      BeforeDecision::Deny {
        reason: "policy".into(),
      }
    }

    async fn after_tool_call(
      &self,
      _call: &ToolCall,
      _result: &ToolExecutionResult,
      _ctx: &ToolContext,
    ) -> AfterDecision {
      AfterDecision::Passthrough
    }
  }

  /// 最小可执行测试工具（参数 schema 要求 `x: string`）。
  struct CountingTool;

  #[async_trait::async_trait]
  impl ra_tools::traits::AgentTool for CountingTool {
    fn schema(&self) -> &ToolSchema {
      static SCHEMA: std::sync::OnceLock<ToolSchema> =
        std::sync::OnceLock::new();
      SCHEMA.get_or_init(|| ToolSchema {
        name: "counting".into(),
        description: "test tool".into(),
        input_schema: Schema(json!({
          "type": "object",
          "properties": { "x": { "type": "string" } },
          "required": ["x"],
          "additionalProperties": false
        })),
        constrained_sampling: None,
      })
    }

    fn label(&self) -> &str {
      "Counting"
    }

    async fn execute(
      &self,
      _tool_call_id: &str,
      _args: serde_json::Value,
      _ctx: &ToolContext,
    ) -> RiboResult<ra_tools::types::ToolExecutionResult> {
      Ok(ra_tools::types::ToolExecutionResult {
        content: vec![ToolOutput::Text(TextContent {
          content: "ok".into(),
          signature: None,
        })],
        ..Default::default()
      })
    }
  }

  // 场景：grants add / revoke 产生 grant_change 审计记录（由 CLI 命令
  // 侧调用 AuditLogger；此处只断言 store 操作本身与审计枚举完备性）。
  #[test]
  fn grants_store_roundtrip_preserves_entries() {
    let dir = TempDir::new("roundtrip");
    let path = dir.path().join("grants.toml");
    let mut store = Grants::empty();
    let added = store.add(GrantInput {
      tool: "fs.write".into(),
      scope: GrantScope::Ttl,
      expires_at: Some(Grant::unix_now() + 60),
      session_key: Some("work".into()),
      note: Some("approved by alice".into()),
    });
    store.save(&path).expect("save");
    let loaded = Grants::load(&path).expect("load");
    let list = loaded.list();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].id, added.id);
    assert_eq!(list[0].tool, "fs.write");
    assert_eq!(list[0].scope, GrantScope::Ttl);
    assert_eq!(list[0].session_key.as_deref(), Some("work"));
    assert_eq!(list[0].note.as_deref(), Some("approved by alice"));
  }

  // 场景：未知 scope 条目跳过（枚举冻结，坏数据不炸评估路径）。
  #[test]
  fn grants_unknown_scope_skipped() {
    let dir = TempDir::new("unknown-scope");
    let path = dir.path().join("grants.toml");
    std::fs::write(
      &path,
      "version = 1\n\n[[grants]]\nid = \"g-a\"\ntool = \"fs.write\"\nscope = \"session\"\nsession_key = \"work\"\ncreated_at = 1\n\n[[grants]]\nid = \"g-b\"\ntool = \"fs.edit\"\nscope = \"nonsense\"\ncreated_at = 1\n\n[[grants]]\nid = \"g-c\"\ntool = \"fs.edit\"\nscope = \"ttl\"\ncreated_at = 1\nexpires_at = 9999999999\n",
    )
    .expect("write");
    let store = Grants::load(&path).expect("load");
    let list = store.list();
    // session scope 合法，条目被保留；真正未知的
    // scope（nonsense）跳过
    assert_eq!(list.len(), 2);
    assert_eq!(list[0].id, "g-a");
    assert_eq!(list[0].scope, GrantScope::Session);
    assert_eq!(list[1].id, "g-c");
  }

  // 场景：session scope 命中不消费——同一会话内同类调用重复命中，
  // 记录保留（随会话失效，不做 TTL 判定）。
  #[test]
  fn session_grant_hits_repeatedly_without_consumption() {
    let dir = TempDir::new("session-grant");
    let path = dir.path().join("grants.toml");
    std::fs::write(
      &path,
      "version = 1\n\n[[grants]]\nid = \"g-s\"\ntool = \"fs.write\"\nscope = \"session\"\nsession_key = \"work\"\ncreated_at = 1\n",
    )
    .expect("write");
    // 同一会话两次评估：均命中
    for _ in 0..2 {
      let hit =
        Grants::evaluate_and_consume(&path, "fs.write", Some("work"), 100);
      assert!(hit.is_some(), "session grant must match repeatedly");
    }
    // 其他会话不命中
    assert!(
      Grants::evaluate_and_consume(&path, "fs.write", Some("other"), 100)
        .is_none()
    );
    // 记录未被消费
    assert_eq!(Grants::load(&path).expect("load").list().len(), 1);
  }

  // 场景：启动清理删除全部 session 记录。
  // 预期：session 条目移除（写审计，此处无 logger 不落审计），
  // oneshot / ttl 保留。
  #[test]
  fn startup_cleanup_removes_all_session_grants() {
    let dir = TempDir::new("startup-cleanup");
    let path = dir.path().join("grants.toml");
    std::fs::write(
      &path,
      "version = 1\n\n[[grants]]\nid = \"g-s1\"\ntool = \"fs.write\"\nscope = \"session\"\nsession_key = \"work\"\ncreated_at = 1\n\n[[grants]]\nid = \"g-s2\"\ntool = \"fs.edit\"\nscope = \"session\"\nsession_key = \"other\"\ncreated_at = 1\n\n[[grants]]\nid = \"g-o\"\ntool = \"fs.read\"\nscope = \"oneshot\"\ncreated_at = 1\n",
    )
    .expect("write");
    let handle = GrantsHandle::new(path.clone(), None);
    assert_eq!(handle.cleanup_startup_session_grants(), 2);
    let list = Grants::load(&path).expect("load").list();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].id, "g-o");
    // 二次清理无残留
    assert_eq!(handle.cleanup_startup_session_grants(), 0);
  }

  // 场景：进程内添加 session grant + 会话关闭清理。
  // 预期：add_grant_inprocess 写入成功（评估命中）；按会话键清理
  // 只删本会话条目。
  #[test]
  fn inprocess_add_and_session_close_cleanup() {
    let dir = TempDir::new("inprocess-add");
    let path = dir.path().join("grants.toml");
    let handle = GrantsHandle::new(path.clone(), None);
    let record = handle
      .add_grant_inprocess(
        &ra_tools::approval::GrantSpec {
          kind: ra_tools::approval::GrantSpecKind::Session,
          tool: "fs.write".to_string(),
          note: Some("审批批准".to_string()),
        },
        "work",
      )
      .expect("add in-process");
    assert_eq!(record.scope, GrantScope::Session);
    // 命中
    assert!(
      Grants::evaluate_and_consume(&path, "fs.write", Some("work"), 100)
        .is_some()
    );
    // 会话关闭清理：只删本会话
    assert_eq!(handle.remove_session_grants("work"), 1);
    assert!(
      Grants::evaluate_and_consume(&path, "fs.write", Some("work"), 100)
        .is_none()
    );
    // 再清理无残留
    assert_eq!(handle.remove_session_grants("work"), 0);
  }
}
