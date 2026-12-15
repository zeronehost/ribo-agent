//! SSE 事件流：broadcast 订阅端到 axum SSE 帧的桥接。

use std::time::Duration;

use axum::response::{
  IntoResponse,
  sse::{Event as SseEvent, KeepAlive, Sse},
};
use futures::future::FutureExt;
use futures::stream::Stream;
use ra_agent::events::AgentEvent;
use ra_core::error::RiboError;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

/// SSE 连续 lag 上限；超过则断开慢消费者。
const MAX_SSE_LAG: usize = 10;

/// 单次运行任务句柄类型（`?stream=1` 的 prompt 在后台执行）。
pub type RunHandle =
  tokio::task::JoinHandle<Result<Vec<ra_core::message::Message>, RiboError>>;

/// 单次运行任务的完整产出：`Ok(Ok(_))` 正常结束；`Ok(Err(_))` 为回合
/// 错误；`Err(_)` 为运行任务自身 panic（JoinError）。
pub type RunOutput = Result<
  Result<Vec<ra_core::message::Message>, RiboError>,
  tokio::task::JoinError,
>;

/// 断开取消守卫：SSE 流被丢弃（含客户端断开与正常收尾）时触发令牌。
///
/// 由 `stream_run` 构造并放进事件流状态；令牌同时由后台运行任务监听，
/// 断开时任务据此调用 `harness.stop` 终止回合。正常收尾后守卫触发
/// 的取消落在空闲会话上（`stop` 返回 `false`），无副作用。
pub struct DisconnectGuard(CancellationToken);

impl DisconnectGuard {
  /// 用给定令牌构造守卫。
  pub fn new(token: CancellationToken) -> Self {
    Self(token)
  }
}

impl Drop for DisconnectGuard {
  fn drop(&mut self) {
    self.0.cancel();
  }
}

/// SSE 事件流状态：会话订阅端 + 审批通知订阅端 + 单次运行任务 + 连续 lag 计数。
struct EventStreamState {
  rx: broadcast::Receiver<AgentEvent>,
  /// 审批通知订阅端（`None` = 未装配审批通道）：载荷为已序列化的
  /// `approval_request` 投影帧，与事件流互不串流。
  notes: Option<broadcast::Receiver<serde_json::Value>>,
  run: Option<RunHandle>,
  /// 单次运行任务的最终产出；由收尾等待分支或排空阶段的一次性
  /// 取出填入。`None` 也可能表示「尚未 poll」，以 [`Self::run_polled`] 区分。
  run_result: Option<RunOutput>,
  /// 运行句柄是否已被 poll 过（句柄完成后二次 poll 会 panic）。
  run_polled: bool,
  /// 断开取消守卫（`None` = 未启用断开取消）：随流状态丢弃时触发令牌。
  // 字段无读点是有意为之：守卫的存活期即语义——客户端断开导致响应体
  // 被丢弃时，字段随状态一起 drop，`Drop` 实现触发取消令牌。
  #[allow(dead_code)]
  cancel: Option<DisconnectGuard>,
  /// 并发 SSE 连接许可（`None` = 未配置上限）：存活期即占用名额，
  /// 随流状态丢弃时归还信号量。
  // 字段无读点是有意为之，同上：drop 归还即语义。
  #[allow(dead_code)]
  sse_permit: Option<tokio::sync::OwnedSemaphorePermit>,
  lag_count: usize,
  done: bool,
}

/// 把一条事件映射为 SSE 帧。
fn event_frame(event: &AgentEvent) -> Option<SseEvent> {
  let value = ra_agent::events_json::event_to_json(event);
  let data = serde_json::to_string(&value).ok()?;
  let tag = value["type"].as_str().unwrap_or("event");
  Some(SseEvent::default().event(tag).data(data))
}

/// 把一条审批通知映射为 SSE 帧（载荷自带 `type` 标签）。
fn notification_frame(value: &serde_json::Value) -> Option<SseEvent> {
  let data = serde_json::to_string(value).ok()?;
  let tag = value["type"].as_str().unwrap_or("notification");
  Some(SseEvent::default().event(tag).data(data))
}

/// 从单次运行产出构造 `run_error` 帧；正常结束返回 `None`。
///
/// 帧载荷只含错误码与短消息，不含模型正文；任务 panic 归入
/// `server.internal`。
fn run_error_frame(result: RunOutput) -> Option<SseEvent> {
  let (code, message) = match result {
    Ok(Ok(_)) => return None,
    Ok(Err(err)) => (err.code().to_string(), err.message().to_string()),
    Err(join) => (
      crate::error::codes::INTERNAL.to_string(),
      format!("run task failed: {join}"),
    ),
  };
  let value = serde_json::json!({
    "type": "run_error",
    "code": code,
    "message": message,
  });
  let data = serde_json::to_string(&value).ok()?;
  Some(SseEvent::default().event("run_error").data(data))
}

