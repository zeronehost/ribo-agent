//! 事件出口实现：广播扇出与测试收集器。
//!
//! - [`BroadcastEmitter`]：`tokio::sync::broadcast` 扇出，供多订阅方
//!   观测循环生命周期；
//! - [`CollectorEmitter`]：存全量事件快照，供测试断言事件序列。

use std::sync::{Arc, Mutex};

use dashmap::DashMap;
use tokio::sync::broadcast;

use crate::{events::AgentEvent, traits::AgentEmitter, webhook::WebhookEgress};

/// 会话级事件中心：按会话键维护独立广播通道，供服务模式隔离事件流。
///
/// 与全局 [`BroadcastEmitter`] 并存：循环发射时同时投递全局通道与
/// 会话通道，订阅方按需要选择。`subscribe` 首次触达某键时 lazily 建通道，
/// 不为未订阅会话预分配资源。
#[derive(Debug, Clone, Default)]
pub struct SessionEventHub {
  channels: Arc<DashMap<String, broadcast::Sender<AgentEvent>>>,
  /// 会话级宿主投影帧通道（如审批请求的 `approval_request` 帧）：
  /// 载荷为已序列化的 JSON 帧，独立于 [`AgentEvent`] 12 变体。
  notifications: Arc<DashMap<String, broadcast::Sender<serde_json::Value>>>,
  /// Webhook egress 出口（与插件订阅平级的独立通道）：`None` = 未配置，
  /// 零开销。有值时 `emit` 对终态事件做旁路入队，网络 IO 在后台 task。
  webhook: Option<WebhookEgress>,
  buffer: usize,
}

impl SessionEventHub {
  /// 创建事件中心；`buffer` 为每个会话通道的容量（满载覆盖最旧）。
  pub fn new(buffer: usize) -> Self {
    Self {
      channels: Arc::new(DashMap::new()),
      notifications: Arc::new(DashMap::new()),
      webhook: None,
      buffer,
    }
  }

  /// 订阅指定会话的事件流（首次订阅时建通道）。
  pub fn subscribe(
    &self,
    session_key: &str,
  ) -> broadcast::Receiver<AgentEvent> {
    let sender = self
      .channels
      .entry(session_key.to_string())
      .or_insert_with(|| {
        let (tx, _) = broadcast::channel(self.buffer);
        tx
      })
      .clone();
    sender.subscribe()
  }

  /// 向指定会话投递事件；无订阅者时静默丢弃（记 debug）。
  ///
  /// 配置了 webhook egress 时，`AgentStart` / `AgentEnd` 同步旁路入队
  ///（有界队列，满丢最旧；网络 IO 在后台 task，不进入本调用路径）。
  pub fn emit(&self, session_key: &str, event: AgentEvent) {
    if let Some(webhook) = &self.webhook {
      webhook.observe(session_key, &event);
    }
    if let Some(sender) = self.channels.get(session_key)
      && let Err(err) = sender.send(event)
    {
      tracing::debug!(
        session_key = %session_key,
        tag = err.0.type_tag(),
        "session event dropped: no subscribers"
      );
    }
  }

  /// 注入 webhook egress 出口（装配期一次性调用）。
  ///
  /// 由装配层从 `[webhooks]` 配置构造；未调用时保持 `None`（零行为变化）。
  pub fn set_webhook_egress(&mut self, egress: Option<WebhookEgress>) {
    self.webhook = egress;
  }

  /// 订阅指定会话的宿主投影帧流（首次订阅时建通道）。
  ///
  /// 与 [`Self::subscribe`] 的事件流相互独立：投影帧是宿主层（审批
  /// 通知等）的观察副本，不进 `AgentEvent` 生命周期序。无晚订阅补发
  /// ——订阅前发出的帧不重放。
  pub fn subscribe_notifications(
    &self,
    session_key: &str,
  ) -> broadcast::Receiver<serde_json::Value> {
    let sender = self
      .notifications
      .entry(session_key.to_string())
      .or_insert_with(|| broadcast::channel(self.buffer).0)
      .clone();
    sender.subscribe()
  }

