//! 内存会话容器：转录、串行锁、取消根、注入队列与过期清理。
//!
//! 当前为内存实现，尚无持久化；跨会话并行由
//! [`SessionManager`] 的分片锁保证，同会话串行由 [`Session::run_lock`]
//! 与运行标志 `running` 的 CAS 双检查保证。

use std::sync::{
  Arc, Mutex, RwLock,
  atomic::{AtomicBool, AtomicI64, Ordering},
};

use ra_core::{
  error::RiboResult,
  message::{Content, Message},
  utils::time::now_ms,
};
use ra_provider::ids::ModelRef;

use crate::{
  abort::AbortHandle,
  queue::PendingMessageQueue,
  session_meta::{SessionKind, SessionMeta},
  traits::SessionProvider,
  usage::UsageLedger,
};

/// 会话（内存版）：转录 + 串行锁 + 取消根。
pub struct Session {
  /// 会话键（当前为 String；未来可引入强类型身份）。
  pub key: String,
  /// 会话类别与父键（合并单锁：两者总是成对读写；物化期由
  /// `set_kind` 标记，`Arc<Session>` 共享下仍可写）。
  origin: Mutex<(SessionKind, Option<String>)>,
  /// 完整转录（读经 [`Session::snapshot`]，写经 [`Session::append_messages`]）。
  messages: RwLock<Vec<Message>>,
  /// 同会话运行串行锁：循环入口 `try_lock` 探测，与 `running` CAS
  /// 构成双检查（CAS 快速拒绝、锁兜底竞态窗口）。
  pub run_lock: tokio::sync::Mutex<()>,
  /// 本会话取消根（`stop` 触发；运行收尾经 [`Session::refresh_cancel`]
  /// 换发新根——`AbortHandle` 一旦 abort 永久保持触发态，无复位语义）。
  cancel: Mutex<AbortHandle>,
  /// steering 队列：运行中插队消息（轮间注入）。
  pub steering_queue: Arc<Mutex<PendingMessageQueue>>,
  /// follow-up 队列：本应停止后续跑的消息。
  pub follow_up_queue: Arc<Mutex<PendingMessageQueue>>,
  /// 是否有活动运行（CAS 门禁，循环入口置位、收尾复位）。
  pub running: AtomicBool,
  /// 创建时间（Unix 毫秒）。
  pub created_at: i64,
  /// 最近一次上下文装配的压缩三态统计（压缩前 / 已压缩 / 当前）；
  /// `None` 表示本进程内既未装配也未被 estimator 回填——绑定估算器的
  /// provider 在冷启动回放后即为 `Some`（total=转录估算 / compressed=0 /
  /// current=0，表示本次进程尚未发起请求）。
  compaction_stats: Mutex<Option<CompactionStats>>,
  /// 最近活跃时间（Unix 毫秒，`cleanup_expired` 依据；读经
  /// [`Session::last_active_at`]）。
  last_active_at: AtomicI64,
  /// 会话用量账本：跨回合累计、重启清零（内存态）。
  /// 挂会话而非循环，使多轮工具调用与多次 prompt 共享同一份总量；
  /// 可注入（子代理派生共享父账本），`Mutex` 提供注入所需的内部可变性，
  /// `Arc` 供 `LoopConfig` 与展示端（Harness）只读访问。
  usage: Mutex<Arc<UsageLedger>>,
  /// 会话级模型 override（内存态，不入 JSONL）。
  /// `Some((provider, model))` 时本回合请求走该模型；重启后随会话
  /// 内存态一起消失，回落 `routing.default`——临时语义由落盘的
  /// `<model-switched>` 标签消息自行说明。
  model_override: Mutex<Option<ModelRef>>,
  /// 本会话工具失败经验表（内存态，不序列化、不落盘、不跨会话）。
  /// 由循环在工具批落定处写入，由上下文装配器读取临时注入段。
  tool_notes: Mutex<ToolNotes>,
}

/// 单条工具失败经验：工具名、脱敏限长摘要与去重计数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ToolNote {
  pub(crate) tool: String,
  pub(crate) summary: String,
  pub(crate) count: usize,
}

/// 本会话工具失败经验表（容量 20，超限淘汰最旧）。
///
/// 只在同步短临界区内读写，不跨 `.await` 持锁；不实现序列化，
/// 不进入 [`Session::snapshot`] 或会话文件。
#[derive(Debug, Default)]
pub(crate) struct ToolNotes {
  entries: Vec<ToolNote>,
}

impl ToolNotes {
  /// 表容量上限；超限淘汰最旧条目。
  pub(crate) const MAX_ENTRIES: usize = 20;
  /// 单条错误摘要的字符上限（脱敏之后截断）。
  pub(crate) const MAX_SUMMARY_CHARS: usize = 120;

