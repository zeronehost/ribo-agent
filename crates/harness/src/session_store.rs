//! JSONL 会话存储：追加写、回放、键编码与逐键写锁。

use std::{
  collections::{HashMap, HashSet, hash_map::DefaultHasher},
  hash::{Hash, Hasher},
  path::PathBuf,
  sync::Arc,
  sync::atomic::{AtomicU64, Ordering},
};

use dashmap::DashMap;
use ra_agent::error::{context_build_error, session_create_failed};
use ra_core::{error::RiboResult, message::Message, utils::time::now_ms};
use serde::{Deserialize, Serialize};

use crate::compaction_state::CompactionCache;
use tokio::{
  fs::{self, OpenOptions},
  io::AsyncWriteExt,
  sync::Mutex,
};

/// JSONL 记录版本号。
const RECORD_VERSION: u32 = 1;

/// 进程内记录序号：与时间戳一起构成记录 `id`（28 号 §4.6 约束 3，
/// 不引入 uuid 依赖；跨重启冲突概率极低，严格去重由 Phase 2 的
/// `run_id` 方案承担）。
static RECORD_SEQ: AtomicU64 = AtomicU64::new(0);

/// 生成 JSONL 消息记录的 `id`：`m{ts:x}-{seq:x}`，进程内唯一。
fn next_record_id(ts: i64) -> String {
  let seq = RECORD_SEQ.fetch_add(1, Ordering::Relaxed);
  format!("m{ts:x}-{seq:x}")
}

/// 快照记录的固定 `run_id`（44 号）：快照不属于任何回合，仅作溯源标记。
/// 回放 / 投影按 `type` 过滤，该值不参与任何回合语义。
const SNAPSHOT_RUN_ID: &str = "snapshot";

/// 编码后文件名的最大字符数（超过则截断并追加摘要后缀）。
const MAX_ENCODED_LEN: usize = 120;

/// JSONL 会话存储。
pub struct JsonlSessionStore {
  /// 会话文件目录（`data_dir/sessions`）。
  root: PathBuf,
  /// 逐键写锁：同键 append / delete 串行化。
  locks: DashMap<String, Arc<Mutex<()>>>,
}

/// 一次回放的结果。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SessionReplay {
  /// 按时间顺序排列的消息。
  pub messages: Vec<Message>,
  /// 破损行 / 未知版本 / 未知记录类型的诊断。
  pub diagnostics: Vec<ReplayDiagnostic>,
  /// 最后一条有效的摘要旁路记录：不进 `messages`，不决定读取起点。
  pub compaction: Option<CompactionCache>,
}

/// 消息节点（28 号 §5.2 分支拓扑入口）。
///
/// `load` 默认从「当前活跃叶节点」（文件中最后一条 message 记录）沿
/// `parent_id` 回溯构建转录；`load_leaf` 可读取任意历史节点路径。
#[derive(Debug, Clone, PartialEq)]
pub struct MessageNode {
  /// 记录 id；旧文件无 `id` 字段时按行号合成 `legacy-{line}`。
  pub id: String,
  /// 父节点 id；`None` 表示根。旧记录无 `parent_id` 字段时按文件序
  /// 解析为前一条消息（线性尾部），维持既有回放语义。
  pub parent_id: Option<String>,
  /// 记录所在行号（从 1 起始）。
  pub line: usize,
  /// 消息本体。
  pub message: Message,
}

/// 命名快照记录（44 号）：`type=snapshot` 行的读侧投影。
///
/// 快照只是给某个节点起名字的标签：不进转录、不决定读取起点，
/// 回滚解析与 `/snapshots` 列表展示用。`line` 按文件序递增，
/// 同名快照取最后一条为最新。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSnapshot {
  /// 记录所在行号（从 1 起始）。
  pub line: usize,
  /// 快照名（允许重名，后者覆盖展示）。
  pub name: String,
  /// 指向的节点 id。
  pub node_id: String,
  /// 打标时间（Unix 毫秒）。
  pub ts: i64,
  /// 固定为 `snapshot` 的溯源标记。
  pub run_id: String,
}

/// 长期记忆投影器读取的单条会话记录（33 号 §6.2）。
///
/// `line` 是 1-based 物理行号，是续投 / 排序的唯一键；不复用
/// [`MessageNode`]，因为投影还需要 `ts` 与 `run_end` 行号。
#[derive(Debug, Clone, PartialEq)]
pub struct ProjectionRecord {
  pub line: usize,
  pub run_id: String,
  pub body: ProjectionBody,
}

/// 投影器关心的记录载荷（与 [`WriteBody`] 字段一一对应）。
#[derive(Debug, Clone, PartialEq)]
pub enum ProjectionBody {
  /// 权威消息；`ts` 为 Unix 毫秒（`created_at` 回填时转秒）。
  Message { ts: i64, message: Box<Message> },
  /// 软阈值兜底快照：仅在该 run 无任何 `message` 时才参与投影。
  Partial { ts: i64, messages: Vec<Message> },
  /// 回合闭合标记；`ts` 只作诊断，不参与续投排序。
  RunEnd { ts: i64 },
}

/// `load` 逐行解析的中间产物（不对外暴露）。
#[derive(Default)]
struct ReplayCollection {
  /// 全部消息节点（含旁路分支），按文件序。
  nodes: Vec<MessageNode>,
  /// 产出过 message 记录的 run_id 集合（用于 partial 与 message 优先判定）。
  message_run_ids: HashSet<String>,
  /// 每回合最后一个 partial 快照。
  partials: Vec<(usize, String, Vec<Message>)>,
  /// run_end 闭合标记集合。
  completed_runs: HashSet<String>,
  /// 命名快照记录（44 号）：不参与转录回放，仅供
  /// [`list_snapshots`](JsonlSessionStore::list_snapshots) 检索。
  snapshots: Vec<SessionSnapshot>,
  diagnostics: Vec<ReplayDiagnostic>,
  compaction: Option<CompactionCache>,
  torn_tail: bool,
}

/// 单条回放诊断。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplayDiagnostic {
  /// 从 1 起始的行号。
  pub line: usize,
  /// 诊断码。
  pub code: ReplayDiagnosticCode,
}

/// 回放诊断码。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplayDiagnosticCode {
  /// 文件末尾的半行（进程被杀 / 断电导致）。
  TornTail,
  /// 非末行的解析失败（手工编辑损坏，或与 append 并发读取时的跨批次半行）。
  CorruptLine,
  /// `type` 字段不在 `meta` / `message` / `compaction` / `partial` /
  /// `run_end` 之中。
  UnknownRecordType,
  /// 版本号高于当前支持版本，按 v1 尽力回放。
  UnsupportedVersion,
  /// `compaction` 摘要记录损坏 / 字段缺失（忽略记录，不中断回放）。
  StaleCompaction,
  /// 存在异常中断（OOM / SIGKILL / 断电）的未闭合回合：无任何
  /// `message` 记录，转录以 `partial` 兜底快照恢复（28 号 §4.5）。
  InterruptedRunRecovered,
  /// `parent_id` 指向不存在的节点（28 号 §5.2）；该节点按根处理，
  /// 回溯路径止于此处。
  DanglingParent,
}

impl JsonlSessionStore {
  /// 以会话文件目录创建存储（目录在首次写入时创建）。
  pub fn new(root: impl Into<PathBuf>) -> Self {
    Self {
      root: root.into(),
      locks: DashMap::new(),
    }
  }

  /// 追加一批消息（回合级原子写），每条记录携带本回合 `run_id`。
  ///
  /// 线性追加（28 号 Phase 1 语义）：`parent_id` 均为 `null`，回放时
  /// 按文件序解析为前一条消息的子节点。分支写入用
  /// [`append_with_parent`](Self::append_with_parent)。
  ///
  /// # Errors
  ///
  /// 目录创建 / 序列化 / 写入失败 → `agent.session_create_failed`。
  pub async fn append(
    &self,
    key: &str,
    run_id: &str,
    messages: &[Message],
  ) -> RiboResult<()> {
    self.append_with_parent(key, run_id, None, messages).await
  }

