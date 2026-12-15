//! SSE 事件流：broadcast 订阅端到 axum SSE 帧的桥接。

use std::time::Duration;

use axum::response::{
  IntoResponse,
  sse::{Event as SseEvent, KeepAlive, Sse},
};
use futures::stream::Stream;
use ra_agent::events::AgentEvent;
use ra_core::error::RiboError;
use tokio::sync::broadcast;

/// SSE 连续 lag 上限；超过则断开慢消费者。
const MAX_SSE_LAG: usize = 10;

/// 单次运行任务句柄类型（`?stream=1` 的 prompt 在后台执行）。
pub type RunHandle =
  tokio::task::JoinHandle<Result<Vec<ra_core::message::Message>, RiboError>>;

/// SSE 事件流状态：会话订阅端 + 审批通知订阅端 + 单次运行任务 + 连续 lag 计数。
struct EventStreamState {
  rx: broadcast::Receiver<AgentEvent>,
  /// 审批通知订阅端（`None` = 未装配审批通道）：载荷为已序列化的
  /// `approval_request` 投影帧，与事件流互不串流。
  notes: Option<broadcast::Receiver<serde_json::Value>>,
  run: Option<RunHandle>,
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
/// 经 `&mut JoinHandle` 等待而不消费句柄——句柄留在状态里供收尾
/// 阶段的 `is_finished` 判定使用。run 收尾本身不会唤醒 broadcast
/// 等待，缺少该分支时「run 先结束、两条通道再无消息」的形态会
/// 永久悬挂。
async fn run_done(run: Option<&mut RunHandle>) {
  match run {
    Some(handle) => {
      let _ = (&mut *handle).await;
    }
    None => std::future::pending::<()>().await,
  }
}

/// 构造 SSE 事件流。
///
/// `notes` 为审批通知订阅端（`None` = 未装配审批通道）；`run` 为
/// `?stream=1` 的单次运行任务：其结束且两条缓冲区读空时关闭流，
/// `None` 表示会话级持续订阅。慢消费者连续 lag 超阈值时断开。
pub fn event_stream(
  rx: broadcast::Receiver<AgentEvent>,
  notes: Option<broadcast::Receiver<serde_json::Value>>,
  run: Option<RunHandle>,
) -> impl Stream<Item = Result<SseEvent, std::io::Error>> {
  futures::stream::unfold(
    EventStreamState {
      rx,
      notes,
      run,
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
            _ = run_done(state.run.as_mut()) => Step::Skip,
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
          _ = run_done(state.run.as_mut()) => Step::Skip,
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
    let mut stream = Box::pin(event_stream(rx, Some(notes), None));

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

    let stream = event_stream(rx, Some(notes), Some(run));
    let frames: Vec<_> = stream.collect().await;
    assert_eq!(frames.len(), 1, "仅一条通知帧后关闭");
    let rendered = format!("{:?}", frames[0].as_ref().expect("帧构造成功"));
    assert!(
      rendered.contains("approval_request"),
      "应含审批通知帧: {rendered}"
    );
  }
}