  /// 归一化摘要：折叠空白 → 窄值级脱敏 → 截断 120 字符。
  fn normalize_summary(raw: &str) -> String {
    let mut summary = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    ra_core::redact::redact_text(&mut summary);
    let summary: String =
      summary.chars().take(Self::MAX_SUMMARY_CHARS).collect();
    if summary.trim().is_empty() {
      "(no error detail)".to_string()
    } else {
      summary
    }
  }

  /// 按 (工具名, 摘要) 去重计数；新条目追加到尾部，超容量淘汰最旧。
  fn record(&mut self, tool: &str, raw_summary: &str) {
    let summary = Self::normalize_summary(raw_summary);
    if let Some(note) = self
      .entries
      .iter_mut()
      .find(|note| note.tool == tool && note.summary == summary)
    {
      note.count += 1;
      return;
    }
    self.entries.push(ToolNote {
      tool: tool.to_string(),
      summary,
      count: 1,
    });
    if self.entries.len() > Self::MAX_ENTRIES {
      self.entries.remove(0);
    }
  }

  /// 清除指定工具的全部失败条目（其他工具保留）。
  fn clear(&mut self, tool: &str) {
    self.entries.retain(|note| note.tool != tool);
  }

  /// 生成临时注入段文本；空表返回空串。
  fn summary_text(&self) -> String {
    if self.entries.is_empty() {
      return String::new();
    }
    let mut out =
      String::from("本会话工具失败经验（仅供本轮参考，不写入计划或回答）：\n");
    for note in &self.entries {
      out.push_str(&format!(
        "- `{}`：{}（已失败 {} 次）\n",
        note.tool, note.summary, note.count
      ));
    }
    out
  }
}

/// 最近一次上下文装配与最近一次请求的统计（token 估算）。
///
/// `total_tokens` / `compressed_tokens` 由 `ContextProvider::build` 每次装配后
/// 写入，`current_tokens` 在每次实际 LLM 请求发出前按该次请求的消息与
/// system prompt 更新；显示端（TUI 侧栏 / CLI `/status`）经 Harness 读取。
/// 估算口径统一走 `estimate_context_tokens` / `estimate_prompt_tokens`（唯一真值）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CompactionStats {
  /// 压缩前消息估算：会话转录 + 本轮输入中对模型可见消息的 token 估算，
  /// 不含 system prompt 与工具 schema。
  pub total_tokens: usize,
  /// 已压缩量：本轮被摘要替代移出视图的 prefix 估算 token
  ///（未触发压缩 / 未切分为 0）。
  pub compressed_tokens: usize,
  /// 当前请求估算：最近一次装配的 system prompt（含摘要注入）+ 压缩后
  /// 请求消息的 token 估算。
  pub current_tokens: usize,
}

impl core::fmt::Debug for Session {
  fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
    // 转录内容不打印（可能很大），只输出条数与状态字段
    f.debug_struct("Session")
      .field("key", &self.key)
      .field(
        "messages",
        &self.messages.read().map(|m| m.len()).unwrap_or(0),
      )
      .field("running", &self.running.load(Ordering::Acquire))
      .field(
        "last_active_at",
        &self.last_active_at.load(Ordering::Acquire),
      )
      .finish()
  }
}

impl Session {
  /// 创建空会话（转录为空、未运行、队列与取消根就绪）。
  pub fn new(key: impl Into<String>) -> Self {
    let key = key.into();
    Self::with_usage_kind(
      key,
      Arc::new(UsageLedger::new()),
      SessionKind::User,
      None,
    )
  }

  /// 创建指定用量账本与会话类别的会话。
  ///
  /// 子代理会话经 [`SessionProvider::get_or_create_with_usage`] 创建：
  /// 注入父会话共享的 [`UsageLedger`]，使子任务消耗计入父预算；
  /// `kind` 与 `parent_session_key` 由调用方按会话来源标记。
  pub fn with_usage_kind(
    key: impl Into<String>,
    usage: Arc<UsageLedger>,
    kind: SessionKind,
    parent_session_key: Option<String>,
  ) -> Self {
    let now = now_ms();
    Self {
      key: key.into(),
      origin: Mutex::new((kind, parent_session_key)),
      messages: RwLock::new(Vec::new()),
      run_lock: tokio::sync::Mutex::new(()),
      cancel: Mutex::new(AbortHandle::new()),
      steering_queue: Arc::new(Mutex::new(PendingMessageQueue::default())),
      follow_up_queue: Arc::new(Mutex::new(PendingMessageQueue::default())),
      running: AtomicBool::new(false),
      created_at: now,
      compaction_stats: Mutex::new(None),
      last_active_at: AtomicI64::new(now),
      usage: Mutex::new(usage),
      model_override: Mutex::new(None),
      tool_notes: Mutex::new(ToolNotes::default()),
    }
  }

