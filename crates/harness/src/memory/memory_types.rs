use super::*;

pub use self::extractor::RuleExtractor;
pub(crate) use self::extractor::user_text;
pub use self::llm_extractor::LlmExtractor;
pub use self::projection::project_run;

pub(crate) const DOMAIN: &str = "memory";
pub(crate) const CODE_IO: &str = "io_failed";
pub(crate) const CODE_INVALID: &str = "invalid_record";
pub(crate) const CODE_ORDINAL: &str = "ordinal_overflow";
pub(crate) const CODE_LOCK: &str = "lock_poisoned";

/// 单条消息允许产出的最大记录数；`record_index >= 该值` 视为越界。
pub const MAX_RECORDS_PER_MESSAGE: usize = 1000;

/// 注入 query 的最大字符数：长代码 / 长文档会稀释关键词
/// 命中率，检索前先按字符边界截断。
pub const MAX_QUERY_CHARS: usize = 200;

pub(crate) fn plain_error(
  code: &'static str,
  message: impl Into<String>,
) -> RiboError {
  RiboError::new(DOMAIN, code, message)
}

/// 按字符边界截断 query 到 [`MAX_QUERY_CHARS`]。
pub fn truncate_query(text: &str) -> &str {
  match text.char_indices().nth(MAX_QUERY_CHARS) {
    Some((index, _)) => &text[..index],
    None => text,
  }
}

/// 把命中项格式化为系统提示的 `<long-term-memory>` 段。
///
/// 每条一行 `[kind] content`，`content` 经 `escape_xml` 转义；整段按
/// 字符边界截断到 `max_chars`。无命中或截断后为空返回 `None`（不产段）。
pub fn format_memory_section(
  hits: &[MemoryHit],
  max_chars: usize,
) -> Option<String> {
  if hits.is_empty() {
    return None;
  }
  let lines: Vec<String> = hits
    .iter()
    .map(|hit| {
      let kind = match hit.record.kind {
        MemoryKind::Episodic => "episodic",
        MemoryKind::Semantic => "semantic",
      };
      format!("[{}] {}", kind, escape_xml(hit.record.content.trim()))
    })
    .collect();
  let body = truncate_chars(&lines.join("\n"), max_chars);
  if body.trim().is_empty() {
    return None;
  }
  Some(format!("<long-term-memory>\n{body}\n</long-term-memory>"))
}

/// 按字符边界截断（`max_chars = 0` 视为不限制）。
pub(crate) fn truncate_chars(text: &str, max_chars: usize) -> String {
  if max_chars == 0 {
    return text.to_string();
  }
  match text.char_indices().nth(max_chars) {
    Some((index, _)) => text[..index].to_string(),
    None => text.to_string(),
  }
}

pub(crate) fn io_error(
  code: &'static str,
  message: impl Into<String>,
  source: impl std::error::Error + Send + Sync + 'static,
) -> RiboError {
  RiboError::new(DOMAIN, code, message).with_source(source)
}

/// 记忆类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MemoryKind {
  /// 情景记忆：保留来源会话上下文。
  Episodic,
  /// 语义记忆：可跨会话全局命中的事实。
  Semantic,
}

/// 一条长期记忆。不复用 `Message`，避免污染模型载荷。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemoryRecord {
  /// 确定性 id：`blake3(session_key \0 run_id \0 ordinal)` 前 8 字节的 hex。
  pub id: String,
  /// `message_index * 1000 + record_index`；落盘保留，供 `created_at` 回填与诊断。
  pub ordinal: usize,
  /// 记忆类型（情节 / 语义）。
  pub kind: MemoryKind,
  /// 来源会话；`MemoryScope::Only` 按此过滤。
  pub session_key: String,
  /// 提取出的摘要 / 事实文本。
  pub content: String,
  /// 关键词标签，供规则检索命中。
  pub tags: Vec<String>,
  /// 来源回合，可追溯。
  pub source_run_id: String,
  /// 来源消息时间戳（Unix 秒）；提取器填 0 占位，投影器按 `ordinal / 1000`
  /// 反查 `WriteBody::Message.ts` 覆盖。
  pub created_at: i64,
  /// 0..1，打分权重。
  pub importance: f32,
}

/// 检索作用域。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryScope<'a> {
  /// 仅检索指定会话。
  Only(&'a str),
  /// 跨会话全局检索。
  All,
}

/// 检索条件。
#[derive(Debug, Clone, Copy)]
pub struct MemoryQuery<'a> {
  /// 本轮输入（或最近一条用户消息），注入路径会先截断到 200 字符。
  pub text: &'a str,
  /// 类型过滤；空切片表示不过滤。
  pub kinds: &'a [MemoryKind],
  /// 会话作用域（单会话 / 全局）。
  pub session_scope: MemoryScope<'a>,
  /// 返回条数上限。
  pub limit: usize,
  /// 打分阈值，低于该值的命中被丢弃。
  pub min_score: f32,
}