  /// 向指定会话投递一条宿主投影帧；无订阅者时静默丢弃（记 debug）。
  pub fn emit_notification(&self, session_key: &str, frame: serde_json::Value) {
    if let Some(sender) = self.notifications.get(session_key)
      && sender.send(frame).is_err()
    {
      tracing::debug!(
        session_key = %session_key,
        "session notification dropped: no subscribers"
      );
    }
  }
}

/// 广播实现：`tokio::sync::broadcast` 扇出，绝不反压循环。
///
/// 发射语义由 broadcast 通道保证：缓冲区满时自动覆盖最旧事件
/// （订阅方收到 `Lagged`，属订阅方自担）；无订阅者时事件被丢弃并记
/// debug 日志。
#[derive(Debug, Clone)]
pub struct BroadcastEmitter {
  tx: broadcast::Sender<AgentEvent>,
}

impl BroadcastEmitter {
  /// 创建广播出口并返回订阅端；`buffer` 建议不小于 512。
  pub fn new(buffer: usize) -> (Self, broadcast::Receiver<AgentEvent>) {
    let (tx, rx) = broadcast::channel(buffer);
    (Self { tx }, rx)
  }

  /// 追加订阅（多订阅方各自持独立副本）。
  pub fn subscribe(&self) -> broadcast::Receiver<AgentEvent> {
    self.tx.subscribe()
  }

  /// 统一发射：无订阅者时静默丢弃（仅记 debug），不影响循环。
  fn send(&self, event: AgentEvent) {
    if let Err(err) = self.tx.send(event) {
      tracing::debug!(tag = err.0.type_tag(), "event dropped: no subscribers");
    }
  }
}

#[async_trait::async_trait]
impl AgentEmitter for BroadcastEmitter {
  async fn emit(&self, event: AgentEvent) {
    self.send(event);
  }

  fn try_emit(&self, event: AgentEvent) {
    self.send(event);
  }
}

/// 双投出口：一次发射同时投递全局广播与会话专属通道。
///
/// 由门面按会话构造，循环体只持有 `Arc<dyn AgentEmitter>` 不感知双投；
/// 两个通道各自独立（`Lagged` / 无订阅者互不影响）。
pub struct DualEmitter {
  global: BroadcastEmitter,
  hub: SessionEventHub,
  session_key: String,
}

impl DualEmitter {
  /// 创建双投出口：`session_key` 为该次运行绑定的会话键。
  pub fn new(
    global: BroadcastEmitter,
    hub: SessionEventHub,
    session_key: impl Into<String>,
  ) -> Self {
    Self {
      global,
      hub,
      session_key: session_key.into(),
    }
  }
}

#[async_trait::async_trait]
impl AgentEmitter for DualEmitter {
  async fn emit(&self, event: AgentEvent) {
    self.global.emit(event.clone()).await;
    self.hub.emit(&self.session_key, event);
  }

  fn try_emit(&self, event: AgentEvent) {
    self.global.try_emit(event.clone());
    self.hub.emit(&self.session_key, event);
  }
}

/// 收集器实现：`Mutex<Vec<AgentEvent>>` 存全量，供测试断言事件序列。
#[derive(Debug, Default)]
pub struct CollectorEmitter {
  events: Mutex<Vec<AgentEvent>>,
}

impl CollectorEmitter {
  /// 创建空收集器。
  pub fn new() -> Self {
    Self::default()
  }

  /// 取当前已收集事件的克隆快照。
  ///
  /// # Panics
  ///
  /// 内部锁中毒时 panic（持有方 panic 时才会发生）。
  pub fn snapshot(&self) -> Vec<AgentEvent> {
    self.events.lock().expect("collector lock poisoned").clone()
  }

