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

mod extractor;
mod llm_extractor;
mod projection;

pub use self::extractor::RuleExtractor;
pub(crate) use self::extractor::user_text;
pub use self::llm_extractor::LlmExtractor;
pub use self::projection::project_run;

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

const DOMAIN: &str = "memory";
const CODE_IO: &str = "io_failed";
const CODE_INVALID: &str = "invalid_record";
const CODE_ORDINAL: &str = "ordinal_overflow";
const CODE_LOCK: &str = "lock_poisoned";

/// 单条消息允许产出的最大记录数；`record_index >= 该值` 视为越界。
pub const MAX_RECORDS_PER_MESSAGE: usize = 1000;

/// 注入 query 的最大字符数：长代码 / 长文档会稀释关键词
/// 命中率，检索前先按字符边界截断。
pub const MAX_QUERY_CHARS: usize = 200;

fn plain_error(code: &'static str, message: impl Into<String>) -> RiboError {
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
fn truncate_chars(text: &str, max_chars: usize) -> String {
  if max_chars == 0 {
    return text.to_string();
  }
  match text.char_indices().nth(max_chars) {
    Some((index, _)) => text[..index].to_string(),
    None => text.to_string(),
  }
}

fn io_error(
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
  root: PathBuf,
  /// 按会话索引，供 `MemoryScope::Only` 使用。
  by_session: DashMap<String, Vec<MemoryRecord>>,
  /// 跨会话检索用的全量索引。
  all: RwLock<Vec<MemoryRecord>>,
  /// 全量 cursor 映射的内存镜像；磁盘上仍是单一 `cursor.json`。
  cursors: DashMap<String, MemoryCursor>,
  /// `cursor.json` 读-修改-写的全局锁（与按会话的投影串行化无关）。
  cursor_write_lock: Mutex<()>,
  #[cfg(test)]
  fail_writes: std::sync::atomic::AtomicBool,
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

  fn load_records(&self) -> RiboResult<()> {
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

  fn load_cursors(&self) -> RiboResult<()> {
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
  fn replace_indexed(&self, record: MemoryRecord) -> RiboResult<()> {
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

  async fn write_cursor_file(&self) -> RiboResult<()> {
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

#[async_trait]
impl MemoryStore for FileMemoryStore {
  async fn upsert(&self, records: Vec<MemoryRecord>) -> RiboResult<()> {
    if records.is_empty() {
      return Ok(());
    }
    #[cfg(test)]
    {
      if self.fail_writes.load(std::sync::atomic::Ordering::Relaxed) {
        return Err(plain_error(CODE_IO, "simulated write failure"));
      }
    }

    let mut payload = String::new();
    for record in &records {
      payload.push_str(&serde_json::to_string(record).map_err(|err| {
        io_error(CODE_INVALID, "serialize memory record", err)
      })?);
      payload.push('\n');
    }
    fs::create_dir_all(&self.root)
      .await
      .map_err(|err| io_error(CODE_IO, "create memory directory", err))?;
    let path = self.root.join("records.jsonl");
    let mut file = OpenOptions::new()
      .create(true)
      .append(true)
      .open(&path)
      .await
      .map_err(|err| io_error(CODE_IO, "open records file", err))?;
    file
      .write_all(payload.as_bytes())
      .await
      .map_err(|err| io_error(CODE_IO, "write records file", err))?;
    file
      .sync_all()
      .await
      .map_err(|err| io_error(CODE_IO, "sync records file", err))?;
    drop(file);

    for record in records {
      self.replace_indexed(record)?;
    }
    Ok(())
  }

  async fn search(
    &self,
    query: &MemoryQuery<'_>,
  ) -> RiboResult<Vec<MemoryHit>> {
    let tokens = query_tokens(query.text);
    if tokens.is_empty() {
      return Ok(Vec::new());
    }
    let selected: Vec<MemoryRecord> = match query.session_scope {
      MemoryScope::All => self
        .all
        .read()
        .map_err(|_| plain_error(CODE_LOCK, "memory index lock poisoned"))?
        .clone(),
      MemoryScope::Only(key) => self
        .by_session
        .get(key)
        .map(|entries| (*entries.value()).clone())
        .unwrap_or_default(),
    };
    let now_secs = now_ms() / 1000;
    let mut hits = Vec::new();
    for record in selected {
      if !query.kinds.is_empty() && !query.kinds.contains(&record.kind) {
        continue;
      }
      let score = score_record(&record, &tokens, now_secs);
      if score >= query.min_score {
        hits.push(MemoryHit { record, score });
      }
    }
    hits.sort_by(|left, right| {
      right
        .score
        .total_cmp(&left.score)
        .then_with(|| right.record.created_at.cmp(&left.record.created_at))
        .then_with(|| left.record.id.cmp(&right.record.id))
    });
    hits.truncate(query.limit);
    Ok(hits)
  }

  async fn last_projected(
    &self,
    session_key: &str,
  ) -> RiboResult<Option<MemoryCursor>> {
    let _guard = self.cursor_write_lock.lock().await;
    Ok(
      self
        .cursors
        .get(session_key)
        .map(|cursor| (*cursor.value()).clone()),
    )
  }

  async fn mark_projected(
    &self,
    session_key: &str,
    run_id: &str,
    line: usize,
  ) -> RiboResult<()> {
    let _guard = self.cursor_write_lock.lock().await;
    let previous = self
      .cursors
      .get(session_key)
      .map(|cursor| (*cursor.value()).clone());
    self.cursors.insert(
      session_key.to_string(),
      MemoryCursor {
        run_id: run_id.to_string(),
        line,
      },
    );
    if let Err(err) = self.write_cursor_file().await {
      match previous {
        Some(old) => {
          self.cursors.insert(session_key.to_string(), old);
        }
        None => {
          self.cursors.remove(session_key);
        }
      }
      return Err(err);
    }
    Ok(())
  }
}

fn is_cjk(ch: char) -> bool {
  matches!(ch, '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}')
}

fn push_token(tokens: &mut Vec<String>, token: String) {
  if !token.is_empty() && !tokens.contains(&token) {
    tokens.push(token);
  }
}

fn flush_word(word: &mut String, tokens: &mut Vec<String>) {
  if !word.is_empty() {
    push_token(tokens, word.to_lowercase());
    word.clear();
  }
}

/// 查询分词：ASCII 词整体保留，中文连续段取相邻二元组（单字段保留单字）。
fn query_tokens(text: &str) -> Vec<String> {
  let chars: Vec<char> = text.chars().collect();
  let mut tokens = Vec::new();
  let mut word = String::new();
  let mut index = 0;
  while index < chars.len() {
    let ch = chars[index];
    if ch.is_ascii_alphanumeric() {
      word.push(ch);
      index += 1;
      continue;
    }
    flush_word(&mut word, &mut tokens);
    if is_cjk(ch) {
      let start = index;
      while index < chars.len() && is_cjk(chars[index]) {
        index += 1;
      }
      let run = &chars[start..index];
      if run.len() == 1 {
        push_token(&mut tokens, run[0].to_string());
      } else {
        for pair in run.windows(2) {
          push_token(&mut tokens, pair.iter().collect());
        }
      }
      continue;
    }
    index += 1;
  }
  flush_word(&mut word, &mut tokens);
  tokens
}

fn score_record(
  record: &MemoryRecord,
  tokens: &[String],
  now_secs: i64,
) -> f32 {
  let mut haystack = record.content.to_lowercase();
  for tag in &record.tags {
    haystack.push(' ');
    haystack.push_str(&tag.to_lowercase());
  }
  let hits = tokens
    .iter()
    .filter(|token| haystack.contains(token.as_str()))
    .count();
  let keyword_hit = hits as f32 / tokens.len() as f32;
  let tag_hit = if record.tags.is_empty() {
    0.0
  } else {
    let matched = record
      .tags
      .iter()
      .filter(|tag| {
        let tag = tag.to_lowercase();
        tokens.iter().any(|token| {
          tag.contains(token.as_str()) || token.contains(tag.as_str())
        })
      })
      .count();
    matched as f32 / record.tags.len() as f32
  };
  let importance = record.importance.clamp(0.0, 1.0);
  let age_days = ((now_secs - record.created_at).max(0) / 86400) as f32;
  let age_factor = (age_days / 30.0).min(1.0);
  // 时间衰减项可独立超过关键词 / 重要度之和（如零命中且 importance < 0.5
  // 的 30 天以上记录），下限钳制保证评分非负，避免 `min_score` 语义被负值干扰。
  (keyword_hit * 0.5 + tag_hit * 0.3 + importance * 0.2 - age_factor * 0.1)
    .max(0.0)
}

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