/// 单步推进结果：产出帧 / 关闭流 / 继续循环。
enum Step {
  Emit(SseEvent),
  Close,
  Skip,
}

/// 消费一条事件流结果，推进状态机（终态判定 / lag 断开 / 帧构造共用）。
fn handle_agent_event(
  event: Result<AgentEvent, broadcast::error::RecvError>,
  state: &mut EventStreamState,
) -> Step {
  match event {
    Ok(event) => {
      // 正常消费即恢复：lag_count 只统计连续 lag，长会话的
      // 偶发慢消费不应被历史累计误杀
      state.lag_count = 0;
      let terminal = event.is_terminal();
      let frame = event_frame(&event);
      if terminal && state.run.is_some() {
        state.done = true;
      }
      frame.map_or(Step::Skip, Step::Emit)
    }
    Err(broadcast::error::RecvError::Lagged(skipped)) => {
      state.lag_count += 1;
      if state.lag_count > MAX_SSE_LAG {
        tracing::warn!(
          lag_count = state.lag_count,
          "sse subscriber too slow; disconnecting"
        );
        return Step::Close;
      }
      Step::Emit(SseEvent::default().event("miss").data(skipped.to_string()))
    }
    Err(broadcast::error::RecvError::Closed) => Step::Close,
  }
}

/// 排空审批通知缓冲（run 已结束后调用）：出一帧或报告耗尽。
fn drain_notifications(
  notes: &mut broadcast::Receiver<serde_json::Value>,
) -> Step {
  match notes.try_recv() {
    Ok(value) => notification_frame(&value).map_or(Step::Skip, Step::Emit),
    Err(broadcast::error::TryRecvError::Empty)
    | Err(broadcast::error::TryRecvError::Closed) => Step::Close,
    Err(broadcast::error::TryRecvError::Lagged(_)) => Step::Skip,
  }
}

/// 等待单次运行任务收尾（select 分支）：`None` = 无单次运行，永不唤醒。
///
/// 经 `&mut JoinHandle` 等待并取回产出（存入状态供排空阶段构造
/// `run_error` 帧）；句柄此后不再被 poll，避免二次 poll panic。
/// run 收尾本身不会唤醒 broadcast 等待，缺少该分支时「run 先结束、
/// 两条通道再无消息」的形态会永久悬挂。
async fn run_done(run: Option<&mut RunHandle>) -> Option<RunOutput> {
  match run {
    Some(handle) => Some((&mut *handle).await),
    // 无单次运行时永不唤醒（等待挂起即可）
    None => {
      std::future::pending::<()>().await;
      None
    }
  }
}

