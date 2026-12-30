use super::*;

/// 可注入输入源（生产用标准输入，E2E 用通道回放实现）。
pub trait LineSource {
  /// 取下一行输入；`None` 表示 EOF。
  ///
  /// 返回值用 RPITIT 并显式携带 `Send` 约束：[`Repl::run`] 的 future
  /// 需要跨任务 spawn（E2E 主循环与 REPL 并行驱动）。
  fn next_line(&mut self) -> impl Future<Output = Option<String>> + Send;
}

/// 审批请求流的 select 辅助：未装配通道（`None`）时永不触发。
pub(crate) async fn approval_request(
  rx: &mut Option<mpsc::UnboundedReceiver<ra_tools::approval::ApprovalRequest>>,
) -> Option<ra_tools::approval::ApprovalRequest> {
  match rx {
    Some(rx) => rx.recv().await,
    None => std::future::pending().await,
  }
}

/// 在途回合状态：在途 key 与当前会话键解耦。
pub(crate) enum TurnState {
  /// 空闲：可发起新回合。
  Idle,
  /// 回合进行中：`key` 为在途会话键（与当前会话键可不同）。
  ///
  /// `pending_approval` 非空表示回合挂起等待人工审批（工具执行链
  /// 内挂起，回合任务未结束）：输入分流按此进入审批应答模式，普通
  /// prompt 转 steering 注入。
  Running {
    /// 在途回合的会话键（`/stop` 定位用）。
    key: String,
    /// prompt 任务句柄（结果经 `turn_done_rx` 回传；EOF 收尾时等待）。
    task: tokio::task::JoinHandle<()>,
    /// 当前展示的待审批请求（`None` = 无挂起）；装箱避免枚举变体过大。
    pending_approval: Option<Box<ra_tools::approval::ApprovalRequest>>,
  },
}

/// REPL 主循环。
pub struct Repl<S: LineSource> {
  pub(crate) source: S,
  pub(crate) session: CliSession,
  pub(crate) renderer: Box<dyn Renderer + Send>,
  pub(crate) turn: TurnState,
  /// 当前会话键（`/sessions <name>` 切换）。
  pub(crate) current_key: String,
  /// prompt 任务结果通道（复位唯一权威）；每回合重建。
  /// `None`（全部 Sender 释放且无值）= 任务 panic 或被杀，异常终止。
  pub(crate) turn_done_rx:
    mpsc::Receiver<Result<(), ra_core::error::RiboError>>,
}
