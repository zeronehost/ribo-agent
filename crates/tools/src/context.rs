//! 工具执行上下文：取消信号、流式输出回调、多用户标识与批量终止标志。

use std::sync::{
  Arc,
  atomic::{AtomicBool, Ordering},
};

use tokio_util::sync::CancellationToken;

use crate::approval::ApprovalChannel;
use crate::types::ToolOutput;

/// 单次（或一轮）工具执行共享的上下文。
///
/// - `signal`：取消令牌，由调用方持有另一端；工具内部应通过
///   `ctx.is_cancelled()` / `ctx.signal()` 感知取消；
/// - `on_update`：流式输出回调，工具产出部分结果（长任务进度）
///   时调用 [`ToolContext::emit`] 推送给上层；
/// - `session_key` / `actor` / `run_id` / `request_id`：多用户标识，
///   由执行链注入（`agent_loop` 从回合归因取值），单用户模式留空；
/// - `halt_batch`：批量终止标志（after 钩子 `EarlyStop` 置位），
///   调度器发射下一调用前检查；每上下文默认独立标志。
pub struct ToolContext {
  /// 取消信号。
  signal: CancellationToken,
  /// 流式输出回调（空实现表示调用方不关心中间输出）。
  on_update: Arc<dyn Fn(ToolOutput) + Send + Sync>,
  /// 会话键（服务模式为带命名空间的逻辑键）。
  session_key: Option<String>,
  /// 请求主体标识（token 对应的用户）。
  actor: Option<String>,
  /// 回合标识。
  run_id: Option<String>,
  /// 外部请求标识（HTTP 请求 ID / RPC 命令 ID）。
  request_id: Option<String>,
  /// 审批通道（`None` = 非交互模式：`Ask` 维持 fail-closed 拒绝）。
  approval: Option<Arc<dyn ApprovalChannel>>,
  /// 批量终止标志（共享：同一工具批内的上下文持有同一实例）。
  halt_batch: Arc<AtomicBool>,
}

impl ToolContext {
  /// 创建上下文：显式指定取消信号与输出回调。
  ///
  /// # 参数
  ///
  /// - `signal`：取消令牌（克隆自调用方持有的令牌）；
  /// - `on_update`：中间输出回调。
  pub fn new(
    signal: CancellationToken,
    on_update: Arc<dyn Fn(ToolOutput) + Send + Sync>,
  ) -> Self {
    Self {
      signal,
      on_update,
      session_key: None,
      actor: None,
      run_id: None,
      request_id: None,
      approval: None,
      halt_batch: Arc::new(AtomicBool::new(false)),
    }
  }

  /// 创建"无人关心"的独立上下文：不可取消、输出丢弃、无用户标识。
  ///
  /// 适用于测试或纯同步的一次性调用。
  pub fn detached() -> Self {
    Self::new(CancellationToken::new(), Arc::new(|_| {}))
  }

  /// 注入多用户标识（builder 风格，返回自身）。
  ///
  /// 服务模式装配时填充四字段；单用户模式不调用，字段保持 `None`。
  pub fn with_identity(
    mut self,
    session_key: impl Into<String>,
    actor: impl Into<String>,
    run_id: impl Into<String>,
    request_id: impl Into<String>,
  ) -> Self {
    self.session_key = Some(session_key.into());
    self.actor = Some(actor.into());
    self.run_id = Some(run_id.into());
    self.request_id = Some(request_id.into());
    self
  }

  /// 注入可缺省的多用户标识（builder 风格，返回自身）。
  ///
  /// `agent_loop` 构造上下文时使用：`run_id` 恒有值，其余按调用链
  /// 当前可得的值注入（缺省为 `None`）。
  pub fn with_identity_parts(
    mut self,
    session_key: Option<String>,
    actor: Option<String>,
    run_id: Option<String>,
    request_id: Option<String>,
  ) -> Self {
    self.session_key = session_key;
    self.actor = actor;
    self.run_id = run_id;
    self.request_id = request_id;
    self
  }

  /// 注入审批通道（builder 风格，返回自身）。
  ///
  /// 交互形态（REPL / TUI / RPC / HTTP）装配时调用；非交互模式
  /// （print / json）不调用，before 钩子返回 `Ask` 时维持 fail-closed
  /// 拒绝，行为与非交互历史版本一致。
  pub fn with_approval(mut self, approval: Arc<dyn ApprovalChannel>) -> Self {
    self.approval = Some(approval);
    self
  }

  /// 审批通道（`None` = 非交互模式）。
  pub fn approval(&self) -> Option<Arc<dyn ApprovalChannel>> {
    self.approval.clone()
  }

  /// 共享批量终止标志（builder 风格，返回自身）。
  ///
  /// 同一工具批的各调用上下文传入同一实例；after 钩子 `EarlyStop`
  /// 置位后，调度器发射下一调用前检查该标志。
  pub fn with_halt_batch(mut self, halt: Arc<AtomicBool>) -> Self {
    self.halt_batch = halt;
    self
  }

  /// 置位批量终止标志（由 manager 的 after 钩子链调用）。
  pub fn halt_batch(&self) {
    self.halt_batch.store(true, Ordering::Relaxed);
  }

  /// 读取批量终止标志快照（调度器发射前检查）。
  pub fn is_batch_halted(&self) -> bool {
    self.halt_batch.load(Ordering::Relaxed)
  }

  /// 会话键（服务模式填充）。
  pub fn session_key(&self) -> Option<&str> {
    self.session_key.as_deref()
  }

  /// 请求主体标识。
  pub fn actor(&self) -> Option<&str> {
    self.actor.as_deref()
  }

  /// 回合标识。
  pub fn run_id(&self) -> Option<&str> {
    self.run_id.as_deref()
  }

  /// 外部请求标识。
  pub fn request_id(&self) -> Option<&str> {
    self.request_id.as_deref()
  }

  /// 取消信号（供 `tokio::select!` 等异步原语等待）。
  pub fn signal(&self) -> &CancellationToken {
    &self.signal
  }

  /// 推送一次中间输出给上层回调。
  pub fn emit(&self, output: ToolOutput) {
    (self.on_update)(output)
  }

  /// 是否已被取消（同步快照；异步等待请用 [`ToolContext::signal`]）。
  pub fn is_cancelled(&self) -> bool {
    self.signal.is_cancelled()
  }
}

impl core::fmt::Debug for ToolContext {
  fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
    // 回调不可打印，只输出取消状态
    f.debug_struct("ToolContext")
      .field("signal_cancelled", &self.is_cancelled())
      .finish_non_exhaustive()
  }
}