  /// 追加一批消息并挂接到指定父节点（28 号 §5.2 分支写入）。
  ///
  /// `parent_id = None` 等价于 [`append`](Self::append)（线性尾部）；
  /// `Some(id)` 时本批**第一条**消息挂到该历史节点，批内后续消息依次
  /// 挂到前一条新消息，形成从分支点出发的完整路径。旧分支记录不删除，
  /// 冷启动 `load` 默认沿最后一条消息（活跃叶）回溯。
  ///
  /// 不校验 `parent_id` 是否存在：回放侧对悬空父节点记
  /// [`DanglingParent`](ReplayDiagnosticCode::DanglingParent) 诊断并按根处理。
  ///
  /// # Errors
  ///
  /// 目录创建 / 序列化 / 写入失败 → `agent.session_create_failed`。
  pub async fn append_with_parent(
    &self,
    key: &str,
    run_id: &str,
    parent_id: Option<&str>,
    messages: &[Message],
  ) -> RiboResult<()> {
    // 空批次不产生 IO，也不创建文件
    if messages.is_empty() {
      return Ok(());
    }

    // 键编码与路径解析
    let encoded = SessionKeyCodec::encode(key)?;
    let path = self.root.join(format!("{encoded}.jsonl"));

    // 逐键写锁（同键写入绝不并发）
    let lock = self.write_lock(&encoded);
    let _guard = lock.lock().await;

    // 一次组装、一次追加
    fs::create_dir_all(&self.root).await.map_err(|err| {
      session_create_failed(key, format!("create sessions dir: {err}"))
    })?;

    // 先打开再判断是否需要 meta 首行：以「文件当前长度」为准，
    // 不用 `try_exists` 预判（预判与写入之间存在竞态窗口）。
    let mut file = OpenOptions::new()
      .create(true)
      .append(true)
      .open(&path)
      .await
      .map_err(|err| {
        session_create_failed(key, format!("open session file: {err}"))
      })?;
    let created = file
      .metadata()
      .await
      .map(|meta| meta.len() == 0)
      .unwrap_or(false);

    // 单次 write_all 尽量压低「写入一半」的窗口，但不承诺单系统调用
    // （write_all 内部可能多次 write）；并发 load 读到跨批次半行时由
    // load 的 CorruptLine 诊断兜底，重新 load 可自愈。
    let mut buffer = String::new();
    if created {
      buffer.push_str(&self.render_meta(key)?);
    }
    let ts = now_ms();
    let mut current_parent = parent_id.map(str::to_string);
    for message in messages {
      let id = next_record_id(ts);
      let record = WriteRecord {
        v: RECORD_VERSION,
        body: WriteBody::Message {
          ts,
          id: id.clone(),
          run_id,
          parent_id: current_parent.as_deref(),
          message,
        },
      };
      let line = serde_json::to_string(&record).map_err(|err| {
        session_create_failed(key, format!("serialize message record: {err}"))
      })?;
      buffer.push_str(&line);
      buffer.push('\n');
      // 批内链式衔接：后续消息挂到刚写入的新节点
      current_parent = Some(id);
    }

    file.write_all(buffer.as_bytes()).await.map_err(|err| {
      session_create_failed(key, format!("append session file: {err}"))
    })?;
    // 写时强同步（28 号 §4.4）：正常转录与 compaction 同等耐久性，
    // 进程崩溃 / 断电时已写入的回合产出不丢。LLM 单轮数十秒，
    // 几毫秒刷盘成本可忽略。
    file.sync_all().await.map_err(|err| {
      session_create_failed(key, format!("sync session file: {err}"))
    })?;

    tracing::info!(
      session_key = %key,
      run_id = %run_id,
      parent_id = ?parent_id,
      messages = messages.len(),
      created,
      "session transcript appended"
    );
    Ok(())
  }

  /// 追加一条摘要旁路记录。
  ///
  /// 与 `append` 共用逐键写锁；首轮（文件不存在）时先写 meta 首行。
  /// 摘要记录**不写回转录**：不截断、不删除任何 `message`。
  ///
  /// # Errors
  ///
  /// 键编码 / 目录创建 / 序列化 / 写入失败 → `agent.session_create_failed`。
  pub async fn append_compaction(
    &self,
    key: &str,
    cache: &CompactionCache,
    kept_message_ids: Option<&[String]>,
  ) -> RiboResult<()> {
    let encoded = SessionKeyCodec::encode(key)?;
    let path = self.root.join(format!("{encoded}.jsonl"));
    let lock = self.write_lock(&encoded);
    let _guard = lock.lock().await;

    fs::create_dir_all(&self.root).await.map_err(|err| {
      session_create_failed(key, format!("create sessions dir: {err}"))
    })?;

    let record = WriteRecord {
      v: RECORD_VERSION,
      body: WriteBody::Compaction {
        summary: &cache.last_summary,
        checkpoint: cache.checkpoint_fingerprint.to_string(),
        model: &cache.summarizer_model,
        ts: cache.generated_at,
        summary_json: cache.summary_json.as_ref(),
        kept_message_ids,
      },
    };
    let line = serde_json::to_string(&record).map_err(|err| {
      session_create_failed(key, format!("serialize compaction record: {err}"))
    })?;

    // 先打开再判断是否需要 meta 首行：以「文件当前长度」为准，
    // 不用 `try_exists` 预判（预判与写入之间存在竞态，且新建空文件
    // 与已存在文件都可能误判）。
    let mut file = OpenOptions::new()
      .create(true)
      .append(true)
      .open(&path)
      .await
      .map_err(|err| {
        session_create_failed(key, format!("open session file: {err}"))
      })?;
    let needs_meta = file
      .metadata()
      .await
      .map(|meta| meta.len() == 0)
      .unwrap_or(true);

    let mut buffer = String::new();
    if needs_meta {
      buffer.push_str(&self.render_meta(key)?);
    }
    buffer.push_str(&line);
    buffer.push('\n');

    file.write_all(buffer.as_bytes()).await.map_err(|err| {
      session_create_failed(key, format!("append compaction record: {err}"))
    })?;
    // 显式同步：确保随后的读（回放 / 冷启动统计）立即看到完整内容
    file.sync_all().await.map_err(|err| {
      session_create_failed(key, format!("sync session file: {err}"))
    })?;

    tracing::info!(
      session_key = %key,
      checkpoint = %cache.checkpoint_fingerprint,
      "compaction record appended"
    );
    Ok(())
  }

  /// 追加一条软阈值兜底快照（28 号 §4.3 Phase 3）。
  ///
  /// 写「截至当前的全部回合产出」；与 `append` / `append_compaction`
  /// 共用逐键写锁，不与正常回合写交错。空快照不写（无兜底价值）。
  ///
  /// # Errors
  ///
  /// 键编码 / 目录创建 / 序列化 / 写入失败 → `agent.session_create_failed`。
  pub async fn append_partial(
    &self,
    key: &str,
    run_id: &str,
    messages: &[Message],
  ) -> RiboResult<()> {
    // 空快照无兜底价值：中断场景下也没有可恢复的产出
    if messages.is_empty() {
      return Ok(());
    }

    let encoded = SessionKeyCodec::encode(key)?;
    let lock = self.write_lock(&encoded);
    let _guard = lock.lock().await;

    let (mut file, needs_meta) = self.open_for_append(key, &encoded).await?;

    let record = WriteRecord {
      v: RECORD_VERSION,
      body: WriteBody::Partial {
        run_id,
        messages,
        created_at: now_ms(),
      },
    };
    let line = serde_json::to_string(&record).map_err(|err| {
      session_create_failed(key, format!("serialize partial record: {err}"))
    })?;

    let mut buffer = String::new();
    if needs_meta {
      buffer.push_str(&self.render_meta(key)?);
    }
    buffer.push_str(&line);
    buffer.push('\n');

    file.write_all(buffer.as_bytes()).await.map_err(|err| {
      session_create_failed(key, format!("append partial record: {err}"))
    })?;
    // 兜底快照的目的就是抗崩溃，必须强同步
    file.sync_all().await.map_err(|err| {
      session_create_failed(key, format!("sync partial record: {err}"))
    })?;

    tracing::info!(
      session_key = %key,
      run_id = %run_id,
      messages = messages.len(),
      "run checkpoint partial appended"
    );
    Ok(())
  }