/// 构造 SSE 事件流。
///
/// `notes` 为审批通知订阅端（`None` = 未装配审批通道）；`run` 为
/// `?stream=1` 的单次运行任务：其结束且两条缓冲区读空时关闭流，
/// `None` 表示会话级持续订阅。慢消费者连续 lag 超阈值时断开。
/// `cancel` 为断开取消守卫：流被丢弃（客户端断开）时触发令牌。
/// `sse_permit` 为并发连接许可（`None` = 未配置上限）：随流丢弃归还。
pub fn event_stream(
  rx: broadcast::Receiver<AgentEvent>,
  notes: Option<broadcast::Receiver<serde_json::Value>>,
  run: Option<RunHandle>,
  cancel: Option<DisconnectGuard>,
  sse_permit: Option<tokio::sync::OwnedSemaphorePermit>,
) -> impl Stream<Item = Result<SseEvent, std::io::Error>> {
  futures::stream::unfold(
    EventStreamState {
      rx,
      notes,
      run,
      run_result: None,
      run_polled: false,
      cancel,
      sse_permit,
      lag_count: 0,
      done: false,
    },
    |mut state: EventStreamState| async move {
      loop {
        // ===== 终态收尾阶段 =====
        // 终态事件已出 → 排空通知缓冲后关闭（审批通知可能紧随终态
        // 事件发出，不能直接丢弃）
        if state.done {
          if let Some(notes) = state.notes.as_mut() {
            match drain_notifications(notes) {
              Step::Emit(frame) => return Some((Ok(frame), state)),
              Step::Skip => continue,
              Step::Close => {}
            }
          }
          return None;
        }
        // ===== 单次运行收尾排空阶段 =====
        // run 已结束 → 先排空通知缓冲再排空事件缓冲，最后关闭流
        //（审批通知可能与 AgentEnd 几乎同时发出，先出通知帧再判终态）
        if state
          .run
          .as_ref()
          .is_some_and(|handle| handle.is_finished())
        {
          if let Some(notes) = state.notes.as_mut() {
            match drain_notifications(notes) {
              Step::Emit(frame) => return Some((Ok(frame), state)),
              Step::Skip => continue,
              Step::Close => {}
            }
          }
          match state.rx.try_recv() {
            Ok(event) => match handle_agent_event(Ok(event), &mut state) {
              Step::Emit(frame) => return Some((Ok(frame), state)),
              Step::Skip => continue,
              Step::Close => return None,
            },
            Err(broadcast::error::TryRecvError::Empty)
            | Err(broadcast::error::TryRecvError::Closed) => {
              // 事件缓冲读空仍未见终态：run 以 Err 结束时补发
              // `run_error` 帧，避免失败路径静默关流。
              // 句柄只允许 poll 一次：run_done 分支已消费则用其产出，
              // 否则从已完成句柄直接取（run 在同步排空间隙完成的形态）。
              let result = if state.run_polled {
                state.run_result.take()
              } else {
                state.run_polled = true;
                state
                  .run
                  .as_mut()
                  .and_then(|handle| (&mut *handle).now_or_never())
              };
              if let Some(frame) = result.and_then(run_error_frame) {
                return Some((Ok(frame), state));
              }
              return None;
            }
            Err(broadcast::error::TryRecvError::Lagged(_)) => {
              // lag 排空阶段不产出 miss 帧：终态已定，只丢弃旧事件
              continue;
            }
          }
        }
        // ===== 双源等待阶段 =====
        // 审批通知优先（biased）——挂起提示应即时可见；run 收尾分支
        // 保证运行任务先于事件结束也能唤醒等待环（run 收尾不唤醒
        // broadcast 等待）。通知通道关闭（进程退出）时摘除，回落
        // 事件单源等待。
        let Some(notes) = state.notes.as_mut() else {
          let step = tokio::select! {
            biased;
            event = state.rx.recv() => match handle_agent_event(event, &mut state) {
              Step::Skip => Step::Skip,
              other => other,
            },
            result = run_done(state.run.as_mut()) => {
              state.run_result = result;
              state.run_polled = true;
              Step::Skip
            }
          };
          match step {
            Step::Emit(frame) => return Some((Ok(frame), state)),
            Step::Skip => continue,
            Step::Close => return None,
          }
        };
        let step = tokio::select! {
          biased;
          note = notes.recv() => match note {
            Ok(value) => notification_frame(&value)
              .map_or(Step::Skip, Step::Emit),
            // 通知通道关闭：摘除后回落事件单源（事件流随后同因关闭）
            Err(broadcast::error::RecvError::Closed) => {
              state.notes = None;
              Step::Skip
            }
            Err(broadcast::error::RecvError::Lagged(_)) => Step::Skip,
          },
          event = state.rx.recv() => match handle_agent_event(event, &mut state) {
            Step::Skip => Step::Skip,
            other => other,
          },
          result = run_done(state.run.as_mut()) => {
            state.run_result = result;
            state.run_polled = true;
            Step::Skip
          }
        };
        match step {
          Step::Emit(frame) => return Some((Ok(frame), state)),
          Step::Skip => continue,
          Step::Close => return None,
        }
      }
    },
  )
}

/// 统一 SSE 响应构造（keep-alive 间隔共用）。
pub fn sse_response<S>(stream: S) -> axum::response::Response
where
  S: Stream<Item = Result<SseEvent, std::io::Error>> + Send + 'static,
{
  Sse::new(stream)
    .keep_alive(
      KeepAlive::new()
        .interval(Duration::from_secs(15))
        .text("keep-alive"),
    )
    .into_response()
}

#[cfg(test)]
mod tests {
  use super::*;
  use futures::StreamExt;

