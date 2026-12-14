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

/// SSE 事件流状态：会话订阅端 + 单次运行任务 + 连续 lag 计数。
struct EventStreamState {
  rx: broadcast::Receiver<AgentEvent>,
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

/// 构造 SSE 事件流。
///
/// `run` 为 `?stream=1` 的单次运行任务：其结束且缓冲区读空时关闭流；
/// `None` 表示会话级持续订阅。慢消费者连续 lag 超阈值时断开。
pub fn event_stream(
  rx: broadcast::Receiver<AgentEvent>,
  run: Option<RunHandle>,
) -> impl Stream<Item = Result<SseEvent, std::io::Error>> {
  futures::stream::unfold(
    EventStreamState {
      rx,
      run,
      lag_count: 0,
      done: false,
    },
    |mut state: EventStreamState| async move {
      loop {
        if state.done {
          return None;
        }
        // 单次运行流：run 已结束且缓冲区读空时关闭。
        if state
          .run
          .as_ref()
          .is_some_and(|handle| handle.is_finished())
        {
          match state.rx.try_recv() {
            Ok(event) => {
              let terminal = event.is_terminal();
              let frame = event_frame(&event);
              if terminal {
                state.done = true;
              }
              if let Some(frame) = frame {
                return Some((Ok(frame), state));
              }
              continue;
            }
            Err(broadcast::error::TryRecvError::Empty)
            | Err(broadcast::error::TryRecvError::Closed) => {
              return None;
            }
            Err(broadcast::error::TryRecvError::Lagged(_)) => continue,
          }
        }
        match state.rx.recv().await {
          Ok(event) => {
            // 正常消费即恢复：lag_count 只统计连续 lag，长会话的
            // 偶发慢消费不应被历史累计误杀
            state.lag_count = 0;
            let terminal = event.is_terminal();
            let frame = event_frame(&event);
            if terminal && state.run.is_some() {
              state.done = true;
            }
            if let Some(frame) = frame {
              return Some((Ok(frame), state));
            }
          }
          Err(broadcast::error::RecvError::Lagged(skipped)) => {
            state.lag_count += 1;
            if state.lag_count > MAX_SSE_LAG {
              tracing::warn!(
                lag_count = state.lag_count,
                "sse subscriber too slow; disconnecting"
              );
              return None;
            }
            let frame =
              SseEvent::default().event("miss").data(skipped.to_string());
            return Some((Ok(frame), state));
          }
          Err(broadcast::error::RecvError::Closed) => return None,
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