  /// 追加一条回合闭合标记（28 号 §4.3 Phase 3）。
  ///
  /// 回合收尾（成功全量落盘或失败补写完成）后写入；回放侧据此判定
  /// 该 `run_id` 的 `partial` 快照可安全忽略。文件不存在时自动补
  /// meta 首行（零产出回合也产生闭合语义）。
  ///
  /// # Errors
  ///
  /// 键编码 / 目录创建 / 序列化 / 写入失败 → `agent.session_create_failed`。
  pub async fn append_run_end(
    &self,
    key: &str,
    run_id: &str,
  ) -> RiboResult<()> {
    let encoded = SessionKeyCodec::encode(key)?;
    let lock = self.write_lock(&encoded);
    let _guard = lock.lock().await;

    let (mut file, needs_meta) = self.open_for_append(key, &encoded).await?;

    let record = WriteRecord {
      v: RECORD_VERSION,
      body: WriteBody::RunEnd {
        run_id,
        created_at: now_ms(),
      },
    };
    let line = serde_json::to_string(&record).map_err(|err| {
      session_create_failed(key, format!("serialize run_end record: {err}"))
    })?;

    let mut buffer = String::new();
    if needs_meta {
      buffer.push_str(&self.render_meta(key)?);
    }
    buffer.push_str(&line);
    buffer.push('\n');

    file.write_all(buffer.as_bytes()).await.map_err(|err| {
      session_create_failed(key, format!("append run_end record: {err}"))
    })?;
    file.sync_all().await.map_err(|err| {
      session_create_failed(key, format!("sync run_end record: {err}"))
    })?;

    tracing::info!(
      session_key = %key,
      run_id = %run_id,
      "run end marker appended"
    );
    Ok(())
  }

  /// 追加一条命名快照记录（44 号）。
  ///
  /// 快照是节点标签，不进转录：`load` 回放忽略该记录（本程序按已知
  /// 类型静默跳过；旧程序记 `UnknownRecordType` 诊断不中断回放）。
  /// 重名允许——[`list_snapshots`](Self::list_snapshots) 按文件序返回，
  /// 展示方取同名最后一条为最新。文件不存在时自动补 meta 首行。
  ///
  /// # Errors
  ///
  /// 键编码 / 目录创建 / 序列化 / 写入失败 → `agent.session_create_failed`。
  pub async fn append_snapshot(
    &self,
    key: &str,
    name: &str,
    node_id: &str,
  ) -> RiboResult<()> {
    let encoded = SessionKeyCodec::encode(key)?;
    let lock = self.write_lock(&encoded);
    let _guard = lock.lock().await;

    let (mut file, needs_meta) = self.open_for_append(key, &encoded).await?;

    let record = WriteRecord {
      v: RECORD_VERSION,
      body: WriteBody::Snapshot {
        name,
        node_id,
        ts: now_ms(),
        run_id: SNAPSHOT_RUN_ID,
      },
    };
    let line = serde_json::to_string(&record).map_err(|err| {
      session_create_failed(key, format!("serialize snapshot record: {err}"))
    })?;

    let mut buffer = String::new();
    if needs_meta {
      buffer.push_str(&self.render_meta(key)?);
    }
    buffer.push_str(&line);
    buffer.push('\n');

    file.write_all(buffer.as_bytes()).await.map_err(|err| {
      session_create_failed(key, format!("append snapshot record: {err}"))
    })?;
    file.sync_all().await.map_err(|err| {
      session_create_failed(key, format!("sync snapshot record: {err}"))
    })?;

    tracing::info!(
      session_key = %key,
      snapshot = %name,
      node_id = %node_id,
      "snapshot record appended"
    );
    Ok(())
  }

  /// 列出会话的全部命名快照（文件序，`line` 递增）。
  ///
  /// 复用回放解析（损坏行容错口径与 [`load`](Self::load) 一致）；
  /// 文件不存在返回空列表。
  ///
  /// # Errors
  ///
  /// 文件读取失败 → `agent.context_build_error`。
  pub async fn list_snapshots(
    &self,
    key: &str,
  ) -> RiboResult<Vec<SessionSnapshot>> {
    let encoded = SessionKeyCodec::encode(key)?;
    let path = self.root.join(format!("{encoded}.jsonl"));
    if !fs::try_exists(&path).await.unwrap_or(false) {
      return Ok(Vec::new());
    }
    let content = fs::read_to_string(&path).await.map_err(|err| {
      context_build_error(key, format!("read session file: {err}"))
    })?;
    Ok(Self::collect_replay(key, &content).snapshots)
  }

  /// 打开会话文件并判断是否需要补 meta 首行（逐键锁由调用方持有）。
  ///
  /// 以「文件当前长度」为准判断首行，不用 `try_exists` 预判（预判与
  /// 写入之间存在竞态窗口）；目录不存在时先创建。
  async fn open_for_append(
    &self,
    key: &str,
    encoded: &str,
  ) -> RiboResult<(tokio::fs::File, bool)> {
    fs::create_dir_all(&self.root).await.map_err(|err| {
      session_create_failed(key, format!("create sessions dir: {err}"))
    })?;
    let path = self.root.join(format!("{encoded}.jsonl"));
    let file = OpenOptions::new()
      .create(true)
      .append(true)
      .open(&path)
      .await
      .map_err(|err| {
        session_create_failed(key, format!("open session file: {err}"))
      })?;
    let needs_meta = file
      .metadata()
      .await
      .map(|meta| meta.len() == 0)
      .unwrap_or(true);
    Ok((file, needs_meta))
  }