  /// 会话用量账本句柄（记账由循环在执行路径上写入；子代理派生时为
  /// 父账本的共享克隆）。
  pub fn usage(&self) -> Arc<UsageLedger> {
    Arc::clone(&self.usage.lock().expect("usage ledger lock"))
  }

  /// 注入共享账本（子代理派生用：子会话与父会话共用同一份累计）。
  ///
  /// 仅在会话物化后、首次进入循环前调用（`get_or_create_with_usage`
  /// 创建路径）；运行中替换账本会让循环记账写向新旧两份，属未定义用法。
  pub fn set_usage(&self, usage: Arc<UsageLedger>) {
    let mut guard = self.usage.lock().expect("usage ledger lock");
    // 指针相等是幂等重入（同一账本重复注入），直接返回
    if Arc::ptr_eq(&guard, &usage) {
      return;
    }
    *guard = usage;
  }

  /// 会话类别（用户会话 / 子代理会话）。
  pub fn kind(&self) -> SessionKind {
    self.origin.lock().expect("session origin lock").0
  }

  /// 父会话键（子代理会话的派生来源；用户会话恒为 `None`）。
  pub fn parent_session_key(&self) -> Option<String> {
    self.origin.lock().expect("session origin lock").1.clone()
  }

  /// 物化期标记会话类别与父键（`get_or_create_with_usage` 创建路径）。
  ///
  /// 仅在会话物化后、首次进入循环前调用；并发同 key 标记写值相同，
  /// 无害。
  pub fn set_kind(
    &self,
    kind: SessionKind,
    parent_session_key: Option<String>,
  ) {
    *self.origin.lock().expect("session origin lock") =
      (kind, parent_session_key);
  }

  /// 设置会话级模型 override（`None` = 清除，回落默认）。
  ///
  /// 仅内存态：跨回合生效、重启失效。调用方（Harness 入口）负责
  /// 校验模型可达性与运行态门禁，本方法只做存储。
  pub fn set_model_override(&self, value: Option<ModelRef>) {
    *self.model_override.lock().expect("model override lock") = value;
  }

  /// 读取会话级模型 override（`None` = 未切换，走装配默认）。
  pub fn model_override(&self) -> Option<ModelRef> {
    self
      .model_override
      .lock()
      .expect("model override lock")
      .clone()
  }

  /// 记录一条工具失败经验，按 (工具名, 摘要) 去重计数。
  ///
  /// `redacted_summary` 预期已由调用方过
  /// [`ra_core::redact::redact_text`]；本方法仍会做一次折叠空白、
  /// 窄值级脱敏与 120 字符截断作为纵深防御。表容量
  /// 容量 20 条，超限淘汰最旧。仅内存态，不进转录、
  /// 不落盘、不跨会话；只在短临界区内读写，不跨 `.await` 持锁。
  pub fn record_tool_failure(&self, tool: &str, redacted_summary: &str) {
    self
      .tool_notes
      .lock()
      .expect("tool notes lock")
      .record(tool, redacted_summary);
  }

  /// 清除指定工具的全部历史失败条目（其他工具保留）。
  pub fn clear_tool_notes(&self, tool: &str) {
    self.tool_notes.lock().expect("tool notes lock").clear(tool);
  }

  /// 生成临时注入段文本（空表返回空串）。
  ///
  /// 供 `ra-harness` 的 `ContextProvider::build` 在返回前追加到请求
  /// 上下文末尾；调用方只拿到 `String`，不接触内部 `Mutex` 或
  /// `ToolNotes` 类型。每次按当前表重新生成，不进转录、不改 system
  /// prompt。
  pub fn tool_notes_summary(&self) -> String {
    self
      .tool_notes
      .lock()
      .expect("tool notes lock")
      .summary_text()
  }

  /// 写入最近一次上下文装配的压缩三态统计（`ContextProvider::build` 调用）。
  ///
  /// `&self` 即可写：内部为 `std::sync::Mutex`，与取消根同一并发纪律。
  pub fn set_compaction_stats(&self, stats: CompactionStats) {
    *self.compaction_stats.lock().expect("compaction stats lock") = Some(stats);
  }

  /// 按实际请求视图更新当前使用量估算，保留已写入的总量与已压缩量。
  ///
  /// 在每次 LLM 请求发出前调用，包含临时规划/反思指令与排队注入消息；
  /// 统计缺失时按零总量/零已压缩新建。单次持锁完成读改写。
  pub(crate) fn record_request_view(
    &self,
    system_prompt: &[Content],
    messages: &[Message],
  ) {
    let current = ra_core::message::estimate_prompt_tokens(system_prompt)
      + ra_core::message::estimate_context_tokens(messages);
    let mut guard =
      self.compaction_stats.lock().expect("compaction stats lock");
    let stats = guard.unwrap_or_default();
    *guard = Some(CompactionStats {
      current_tokens: current,
      ..stats
    });
  }