  // 场景：审批通知帧合并进事件流（会话级持续订阅形态）。
  // 预期：通知先于事件产出，SSE event 标签为 approval_request；
  // 事件流随后正常产出事件帧。（Event 无 getter，经 Debug 渲染断言）
  #[tokio::test]
  async fn approval_notification_frames_merge_into_stream() {
    let (tx, rx) = broadcast::channel(16);
    let (ntx, notes) = broadcast::channel(16);
    let mut stream = Box::pin(event_stream(rx, Some(notes), None, None, None));

    ntx
      .send(serde_json::json!({
        "type": "approval_request",
        "request_id": "req-1",
        "tool": "fs.write"
      }))
      .expect("通知已广播");
    tx.send(AgentEvent::AgentStart).expect("事件已广播");

    let first = stream.next().await.expect("首帧应为审批通知");
    let rendered = format!("{:?}", first.expect("帧构造成功"));
    assert!(rendered.contains("approval_request"), "首帧: {rendered}");
    assert!(
      rendered.contains("req-1"),
      "首帧应含 request_id: {rendered}"
    );

    let second = stream.next().await.expect("次帧应为事件");
    let rendered = format!("{:?}", second.expect("帧构造成功"));
    assert!(rendered.contains("agent_start"), "次帧: {rendered}");
  }

  // 场景：单次运行流（run 已结束）先排空通知缓冲再关闭。
  // 预期：审批通知帧仍能产出，随后流关闭（不悬挂）。
  #[tokio::test]
  async fn run_stream_drains_notifications_before_close() {
    let (_tx, rx) = broadcast::channel::<AgentEvent>(16);
    let (ntx, notes) = broadcast::channel(16);
    let run = tokio::spawn(async { Ok(Vec::new()) });

    ntx
      .send(serde_json::json!({ "type": "approval_request", "request_id": "req-2" }))
      .expect("通知已广播");

    let stream = event_stream(rx, Some(notes), Some(run), None, None);
    let frames: Vec<_> = stream.collect().await;
    assert_eq!(frames.len(), 1, "仅一条通知帧后关闭");
    let rendered = format!("{:?}", frames[0].as_ref().expect("帧构造成功"));
    assert!(
      rendered.contains("approval_request"),
      "应含审批通知帧: {rendered}"
    );
  }

  // 场景：单次运行以回合错误结束且未发过终态事件。
  // 预期：流在关闭前补发一条 run_error 帧（event 标签与错误码可辨），
  // 失败路径不再静默关流。
  #[tokio::test]
  async fn run_failure_emits_run_error_frame() {
    let (_tx, rx) = broadcast::channel::<AgentEvent>(16);
    let run = tokio::spawn(async {
      Err(RiboError::new(
        "agent",
        "agent.max_iterations",
        "iteration limit exceeded",
      ))
    });

    let stream = event_stream(rx, None, Some(run), None, None);
    let frames: Vec<_> = stream.collect().await;
    assert_eq!(frames.len(), 1, "仅一条 run_error 帧后关闭");
    let rendered = format!("{:?}", frames[0].as_ref().expect("帧构造成功"));
    assert!(
      rendered.contains("run_error"),
      "应含 run_error 标签: {rendered}"
    );
    assert!(
      rendered.contains("agent.max_iterations"),
      "应含错误码: {rendered}"
    );
  }

  // 场景：单次运行任务自身 panic。
  // 预期：补发 run_error 帧且错误码为 server.internal，流随后关闭。
  #[tokio::test]
  async fn run_panic_emits_internal_error_frame() {
    let (_tx, rx) = broadcast::channel::<AgentEvent>(16);
    let run = tokio::spawn(async { panic!("boom") });

    let stream = event_stream(rx, None, Some(run), None, None);
    let frames: Vec<_> = stream.collect().await;
    assert_eq!(frames.len(), 1, "仅一条 run_error 帧后关闭");
    let rendered = format!("{:?}", frames[0].as_ref().expect("帧构造成功"));
    assert!(
      rendered.contains("run_error"),
      "应含 run_error 标签: {rendered}"
    );
    assert!(
      rendered.contains("server.internal"),
      "应含 server.internal: {rendered}"
    );
  }

  // 场景：run 正常结束（无通知通道）。
  // 预期：不补发 run_error，直接关流。
  #[tokio::test]
  async fn run_success_without_terminal_event_closes_silently() {
    let (_tx, rx) = broadcast::channel::<AgentEvent>(16);
    let run = tokio::spawn(async { Ok(Vec::new()) });

    let stream = event_stream(rx, None, Some(run), None, None);
    let frames: Vec<_> = stream.collect().await;
    assert!(frames.is_empty(), "正常结束不产出帧: {frames:?}");
  }

  // 场景：断开取消守卫随流丢弃触发令牌。
  // 预期：流被 drop 后令牌处于取消态（客户端断开的传导路径）。
  #[tokio::test]
  async fn disconnect_guard_cancels_token_on_drop() {
    let token = CancellationToken::new();
    {
      let _guard = DisconnectGuard::new(token.clone());
      assert!(!token.is_cancelled(), "持有期间未取消");
    }
    assert!(token.is_cancelled(), "守卫丢弃后应触发取消");
  }
}