  /// 读取最后一条有效的摘要旁路记录。
  ///
  /// 损坏 / 字段非法 / 指纹解析失败的记录记 `StaleCompaction` 诊断并跳过，
  /// 返回最后一条有效记录；不存在返回 `Ok(None)`。
  ///
  /// # Errors
  ///
  /// 文件读取失败 → `agent.context_build_error`。
  pub async fn load_compaction(
    &self,
    key: &str,
  ) -> RiboResult<Option<CompactionCache>> {
    let encoded = SessionKeyCodec::encode(key)?;
    let path = self.root.join(format!("{encoded}.jsonl"));
    if !fs::try_exists(&path).await.unwrap_or(false) {
      return Ok(None);
    }
    let content = fs::read_to_string(&path).await.map_err(|err| {
      context_build_error(key, format!("read session file: {err}"))
    })?;

    let mut latest = None;
    for raw in content.lines() {
      let trimmed = raw.trim();
      if trimmed.is_empty() {
        continue;
      }
      let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed) else {
        tracing::debug!(session_key = %key, "non-JSON line skipped in compaction scan");
        continue;
      };
      if value.get("type").and_then(serde_json::Value::as_str)
        != Some("compaction")
      {
        continue;
      }
      match serde_json::from_value::<CompactionRecord>(value) {
        Ok(record) => match record.checkpoint.parse::<u64>() {
          Ok(checkpoint) => {
            latest = Some(CompactionCache {
              last_summary: record.summary,
              checkpoint_fingerprint: checkpoint,
              summarizer_model: record.model,
              generated_at: record.ts,
              summary_json: record.summary_json,
            });
          }
          Err(_) => tracing::warn!(
            session_key = %key,
            "compaction record has invalid checkpoint fingerprint"
          ),
        },
        Err(err) => tracing::warn!(
          session_key = %key,
          error = %err,
          "compaction record corrupt; ignored"
        ),
      }
    }
    Ok(latest)
  }

  /// 回放会话（默认沿当前活跃叶节点的祖先链构建转录）。
  ///
  /// 「活跃叶」= 文件中最后一条 message 记录。线性会话下与既有全量回放
  /// 等价；分支会话下只返回当前分支路径，旁路分支记录保留在日志中，
  /// 可由 [`list_leaves`](Self::list_leaves) / [`load_leaf`](Self::load_leaf)
  /// 检索。未闭合且无任何 message 记录的中断回合仍以 partial 兜底恢复。
  ///
  /// # Errors
  ///
  /// 打开 / 读取文件失败 → `agent.context_build_error`
  /// （回放失败即历史上下文不可恢复，属上下文装配路径）。
  pub async fn load(&self, key: &str) -> RiboResult<SessionReplay> {
    self.load_impl(key, None).await
  }

  /// 按指定节点（叶或任意历史节点）回溯历史路径（28 号 §5.2
  /// `get_history(leaf_id)`）；传入非叶节点即得到「到该节点为止」的前缀。
  ///
  /// 与 [`load`](Self::load) 的差别：**不追加 partial 恢复消息**——快照
  /// 属于当前活跃回合，不应混入指定历史节点的视图。
  ///
  /// # Errors
  ///
  /// 文件读取失败或 `leaf_id` 不存在 → `agent.context_build_error`。
  pub async fn load_leaf(
    &self,
    key: &str,
    leaf_id: &str,
  ) -> RiboResult<SessionReplay> {
    self.load_impl(key, Some(leaf_id)).await
  }

  /// 列出全部消息节点（含分支旁路），按文件序。
  ///
  /// 旧记录无 `id` 时合成 `legacy-{line}`；无 `parent_id` 时按文件序
  /// 解析为前一条消息的子节点。调用方可用返回的 `id` 作为分支写入的
  /// `parent_id` 或 [`load_leaf`](Self::load_leaf) 的叶标识。
  ///
  /// # Errors
  ///
  /// 文件读取失败 → `agent.context_build_error`。
  pub async fn list_nodes(&self, key: &str) -> RiboResult<Vec<MessageNode>> {
    let encoded = SessionKeyCodec::encode(key)?;
    let path = self.root.join(format!("{encoded}.jsonl"));
    if !fs::try_exists(&path).await.unwrap_or(false) {
      return Ok(Vec::new());
    }
    let content = fs::read_to_string(&path).await.map_err(|err| {
      context_build_error(key, format!("read session file: {err}"))
    })?;
    Ok(Self::collect_replay(key, &content).nodes)
  }

  /// 列出全部叶节点 id（被任意节点 `parent_id` 引用者以外），按文件序。
  ///
  /// # Errors
  ///
  /// 文件读取失败 → `agent.context_build_error`。
  pub async fn list_leaves(&self, key: &str) -> RiboResult<Vec<String>> {
    let nodes = self.list_nodes(key).await?;
    let parents: HashSet<String> = nodes
      .iter()
      .filter_map(|node| node.parent_id.clone())
      .collect();
    Ok(
      nodes
        .into_iter()
        .filter(|node| !parents.contains(&node.id))
        .map(|node| node.id)
        .collect(),
    )
  }

  async fn load_impl(
    &self,
    key: &str,
    leaf_id: Option<&str>,
  ) -> RiboResult<SessionReplay> {
    let encoded = SessionKeyCodec::encode(key)?;
    let path = self.root.join(format!("{encoded}.jsonl"));

    // 文件不存在 = 空历史（首次会话的正常路径，不报错）；
    // 但显式指定叶节点时不存在即错误，避免静默返回空转录。
    if !fs::try_exists(&path).await.unwrap_or(false) {
      if let Some(leaf) = leaf_id {
        return Err(context_build_error(
          key,
          format!("leaf id not found: {leaf}"),
        ));
      }
      return Ok(SessionReplay::default());
    }

    let content = fs::read_to_string(&path).await.map_err(|err| {
      context_build_error(key, format!("read session file: {err}"))
    })?;
    let collected = Self::collect_replay(key, &content);

    let mut replay = SessionReplay {
      diagnostics: collected.diagnostics,
      compaction: collected.compaction,
      ..SessionReplay::default()
    };

    // 分支回溯（28 号 §5.2）：按 id 找叶节点，沿 parent_id 逐级回溯，
    // 反序得到根→叶的完整路径。visited 防止手工构造的环导致死循环。
    let index_by_id: HashMap<String, usize> = collected
      .nodes
      .iter()
      .enumerate()
      .map(|(index, node)| (node.id.clone(), index))
      .collect();
    let leaf_index = match leaf_id {
      Some(id) => Some(index_by_id.get(id).copied().ok_or_else(|| {
        context_build_error(key, format!("leaf id not found: {id}"))
      })?),
      None => collected.nodes.len().checked_sub(1),
    };
    let mut path_nodes = Vec::new();
    if let Some(mut cursor) = leaf_index {
      let mut visited = HashSet::new();
      while let Some(node) = collected.nodes.get(cursor) {
        if !visited.insert(cursor) {
          break;
        }
        path_nodes.push(node.clone());
        match node.parent_id.as_ref() {
          Some(parent) => match index_by_id.get(parent) {
            Some(&index) => cursor = index,
            None => break,
          },
          None => break,
        }
      }
    }
    path_nodes.reverse();
    // 活跃叶路径携带各自行号：与 partial 恢复消息按行号合并，保证中断
    // 回合的恢复消息位于其后新回合的 message 之前（28 号 §4.5）。
    let mut events: Vec<(usize, Message)> = path_nodes
      .into_iter()
      .map(|node| (node.line, node.message))
      .collect();

    // 仅默认（活跃叶）视图追加 partial 恢复；指定历史叶时快照与
    // 该路径无关，不混入（见 load_leaf 文档）。
    if leaf_id.is_none() {
      let mut recovered_count = 0usize;
      for (line, run_id, messages) in &collected.partials {
        // 闭合回合：message 记录已完整落盘，快照可安全忽略
        if collected.completed_runs.contains(run_id) {
          continue;
        }
        // 未闭合但已有 message 记录：全量落盘或补写完成（仅 run_end
        // 写失败窗口），message 为权威、忽略快照——避免快照与补写
        // 消息重叠造成重复
        if collected.message_run_ids.contains(run_id) {
          continue;
        }
        // 中断回合：无任何 message 记录，以快照恢复
        recovered_count += 1;
        events.reserve(messages.len());
        for message in messages {
          events.push((*line, message.clone()));
        }
        replay.diagnostics.push(ReplayDiagnostic {
          line: *line,
          code: ReplayDiagnosticCode::InterruptedRunRecovered,
        });
      }
      if recovered_count > 0 {
        tracing::warn!(
          session_key = %key,
          recovered_runs = recovered_count,
          "recovered interrupted runs from partial snapshots"
        );
      }
    }
    // 稳定排序：同快照的多条恢复消息保持快照内顺序；指定历史叶视图
    // 只有节点链消息，行号天然递增，排序结果与原回溯顺序一致。
    events.sort_by_key(|(line, _)| *line);
    replay.messages = events.into_iter().map(|(_, message)| message).collect();

    // TornTail 物理截断自愈（28 号 §4.4）：坏行永久留在文件里会让
    // 每次回放都重复报诊断，且后续 append 会在半行之后继续追加。
    if collected.torn_tail {
      self
        .truncate_torn_tail(key, &encoded, &path, &content)
        .await;
    }

    if !replay.diagnostics.is_empty() {
      tracing::warn!(
        session_key = %key,
        messages = replay.messages.len(),
        diagnostics = replay.diagnostics.len(),
        "session replay completed with diagnostics"
      );
    } else {
      tracing::info!(
        session_key = %key,
        messages = replay.messages.len(),
        "session replay loaded"
      );
    }
    Ok(replay)
  }

  /// 会话文件的磁盘路径（crates 内诊断模块使用；52 号回放按行解析）。
  ///
  /// # Errors
  ///
  /// 键编码失败 → `agent.session_create_failed`。
  pub(crate) fn session_file_path(&self, key: &str) -> RiboResult<PathBuf> {
    let encoded = SessionKeyCodec::encode(key)?;
    Ok(self.root.join(format!("{encoded}.jsonl")))
  }

  /// 会话文件是否存在（IO 错误按不存在处理并告警）。
  pub async fn exists(&self, key: &str) -> bool {
    let Ok(encoded) = SessionKeyCodec::encode(key) else {
      return false;
    };
    let path = self.root.join(format!("{encoded}.jsonl"));
    match fs::try_exists(&path).await {
      Ok(exists) => exists,
      Err(err) => {
        tracing::warn!(session_key = %key, error = %err, "session exists check failed");
        false
      }
    }
  }

  /// 删除会话文件；文件不存在视为成功（幂等）。
  ///
  /// 与 `append` 使用同一把逐键写锁，避免「写入进行中删除」产生幽灵文件。
  pub async fn delete(&self, key: &str) -> RiboResult<()> {
    let encoded = SessionKeyCodec::encode(key)?;
    let path = self.root.join(format!("{encoded}.jsonl"));

    let lock = self.write_lock(&encoded);
    let _guard = lock.lock().await;

    match fs::remove_file(&path).await {
      Ok(()) => {
        tracing::info!(session_key = %key, "session file removed");
        Ok(())
      }
      Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
      Err(err) => Err(session_create_failed(
        key,
        format!("delete session file: {err}"),
      )),
    }
  }

  /// 列出全部会话键（无稳定顺序，调用方排序）。
  ///
  /// 目录不存在 → 空列表；单个文件读取失败只告警并跳过。
  pub async fn list_keys(&self) -> RiboResult<Vec<String>> {
    if !fs::try_exists(&self.root).await.unwrap_or(false) {
      return Ok(Vec::new());
    }

    let mut keys = Vec::new();
    let mut entries = fs::read_dir(&self.root).await.map_err(|err| {
      session_create_failed("", format!("list sessions dir: {err}"))
    })?;

    while let Some(entry) = entries.next_entry().await.map_err(|err| {
      session_create_failed("", format!("read sessions dir entry: {err}"))
    })? {
      let path = entry.path();
      let is_jsonl = path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("jsonl"));
      if !is_jsonl {
        continue;
      }

      let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default();

      // 优先读首行 meta.key；缺失或损坏时回退文件名解码
      match Self::read_meta_key(&path).await {
        Some(key) => keys.push(key),
        None => {
          if let Some(key) = SessionKeyCodec::decode(stem) {
            keys.push(key);
          } else {
            tracing::warn!(file = %path.display(), "skip session file with undecodable name and missing meta");
          }
        }
      }
    }

    Ok(keys)
  }

  /// 从首行 `meta` 记录中取出原始会话键。
  async fn read_meta_key(path: &std::path::Path) -> Option<String> {
    let content = fs::read_to_string(path).await.ok()?;
    let first = content.lines().next()?;
    let value: serde_json::Value = serde_json::from_str(first).ok()?;
    if value.get("type").and_then(serde_json::Value::as_str) != Some("meta") {
      return None;
    }
    value
      .get("key")
      .and_then(serde_json::Value::as_str)
      .map(|s| s.to_string())
  }

  /// TornTail 物理截断自愈：把文件截回最后一个合法 `\n` 处。
  ///
  /// 持逐键写锁，避免与并发 `append` / `delete` 竞争；锁内二次核对
  /// 当前文件长度，已变小（被并发修复）则跳过。失败仅告警，不影响
  /// 本次回放结果——自愈是尽力而为，不是正确性依赖。
  async fn truncate_torn_tail(
    &self,
    key: &str,
    encoded: &str,
    path: &std::path::Path,
    content: &str,
  ) {
    // 末行损坏时，最后合法内容止于最后一个 '\n'；无 '\n' 说明整份
    // 文件只有半行（甚至 meta 都没写完），截断到 0。
    let valid_len = content.rfind('\n').map_or(0, |i| i + 1) as u64;

    let lock = self.write_lock(encoded);
    let _guard = lock.lock().await;
    let opened = OpenOptions::new().write(true).open(path).await;
    let file = match opened {
      Ok(file) => file,
      Err(err) => {
        tracing::warn!(
          session_key = %key,
          error = %err,
          "torn tail truncation open failed; left as-is"
        );
        return;
      }
    };

    let current = file.metadata().await.map(|meta| meta.len()).unwrap_or(0);
    if current <= valid_len {
      // 已被并发截断或内容以 '\n' 结尾（末行完整但解析失败，属
      // CorruptLine 语义），无需截断
      return;
    }
    if let Err(err) = file.set_len(valid_len).await {
      tracing::warn!(
        session_key = %key,
        error = %err,
        "torn tail truncation failed; left as-is"
      );
      return;
    }
    if let Err(err) = file.sync_all().await {
      tracing::warn!(
        session_key = %key,
        error = %err,
        "torn tail truncation sync failed"
      );
    }
    tracing::warn!(
      session_key = %key,
      truncated_from = current,
      truncated_to = valid_len,
      "torn tail truncated to last valid line"
    );
  }

  /// 取（必要时创建）某键的写锁，返回克隆的 `Arc` 以便跨 await 使用。
  fn write_lock(&self, encoded: &str) -> Arc<Mutex<()>> {
    self
      .locks
      .entry(encoded.to_string())
      .or_insert_with(|| Arc::new(Mutex::new(())))
      .clone()
  }

  /// 逐行解析 JSONL，收集回放所需的全部中间结构。
  ///
  /// 单行问题只记诊断、不中断回放；末行解析失败额外标记 `torn_tail`，
  /// 由 `load_impl` 持写锁物理截断。
  fn collect_replay(key: &str, content: &str) -> ReplayCollection {
    let mut collection = ReplayCollection::default();
    let lines: Vec<&str> = content.lines().collect();
    let last = lines.len().saturating_sub(1);

    for (index, raw) in lines.iter().enumerate() {
      let trimmed = raw.trim();
      if trimmed.is_empty() {
        continue;
      }
      let line = index + 1;

      let value: serde_json::Value = match serde_json::from_str(trimmed) {
        Ok(value) => value,
        Err(_) => {
          let code = if index == last {
            collection.torn_tail = true;
            ReplayDiagnosticCode::TornTail
          } else {
            ReplayDiagnosticCode::CorruptLine
          };
          collection.diagnostics.push(ReplayDiagnostic { line, code });
          continue;
        }
      };

      // 版本：高版本按 v1 尽力回放
      let version = value
        .get("v")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(u64::from(RECORD_VERSION));
      if version != u64::from(RECORD_VERSION) {
        collection.diagnostics.push(ReplayDiagnostic {
          line,
          code: ReplayDiagnosticCode::UnsupportedVersion,
        });
      }

      match value.get("type").and_then(serde_json::Value::as_str) {
        Some("meta") => {}
        Some("message") => {
          let run_id = value
            .get("run_id")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string);
          let id = value
            .get("id")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| format!("legacy-{line}"));
          // `parent_id` 缺失 / null => 线性尾部（前一条节点）；
          // 显式 id => 分支挂接。旧文件天然按线性链回放。
          let parent_id = value
            .get("parent_id")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .or_else(|| collection.nodes.last().map(|node| node.id.clone()));
          let Some(message_value) = value.get("message") else {
            continue;
          };
          match serde_json::from_value::<Message>(message_value.clone()) {
            Ok(message) => {
              if let Some(run_id) = run_id {
                collection.message_run_ids.insert(run_id);
              }
              collection.nodes.push(MessageNode {
                id,
                parent_id,
                line,
                message,
              });
            }
            Err(_) => collection.diagnostics.push(ReplayDiagnostic {
              line,
              code: ReplayDiagnosticCode::CorruptLine,
            }),
          }
        }
        Some("partial") => {
          match serde_json::from_value::<PartialRecord>(value.clone()) {
            Ok(record) => {
              if let Some(slot) = collection
                .partials
                .iter_mut()
                .find(|(_, run, _)| run == &record.run_id)
              {
                *slot = (line, record.run_id, record.messages);
              } else {
                collection.partials.push((
                  line,
                  record.run_id,
                  record.messages,
                ));
              }
            }
            Err(err) => {
              tracing::warn!(
                session_key = %key,
                line,
                error = %err,
                "corrupt partial record ignored during replay"
              );
              collection.diagnostics.push(ReplayDiagnostic {
                line,
                code: ReplayDiagnosticCode::CorruptLine,
              });
            }
          }
        }
        Some("run_end") => {
          match serde_json::from_value::<RunEndRecord>(value.clone()) {
            Ok(record) => {
              collection.completed_runs.insert(record.run_id);
            }
            Err(err) => {
              tracing::warn!(
                session_key = %key,
                line,
                error = %err,
                "corrupt run_end record ignored during replay"
              );
              collection.diagnostics.push(ReplayDiagnostic {
                line,
                code: ReplayDiagnosticCode::CorruptLine,
              });
            }
          }
        }
        Some("compaction") => {
          match serde_json::from_value::<CompactionRecord>(value.clone()) {
            Ok(record) => match record.checkpoint.parse::<u64>() {
              Ok(checkpoint) => {
                collection.compaction = Some(CompactionCache {
                  last_summary: record.summary,
                  checkpoint_fingerprint: checkpoint,
                  summarizer_model: record.model,
                  generated_at: record.ts,
                  summary_json: record.summary_json,
                });
              }
              Err(err) => {
                tracing::warn!(
                  session_key = %key,
                  line,
                  error = %err,
                  "stale compaction checkpoint ignored during replay"
                );
                collection.diagnostics.push(ReplayDiagnostic {
                  line,
                  code: ReplayDiagnosticCode::StaleCompaction,
                });
              }
            },
            Err(err) => {
              tracing::warn!(
                session_key = %key,
                line,
                error = %err,
                "stale compaction record ignored during replay"
              );
              collection.diagnostics.push(ReplayDiagnostic {
                line,
                code: ReplayDiagnosticCode::StaleCompaction,
              });
            }
          }
        }
        Some("snapshot") => {
          // 44 号：节点标签，不进转录、不决定读取起点；解析失败与
          // run_end 同口径记 CorruptLine，不中断回放。
          match serde_json::from_value::<SnapshotRecord>(value.clone()) {
            Ok(record) => {
              collection.snapshots.push(SessionSnapshot {
                line,
                name: record.name,
                node_id: record.node_id,
                ts: record.ts,
                run_id: record.run_id,
              });
            }
            Err(err) => {
              tracing::warn!(
                session_key = %key,
                line,
                error = %err,
                "corrupt snapshot record ignored during replay"
              );
              collection.diagnostics.push(ReplayDiagnostic {
                line,
                code: ReplayDiagnosticCode::CorruptLine,
              });
            }
          }
        }
        _ => collection.diagnostics.push(ReplayDiagnostic {
          line,
          code: ReplayDiagnosticCode::UnknownRecordType,
        }),
      }
    }

    // 悬空父节点诊断：回溯时该节点按根处理（不丢消息）
    let ids: HashSet<String> = collection
      .nodes
      .iter()
      .map(|node| node.id.clone())
      .collect();
    for node in &collection.nodes {
      if node
        .parent_id
        .as_ref()
        .is_some_and(|parent| !ids.contains(parent))
      {
        collection.diagnostics.push(ReplayDiagnostic {
          line: node.line,
          code: ReplayDiagnosticCode::DanglingParent,
        });
      }
    }

    collection
  }

  /// 渲染首行 `meta` 记录。
  fn render_meta(&self, key: &str) -> RiboResult<String> {
    let record = WriteRecord {
      v: RECORD_VERSION,
      body: WriteBody::Meta {
        key,
        created_at: now_ms(),
      },
    };
    let line = serde_json::to_string(&record).map_err(|err| {
      session_create_failed(key, format!("serialize meta record: {err}"))
    })?;
    Ok(format!("{line}\n"))
  }

  /// 供长期记忆投影器读取会话 JSONL（33 号 §6.2）。
  ///
  /// 容错口径与 [`load`](Self::load) 一致：非 JSON 行（含并发写时读到
  /// 的半行）跳过 + 告警，字段非法的 `message` / `partial` / `run_end`
  /// 记录同样跳过；旧记录无 `run_id` 时不产出投影记录（无法归属回合）。
  /// 返回的记录按物理行号升序，是续投排序的唯一依据。
  ///
  /// # Errors
  ///
  /// 键编码 / 文件读取失败 → `agent.*` 域错误。
  pub async fn load_projection(
    &self,
    key: &str,
  ) -> RiboResult<Vec<ProjectionRecord>> {
    let encoded = SessionKeyCodec::encode(key)?;
    let path = self.root.join(format!("{encoded}.jsonl"));
    if !fs::try_exists(&path).await.unwrap_or(false) {
      return Ok(Vec::new());
    }
    let content = fs::read_to_string(&path).await.map_err(|err| {
      context_build_error(
        key,
        format!("read session file for projection: {err}"),
      )
    })?;
    Ok(collect_projection(key, &content))
  }
}

