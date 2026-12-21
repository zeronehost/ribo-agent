//! JSONL 会话存储：追加写、回放、hash 路径与逐键写锁。

use std::{
  collections::{HashMap, HashSet},
  path::PathBuf,
  sync::Arc,
  sync::atomic::{AtomicU64, Ordering},
};

use dashmap::DashMap;
use ra_agent::{
  error::{context_build_error, session_create_failed, session_hash_collision},
  session_meta::{SessionKind, SessionMeta},
};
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

/// 进程内记录序号：与时间戳一起构成记录 `id`。
static RECORD_SEQ: AtomicU64 = AtomicU64::new(0);

/// 生成 JSONL 消息记录的 `id`：`m{ts:x}-{seq:x}`，进程内唯一。
fn next_record_id(ts: i64) -> String {
  let seq = RECORD_SEQ.fetch_add(1, Ordering::Relaxed);
  format!("m{ts:x}-{seq:x}")
}

/// 快照记录的固定 `run_id`：快照不属于任何回合，仅作溯源标记。
/// 回放 / 投影按 `type` 过滤，该值不参与任何回合语义。
const SNAPSHOT_RUN_ID: &str = "snapshot";

/// JSONL 会话存储。
pub struct JsonlSessionStore {
  /// 会话文件目录（`data_dir/sessions`）。
  root: PathBuf,
  /// 逐键写锁：同键 append / delete 串行化。
  locks: DashMap<String, Arc<Mutex<()>>>,
  /// 运行链状态：按 `(session_key, run_id)` 记录回合内的落盘进度，
  /// 支撑逐轮增量追加时跳过已落盘前缀并续接 parent 链。
  /// 条目在回合收尾（`end_run_chain`）回收；进程崩溃残留的条目
  /// 随进程消失，且新回合 run_id 唯一，不会误命中。
  run_chains: DashMap<(String, String), RunChainState>,
}

/// 一次回合内的增量落盘进度。
#[derive(Debug, Clone)]
struct RunChainState {
  /// 本回合首批消息的挂接父节点（分支叶 id；`None` = 根链）。
  base_parent: Option<String>,
  /// 已写入的最后一条记录 id；`None` = 尚无记录。
  last_id: Option<String>,
  /// 已落盘的累计产出条数（按本回合 `new_messages` 前缀计）。
  persisted: usize,
}

/// 列举到的会话文件及其首行元数据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionFile {
  /// 文件路径。
  pub path: PathBuf,
  /// 首行 meta 里的原始键，与 `meta.key` 恒相等。
  pub key: String,
  /// 首行元数据。
  pub meta: SessionMeta,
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

/// 消息节点。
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

/// 命名快照记录：`type=snapshot` 行的读侧投影。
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

/// 长期记忆投影器读取的单条会话记录。
///
/// `line` 是 1-based 物理行号，是续投 / 排序的唯一键；不复用
/// [`MessageNode`]，因为投影还需要 `ts` 与 `run_end` 行号。
#[derive(Debug, Clone, PartialEq)]
pub struct ProjectionRecord {
  /// 记录所在 JSONL 行号（1-based，续投 / 排序唯一键）。
  pub line: usize,
  /// 记录归属的回合 id。
  pub run_id: String,
  /// 记录载荷。
  pub body: ProjectionBody,
}

/// 投影器关心的记录载荷（与 `WriteBody` 字段一一对应）。
#[derive(Debug, Clone, PartialEq)]
pub enum ProjectionBody {
  /// 权威消息；`ts` 为 Unix 毫秒（`created_at` 回填时转秒）。
  Message {
    /// 消息时间戳（Unix 毫秒）。
    ts: i64,
    /// 消息本体。
    message: Box<Message>,
  },
  /// 软阈值兜底快照：仅在该 run 无任何 `message` 时才参与投影。
  Partial {
    /// 快照时间戳（Unix 毫秒）。
    ts: i64,
    /// 快照内的消息列表。
    messages: Vec<Message>,
  },
  /// 回合闭合标记；`ts` 只作诊断，不参与续投排序。
  RunEnd {
    /// 闭合时间戳（Unix 毫秒）。
    ts: i64,
  },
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
  /// 命名快照记录：不参与转录回放，仅供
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
  /// `message` 记录，转录以 `partial` 兜底快照恢复。
  InterruptedRunRecovered,
  /// `parent_id` 指向不存在的节点；该节点按根处理，
  /// 回溯路径止于此处。
  DanglingParent,
}

impl JsonlSessionStore {
  /// 以会话文件目录创建存储（目录在首次写入时创建）。
  pub fn new(root: impl Into<PathBuf>) -> Self {
    Self {
      root: root.into(),
      locks: DashMap::new(),
      run_chains: DashMap::new(),
    }
  }

  /// 会话键的 hash：blake3 输出的 64 位小写十六进制串。
  ///
  /// # Errors
  ///
  /// 空键返回 `agent.session_create_failed`。
  fn session_hash(key: &str) -> RiboResult<String> {
    if key.is_empty() {
      return Err(session_create_failed("", "empty session key"));
    }
    Ok(blake3::hash(key.as_bytes()).to_hex().to_string())
  }

  /// 会话 JSONL 路径：hash 前两位做目录，hash 全文做文件名。
  ///
  /// # Errors
  ///
  /// 空键返回 `agent.session_create_failed`。
  fn session_path(&self, key: &str) -> RiboResult<PathBuf> {
    let hash = Self::session_hash(key)?;
    Ok(self.session_path_from_hash(&hash))
  }