  /// 读取最近一次装配/请求的压缩三态统计（未装配过返回 `None`）。
  pub fn compaction_stats(&self) -> Option<CompactionStats> {
    *self.compaction_stats.lock().expect("compaction stats lock")
  }

  /// 触发会话取消：当前取消根 abort，级联到全部子令牌（`stop` 路径）。
  pub fn abort_cancel(&self) {
    self.cancel.lock().expect("cancel root lock").abort();
  }

  /// 克隆当前取消根令牌（`LoopConfig::for_session` / 上下文压缩装配用）。
  pub fn cancel_token(&self) -> tokio_util::sync::CancellationToken {
    self
      .cancel
      .lock()
      .expect("cancel root lock")
      .token()
      .clone()
  }

  /// 取消根是否已触发（观测用）。
  pub fn cancel_is_aborted(&self) -> bool {
    self.cancel.lock().expect("cancel root lock").is_aborted()
  }

  /// 换发新取消根：上一次运行的 `stop` 会永久 abort 旧根
  /// （`AbortHandle` 无复位语义），运行收尾时调用保证会话在
  /// `/stop` 之后可继续对话。
  ///
  /// 并发安全：仅由「已持有 run_lock + running 标志」的运行收尾路径
  /// 调用；外部 `stop` 在无活动运行时是 no-op（`is_running` 检查），
  /// 不会与新根产生竞态。
  pub fn refresh_cancel(&self) {
    *self.cancel.lock().expect("cancel root lock") = AbortHandle::new();
  }

  /// 批量追加转录并刷新活跃时间（空切片直接返回）。
  ///
  /// # Panics
  ///
  /// 转录读写锁中毒时 panic（持有方 panic 时才会发生）。
  pub fn append_messages(&self, msgs: &[Message]) {
    if msgs.is_empty() {
      return;
    }
    self
      .messages
      .write()
      .expect("session transcript lock poisoned")
      .extend(msgs.iter().cloned());
    self.touch();
  }

  /// 整体替换转录（分支切换用）。
  ///
  /// 调用方必须保证会话当前无活动运行：典型流程是先 `try_lock` 住
  /// `run_lock` 再替换，随后释放锁交还主循环。运行期间调用会直接
  /// 改写循环正在使用的上下文，属未定义用法。
  ///
  /// # Panics
  ///
  /// 转录读写锁中毒时 panic（持有方 panic 时才会发生）。
  pub fn replace_messages(&self, msgs: Vec<Message>) {
    *self
      .messages
      .write()
      .expect("session transcript lock poisoned") = msgs;
    self.touch();
  }

  /// 取转录快照（全量克隆；大转录场景由调用方承担拷贝成本）。
  ///
  /// # Panics
  ///
  /// 转录读写锁中毒时 panic（持有方 panic 时才会发生）。
  pub fn snapshot(&self) -> Vec<Message> {
    self
      .messages
      .read()
      .expect("session transcript lock poisoned")
      .clone()
  }

  /// 取转录消息条数（只读锁、不克隆消息体）。
  ///
  /// 与 [`Session::snapshot`] 的区别：本方法仅获取读锁并读取长度，不做
  /// `Vec<Message>` 深拷贝。调用方只需要条数（如错误路径记录差量起点）
  /// 时应优先使用本方法，避免大转录场景下的 O(n) 拷贝开销。
  ///
  /// # Panics
  ///
  /// 转录读写锁中毒时 panic（持有方 panic 时才会发生）。
  pub fn message_count(&self) -> usize {
    self
      .messages
      .read()
      .expect("session transcript lock poisoned")
      .len()
  }

  /// 刷新最近活跃时间（每次写入转录后调用）。
  pub fn touch(&self) {
    self.last_active_at.store(now_ms(), Ordering::Release);
  }

  /// 最近活跃时间（Unix 毫秒）。
  pub fn last_active_at(&self) -> i64 {
    self.last_active_at.load(Ordering::Acquire)
  }

  /// 向 steering 队列插队一条消息（运行中生效，轮间注入）。
  ///
  /// # Panics
  ///
  /// 队列锁中毒时 panic（持有方 panic 时才会发生）。
  pub fn enqueue_steering(&self, message: Message) {
    self
      .steering_queue
      .lock()
      .expect("steering queue lock poisoned")
      .enqueue(message);
  }

