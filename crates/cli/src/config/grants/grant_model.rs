use super::*;

/// 授权记录 schema 版本。
pub const SCHEMA_VERSION: i64 = 1;
/// 授权文件名（`<global 根>/grants.toml`，独立于 trust 语义）。
pub const GRANTS_FILE_NAME: &str = "grants.toml";
pub(crate) const DOMAIN: &str = "config";

pub(crate) fn grants_error(
  code: &'static str,
  message: impl Into<String>,
) -> RiboError {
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
  pub(crate) fn as_str(self) -> &'static str {
    match self {
      Self::Oneshot => "oneshot",
      Self::Ttl => "ttl",
      Self::Session => "session",
    }
  }

  pub(crate) fn parse(raw: &str) -> Option<Self> {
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
  pub(crate) fn unix_now() -> i64 {
    jiff::Timestamp::now().as_second()
  }

  /// 是否命中指定调用（工具精确匹配 + 会话过滤 + 未过期）。
  ///
  /// session scope 要求条目与调用的会话键精确一致（规范化键）；无
  /// 过期判定（随会话失效）。
  pub(crate) fn matches(
    &self,
    tool: &str,
    session_key: Option<&str>,
    now: i64,
  ) -> bool {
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
  pub(crate) doc: DocumentMut,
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
  pub(crate) fn load_quiet(path: &Path) -> Self {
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

  pub(crate) fn ensure_grants_array(
    &mut self,
  ) -> &mut toml_edit::ArrayOfTables {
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

  pub(crate) fn grants_array(&self) -> Option<&toml_edit::ArrayOfTables> {
    self.doc.get("grants")?.as_array_of_tables()
  }

  pub(crate) fn grants_array_mut(
    &mut self,
  ) -> Option<&mut toml_edit::ArrayOfTables> {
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
pub(crate) fn parse_grant_table(table: &Table) -> Option<Grant> {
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

pub(crate) fn get_string(table: &Table, key: &str) -> Option<String> {
  table
    .get(key)
    .and_then(Item::as_value)
    .and_then(Value::as_str)
    .map(str::to_owned)
}

pub(crate) fn insert_string(table: &mut Table, key: &str, value: &str) {
  let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
  insert_raw(table, key, &format!("\"{escaped}\""));
}

pub(crate) fn insert_int(table: &mut Table, key: &str, value: i64) {
  insert_raw(table, key, &value.to_string());
}

pub(crate) fn insert_raw(table: &mut Table, key: &str, raw: &str) {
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
  pub(crate) handle: GrantsHandle,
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
  pub(crate) path: PathBuf,
  pub(crate) audit: Option<Arc<AuditLogger>>,
  pub(crate) lock: Arc<Mutex<()>>,
}