/// 从会话 JSONL 文本中提取投影记录（半行容错，见 `load_projection`）。
fn collect_projection(key: &str, content: &str) -> Vec<ProjectionRecord> {
  let mut out = Vec::new();
  for (index, raw) in content.lines().enumerate() {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
      continue;
    }
    let line = index + 1;
    let value: serde_json::Value = match serde_json::from_str(trimmed) {
      Ok(value) => value,
      Err(err) => {
        tracing::warn!(
          session_key = %key,
          line,
          error = %err,
          "skip torn/corrupt session line during projection"
        );
        continue;
      }
    };
    let Some(run_id) = value.get("run_id").and_then(serde_json::Value::as_str)
    else {
      // meta / compaction / 旧版无 run_id 的消息：不参与投影
      continue;
    };
    let ts = value
      .get("ts")
      .or_else(|| value.get("created_at"))
      .and_then(serde_json::Value::as_i64)
      .unwrap_or(0);
    let body = match value.get("type").and_then(serde_json::Value::as_str) {
      Some("message") => {
        let Some(message_value) = value.get("message") else {
          continue;
        };
        match serde_json::from_value::<Message>(message_value.clone()) {
          Ok(message) => ProjectionBody::Message {
            ts,
            message: Box::new(message),
          },
          Err(err) => {
            tracing::warn!(
              session_key = %key,
              line,
              error = %err,
              "corrupt message skipped during projection"
            );
            continue;
          }
        }
      }
      Some("partial") => {
        let Some(messages_value) = value.get("messages") else {
          continue;
        };
        match serde_json::from_value::<Vec<Message>>(messages_value.clone()) {
          Ok(messages) => ProjectionBody::Partial { ts, messages },
          Err(err) => {
            tracing::warn!(
              session_key = %key,
              line,
              error = %err,
              "corrupt partial skipped during projection"
            );
            continue;
          }
        }
      }
      Some("run_end") => ProjectionBody::RunEnd { ts },
      _ => continue,
    };
    out.push(ProjectionRecord {
      line,
      run_id: run_id.to_string(),
      body,
    });
  }
  out
}