  /// 向 follow-up 队列排入一条消息（本次运行停止后续跑）。
  ///
  /// # Panics
  ///
  /// 队列锁中毒时 panic（持有方 panic 时才会发生）。
  pub fn enqueue_follow_up(&self, message: Message) {
    self
      .follow_up_queue
      .lock()
      .expect("follow-up queue lock poisoned")
      .enqueue(message);
  }

  /// 队列是否仍有待注入消息（steering 或 follow-up 任一非空）。
  ///
  /// # Panics
  ///
  /// 队列锁中毒时 panic（持有方 panic 时才会发生）。
  pub fn has_queued_messages(&self) -> bool {
    let steering = self
      .steering_queue
      .lock()
      .expect("steering queue lock poisoned");
    let follow_up = self
      .follow_up_queue
      .lock()
      .expect("follow-up queue lock poisoned");
    !steering.is_empty() || !follow_up.is_empty()
  }

  /// 是否有活动运行（同步快照）。
  pub fn is_running(&self) -> bool {
    self.running.load(Ordering::Acquire)
  }
}

/// 会话管理器（[`SessionProvider`] 的生产实现，内存版）。
pub struct SessionManager {
  sessions: dashmap::DashMap<String, Arc<Session>>,
}

// 无参 new 必须配 Default（clippy new_without_default）
impl Default for SessionManager {
  fn default() -> Self {
    Self {
      sessions: dashmap::DashMap::new(),
    }
  }
}

impl SessionManager {
  /// 创建空会话表。
  pub fn new() -> Self {
    Self::default()
  }
}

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

#[cfg(test)]
mod tests {
  use std::{
    sync::{
      Arc,
      atomic::{AtomicI64, Ordering},
    },
    time::Duration,
  };

  use super::*;

  /// 构造固定时间戳的用户消息（转录整体相等断言用）。
  fn fixed_user_message(text: &str) -> Message {
    Message::from(ra_core::message::UserMessage {
      visibility: None,
      content: ra_core::message::UserContent::Text(text.to_string()),
      timestamp: 42,
    })
  }

  // 场景：Session::new 初始状态。
  // 预期：键写入、转录为空、未运行、注入队列为空、时间戳为当前毫秒。
  #[test]
  fn new_session_starts_empty_and_idle() {
    let session = Session::new("s1");

    assert_eq!(session.key, "s1");
    assert!(session.snapshot().is_empty());
    assert!(!session.is_running());
    assert!(!session.has_queued_messages());
    assert!(session.created_at > 0);
    assert!(session.last_active_at() > 0);
  }

  // 场景：append_messages 传入空切片。
  // 预期：直接返回，转录保持为空（不触发 touch 的空写路径）。
  #[test]
  fn append_empty_slice_leaves_transcript_unchanged() {
    let session = Session::new("s1");

    session.append_messages(&[]);

    assert!(session.snapshot().is_empty());
  }

  // 场景：批量追加后取快照。
  // 预期：快照与入参整体相等（转录序保持）。
  #[test]
  fn append_then_snapshot_roundtrips() {
    let session = Session::new("s1");
    let messages = vec![fixed_user_message("a"), fixed_user_message("b")];

    session.append_messages(&messages);

    assert_eq!(session.snapshot(), messages);
  }

  // 场景：replace_messages 整体替换转录（分支切换）。
  // 预期：旧消息清空、新消息按序生效；后续 append 在新转录上继续。
  #[test]
  fn replace_messages_resets_transcript() {
    let session = Session::new("s1");
    session.append_messages(&[
      fixed_user_message("old-a"),
      fixed_user_message("old-b"),
    ]);

    session.replace_messages(vec![fixed_user_message("new-a")]);
    assert_eq!(session.snapshot(), vec![fixed_user_message("new-a")]);

    session.append_messages(&[fixed_user_message("new-b")]);
    assert_eq!(
      session.snapshot(),
      vec![fixed_user_message("new-a"), fixed_user_message("new-b")]
    );
  }

  // 场景：message_count 只读长度、不克隆消息体。
  // 预期：条数与 snapshot().len() 一致；追加后同步增长；空切片不改变。
  #[test]
  fn message_count_matches_snapshot_len() {
    let session = Session::new("s1");
    assert_eq!(session.message_count(), 0);

    session
      .append_messages(&[fixed_user_message("a"), fixed_user_message("b")]);
    assert_eq!(session.message_count(), 2);
    assert_eq!(session.message_count(), session.snapshot().len());

    session.append_messages(&[]);
    assert_eq!(session.message_count(), 2);
  }

  // 场景：touch 刷新最近活跃时间。
  // 预期：touch 后 last_active_at 不小于原值。
  #[test]
  fn touch_refreshes_last_active() {
    let session = Session::new("s1");
    let before = session.last_active_at();

    std::thread::sleep(Duration::from_millis(5));
    session.touch();

    assert!(session.last_active_at() >= before);
  }

