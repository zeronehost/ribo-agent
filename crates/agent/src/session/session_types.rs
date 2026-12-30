use super::*;

/// 会话（内存版）：转录 + 串行锁 + 取消根。
pub struct Session {
  /// 会话键（当前为 String；未来可引入强类型身份）。
  pub key: String,
  /// 会话类别与父键（合并单锁：两者总是成对读写；物化期由
  /// `set_kind` 标记，`Arc<Session>` 共享下仍可写）。
  pub(crate) origin: Mutex<(SessionKind, Option<String>)>,
  /// 完整转录（读经 [`Session::snapshot`]，写经 [`Session::append_messages`]）。
  pub(crate) messages: RwLock<Vec<Message>>,
  /// 同会话运行串行锁：循环入口 `try_lock` 探测，与 `running` CAS
  /// 构成双检查（CAS 快速拒绝、锁兜底竞态窗口）。
  pub run_lock: tokio::sync::Mutex<()>,
  /// 本会话取消根（`stop` 触发；运行收尾经 [`Session::refresh_cancel`]
  /// 换发新根——`AbortHandle` 一旦 abort 永久保持触发态，无复位语义）。
  pub(crate) cancel: Mutex<AbortHandle>,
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
  pub(crate) compaction_stats: Mutex<Option<CompactionStats>>,
  /// 最近活跃时间（Unix 毫秒，`cleanup_expired` 依据；读经
  /// [`Session::last_active_at`]）。
  pub(crate) last_active_at: AtomicI64,
  /// 会话用量账本：跨回合累计、重启清零（内存态）。
  /// 挂会话而非循环，使多轮工具调用与多次 prompt 共享同一份总量；
  /// 可注入（子代理派生共享父账本），`Mutex` 提供注入所需的内部可变性，
  /// `Arc` 供 `LoopConfig` 与展示端（Harness）只读访问。
  pub(crate) usage: Mutex<Arc<UsageLedger>>,
  /// 会话级模型 override（内存态，不入 JSONL）。
  /// `Some((provider, model))` 时本回合请求走该模型；重启后随会话
  /// 内存态一起消失，回落 `routing.default`——临时语义由落盘的
  /// `<model-switched>` 标签消息自行说明。
  pub(crate) model_override: Mutex<Option<ModelRef>>,
  /// 本会话工具失败经验表（内存态，不序列化、不落盘、不跨会话）。
  /// 由循环在工具批落定处写入，由上下文装配器读取临时注入段。
  pub(crate) tool_notes: Mutex<ToolNotes>,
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
  pub(crate) entries: Vec<ToolNote>,
}

impl ToolNotes {
  /// 表容量上限；超限淘汰最旧条目。
  pub(crate) const MAX_ENTRIES: usize = 20;
  /// 单条错误摘要的字符上限（脱敏之后截断）。
  pub(crate) const MAX_SUMMARY_CHARS: usize = 120;

  /// 归一化摘要：折叠空白 → 窄值级脱敏 → 截断 120 字符。
  pub(crate) fn normalize_summary(raw: &str) -> String {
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
  pub(crate) fn record(&mut self, tool: &str, raw_summary: &str) {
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
  pub(crate) fn clear(&mut self, tool: &str) {
    self.entries.retain(|note| note.tool != tool);
  }

  /// 生成临时注入段文本；空表返回空串。
  pub(crate) fn summary_text(&self) -> String {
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
/// 估算规则统一走 `estimate_context_tokens` / `estimate_prompt_tokens`。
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