/// 会话键 ↔ 文件名的双向编解码。
///
/// 规则：
/// 1. 只保留 `[A-Za-z0-9._-]`，其余字节按 `%XX`（大写十六进制）编码；
/// 2. 拒绝空键；编码结果天然不含 `/`、`\`（防目录穿越）；
/// 3. 超过 [`MAX_ENCODED_LEN`] 时截断并追加 64 位摘要后缀。
pub struct SessionKeyCodec;

impl SessionKeyCodec {
  /// 编码会话键为文件名主干。
  ///
  /// # Errors
  ///
  /// 空键返回 `agent.session_create_failed`（reason = `empty session key`）。
  pub fn encode(key: &str) -> RiboResult<String> {
    if key.is_empty() {
      return Err(session_create_failed("", "empty session key"));
    }

    let mut encoded = String::with_capacity(key.len());
    for byte in key.bytes() {
      match byte {
        b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'.' | b'-' | b'_' => {
          encoded.push(byte as char);
        }
        other => {
          encoded.push_str(&format!("%{other:02X}"));
        }
      }
    }

    // 截断并追加摘要后缀，保证文件名长度可控且可追溯
    if encoded.chars().count() <= MAX_ENCODED_LEN {
      return Ok(encoded);
    }

    let mut prefix: String = encoded.chars().take(96).collect();
    // 回退到完整转义边界：若末尾是 '%' 或 '%X'，再向前回退，避免切断转义序列
    while prefix.ends_with('%')
      || (prefix.len() >= 2
        && prefix.as_bytes()[prefix.len() - 2] == b'%'
        && prefix.as_bytes()[prefix.len() - 1].is_ascii_hexdigit())
    {
      prefix.pop();
    }

    let mut hasher = DefaultHasher::new();
    encoded.hash(&mut hasher);
    let suffix = hasher.finish();
    Ok(format!("{prefix}-{suffix:016x}"))
  }