  /// 取当前已收集事件的类型标签序列（测试断言用）。
  ///
  /// # Panics
  ///
  /// 内部锁中毒时 panic（持有方 panic 时才会发生）。
  pub fn tags(&self) -> Vec<&'static str> {
    self.snapshot().iter().map(AgentEvent::type_tag).collect()
  }

  /// 取生命周期事件的类型标签序列（过滤显示层 [`AgentEvent::TurnStateChanged`]）。
  ///
  /// 状态事件与生命周期事件同流共存但不属于生命周期序；生命周期序断言
  /// 用本方法，状态事件序列由 `turn_state` 与 `run_loop` 的专门测试覆盖。
  ///
  /// # Panics
  ///
  /// 内部锁中毒时 panic（持有方 panic 时才会发生）。
  pub fn lifecycle_tags(&self) -> Vec<&'static str> {
    self
      .snapshot()
      .iter()
      .filter(|event| !matches!(event, AgentEvent::TurnStateChanged(_)))
      .map(AgentEvent::type_tag)
      .collect()
  }

  /// 清空已收集事件（长测试分段断言用）。
  ///
  /// # Panics
  ///
  /// 内部锁中毒时 panic（持有方 panic 时才会发生）。
  pub fn clear(&self) {
    self.events.lock().expect("collector lock poisoned").clear();
  }
}

#[async_trait::async_trait]
impl AgentEmitter for CollectorEmitter {
  async fn emit(&self, event: AgentEvent) {
    self
      .events
      .lock()
      .expect("collector lock poisoned")
      .push(event);
  }

  fn try_emit(&self, event: AgentEvent) {
    self
      .events
      .lock()
      .expect("collector lock poisoned")
      .push(event);
  }
}

#[cfg(test)]
mod tests {
  use std::sync::Arc;

  use tokio::sync::broadcast;

  use super::*;

  // 场景：BroadcastEmitter 广播到全部订阅端。
  // 预期：emit 与 try_emit 的事件均可在每个订阅端按序接收。
  #[tokio::test]
  async fn broadcast_reaches_all_subscribers() {
    let (emitter, mut first) = BroadcastEmitter::new(16);
    let mut second = emitter.subscribe();

    emitter.try_emit(AgentEvent::AgentStart);
    emitter.emit(AgentEvent::TurnStart).await;

    assert!(matches!(first.try_recv(), Ok(AgentEvent::AgentStart)));
    assert!(matches!(first.try_recv(), Ok(AgentEvent::TurnStart)));
    assert!(matches!(second.try_recv(), Ok(AgentEvent::AgentStart)));
    assert!(matches!(second.try_recv(), Ok(AgentEvent::TurnStart)));
  }

  // 场景：无订阅者（订阅端已丢弃）时发射。
  // 预期：静默丢弃不 panic；重新订阅后仍可接收后续事件。
  #[tokio::test]
  async fn broadcast_without_subscribers_does_not_panic() {
    let (emitter, rx) = BroadcastEmitter::new(16);
    drop(rx);

    emitter.try_emit(AgentEvent::AgentStart);
    emitter
      .emit(AgentEvent::AgentEnd {
        messages: Vec::new(),
        outcome: crate::types::LoopOutcome::Completed,
      })
      .await;

    let mut late = emitter.subscribe();
    emitter.try_emit(AgentEvent::TurnStart);
    assert!(matches!(late.try_recv(), Ok(AgentEvent::TurnStart)));
  }

  // 场景：BroadcastEmitter 克隆共享同一通道（BaseAgent 每次运行克隆出口）。
  // 预期：克隆体发射的事件在原订阅端可见。
  #[tokio::test]
  async fn cloned_broadcast_emitter_shares_channel() {
    let (emitter, mut rx) = BroadcastEmitter::new(16);
    let clone = emitter.clone();

    clone.try_emit(AgentEvent::AgentStart);
    assert!(matches!(rx.try_recv(), Ok(AgentEvent::AgentStart)));
  }

  // 场景：缓冲区满载时最旧事件被覆盖。
  // 预期：容量 2 内连续发射 4 个事件后，订阅端 try_recv 先返回 Lagged。
  #[tokio::test]
  async fn broadcast_lags_when_buffer_overflows() {
    let (emitter, mut rx) = BroadcastEmitter::new(2);
    for _ in 0..4 {
      emitter.try_emit(AgentEvent::TurnStart);
    }

    assert!(matches!(
      rx.try_recv(),
      Err(broadcast::error::TryRecvError::Lagged(_))
    ));
  }