  // 场景：两个注入队列与 has_queued_messages 的组合。
  // 预期：任一队列非空即 true；分别排空后才恢复 false。
  #[test]
  fn queue_occupancy_reflects_both_queues() {
    let session = Session::new("s1");

    assert!(!session.has_queued_messages());

    session.enqueue_steering(fixed_user_message("s"));
    assert!(session.has_queued_messages());

    session.enqueue_follow_up(fixed_user_message("f"));
    assert!(session.has_queued_messages());

    // 排空 steering 后仍因 follow-up 非空而保持 true
    session
      .steering_queue
      .lock()
      .expect("steering 锁有效")
      .try_drain();
    assert!(session.has_queued_messages());

    session
      .follow_up_queue
      .lock()
      .expect("follow-up 锁有效")
      .try_drain();
    assert!(!session.has_queued_messages());
  }

  // 场景：running 原子标志的置位与复位。
  // 预期：is_running 同步反映标志当前值（CAS 门禁的基础）。
  #[test]
  fn running_flag_roundtrip() {
    let session = Session::new("s1");

    session.running.store(true, Ordering::Release);
    assert!(session.is_running());

    session.running.store(false, Ordering::Release);
    assert!(!session.is_running());
  }

  // 场景：Session 的 Debug 输出。
  // 预期：包含会话键与转录条数；转录内容不得出现（防泄露）。
  #[test]
  fn debug_contains_key_and_message_count() {
    let session = Session::new("s1");
    session.append_messages(&[fixed_user_message("secret-content")]);

    let debug = format!("{session:?}");

    assert!(debug.contains("s1"), "调试输出应含会话键: {debug}");
    assert!(
      debug.contains("messages: 1"),
      "调试输出应含转录条数: {debug}"
    );
    assert!(
      !debug.contains("secret-content"),
      "转录内容不得出现在调试输出"
    );
  }

  // 场景：model_override 的写读与清除。
  // 预期：Some 值写入后读回相等；置 None 后读回 None（内存态语义）。
  #[test]
  fn model_override_roundtrip_and_clear() {
    let session = Session::new("s1");
    assert!(session.model_override().is_none());

    let model_ref = (
      ra_provider::ids::ProviderId::parse("mock").expect("合法 provider id"),
      ra_provider::ids::ModelId::parse("m2").expect("合法 model id"),
    );
    session.set_model_override(Some(model_ref.clone()));
    assert_eq!(session.model_override(), Some(model_ref));

    session.set_model_override(None);
    assert!(session.model_override().is_none());
  }

  // 场景：SessionManager 初始为空表，get_or_create 幂等。
  // 预期：两次取/建返回同一 Arc 实例（指针相等）。
  #[tokio::test]
  async fn get_or_create_is_idempotent() {
    let manager = SessionManager::default();
    assert!(manager.list().await.is_empty());

    let first = manager
      .get_or_create("s1")
      .await
      .expect("内存实现不产生错误");
    let second = manager
      .get_or_create("s1")
      .await
      .expect("内存实现不产生错误");

    assert!(Arc::ptr_eq(&first, &second));
    assert_eq!(first.key, "s1");
  }

  // 场景：get 对不存在与已存在会话的行为。
  // 预期：不存在返回 None；已创建返回 Some。
  #[tokio::test]
  async fn get_returns_existing_session_only() {
    let manager = SessionManager::new();

    assert!(manager.get("ghost").await.is_none());
    manager.get_or_create("s1").await.expect("创建应成功");
    assert!(manager.get("s1").await.is_some());
  }

  // 场景：remove 的删除语义。
  // 预期：存在时返回 true 并移除；再次移除返回 false。
  #[tokio::test]
  async fn remove_reports_actual_deletion() {
    let manager = SessionManager::new();
    manager.get_or_create("s1").await.expect("创建应成功");

    assert!(manager.remove("s1").await);
    assert!(!manager.remove("s1").await);
    assert!(manager.get("s1").await.is_none());
  }

  // 场景：list 列出现存会话键。
  // 预期：返回全部键（无稳定顺序，排序后整体比较）。
  #[tokio::test]
  async fn list_returns_all_keys() {
    let manager = SessionManager::new();
    for key in ["s1", "s2", "s3"] {
      manager.get_or_create(key).await.expect("创建应成功");
    }

    let mut keys = manager.list().await;
    keys.sort();

    assert_eq!(keys, vec!["s1", "s2", "s3"]);
  }

