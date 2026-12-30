use super::*;

/// JSONL 记录版本号。
pub(crate) const RECORD_VERSION: u32 = 1;

/// 进程内记录序号：与时间戳一起构成记录 `id`。
pub(crate) static RECORD_SEQ: AtomicU64 = AtomicU64::new(0);

/// 生成 JSONL 消息记录的 `id`：`m{ts:x}-{seq:x}`，进程内唯一。
pub(crate) fn next_record_id(ts: i64) -> String {
  let seq = RECORD_SEQ.fetch_add(1, Ordering::Relaxed);
  format!("m{ts:x}-{seq:x}")
}

/// 快照记录的固定 `run_id`：快照不属于任何回合，仅作溯源标记。
/// 回放 / 投影按 `type` 过滤，该值不参与任何回合语义。
pub(crate) const SNAPSHOT_RUN_ID: &str = "snapshot";

/// JSONL 会话存储。
pub struct JsonlSessionStore {
  /// 会话文件目录（`data_dir/sessions`）。
  pub(crate) root: PathBuf,
  /// 逐键写锁：同键 append / delete 串行化。
  pub(crate) locks: DashMap<String, Arc<Mutex<()>>>,
  /// 运行链状态：按 `(session_key, run_id)` 记录回合内的落盘进度，
  /// 支撑逐轮增量追加时跳过已落盘前缀并续接 parent 链。
  /// 条目在回合收尾（`end_run_chain`）回收；进程崩溃残留的条目
  /// 随进程消失，且新回合 run_id 唯一，不会误命中。
  pub(crate) run_chains: DashMap<(String, String), RunChainState>,
}

/// 一次回合内的增量落盘进度。
#[derive(Debug, Clone)]
pub(crate) struct RunChainState {
  /// 本回合首批消息的挂接父节点（分支叶 id；`None` = 根链）。
  pub(crate) base_parent: Option<String>,
  /// 已写入的最后一条记录 id；`None` = 尚无记录。
  pub(crate) last_id: Option<String>,
  /// 已落盘的累计产出条数（按本回合 `new_messages` 前缀计）。
  pub(crate) persisted: usize,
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
pub(crate) struct ReplayCollection {
  /// 全部消息节点（含旁路分支），按文件序。
  pub(crate) nodes: Vec<MessageNode>,
  /// 产出过 message 记录的 run_id 集合（用于 partial 与 message 优先判定）。
  pub(crate) message_run_ids: HashSet<String>,
  /// 每回合最后一个 partial 快照。
  pub(crate) partials: Vec<(usize, String, Vec<Message>)>,
  /// run_end 闭合标记集合。
  pub(crate) completed_runs: HashSet<String>,
  /// 命名快照记录：不参与转录回放，仅供
  /// [`list_snapshots`](JsonlSessionStore::list_snapshots) 检索。
  pub(crate) snapshots: Vec<SessionSnapshot>,
  pub(crate) diagnostics: Vec<ReplayDiagnostic>,
  pub(crate) compaction: Option<CompactionCache>,
  pub(crate) torn_tail: bool,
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