  /// 由文件名主干反解会话键。
  ///
  /// 仅对未截断的键成立（截断键以文件首行 `meta.key` 为准）；
  /// 百分号转义非法时返回 `None`。
  pub fn decode(stem: &str) -> Option<String> {
    let bytes = stem.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
      match bytes[i] {
        b'%' => {
          if i + 2 >= bytes.len() {
            return None;
          }
          let hi = (bytes[i + 1] as char).to_digit(16)?;
          let lo = (bytes[i + 2] as char).to_digit(16)?;
          out.push(((hi << 4) | lo) as u8);
          i += 3;
        }
        other => {
          out.push(other);
          i += 1;
        }
      }
    }
    String::from_utf8(out).ok()
  }
}

/// 写侧记录：版本在前，载荷经 `flatten` 平铺。
#[derive(Serialize)]
struct WriteRecord<'a> {
  v: u32,
  #[serde(flatten)]
  body: WriteBody<'a>,
}

/// 写侧载荷：`type` 为内部标签。
#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WriteBody<'a> {
  Meta {
    key: &'a str,
    created_at: i64,
  },
  Message {
    ts: i64,
    /// 消息唯一标识（28 号 §4.1）；回放据此构建分支拓扑索引，
    /// 也是 `parent_id` 的指向目标。
    id: String,
    /// 产出该消息的回合唯一标识（28 号 §4.2 Phase 2）；同一回合的
    /// 成功落盘与失败补写共用同一 ID。旧文件无此字段，回放按线性
    /// 顺序照常处理（serde 缺字段不影响手写 Value 解析路径）。
    run_id: &'a str,
    /// 父节点指向；`null` = 追加到线性尾部（回放按文件序解析为前一条），
    /// `Some(id)` = 从历史节点分支（28 号 §5.2）。
    parent_id: Option<&'a str>,
    message: &'a Message,
  },
  /// 软阈值兜底快照（28 号 §4.3 Phase 3）：写「截至当前的全部回合产出」。
  /// 回放以 `message` 记录为权威，仅当回合中断且无任何 `message` 记录时
  /// 以此恢复；因此同一回合的多次快照不会造成重复。
  Partial {
    run_id: &'a str,
    messages: &'a [Message],
    created_at: i64,
  },
  /// 回合闭合标记（28 号 §4.3 Phase 3）：出现即表示该 `run_id` 的落盘
  /// 已结束（成功全量落盘或失败补写完成），其 `partial` 记录可安全忽略。
  RunEnd {
    run_id: &'a str,
    created_at: i64,
  },
  /// 摘要旁路记录：纯缓存，不截断 / 不删除任何 message，
  /// 也不决定模型读取起点。`v` 保持 1（硬切换不靠版本号区分）。
  Compaction {
    summary: &'a str,
    /// 指纹以十进制字符串写入，避免 JSON 数字精度问题。
    checkpoint: String,
    model: &'a str,
    ts: i64,
    /// 结构化摘要原始 JSON（41 号新增可选字段）；`None` 时不写入，
    /// 旧程序读新记录按 serde 默认忽略未知字段，兼容已核实。
    #[serde(skip_serializing_if = "Option::is_none")]
    summary_json: Option<&'a serde_json::Value>,
    /// 压缩时保留的近期消息节点 id（52 号新增可选字段）：压缩对比视图
    /// 据此精确重建「当时送入模型的序列」。仅新会话（message 记录带
    /// id）写入；旧会话传 `None`——不得对旧记录写出引用不存在 id 的
    /// 字段（54 号 §7 同口径）。`None` 时不写入，读取兼容同 `summary_json`。
    #[serde(skip_serializing_if = "Option::is_none")]
    kept_message_ids: Option<&'a [String]>,
  },
  /// 命名快照记录（44 号）：给节点起名字的标签，不进转录。
  /// 旧程序遇到该类型按 `UnknownRecordType` 诊断跳过，不中断回放。
  Snapshot {
    name: &'a str,
    node_id: &'a str,
    ts: i64,
    /// 固定 `snapshot`（不参与回合语义，仅溯源）。
    run_id: &'a str,
  },
}

/// 读侧摘要记录载荷：与 `WriteBody::Compaction` 字段一一对应。
///
/// 未启用 `deny_unknown_fields`：旧程序读新记录（含 `summary_json`）
/// 按 serde 默认忽略未知字段；本程序读旧记录（无 `summary_json`）取
/// `None`——41 号兼容性核实的落点。
#[derive(Deserialize)]
struct CompactionRecord {
  summary: String,
  checkpoint: String,
  model: String,
  ts: i64,
  /// 结构化摘要原始 JSON；旧记录无此字段时为 `None`。
  summary_json: Option<serde_json::Value>,
  // `kept_message_ids`（52 号可选字段）不由本结构读出：回放模块
  // 自行按行解析原始 JSON（含摘要全文与保留集），这里只消费缓存
  // 恢复所需的四字段 + summary_json。
}

/// 读侧兜底快照载荷：与 `WriteBody::Partial` 字段一一对应。
#[derive(Deserialize)]
struct PartialRecord {
  run_id: String,
  messages: Vec<Message>,
}

/// 读侧回合闭合标记载荷：与 `WriteBody::RunEnd` 字段一一对应。
#[derive(Deserialize)]
struct RunEndRecord {
  run_id: String,
}

/// 读侧命名快照载荷：与 `WriteBody::Snapshot` 字段一一对应。
/// `ts` / `run_id` 带默认值：手写或半成品的快照行仍可解析出核心字段。
#[derive(Deserialize)]
struct SnapshotRecord {
  name: String,
  node_id: String,
  #[serde(default)]
  ts: i64,
  #[serde(default)]
  run_id: String,
}