  // 场景：cleanup_expired 三分支——过期清除、刚活跃保留、运行中保留。
  // 预期：仅「非运行且空闲超限」的会话被移除，返回移除数 1。
  #[tokio::test]
  async fn cleanup_expired_only_removes_idle_inactive_sessions() {
    let manager = SessionManager::new();

    // 准备：expired 与 running 同批创建，随后一同闲置超限
    manager.get_or_create("expired").await.expect("创建应成功");
    let running = manager.get_or_create("running").await.expect("创建应成功");
    running.running.store(true, Ordering::Release);
    tokio::time::sleep(Duration::from_millis(30)).await;

    // 场景 2：刚活跃（闲置约 0ms，低于阈值）
    manager.get_or_create("fresh").await.expect("创建应成功");

    let removed = manager.cleanup_expired(Duration::from_millis(10)).await;

    assert_eq!(removed, 1);
    assert!(manager.get("expired").await.is_none());
    assert!(manager.get("fresh").await.is_some());
    assert!(manager.get("running").await.is_some());
  }

  // 场景：last_active_at 读接口与内部原子字段一致（AtomicI64 语义）。
  // 预期：经 touch 写入后读回同一值（Release/Acquire 配对可见）。
  #[test]
  fn last_active_reads_back_written_value() {
    let session = Session::new("s1");
    let probe = AtomicI64::new(session.last_active_at());

    session.touch();
    probe.store(session.last_active_at(), Ordering::Release);

    assert_eq!(
      session.last_active_at(),
      probe.load(Ordering::Acquire),
      "读写接口应观测同一原子字段"
    );
  }

  // 场景：Session::new 默认类别与 with_usage_kind 注入共享账本。
  // 预期：new 产出 User / 无父会话 / 独立账本；with_usage_kind 注入的
  // Subagent 会话持有调用方传入的同一账本实例（Arc 指针相等）。
  #[test]
  fn with_usage_kind_shares_injected_ledger() {
    let user = Session::new("s1");
    assert_eq!(user.kind(), SessionKind::User);
    assert_eq!(user.parent_session_key(), None);

    let ledger = Arc::new(UsageLedger::new());
    let child = Session::with_usage_kind(
      "p/sub/run/call",
      Arc::clone(&ledger),
      SessionKind::Subagent,
      Some("p".to_string()),
    );
    assert_eq!(child.kind(), SessionKind::Subagent);
    assert_eq!(child.parent_session_key().as_deref(), Some("p"));
    assert!(Arc::ptr_eq(&child.usage(), &ledger), "应共享注入的账本");
    assert!(!Arc::ptr_eq(&user.usage(), &ledger), "独立账本不应共享");
  }

  // 场景：SessionManager 覆盖 get_or_create_with_usage——共享账本与类别。
  // 预期：新建子会话持有父账本同一 Arc、kind 为 Subagent、父键已标记；
  // 再次取同键返回同一实例（幂等，不覆盖既有会话的账本与类别）。
  #[tokio::test]
  async fn manager_get_or_create_with_usage_shares_ledger() {
    let manager = SessionManager::new();
    let ledger = Arc::new(UsageLedger::new());

    let child = manager
      .get_or_create_with_usage(
        "p/sub/run_1/call_1",
        Arc::clone(&ledger),
        SessionKind::Subagent,
        Some("p".to_string()),
      )
      .await
      .expect("内存实现不产生错误");

    assert!(Arc::ptr_eq(&child.usage(), &ledger));
    assert_eq!(child.kind(), SessionKind::Subagent);
    assert_eq!(child.parent_session_key().as_deref(), Some("p"));

    // 幂等：同键再次取（换一个账本参数）返回既有实例
    let again = manager
      .get_or_create_with_usage(
        "p/sub/run_1/call_1",
        Arc::new(UsageLedger::new()),
        SessionKind::User,
        None,
      )
      .await
      .expect("内存实现不产生错误");
    assert!(Arc::ptr_eq(&child, &again));
    assert_eq!(again.kind(), SessionKind::Subagent);
  }

