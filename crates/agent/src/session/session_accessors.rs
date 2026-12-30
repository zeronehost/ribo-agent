use super::*;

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

  /// 注入共享账本（子代理派生用：子会话与父会话共用份累计）。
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
  pub(crate) sessions: dashmap::DashMap<String, Arc<Session>>,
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