#[cfg(test)]
mod tests {
  use super::*;
  use ra_core::message::{
    AssistantMessage, Content, Message, TextContent, UserContent,
  };

  /// 构造一条用户文本消息。
  fn user_msg(text: &str) -> Message {
    Message::User(ra_core::message::UserMessage {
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
    let file = dir.join("s1.jsonl");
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

    let file = dir.join("s1.jsonl");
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

  /// 键编码不含分隔符、短键可往返、长键被截断且稳定。
  #[test]
  fn key_codec_roundtrip_and_length_cap() {
    // 短键：纯 ASCII 可往返
    assert_eq!(
      SessionKeyCodec::decode(&SessionKeyCodec::encode("abc-123").unwrap())
        .unwrap(),
      "abc-123"
    );

    // 含路径分隔符与空格：编码后不出现 '/' '\\'
    let encoded = SessionKeyCodec::encode("a/b c").unwrap();
    assert!(!encoded.contains('/'));
    assert!(!encoded.contains('\\'));
    assert!(!encoded.contains(' '));

    // 超长键：截断后长度 ≤ MAX_ENCODED_LEN，且多次编码稳定
    let long = "a".repeat(500);
    let enc1 = SessionKeyCodec::encode(&long).unwrap();
    let enc2 = SessionKeyCodec::encode(&long).unwrap();
    assert_eq!(enc1, enc2);
    assert!(enc1.chars().count() <= MAX_ENCODED_LEN);

    // 空键报错
    assert!(SessionKeyCodec::encode("").is_err());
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
    let file = dir.join("s1.jsonl");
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

    let content = std::fs::read_to_string(dir.join("solo.jsonl")).unwrap();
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
    std::fs::write(dir.join("s1.jsonl"), content).unwrap();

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

    let file = dir.join("s1.jsonl");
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

  // 场景：消息记录携带 id / parent_id / run_id 预留字段（28 号 §4.1、
  // §4.2 Phase 2）。
  // 预期：每条记录有非空 id 与传入的 run_id，parent_id 为 null；
  // 多次 append 的 id 不重复，run_id 按批次各归其回合。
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

    let content = std::fs::read_to_string(dir.join("s1.jsonl")).unwrap();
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

  // 场景：TornTail 物理截断自愈（28 号 §4.4）。
  // 预期：本次回放保留 TornTail 诊断；文件被截回最后合法 '\n'；
  // 截断后继续 append，再次回放干净且消息完整。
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
    std::fs::write(dir.join("s1.jsonl"), &content).unwrap();

    let replay = store.load("s1").await.unwrap();
    assert_eq!(replay.messages, vec![valid.clone()]);
    assert!(
      replay
        .diagnostics
        .iter()
        .any(|d| d.code == ReplayDiagnosticCode::TornTail)
    );

    // 文件已截断：半行（ts=3，合法记录为 ts=2，以此区分）不再存在，且以换行结尾
    let truncated = std::fs::read_to_string(dir.join("s1.jsonl")).unwrap();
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

  // 场景：整份文件只有半行（meta 都没写完）。
  // 预期：截断到 0，文件清空；后续 append 重新补 meta 首行。
  #[tokio::test]
  async fn torn_tail_only_line_truncates_to_empty() {
    let dir =
      crate::test_util::test_dir("torn_tail_only_line_truncates_to_empty");
    let store = JsonlSessionStore::new(dir.clone());
    std::fs::write(
      dir.join("solo.jsonl"),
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
    assert_eq!(std::fs::metadata(dir.join("solo.jsonl")).unwrap().len(), 0);

    // 清空后的文件可正常重建
    store
      .append("solo", "r-test", &[user_msg("fresh")])
      .await
      .unwrap();
    let replay = store.load("solo").await.unwrap();
    assert_eq!(replay.messages.len(), 1);
    assert!(replay.diagnostics.is_empty());
  }

  // 场景：中间行损坏（CorruptLine）不做物理截断。
  // 预期：文件内容保持原样，仅记诊断。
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
    std::fs::write(dir.join("s1.jsonl"), &content).unwrap();

    let replay = store.load("s1").await.unwrap();
    assert_eq!(replay.messages, vec![valid]);
    assert!(
      replay
        .diagnostics
        .iter()
        .any(|d| d.code == ReplayDiagnosticCode::CorruptLine)
    );
    assert_eq!(
      std::fs::read_to_string(dir.join("s1.jsonl")).unwrap(),
      content,
      "CorruptLine 不应改动文件"
    );
  }

  // 场景：正常回合（触发过 partial + 成功落盘 + 闭合标记）回放。
  // 预期：闭合回合的 partial 被忽略，转录只含 message 记录，无重复。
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

  // 场景：中断回合（OOM / SIGKILL，仅有 partial、无 message 无 run_end）。
  // 预期：以 partial 恢复转录，且记 InterruptedRunRecovered 诊断。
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

  // 场景：run_end 写失败窗口（partial + 补写 message，无闭合标记）。
  // 预期：message 记录为权威，快照忽略——不产生「快照 + 补写重叠」重复。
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

  // 场景：零产出回合（仅 run_end，文件由闭合标记首建）。
  // 预期：自动补 meta 首行；回放无消息、无诊断。
  #[tokio::test]
  async fn run_end_only_file_replays_empty() {
    let dir = crate::test_util::test_dir("run_end_only_file_replays_empty");
    let store = JsonlSessionStore::new(dir.clone());
    store.append_run_end("solo", "r1").await.unwrap();

    let content = std::fs::read_to_string(dir.join("solo.jsonl")).unwrap();
    let meta_count = content
      .lines()
      .filter(|l| l.contains("\"type\":\"meta\""))
      .count();
    assert_eq!(meta_count, 1, "闭合标记首建文件应补 meta 首行");

    let replay = store.load("solo").await.unwrap();
    assert!(replay.messages.is_empty());
    assert!(replay.diagnostics.is_empty());
  }

  // 场景：中断回合之后新进程续写（partial(r1) → message(r2) + run_end(r2)）。
  // 预期：恢复消息按快照行号插入，位于 r2 的 message 之前，顺序真实。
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

  // 场景：从历史节点分支写入，活跃叶与历史叶各自回放（28 号 §5.2）。
  // 预期：默认 load 只含新分支路径；load_leaf 仍可取回旧分支完整路径。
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

  // 场景：load_leaf 指定不存在的叶 id。
  // 预期：返回 context_build_error，不静默返回空转录。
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

  // 场景：显式 parent_id 指向不存在的节点。
  // 预期：消息保留、按根节点处理，并记 DanglingParent 诊断。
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

  // 场景：旧文件没有 id / parent_id 字段（Phase 1 及更早记录）。
  // 预期：按行号合成 id 并串成线性链，默认回放与旧行为一致。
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
    std::fs::write(dir.join("s1.jsonl"), content).unwrap();

    let replay = store.load("s1").await.unwrap();
    assert_eq!(replay.messages, vec![user_msg("a"), user_msg("b")]);
    let nodes = store.list_nodes("s1").await.unwrap();
    assert_eq!(nodes[0].id, "legacy-2");
    assert_eq!(nodes[1].id, "legacy-3");
    assert_eq!(nodes[1].parent_id.as_deref(), Some("legacy-2"));
  }

  // 场景（44 号）：打标 → 重启（新 store 实例）→ list_snapshots 可见。
  // 预期：快照记录落盘、指向正确节点、load 回放无 UnknownRecordType
  // 诊断（本程序把 snapshot 当已知类型静默跳过）。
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

  // 场景（44 号）：无快照的会话 list_snapshots 返回空；重名允许且
  // 文件序保留（展示方取最后一条为最新）。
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
}