/// 命中项 = 记录 + 打分明细。
#[derive(Debug, Clone, PartialEq)]
pub struct MemoryHit {
  /// 命中的记忆记录。
  pub record: MemoryRecord,
  /// 打分（0..1，越高越相关）。
  pub score: f32,
}

/// 投影水位：`run_id` 是幂等身份，`line` 是唯一的续投排序键。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryCursor {
  /// 已投影到的回合 id（幂等身份）。
  pub run_id: String,
  /// `run_end` 记录的 1-based JSONL 行号；旧格式缺省 0 表示从头扫。
  #[serde(default)]
  pub line: usize,
}

/// 配置。`enabled` 默认关闭——注入改变模型输入，属高影响行为。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemoryConfig {
  /// 是否启用记忆注入（改变模型输入，默认关闭）。
  pub enabled: bool,
  /// 注入条数上限。
  pub max_items: usize,
  /// 注入文本总字符上限。
  pub max_chars: usize,
  /// 注入打分阈值（低于丢弃）。
  pub min_score: f32,
}

impl Default for MemoryConfig {
  fn default() -> Self {
    Self {
      enabled: false,
      max_items: 5,
      max_chars: 1024,
      min_score: 0.3,
    }
  }
}

/// 由消息位置与消息内序号派生 `ordinal`。
///
/// 单条消息产出 `record_index >= 1000` 时返回 `ordinal_overflow`，避免
/// 越界到下一个 `message_index` 的区间造成 id 冲突。
pub fn memory_ordinal(
  message_index: usize,
  record_index: usize,
) -> RiboResult<usize> {
  if record_index >= MAX_RECORDS_PER_MESSAGE {
    return Err(plain_error(
      CODE_ORDINAL,
      format!("record index {record_index} exceeds {MAX_RECORDS_PER_MESSAGE}"),
    ));
  }
  message_index
    .checked_mul(MAX_RECORDS_PER_MESSAGE)
    .and_then(|value| value.checked_add(record_index))
    .ok_or_else(|| plain_error(CODE_ORDINAL, "ordinal overflowed usize"))
}

/// 确定性记录 id：`session_key \0 run_id \0 ordinal` 的 blake3 前 8 字节 hex。
pub fn memory_record_id(
  session_key: &str,
  run_id: &str,
  ordinal: usize,
) -> String {
  let mut hasher = blake3::Hasher::new();
  hasher.update(session_key.as_bytes());
  hasher.update(&[0]);
  hasher.update(run_id.as_bytes());
  hasher.update(&[0]);
  hasher.update(ordinal.to_string().as_bytes());
  hasher
    .finalize()
    .as_bytes()
    .iter()
    .take(8)
    .map(|byte| format!("{byte:02x}"))
    .collect()
}

/// 记忆提取器。签名不含时间戳：提取器把
/// `created_at` 填 0 占位，由投影器统一回填。
#[async_trait]
pub trait MemoryExtractor: Send + Sync {
  /// 从本回合用户消息中提取记忆记录；失败由调用方降级处理。
  ///
  /// # Errors
  ///
  /// 提取流程内部错误（如模型调用失败）时返回错误；调用方
  /// 保留水位、下次重试，不阻断用户回合。
  async fn extract(
    &self,
    session_key: &str,
    run_id: &str,
    messages: &[Message],
  ) -> RiboResult<Vec<MemoryRecord>>;
}

/// 跨会话长期记忆存储：日志投影的唯一写入方与检索入口。
#[async_trait]
pub trait MemoryStore: Send + Sync {
  /// 幂等写入：按 `record.id` 覆盖，整批原子落盘。
  async fn upsert(&self, records: Vec<MemoryRecord>) -> RiboResult<()>;
  /// 检索：按 query 过滤 + 打分，降序返回至多 `limit` 条。
  async fn search(&self, query: &MemoryQuery<'_>)
  -> RiboResult<Vec<MemoryHit>>;
  /// 读水位；`None` 表示该会话尚未投影。
  async fn last_projected(
    &self,
    session_key: &str,
  ) -> RiboResult<Option<MemoryCursor>>;
  /// 推进水位；仅在上游 `upsert` 成功后调用。
  async fn mark_projected(
    &self,
    session_key: &str,
    run_id: &str,
    line: usize,
  ) -> RiboResult<()>;
}

/// JSONL 文件 + 内存索引实现。
pub struct FileMemoryStore {
  pub(crate) root: PathBuf,
  /// 按会话索引，供 `MemoryScope::Only` 使用。
  pub(crate) by_session: DashMap<String, Vec<MemoryRecord>>,
  /// 跨会话检索用的全量索引。
  pub(crate) all: RwLock<Vec<MemoryRecord>>,
  /// 全量 cursor 映射的内存镜像；磁盘上仍是单一 `cursor.json`。
  pub(crate) cursors: DashMap<String, MemoryCursor>,
  /// `cursor.json` 读-修改-写的全局锁（与按会话的投影串行化无关）。
  pub(crate) cursor_write_lock: Mutex<()>,
  #[cfg(test)]
  pub(crate) fail_writes: std::sync::atomic::AtomicBool,
}

impl FileMemoryStore {
  /// 打开存储目录；目录不存在时不创建，首次写入时再建。
  pub fn new(root: impl Into<PathBuf>) -> RiboResult<Self> {
    let store = Self {
      root: root.into(),
      by_session: DashMap::new(),
      all: RwLock::new(Vec::new()),
      cursors: DashMap::new(),
      cursor_write_lock: Mutex::new(()),
      #[cfg(test)]
      fail_writes: std::sync::atomic::AtomicBool::new(false),
    };
    store.load_records()?;
    store.load_cursors()?;
    Ok(store)
  }