  // 场景：SessionManager 覆盖 list_with_meta——读内存真实类别。
  // 预期：用户会话 meta kind 为 User、created_at 为 0 占位；子代理会话
  // meta kind 为 Subagent 且父键与内存一致；元组 key 与 meta.key 恒相等。
  #[tokio::test]
  async fn manager_list_with_meta_reads_real_kind() {
    let manager = SessionManager::new();
    manager.get_or_create("s1").await.expect("创建用户会话");
    let ledger = Arc::new(UsageLedger::new());
    manager
      .get_or_create_with_usage(
        "s1/sub/run_1/call_1",
        ledger,
        SessionKind::Subagent,
        Some("s1".to_string()),
      )
      .await
      .expect("创建子代理会话");

    let mut entries = manager.list_with_meta().await;
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].0, "s1");
    assert_eq!(entries[0].1, SessionMeta::user("s1".to_string(), 0));
    assert_eq!(entries[1].0, "s1/sub/run_1/call_1");
    assert_eq!(entries[1].1.kind, SessionKind::Subagent);
    assert_eq!(
      entries[1].1.parent_session_key.as_deref(),
      Some("s1"),
      "meta 父键应与内存会话一致"
    );
    assert_eq!(entries[1].0, entries[1].1.key);
  }

  // 场景：工具失败经验去重计数、按工具名清除、容量 20 淘汰最旧。
  // 预期：相同 (工具名, 摘要) 计数递增；清除指定工具后其他工具保留；
  // 超过 20 条时淘汰最早插入的条目。
  #[test]
  fn tool_notes_dedup_clear_and_capacity() {
    let session = Session::new("notes");
    session.record_tool_failure("fs.write", "path missing");
    session.record_tool_failure("fs.write", "path missing");
    session.record_tool_failure("fs.edit", "old not found");
    let summary = session.tool_notes_summary();
    assert!(summary.contains("本会话工具失败经验"));
    assert!(summary.contains("`fs.write`：path missing（已失败 2 次）"));
    assert!(summary.contains("`fs.edit`：old not found（已失败 1 次）"));

    session.clear_tool_notes("fs.write");
    let summary = session.tool_notes_summary();
    assert!(!summary.contains("fs.write"));
    assert!(summary.contains("fs.edit"));

    for i in 0..25 {
      session.record_tool_failure("echo", &format!("err-{i}"));
    }
    let summary = session.tool_notes_summary();
    assert!(!summary.contains("err-0"), "最旧条目应被淘汰");
    assert!(summary.contains("err-24"));
    let lines = summary
      .lines()
      .filter(|line| line.starts_with("- "))
      .count();
    assert_eq!(lines, ToolNotes::MAX_ENTRIES, "容量应为 20 条");
    assert!(session.snapshot().is_empty(), "笔记不进转录");
    assert!(
      !format!("{session:?}").contains("err-24"),
      "Debug 不打印笔记"
    );
  }

  // 场景：摘要含凭据形态与超长文本。
  // 预期：R1/R2/R3 值被替换，折叠空白并截断到 120 字符。
  #[test]
  fn tool_notes_redact_and_truncate_summary() {
    let session = Session::new("notes-redact");
    let raw = format!(
      "api_key=sk-abcdefghijklmnopqrstuvwxyz Bearer exampletoken123456 {}",
      "x".repeat(300)
    );
    session.record_tool_failure("fs.read", &raw);
    let summary = session.tool_notes_summary();
    assert!(!summary.contains("sk-abcdefghijklmnopqrstuvwxyz"));
    assert!(!summary.contains("exampletoken123456"));
    assert!(summary.contains("api_key=[REDACTED]"));
    assert!(summary.contains("Bearer [REDACTED]"));
    let detail = summary
      .lines()
      .find(|line| line.starts_with("- `fs.read`"))
      .expect("笔记条目");
    let after_colon = detail.split_once("：").expect("分隔符").1;
    let body = after_colon.split_once("（已失败").expect("计数后缀").0;
    assert!(
      body.chars().count() <= ToolNotes::MAX_SUMMARY_CHARS,
      "摘要应截断到 120 字符"
    );
  }

  // 场景：请求前按实际请求视图更新当前使用量，且统计缺失/已存在两条路径。
  // 预期：total/compressed 保持装配时写入的值，只替换 current_tokens；
  // 未装配过时按零总量/零已压缩新建。
  #[test]
  fn record_request_view_updates_current_only() {
    use ra_core::message::{TextContent, UserContent, UserMessage};

    let session = Session::new("stats-view");
    let system_prompt = vec![Content::Text(TextContent {
      content: "b".repeat(40),
      signature: None,
    })];
    let messages = vec![Message::User(UserMessage {
      visibility: None,
      content: UserContent::Text("a".repeat(400)),
      timestamp: 0,
    })];
    let expected_current =
      ra_core::message::estimate_prompt_tokens(&system_prompt)
        + ra_core::message::estimate_context_tokens(&messages);
    assert_eq!(expected_current, 10 + 100 + 4);

    session.record_request_view(&system_prompt, &messages);
    let initial = session.compaction_stats().expect("统计应新建");
    assert_eq!(initial.total_tokens, 0);
    assert_eq!(initial.compressed_tokens, 0);
    assert_eq!(initial.current_tokens, expected_current);

    session.set_compaction_stats(CompactionStats {
      total_tokens: 999,
      compressed_tokens: 333,
      current_tokens: 1,
    });
    session.record_request_view(&system_prompt, &messages);
    let updated = session.compaction_stats().expect("统计仍在");
    assert_eq!(updated.total_tokens, 999);
    assert_eq!(updated.compressed_tokens, 333);
    assert_eq!(updated.current_tokens, expected_current);
  }
}