  // 场景：CollectorEmitter 的收集、快照、标签与清空。
  // 预期：emit/try_emit 均入集；tags 输出类型标签序列；clear 后为空。
  #[tokio::test]
  async fn collector_records_snapshots_tags_and_clears() {
    let collector = Arc::new(CollectorEmitter::new());
    let emitter: Arc<dyn AgentEmitter> = collector.clone();

    emitter.emit(AgentEvent::AgentStart).await;
    emitter.try_emit(AgentEvent::TurnStart);

    assert_eq!(collector.snapshot().len(), 2);
    assert_eq!(collector.tags(), vec!["agent_start", "turn_start"]);
    collector.clear();
    assert!(collector.snapshot().is_empty());
    assert!(collector.tags().is_empty());
  }

  // 场景：CollectorEmitter::default 与 new 等价。
  // 预期：初始为空（无预置事件）。
  #[test]
  fn collector_default_is_empty() {
    let collector = CollectorEmitter::default();

    assert!(collector.snapshot().is_empty());
    assert!(collector.tags().is_empty());
  }

  // 场景：两个用户订阅各自的会话事件流。
  // 预期：向 alice 投递的事件只进 alice 的接收端，bob 的流收不到。
  #[test]
  fn session_events_are_isolated_per_key() {
    let hub = SessionEventHub::new(16);
    let mut alice = hub.subscribe("alice/chat");
    let mut bob = hub.subscribe("bob/chat");

    hub.emit("alice/chat", AgentEvent::AgentStart);

    assert!(matches!(alice.try_recv(), Ok(AgentEvent::AgentStart)));
    assert!(matches!(
      bob.try_recv(),
      Err(broadcast::error::TryRecvError::Empty)
    ));
  }

  // 场景：DualEmitter 同时投递全局与会话通道。
  // 预期：两个订阅端各自收到一份事件，会话端只收本会话。
  #[tokio::test]
  async fn dual_emitter_reaches_both_channels() {
    let (global, mut global_rx) = BroadcastEmitter::new(16);
    let hub = SessionEventHub::new(16);
    let mut session_rx = hub.subscribe("alice/chat");
    let emitter = DualEmitter::new(global, hub, "alice/chat");

    emitter.emit(AgentEvent::TurnStart).await;

    assert!(matches!(global_rx.try_recv(), Ok(AgentEvent::TurnStart)));
    assert!(matches!(session_rx.try_recv(), Ok(AgentEvent::TurnStart)));
  }

  // 场景：投影帧按会话隔离投递，且与事件流互不干扰。
  // 预期：alice 的投影帧只进 alice 的通知订阅端；事件订阅端不受影响。
  #[test]
  fn notifications_are_isolated_per_key() {
    let hub = SessionEventHub::new(16);
    let mut alice = hub.subscribe_notifications("alice/chat");
    let mut bob = hub.subscribe_notifications("bob/chat");
    let mut alice_events = hub.subscribe("alice/chat");

    hub.emit_notification(
      "alice/chat",
      serde_json::json!({"type": "approval_request"}),
    );

    assert_eq!(
      alice.try_recv().expect("alice 应收到投影帧")["type"],
      "approval_request"
    );
    assert!(matches!(
      bob.try_recv(),
      Err(broadcast::error::TryRecvError::Empty)
    ));
    // 通知与事件互不串流：事件订阅端收不到投影帧
    assert!(matches!(
      alice_events.try_recv(),
      Err(broadcast::error::TryRecvError::Empty)
    ));
  }

  // 场景：无订阅者时投递投影帧。
  // 预期：静默丢弃不 panic；重新订阅后可接收后续帧（无补发）。
  #[test]
  fn notifications_without_subscribers_do_not_panic() {
    let hub = SessionEventHub::new(16);
    hub.emit_notification(
      "alice/chat",
      serde_json::json!({"type": "approval_request"}),
    );

    let mut late = hub.subscribe_notifications("alice/chat");
    hub.emit_notification(
      "alice/chat",
      serde_json::json!({"type": "approval_request"}),
    );
    assert_eq!(
      late.try_recv().expect("订阅后应收到新帧")["type"],
      "approval_request"
    );
  }
}