  /// 仅供单测注入写失败，验证「整批不落盘 + 内存索引不变」。
  #[cfg(test)]
  pub fn set_fail_writes(&self, fail: bool) {
    self
      .fail_writes
      .store(fail, std::sync::atomic::Ordering::Relaxed);
  }

  pub(crate) fn load_records(&self) -> RiboResult<()> {
    let path = self.root.join("records.jsonl");
    let text = match std::fs::read_to_string(&path) {
      Ok(text) => text,
      Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
      Err(err) => {
        return Err(io_error(CODE_IO, format!("read {}", path.display()), err));
      }
    };
    for (index, line) in text.lines().enumerate() {
      if line.trim().is_empty() {
        continue;
      }
      match serde_json::from_str::<MemoryRecord>(line) {
        Ok(record) => self.replace_indexed(record)?,
        Err(err) => tracing::warn!(
          line = index + 1,
          error = %err,
          "skip corrupt memory record"
        ),
      }
    }
    Ok(())
  }

  pub(crate) fn load_cursors(&self) -> RiboResult<()> {
    let path = self.root.join("cursor.json");
    let text = match std::fs::read_to_string(&path) {
      Ok(text) => text,
      Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
      Err(err) => {
        return Err(io_error(CODE_IO, format!("read {}", path.display()), err));
      }
    };
    match serde_json::from_str::<HashMap<String, MemoryCursor>>(&text) {
      Ok(cursors) => {
        for (key, cursor) in cursors {
          self.cursors.insert(key, cursor);
        }
      }
      Err(err) => {
        tracing::warn!(error = %err, "skip corrupt memory cursor file")
      }
    }
    Ok(())
  }

  /// 按 id 覆盖内存索引：旧记录先从会话索引与全量索引移除，再插入新记录。
  pub(crate) fn replace_indexed(&self, record: MemoryRecord) -> RiboResult<()> {
    let mut all = self
      .all
      .write()
      .map_err(|_| plain_error(CODE_LOCK, "memory index lock poisoned"))?;
    if let Some(position) = all.iter().position(|old| old.id == record.id) {
      let old = all.remove(position);
      if let Some(mut entries) = self.by_session.get_mut(&old.session_key) {
        entries.retain(|item| item.id != record.id);
      }
    }
    all.push(record.clone());
    self
      .by_session
      .entry(record.session_key.clone())
      .or_default()
      .push(record);
    Ok(())
  }

  pub(crate) async fn write_cursor_file(&self) -> RiboResult<()> {
    let snapshot: HashMap<String, MemoryCursor> = self
      .cursors
      .iter()
      .map(|entry| ((*entry.key()).clone(), (*entry.value()).clone()))
      .collect();
    let payload = serde_json::to_string_pretty(&snapshot)
      .map_err(|err| io_error(CODE_INVALID, "serialize memory cursor", err))?;
    fs::create_dir_all(&self.root)
      .await
      .map_err(|err| io_error(CODE_IO, "create memory directory", err))?;
    let temporary = self.root.join("cursor.json.tmp");
    let target = self.root.join("cursor.json");
    let mut file = OpenOptions::new()
      .create(true)
      .truncate(true)
      .write(true)
      .open(&temporary)
      .await
      .map_err(|err| io_error(CODE_IO, "open cursor temp file", err))?;
    file
      .write_all(payload.as_bytes())
      .await
      .map_err(|err| io_error(CODE_IO, "write cursor temp file", err))?;
    file
      .sync_all()
      .await
      .map_err(|err| io_error(CODE_IO, "sync cursor temp file", err))?;
    drop(file);
    fs::rename(&temporary, &target)
      .await
      .map_err(|err| io_error(CODE_IO, "rename cursor file", err))?;
    Ok(())
  }
}