  /// 由已算出的 hash 组装会话文件路径。
  fn session_path_from_hash(&self, hash: &str) -> PathBuf {
    self.root.join(&hash[..2]).join(format!("{hash}.jsonl"))
  }

  /// 追加一批消息（回合级原子写），每条记录携带本回合 `run_id`。
  ///
  /// 线性追加：`parent_id` 均为 `null`，回放时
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

  /// 追加一批消息并挂接到指定父节点。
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

    // hash 路径与逐键写锁（同键写入绝不并发）
    let hash = Self::session_hash(key)?;
    let lock = self.write_lock(&hash);
    let _guard = lock.lock().await;

    self
      .append_message_batch_locked(key, &hash, run_id, parent_id, messages)
      .await?;
    Ok(())
  }

  /// 逐轮增量落盘：把本回合尚未落盘的产出追加进转录并续接 parent 链。
  ///
  /// `messages` 传「截至当前的累计回合产出」（与 `LoopReport.new_messages`
  /// 同一口径）；实现按 [`begin_run_chain`](Self::begin_run_chain) 建立的
  /// 运行链状态跳过已落盘前缀，只追加新增部分：首批挂到回合基点
  /// （分支叶或根），后续批次续接上一条记录，落盘进度随之推进。多次
  /// 调用幂等——重复传入已落盘前缀不产生重复记录。回合收尾由
  /// [`end_run_chain`](Self::end_run_chain) 回收状态。
  ///
  /// 与 [`append_with_parent`](Self::append_with_parent) 共用逐键写锁与
  /// 记录格式；每条记录 `ts` 取消息自身时间戳（产生时刻而非落盘时刻）。
  ///
  /// # Errors
  ///
  /// 同 [`append_with_parent`](Self::append_with_parent) 的错误语义。
  pub async fn append_run_progress(
    &self,
    key: &str,
    run_id: &str,
    messages: &[Message],
  ) -> RiboResult<()> {
    // 读取进度快照；无条目视为全新回合（根链起步）
    let state = self
      .run_chains
      .entry((key.to_string(), run_id.to_string()))
      .or_insert_with(|| RunChainState {
        base_parent: None,
        last_id: None,
        persisted: 0,
      })
      .clone();

    // 跳过已落盘前缀：本回合产出只增不减，按条数前缀对齐
    let skip = state.persisted.min(messages.len());
    if skip >= messages.len() {
      return Ok(());
    }
    let new_messages = &messages[skip..];
    // 首批挂回合基点（分支叶或根）；已写过则续接上一条记录
    let first_parent = state.last_id.clone().or(state.base_parent.clone());

    // hash 路径与逐键写锁（同键写入绝不并发）
    let hash = Self::session_hash(key)?;
    let lock = self.write_lock(&hash);
    let _guard = lock.lock().await;

    let last_id = self
      .append_message_batch_locked(
        key,
        &hash,
        run_id,
        first_parent.as_deref(),
        new_messages,
      )
      .await?;

    // 推进落盘进度。同 `(key, run_id)` 的写入按构造串行：循环逐轮触发、
    // 门面收尾在循环返回之后，无需额外互斥
    if let Some(mut st) = self
      .run_chains
      .get_mut(&(key.to_string(), run_id.to_string()))
    {
      st.persisted = skip + new_messages.len();
      st.last_id = Some(last_id);
    }
    tracing::info!(
      session_key = %key,
      run_id = %run_id,
      appended = new_messages.len(),
      persisted = skip + new_messages.len(),
      "run progress appended"
    );
    Ok(())
  }

  /// 登记回合的运行链状态：记录本回合首批消息的挂接基点。
  ///
  /// 在回合启动前调用——分支续写传目标叶节点 id，普通回合传 `None`；
  /// 同 `(key, run_id)` 已有条目时保留原状（幂等）。
  pub fn begin_run_chain(
    &self,
    key: &str,
    run_id: &str,
    base_parent: Option<&str>,
  ) {
    self
      .run_chains
      .entry((key.to_string(), run_id.to_string()))
      .or_insert_with(|| RunChainState {
        base_parent: base_parent.map(str::to_string),
        last_id: None,
        persisted: 0,
      });
  }

  /// 回收回合的运行链状态（回合收尾调用，成败都回收）。
  pub fn end_run_chain(&self, key: &str, run_id: &str) {
    self
      .run_chains
      .remove(&(key.to_string(), run_id.to_string()));
  }

  /// 写入一批消息记录（调用方已持逐键写锁），返回最后一条记录 id。
  ///
  /// 首次写入前建立文件与首行 meta；每条记录的 `ts` 取消息自身时间戳，
  /// 批内按 `first_parent` 链式衔接。非空批次才允许进入。
  ///
  /// # Errors
  ///
  /// 目录创建 / 序列化 / 写入失败 → `agent.session_create_failed`。
  async fn append_message_batch_locked(
    &self,
    key: &str,
    hash: &str,
    run_id: &str,
    first_parent: Option<&str>,
    messages: &[Message],
  ) -> RiboResult<String> {
    debug_assert!(!messages.is_empty(), "空批次由调用方拦截，不产生 IO");
    let path = self.session_path_from_hash(hash);

    // 首次写入前建立文件与首行 meta；当前已持写锁，create_session 内部不再拿锁
    self
      .create_session(key, &SessionMeta::user(key.to_string(), now_ms()))
      .await?;

    let mut file = OpenOptions::new()
      .create(true)
      .append(true)
      .open(&path)
      .await
      .map_err(|err| {
        session_create_failed(key, format!("open session file: {err}"))
      })?;

    // 单次 write_all 尽量压低「写入一半」的窗口，但不承诺单系统调用
    // （write_all 内部可能多次 write）；并发 load 读到跨批次半行时由
    // load 的 CorruptLine 诊断兜底，重新 load 可自愈。
    let mut buffer = String::new();
    let mut current_parent = first_parent.map(str::to_string);
    for message in messages {
      // 记录 ts 取消息自身时间戳：批量落盘时保留每条消息的产生时刻，
      // 而非统一取落盘时刻
      let ts = message.timestamp();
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
    // 写时强同步：正常转录与 compaction 同等耐久性，
    // 进程崩溃 / 断电时已写入的回合产出不丢。LLM 单轮数十秒，
    // 几毫秒刷盘成本可忽略。
    file.sync_all().await.map_err(|err| {
      session_create_failed(key, format!("sync session file: {err}"))
    })?;

    tracing::info!(
      session_key = %key,
      run_id = %run_id,
      parent_id = ?first_parent,
      messages = messages.len(),
      "session transcript appended"
    );
    Ok(current_parent.expect("非空批次至少写入一条记录"))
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
    let hash = Self::session_hash(key)?;
    let path = self.session_path_from_hash(&hash);
    let lock = self.write_lock(&hash);
    let _guard = lock.lock().await;

    self
      .create_session(key, &SessionMeta::user(key.to_string(), now_ms()))
      .await?;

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

    let mut file = OpenOptions::new()
      .create(true)
      .append(true)
      .open(&path)
      .await
      .map_err(|err| {
        session_create_failed(key, format!("open session file: {err}"))
      })?;

    let mut buffer = String::new();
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

  /// 追加一条软阈值兜底快照。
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

    let hash = Self::session_hash(key)?;
    let lock = self.write_lock(&hash);
    let _guard = lock.lock().await;

    let mut file = self.open_for_append(key, &hash).await?;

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

  /// 追加一条回合闭合标记。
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
    let hash = Self::session_hash(key)?;
    let lock = self.write_lock(&hash);
    let _guard = lock.lock().await;

    let mut file = self.open_for_append(key, &hash).await?;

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

  /// 追加一条命名快照记录。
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
    let hash = Self::session_hash(key)?;
    let lock = self.write_lock(&hash);
    let _guard = lock.lock().await;

    let mut file = self.open_for_append(key, &hash).await?;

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
    let path = self.session_path(key)?;
    if !fs::try_exists(&path).await.unwrap_or(false) {
      return Ok(Vec::new());
    }
    let content = fs::read_to_string(&path).await.map_err(|err| {
      context_build_error(key, format!("read session file: {err}"))
    })?;
    Ok(Self::collect_replay(key, &content).snapshots)
  }

  /// 打开会话文件追加写（逐键锁由调用方持有）。
  ///
  /// 首次写入前创建文件并写首行 meta；调用方已持写锁，内部不再拿锁。
  async fn open_for_append(
    &self,
    key: &str,
    hash: &str,
  ) -> RiboResult<tokio::fs::File> {
    self
      .create_session(key, &SessionMeta::user(key.to_string(), now_ms()))
      .await?;
    let path = self.session_path_from_hash(hash);
    OpenOptions::new()
      .create(true)
      .append(true)
      .open(&path)
      .await
      .map_err(|err| {
        session_create_failed(key, format!("open session file: {err}"))
      })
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
    let path = self.session_path(key)?;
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

  /// 按指定节点（叶或任意历史节点）回溯历史路径；传入非叶节点即得到「到该节点为止」的前缀。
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
    let path = self.session_path(key)?;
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
    let hash = Self::session_hash(key)?;
    let path = self.session_path_from_hash(&hash);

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

    // 分支回溯：按 id 找叶节点，沿 parent_id 逐级回溯，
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
    // 回合的恢复消息位于其后新回合的 message 之前。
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

    // TornTail 物理截断自愈：坏行永久留在文件里会让
    // 每次回放都重复报诊断，且后续 append 会在半行之后继续追加。
    if collected.torn_tail {
      self.truncate_torn_tail(key, &hash, &path, &content).await;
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

  /// 会话文件的磁盘路径（诊断与测试使用；回放按行解析）。
  ///
  /// # Errors
  ///
  /// 空键返回 `agent.session_create_failed`。
  pub fn session_file_path(&self, key: &str) -> RiboResult<PathBuf> {
    self.session_path(key)
  }

  /// 会话文件是否存在（IO 错误按不存在处理并告警）。
  pub async fn exists(&self, key: &str) -> bool {
    let Ok(hash) = Self::session_hash(key) else {
      return false;
    };
    let path = self.session_path_from_hash(&hash);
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
    let hash = Self::session_hash(key)?;
    let path = self.session_path_from_hash(&hash);

    let lock = self.write_lock(&hash);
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
  /// 只扫 hash 分片目录，根目录旧文件不再返回。
  pub async fn list_keys(&self) -> RiboResult<Vec<String>> {
    Ok(
      self
        .list_session_files()
        .await?
        .into_iter()
        .map(|file| file.key)
        .collect(),
    )
  }

  /// 列举新格式会话文件及其首行元数据。
  ///
  /// 只认两位小写 hex 子目录下的 64 位小写 hex 文件名。命名不合规的条目
  /// 忽略并记 debug（用户可能放置杂文件）；命名合规但 meta 缺失或损坏的
  /// 跳过并记 warn。
  ///
  /// # Errors
  ///
  /// 读取 sessions 目录失败 → `agent.session_create_failed`。
  pub async fn list_session_files(&self) -> RiboResult<Vec<SessionFile>> {
    let mut files = Vec::new();
    if !fs::try_exists(&self.root).await.unwrap_or(false) {
      return Ok(files);
    }

    let mut dirs = fs::read_dir(&self.root).await.map_err(|err| {
      session_create_failed("", format!("list sessions dir: {err}"))
    })?;
    while let Some(entry) = dirs.next_entry().await.map_err(|err| {
      session_create_failed("", format!("read sessions dir entry: {err}"))
    })? {
      if !entry.file_type().await.is_ok_and(|kind| kind.is_dir()) {
        continue;
      }
      let name = entry.file_name();
      let Some(dir_name) = name.to_str() else {
        continue;
      };
      if !is_lower_hex(dir_name, 2) {
        tracing::debug!(
          dir = %entry.path().display(),
          "skip non-hex session subdirectory"
        );
        continue;
      }

      let mut entries = match fs::read_dir(entry.path()).await {
        Ok(entries) => entries,
        Err(err) => {
          tracing::warn!(
            dir = %entry.path().display(),
            error = %err,
            "read session subdirectory failed"
          );
          continue;
        }
      };
      while let Some(file) = entries.next_entry().await.map_err(|err| {
        session_create_failed("", format!("read sessions dir entry: {err}"))
      })? {
        let path = file.path();
        let name = file.file_name();
        let Some(file_name) = name.to_str() else {
          continue;
        };
        let Some(stem) = file_name.strip_suffix(".jsonl") else {
          tracing::debug!(file = %path.display(), "skip non-session file");
          continue;
        };
        if !is_lower_hex(stem, 64) {
          tracing::debug!(file = %path.display(), "skip non-session file");
          continue;
        }
        match Self::read_meta(&path).await {
          Ok(Some(meta)) => files.push(SessionFile {
            path,
            key: meta.key.clone(),
            meta,
          }),
          Ok(None) => tracing::warn!(
            file = %path.display(),
            "skip session file without meta"
          ),
          Err(err) => tracing::warn!(
            file = %path.display(),
            error = %err,
            "skip session file with corrupt meta"
          ),
        }
      }
    }
    Ok(files)
  }

  /// 按会话键读取首行 meta（[`Self::read_meta`] 的按键便捷入口）。
  ///
  /// # Errors
  ///
  /// 空 key 或 meta 损坏 → `agent.session_create_failed`。
  pub async fn session_meta(
    &self,
    key: &str,
  ) -> RiboResult<Option<SessionMeta>> {
    let path = self.session_path(key)?;
    Self::read_meta(&path).await
  }

  /// 读取会话文件首行 meta。
  ///
  /// `Ok(None)` 表示文件不存在或首行不是 meta；`Err` 表示首行是 meta
  /// 但 JSON 损坏、字段类型非法或读文件失败。缺字段按 User / None / 0 默认。
  ///
  /// # Errors
  ///
  /// 首行 meta 解析失败 → `agent.session_create_failed`。
  pub async fn read_meta(
    path: &std::path::Path,
  ) -> RiboResult<Option<SessionMeta>> {
    let content = match fs::read_to_string(path).await {
      Ok(content) => content,
      Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
        return Ok(None);
      }
      Err(err) => {
        return Err(session_create_failed(
          path.display().to_string(),
          format!("read session file: {err}"),
        ));
      }
    };
    let Some(first) = content.lines().next() else {
      return Ok(None);
    };
    let value: serde_json::Value =
      serde_json::from_str(first.trim()).map_err(|err| {
        session_create_failed(
          path.display().to_string(),
          format!("parse meta record: {err}"),
        )
      })?;
    if value.get("type").and_then(serde_json::Value::as_str) != Some("meta") {
      return Ok(None);
    }
    let key = value
      .get("key")
      .and_then(serde_json::Value::as_str)
      .ok_or_else(|| {
        session_create_failed(
          path.display().to_string(),
          "meta record missing key",
        )
      })?;
    let kind = match value.get("kind").and_then(serde_json::Value::as_str) {
      Some("subagent") => SessionKind::Subagent,
      Some("user") | None => SessionKind::User,
      Some(other) => {
        return Err(session_create_failed(
          path.display().to_string(),
          format!("invalid session kind: {other}"),
        ));
      }
    };
    let parent_session_key = match value.get("parent_session_key") {
      None | Some(serde_json::Value::Null) => None,
      Some(serde_json::Value::String(parent)) => Some(parent.clone()),
      Some(_) => {
        return Err(session_create_failed(
          path.display().to_string(),
          "invalid parent_session_key",
        ));
      }
    };
    let created_at = match value.get("created_at") {
      None => 0,
      Some(value) => value.as_i64().ok_or_else(|| {
        session_create_failed(path.display().to_string(), "invalid created_at")
      })?,
    };
    Ok(Some(SessionMeta {
      key: key.to_string(),
      kind,
      parent_session_key,
      created_at,
    }))
  }

  /// 确保会话首行 meta 为指定形态（子代理会话标记的落盘入口）。
  ///
  /// 持 `write_lock(hash)` 调 [`Self::create_session`]：目标不存在时
  /// 写入 `meta`；已存在且首行 meta 的 key 一致时幂等成功（不覆盖，
  /// 既有 kind 保持不变）；key 不一致报 hash 碰撞、meta 损坏报创建失败。
  ///
  /// # Errors
  ///
  /// 同 [`Self::create_session`] 的错误语义。
  pub async fn ensure_meta(
    &self,
    key: &str,
    meta: &SessionMeta,
  ) -> RiboResult<()> {
    let hash = Self::session_hash(key)?;
    let lock = self.write_lock(&hash);
    let _guard = lock.lock().await;
    self.create_session(key, meta).await
  }

  /// 创建会话文件并写首行 meta。
  ///
  /// 内部不拿锁：调用方须先持有 `write_lock(hash)`，避免重入死锁。
  /// 目标已存在时按首行 meta 区分幂等成功、hash 碰撞与 meta 损坏。
  ///
  /// # Errors
  ///
  /// 键不一致、hash 碰撞、meta 损坏或写盘失败 → `agent.session_create_failed`
  /// 或 `agent.session_hash_collision`。
  async fn create_session(
    &self,
    key: &str,
    meta: &SessionMeta,
  ) -> RiboResult<()> {
    if meta.key != key {
      return Err(session_create_failed(
        key,
        format!("meta key mismatch: {}", meta.key),
      ));
    }
    let hash = Self::session_hash(key)?;
    let path = self.session_path_from_hash(&hash);
    fs::create_dir_all(path.parent().unwrap_or(&self.root))
      .await
      .map_err(|err| {
        session_create_failed(key, format!("create sessions dir: {err}"))
      })?;

    if fs::try_exists(&path).await.unwrap_or(false) {
      let len = fs::metadata(&path)
        .await
        .map_err(|err| {
          session_create_failed(key, format!("stat session file: {err}"))
        })?
        .len();
      if len > 0 {
        return match Self::read_meta(&path).await {
          Ok(Some(existing)) if existing.key == key => Ok(()),
          Ok(Some(_)) => Err(session_hash_collision(key)),
          Ok(None) => Err(session_create_failed(
            key,
            format!("existing session file has no meta: {}", path.display()),
          )),
          Err(err) => Err(session_create_failed(
            key,
            format!("existing session file has corrupt meta: {err}"),
          )),
        };
      }
      // 0 字节文件是 torn tail 截断后的中间态，按未初始化处理
      fs::remove_file(&path).await.map_err(|err| {
        session_create_failed(key, format!("remove empty session file: {err}"))
      })?;
    }

    let tmp = self.root.join(&hash[..2]).join(format!(
      ".{hash}.tmp.{}.{}",
      std::process::id(),
      RECORD_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let mut file = OpenOptions::new()
      .create_new(true)
      .write(true)
      .open(&tmp)
      .await
      .map_err(|err| {
        session_create_failed(key, format!("create temp session file: {err}"))
      })?;
    let line = self.render_meta(meta)?;
    file.write_all(line.as_bytes()).await.map_err(|err| {
      session_create_failed(key, format!("write meta record: {err}"))
    })?;
    file.sync_all().await.map_err(|err| {
      session_create_failed(key, format!("sync meta record: {err}"))
    })?;
    drop(file);
    fs::rename(&tmp, &path).await.map_err(|err| {
      session_create_failed(key, format!("rename temp session file: {err}"))
    })?;
    tracing::info!(session_key = %key, "session file created");
    Ok(())
  }

  /// TornTail 物理截断自愈：把文件截回最后一个合法 `\n` 处。
  ///
  /// 持逐键写锁，避免与并发 `append` / `delete` 竞争；锁内二次核对
  /// 当前文件长度，已变小（被并发修复）则跳过。失败仅告警，不影响
  /// 本次回放结果——自愈是尽力而为，不是正确性依赖。
  async fn truncate_torn_tail(
    &self,
    key: &str,
    hash: &str,
    path: &std::path::Path,
    content: &str,
  ) {
    // 末行损坏时，最后合法内容止于最后一个 '\n'；无 '\n' 说明整份
    // 文件只有半行（甚至 meta 都没写完），截断到 0。
    let valid_len = content.rfind('\n').map_or(0, |i| i + 1) as u64;

    let lock = self.write_lock(hash);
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

  /// 取（必要时创建）某 hash 的写锁，返回克隆的 `Arc` 以便跨 await 使用。
  fn write_lock(&self, hash: &str) -> Arc<Mutex<()>> {
    self
      .locks
      .entry(hash.to_string())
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
          // 快照记录只是节点标签：不进转录、不决定读取起点；解析失败与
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
  fn render_meta(&self, meta: &SessionMeta) -> RiboResult<String> {
    let record = WriteRecord {
      v: RECORD_VERSION,
      body: WriteBody::Meta {
        key: &meta.key,
        kind: meta.kind,
        parent_session_key: meta.parent_session_key.as_deref(),
        created_at: meta.created_at,
      },
    };
    let line = serde_json::to_string(&record).map_err(|err| {
      session_create_failed(
        meta.key.as_str(),
        format!("serialize meta record: {err}"),
      )
    })?;
    Ok(format!("{line}\n"))
  }

  /// 供长期记忆投影器读取会话 JSONL。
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
    let path = self.session_path(key)?;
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

/// 判断字符串是否为指定长度的小写十六进制串。
fn is_lower_hex(text: &str, len: usize) -> bool {
  text.len() == len
    && text
      .bytes()
      .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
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
    kind: SessionKind,
    parent_session_key: Option<&'a str>,
    created_at: i64,
  },
  Message {
    ts: i64,
    /// 消息唯一标识；回放据此构建分支拓扑索引，
    /// 也是 `parent_id` 的指向目标。
    id: String,
    /// 产出该消息的回合唯一标识；同一回合的
    /// 成功落盘与失败补写共用同一 ID。旧文件无此字段，回放按线性
    /// 顺序照常处理（serde 缺字段不影响手写 Value 解析路径）。
    run_id: &'a str,
    /// 父节点指向；`null` = 追加到线性尾部（回放按文件序解析为前一条），
    /// `Some(id)` = 从历史节点分支。
    parent_id: Option<&'a str>,
    message: &'a Message,
  },
  /// 软阈值兜底快照：写「截至当前的全部回合产出」。
  /// 回放以 `message` 记录为权威，仅当回合中断且无任何 `message` 记录时
  /// 以此恢复；因此同一回合的多次快照不会造成重复。
  Partial {
    run_id: &'a str,
    messages: &'a [Message],
    created_at: i64,
  },
  /// 回合闭合标记：出现即表示该 `run_id` 的落盘
  /// 已结束（成功全量落盘或失败补写完成），其 `partial` 记录可安全忽略。
  RunEnd { run_id: &'a str, created_at: i64 },
  /// 摘要旁路记录：纯缓存，不截断 / 不删除任何 message，
  /// 也不决定模型读取起点。`v` 保持 1（硬切换不靠版本号区分）。
  Compaction {
    summary: &'a str,
    /// 指纹以十进制字符串写入，避免 JSON 数字精度问题。
    checkpoint: String,
    model: &'a str,
    ts: i64,
    /// 结构化摘要原始 JSON（新增可选字段）；`None` 时不写入，
    /// 旧程序读新记录按 serde 默认忽略未知字段，兼容已核实。
    #[serde(skip_serializing_if = "Option::is_none")]
    summary_json: Option<&'a serde_json::Value>,
    /// 压缩时保留的近期消息节点 id（新增可选字段）：压缩对比视图
    /// 据此精确重建「当时送入模型的序列」。仅新会话（message 记录带
    /// id）写入；旧会话传 `None`——不得对旧记录写出引用不存在 id 的
    /// 字段。`None` 时不写入，读取兼容同 `summary_json`。
    #[serde(skip_serializing_if = "Option::is_none")]
    kept_message_ids: Option<&'a [String]>,
  },
  /// 命名快照记录：给节点起名字的标签，不进转录。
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
/// `None`——新旧格式两侧兼容（兼容性已核实）。
#[derive(Deserialize)]
struct CompactionRecord {
  summary: String,
  checkpoint: String,
  model: String,
  ts: i64,
  /// 结构化摘要原始 JSON；旧记录无此字段时为 `None`。
  summary_json: Option<serde_json::Value>,
  // `kept_message_ids`（可选字段）不由本结构读出：回放模块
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
  use ra_agent::error::{SESSION_CREATE_FAILED, SESSION_HASH_COLLISION};
  use ra_core::message::{
    AssistantMessage, Content, Message, TextContent, UserContent,
  };

  /// 构造一条用户文本消息。
  fn user_msg(text: &str) -> Message {
    Message::User(ra_core::message::UserMessage {
      visibility: None,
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

  /// 测试辅助：按 key 取会话文件路径，并按需创建父目录。
  fn session_file(dir: &std::path::Path, key: &str) -> std::path::PathBuf {
    let store = JsonlSessionStore::new(dir);
    let path = store.session_file_path(key).expect("session path");
    if let Some(parent) = path.parent() {
      std::fs::create_dir_all(parent).expect("create session dir");
    }
    path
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
    let file = session_file(&dir, "s1");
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
          kind: SessionKind::User,
          parent_session_key: None,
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

    let file = session_file(&dir, "s1");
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

  /// hash 文件名：固定 64 位小写 hex、前两位目录、同键稳定、不同键不同。
  #[test]
  fn session_path_uses_stable_hash_layout() {
    let dir =
      crate::test_util::test_dir("session_path_uses_stable_hash_layout");
    let store = JsonlSessionStore::new(dir);

    let path = store.session_file_path("s1").expect("s1 path");
    let name = path.file_name().unwrap().to_str().unwrap();
    let stem = name.strip_suffix(".jsonl").expect("jsonl 后缀");
    assert_eq!(stem.len(), 64);
    assert!(is_lower_hex(stem, 64));
    let prefix = path
      .parent()
      .unwrap()
      .file_name()
      .unwrap()
      .to_str()
      .unwrap();
    assert_eq!(prefix, &stem[..2]);

    assert_eq!(path, store.session_file_path("s1").expect("稳定路径"));
    assert_ne!(path, store.session_file_path("s2").expect("不同键路径"));
    assert!(store.session_file_path("").is_err());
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
    let file = session_file(&dir, "s1");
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

    let content = std::fs::read_to_string(session_file(&dir, "solo")).unwrap();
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
    std::fs::write(session_file(&dir, "s1"), content).unwrap();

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

    let file = session_file(&dir, "s1");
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

  // 场景：消息记录携带 id / parent_id / run_id 预留字段。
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

    let content = std::fs::read_to_string(session_file(&dir, "s1")).unwrap();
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

  // 场景：TornTail 物理截断自愈。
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
          kind: SessionKind::User,
          parent_session_key: None,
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
    std::fs::write(session_file(&dir, "s1"), &content).unwrap();

    let replay = store.load("s1").await.unwrap();
    assert_eq!(replay.messages, vec![valid.clone()]);
    assert!(
      replay
        .diagnostics
        .iter()
        .any(|d| d.code == ReplayDiagnosticCode::TornTail)
    );

    // 文件已截断：半行（ts=3，合法记录为 ts=2，以此区分）不再存在，且以换行结尾
    let truncated = std::fs::read_to_string(session_file(&dir, "s1")).unwrap();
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
      session_file(&dir, "solo"),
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
    assert_eq!(
      std::fs::metadata(session_file(&dir, "solo")).unwrap().len(),
      0
    );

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
          kind: SessionKind::User,
          parent_session_key: None,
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
    std::fs::write(session_file(&dir, "s1"), &content).unwrap();

    let replay = store.load("s1").await.unwrap();
    assert_eq!(replay.messages, vec![valid]);
    assert!(
      replay
        .diagnostics
        .iter()
        .any(|d| d.code == ReplayDiagnosticCode::CorruptLine)
    );
    assert_eq!(
      std::fs::read_to_string(session_file(&dir, "s1")).unwrap(),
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

    let content = std::fs::read_to_string(session_file(&dir, "solo")).unwrap();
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

  // 场景：从历史节点分支写入，活跃叶与历史叶各自回放。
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
        kind: SessionKind::User,
        parent_session_key: None,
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
    std::fs::write(session_file(&dir, "s1"), content).unwrap();

    let replay = store.load("s1").await.unwrap();
    assert_eq!(replay.messages, vec![user_msg("a"), user_msg("b")]);
    let nodes = store.list_nodes("s1").await.unwrap();
    assert_eq!(nodes[0].id, "legacy-2");
    assert_eq!(nodes[1].id, "legacy-3");
    assert_eq!(nodes[1].parent_id.as_deref(), Some("legacy-2"));
  }

  // 场景：打标 → 重启（新 store 实例）→ list_snapshots 可见。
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

  // 场景：无快照的会话 list_snapshots 返回空；重名允许且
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

  /// 测试辅助：按 key 写一行原始文本到会话文件。
  fn write_raw_session(dir: &std::path::Path, key: &str, content: &str) {
    std::fs::write(session_file(dir, key), content)
      .expect("write raw session file");
  }

  /// 测试辅助：渲染一行 meta 文本。
  fn meta_line(key: &str, created_at: i64) -> String {
    serde_json::to_string(&WriteRecord {
      v: RECORD_VERSION,
      body: WriteBody::Meta {
        key,
        kind: SessionKind::User,
        parent_session_key: None,
        created_at,
      },
    })
    .expect("serialize meta")
  }

  // 场景：read_meta 区分「无 meta」与「meta 损坏」，缺字段按默认解析。
  // 预期：文件不存在 / 首行非 meta → Ok(None)；首行是 meta 但 JSON 损坏 → Err；
  // 旧 meta 缺 kind / parent / created_at → User / None / 0。
  #[tokio::test]
  async fn read_meta_distinguishes_missing_and_corrupt() {
    let dir =
      crate::test_util::test_dir("read_meta_distinguishes_missing_and_corrupt");

    let missing = session_file(&dir, "missing");
    assert!(
      JsonlSessionStore::read_meta(&missing)
        .await
        .unwrap()
        .is_none()
    );

    write_raw_session(&dir, "not-meta", "{\"v\":1,\"type\":\"message\"}\n");
    let not_meta = session_file(&dir, "not-meta");
    assert!(
      JsonlSessionStore::read_meta(&not_meta)
        .await
        .unwrap()
        .is_none()
    );

    write_raw_session(
      &dir,
      "corrupt",
      "{\"v\":1,\"type\":\"meta\",\"key\":\"corrupt\",\n",
    );
    let corrupt = session_file(&dir, "corrupt");
    assert!(JsonlSessionStore::read_meta(&corrupt).await.is_err());

    write_raw_session(
      &dir,
      "legacy",
      "{\"v\":1,\"type\":\"meta\",\"key\":\"legacy\"}\n",
    );
    let legacy = session_file(&dir, "legacy");
    let meta = JsonlSessionStore::read_meta(&legacy)
      .await
      .unwrap()
      .expect("legacy meta");
    assert_eq!(meta.key, "legacy");
    assert_eq!(meta.kind, SessionKind::User);
    assert_eq!(meta.parent_session_key, None);
    assert_eq!(meta.created_at, 0);
  }

  // 场景：read_meta 读取完整 meta（含 kind / parent / created_at），忽略 v。
  // 预期：三个字段原样还原。
  #[tokio::test]
  async fn read_meta_parses_all_fields_and_ignores_v() {
    let dir =
      crate::test_util::test_dir("read_meta_parses_all_fields_and_ignores_v");
    let line = r#"{"v":1,"type":"meta","key":"s1","kind":"subagent","parent_session_key":"parent","created_at":1234}"#;
    write_raw_session(&dir, "s1", &format!("{line}\n"));

    let path = session_file(&dir, "s1");
    let meta = JsonlSessionStore::read_meta(&path)
      .await
      .unwrap()
      .expect("meta");
    assert_eq!(meta.key, "s1");
    assert_eq!(meta.kind, SessionKind::Subagent);
    assert_eq!(meta.parent_session_key.as_deref(), Some("parent"));
    assert_eq!(meta.created_at, 1234);
  }

  // 场景：create_session 目标已存在的三分支。
  // 预期：key 一致幂等；key 不一致报创建失败；首行 key 不符报 hash 碰撞；
  // meta 损坏报创建失败且不误报碰撞。
  #[tokio::test]
  async fn create_session_existing_file_branches() {
    let dir =
      crate::test_util::test_dir("create_session_existing_file_branches");
    let store = JsonlSessionStore::new(dir.clone());

    store.append("s1", "r1", &[user_msg("hi")]).await.unwrap();
    store
      .create_session("s1", &SessionMeta::user("s1".to_string(), 999))
      .await
      .expect("key 一致应幂等成功");
    let path = session_file(&dir, "s1");
    let content = std::fs::read_to_string(&path).unwrap();
    assert_eq!(content.lines().count(), 2, "幂等不应重写文件");

    let err = store
      .create_session("s1", &SessionMeta::user("other".to_string(), 1))
      .await
      .expect_err("key 不一致应失败");
    assert_eq!(err.code(), SESSION_CREATE_FAILED);

    // 目标文件首行 meta 的 key 不是请求 key：真 hash 碰撞
    write_raw_session(&dir, "s1", &format!("{}\n", meta_line("s2", 1)));
    let err = store
      .create_session("s1", &SessionMeta::user("s1".to_string(), 2))
      .await
      .expect_err("hash 碰撞应失败");
    assert_eq!(err.code(), SESSION_HASH_COLLISION);

    // 首行是 meta 但 JSON 不完整：meta 损坏
    write_raw_session(
      &dir,
      "s1",
      "{\"v\":1,\"type\":\"meta\",\"key\":\"s1\",\n",
    );
    let err = store
      .create_session("s1", &SessionMeta::user("s1".to_string(), 2))
      .await
      .expect_err("meta 损坏应失败");
    assert_eq!(err.code(), SESSION_CREATE_FAILED);
    assert_ne!(err.code(), SESSION_HASH_COLLISION);
  }

  // 场景：列举只认 hash 分片目录的新格式。
  // 预期：根目录旧 .jsonl、非两位 hex 子目录、非 64 hex 文件名、meta 损坏文件都不返回。
  #[tokio::test]
  async fn list_session_files_only_scans_new_layout() {
    let dir =
      crate::test_util::test_dir("list_session_files_only_scans_new_layout");
    let store = JsonlSessionStore::new(dir.clone());
    store.append("s1", "r1", &[user_msg("hi")]).await.unwrap();

    std::fs::write(dir.join("old.jsonl"), format!("{}\n", meta_line("old", 1)))
      .expect("write legacy root file");
    let wrong_dir = dir.join("zz").join(format!("{}.jsonl", "a".repeat(64)));
    std::fs::create_dir_all(wrong_dir.parent().unwrap()).unwrap();
    std::fs::write(&wrong_dir, format!("{}\n", meta_line("wrong-dir", 1)))
      .unwrap();
    let bad_name = dir.join("ab").join("short.jsonl");
    std::fs::create_dir_all(bad_name.parent().unwrap()).unwrap();
    std::fs::write(&bad_name, format!("{}\n", meta_line("bad-name", 1)))
      .unwrap();
    write_raw_session(&dir, "corrupt", "{\"v\":1,\"type\":\"meta\",\n");

    let files = store.list_session_files().await.unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].key, "s1");
    assert_eq!(files[0].key, files[0].meta.key);
    assert_eq!(store.list_keys().await.unwrap(), vec!["s1".to_string()]);
  }

  // 场景：所有写入方法都落在 hash 分片目录。
  // 预期：append / compaction / partial / run_end / snapshot 共用同一路径，
  // 各读取方法都能从该路径回放或列举。
  #[tokio::test]
  async fn all_write_paths_use_hash_layout() {
    let dir = crate::test_util::test_dir("all_write_paths_use_hash_layout");
    let store = JsonlSessionStore::new(dir);
    let cache = CompactionCache {
      last_summary: "summary".to_string(),
      checkpoint_fingerprint: 1,
      summarizer_model: "mock".to_string(),
      generated_at: 2,
      summary_json: None,
    };

    store.append("s1", "r1", &[user_msg("hi")]).await.unwrap();
    store.append_compaction("s1", &cache, None).await.unwrap();
    store
      .append_partial("s1", "r1", &[user_msg("p")])
      .await
      .unwrap();
    store.append_run_end("s1", "r1").await.unwrap();
    store.append_snapshot("s1", "snap", "m1-0").await.unwrap();

    assert!(store.session_file_path("s1").unwrap().exists());
    assert!(store.load("s1").await.is_ok());
    assert!(store.list_snapshots("s1").await.is_ok());
    assert!(store.load_compaction("s1").await.is_ok());
    assert!(store.load_projection("s1").await.is_ok());
    assert!(store.list_nodes("s1").await.is_ok());
    assert!(store.exists("s1").await);
  }
}
