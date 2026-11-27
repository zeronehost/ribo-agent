//! 插件事件分发器：宿主 broadcast → 投影 → Manifest 白名单 → 插件 `on_event`。
//!
//! 设计要点（`todo/30_on_event门禁实现设计.md` §5）：
//!
//! - **独立 task**：从 `broadcast::Receiver` 拉事件，不进 Agent 主循环，
//!   不阻塞渲染；分发失败与 `Lagged` 一律降级为日志，不反馈到回合结果；
//! - **装配与 spawn 解耦**：装配层只构造本结构（纯同步、零 runtime
//!   依赖），[`PluginEventDispatcher::spawn`] 是唯一持有 `tokio::spawn`
//!   的入口，由 CLI/TUI 入口调用；
//! - **故障隔离**：插件 `on_event` panic 经 `catch_unwind`（`AssertUnwindSafe`
//!   + 先 `Arc::clone`）拦截，只记 error 日志，不拖垮事件 task；
//! - **best-effort**：`Lagged` 丢帧记 warn 不补帧；插件不得依赖事件做
//!   状态一致性判断（契约见 [`crate::traits::Plugin::on_event`]）；
//! - **顺序性**：单 receiver 顺序 `recv` + 按订阅顺序串行同步调用，
//!   同一插件收到的事件严格 FIFO；插件间无状态耦合。当前为单 task
//!   串行分发——`on_event` 契约限定轻量同步操作（禁止 IO / 等待），
//!   插件之间近似互不影响；重量级插件出现时演进为「每插件独立有界
//!   队列 + 独立 task」，FIFO 保证不变。

use std::collections::HashSet;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use ra_agent::events::AgentEvent;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

use crate::events::{PluginEventKind, project_event};
use crate::registry::PluginRegistry;

/// 订阅白名单：`plugin_id → 允许接收的事件种类集合`。
///
/// 装配期从 [`AuthorityManifest::event_subscribe`](crate::authority::
/// AuthorityManifest) 提取；未声明的插件不出现在本表中 = 不订阅。
pub type Subscriptions = Vec<(String, HashSet<PluginEventKind>)>;

/// 分发器句柄：供上层（CLI/TUI）在退出路径取消并回收 task。
pub struct DispatcherHandle {
  /// 取消令牌：cancel 后 `run` 循环经 `tokio::select!` 即时退出。
  pub cancel: CancellationToken,
  /// 分发 task 句柄：`await` 回收。
  pub join: tokio::task::JoinHandle<()>,
}

impl DispatcherHandle {
  /// 优雅关停：取消 token 并等待 task 收敛（`Cancelled` / `Closed` 退出）。
  pub async fn shutdown(self) {
    self.cancel.cancel();
    let _ = self.join.await;
  }
}

/// 插件事件分发器：把宿主事件按 Manifest 授权投影后分发给插件。
pub struct PluginEventDispatcher {
  registry: Arc<PluginRegistry>,
  receiver: broadcast::Receiver<AgentEvent>,
  subscriptions: Subscriptions,
  cancel: CancellationToken,
}

impl PluginEventDispatcher {
  /// 构造分发器（纯同步，无 runtime 依赖；**不 spawn**）。
  pub fn new(
    registry: Arc<PluginRegistry>,
    receiver: broadcast::Receiver<AgentEvent>,
    subscriptions: Subscriptions,
    cancel: CancellationToken,
  ) -> Self {
    Self {
      registry,
      receiver,
      subscriptions,
      cancel,
    }
  }

  /// 启动分发 task。唯一持有 `tokio::spawn` 的入口（装配层不 spawn，
  /// 由 CLI/TUI 入口在 runtime 内调用）。
  pub fn spawn(self) -> DispatcherHandle {
    let cancel = self.cancel.clone();
    let join = tokio::spawn(self.run());
    DispatcherHandle { cancel, join }
  }

  /// 分发主循环：`select!` 同时监听取消与广播——保证 cancel 即时生效
  /// （若只 `recv().await`，无新事件时 cancel 会阻塞到下一事件才退出）。
  pub async fn run(mut self) {
    loop {
      tokio::select! {
        _ = self.cancel.cancelled() => break,
        res = self.receiver.recv() => match res {
          Ok(event) => self.dispatch(&event),
          // 广播满缓冲丢帧：best-effort 语义，记 warn 不补帧
          Err(broadcast::error::RecvError::Lagged(n)) => {
            tracing::warn!(
              skipped = n,
              "plugin event dispatcher lagged; events dropped"
            );
          }
          // 无事件源：随广播关闭自然退出，不误报错误
          Err(broadcast::error::RecvError::Closed) => break,
        },
      }
    }
  }

  /// 单事件分发：投影 → 白名单 → 按订阅顺序串行同步调用（同插件 FIFO）。
  fn dispatch(&self, event: &AgentEvent) {
    let Some(tag) = project_event(event) else {
      return; // 白名单外事件对插件不可见
    };
    let kind = tag.kind();
    for (plugin_id, allowed) in &self.subscriptions {
      if !allowed.contains(&kind) {
        continue;
      }
      let Some(plugin) = self.registry.get(plugin_id) else {
        tracing::warn!(
          plugin_id = %plugin_id,
          "subscribed plugin not registered; event skipped"
        );
        continue;
      };
      // Plugin 是 Arc<dyn Plugin>，&self 跨 UnwindSafe 边界：
      // 先 clone Arc 再 AssertUnwindSafe——回调内 panic 不毒化外层借用，
      // 只记 error 日志并继续服务其他插件
      let plugin = Arc::clone(&plugin);
      let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
        plugin.on_event(&tag);
      }));
      if result.is_err() {
        tracing::error!(
          plugin_id = %plugin_id,
          tag = kind.type_tag(),
          "plugin on_event panicked; isolated"
        );
      }
    }
  }
}

#[cfg(test)]
mod tests {
  use std::sync::{Arc, mpsc as std_mpsc};

  use ra_agent::events::AgentEvent;
  use ra_core::error::RiboResult;
  use ra_tools::context::ToolContext;
  use serde_json::json;
  use tokio_util::sync::CancellationToken;

  use super::*;
  use crate::events::PluginEventTag;
  use crate::traits::{Plugin, ToolManifest};

  /// 记录型 mock 插件：把收到的 tag 序列推入共享通道；
  /// `panic_on` 指定的标签到达时先 panic（隔离测试用）。
  struct RecordingPlugin {
    id: &'static str,
    tx: std_mpsc::Sender<String>,
    panic_on: Option<&'static str>,
  }

  impl RecordingPlugin {
    fn new(id: &'static str) -> (Self, std_mpsc::Receiver<String>) {
      let (tx, rx) = std_mpsc::channel();
      (
        Self {
          id,
          tx,
          panic_on: None,
        },
        rx,
      )
    }

    fn panicking(
      id: &'static str,
      on: &'static str,
    ) -> (Self, std_mpsc::Receiver<String>) {
      let (tx, rx) = std_mpsc::channel();
      (
        Self {
          id,
          tx,
          panic_on: Some(on),
        },
        rx,
      )
    }
  }

  #[async_trait::async_trait]
  impl Plugin for RecordingPlugin {
    fn id(&self) -> &str {
      self.id
    }

    fn tools(&self) -> Vec<ToolManifest> {
      vec![ToolManifest {
        name: "noop".to_string(),
        description: "mock tool".to_string(),
        parameters: json!({ "type": "object", "properties": {} }),
        timeout_hint: None,
        idempotent: true,
        memory_limit_bytes: None,
      }]
    }

    async fn execute(
      &self,
      _tool: &str,
      args: serde_json::Value,
      _ctx: &ToolContext,
    ) -> RiboResult<serde_json::Value> {
      Ok(args)
    }

    fn on_event(&self, event: &PluginEventTag) {
      let tag = event.type_tag();
      if self.panic_on == Some(tag) {
        panic!("boom from plugin {}", self.id);
      }
      let _ = self.tx.send(tag.to_string());
    }
  }

  fn setup(
    plugins: &[RecordingPlugin],
    subscriptions: Subscriptions,
  ) -> (broadcast::Sender<AgentEvent>, PluginEventDispatcher) {
    let registry = Arc::new(PluginRegistry::new(Arc::new(
      ra_tools::manager::ToolManager::new(),
    )));
    for plugin in plugins {
      registry
        .register(Arc::new(plugin.clone()))
        .expect("register mock plugin");
    }
    let (sender, receiver) = broadcast::channel(64);
    let dispatcher = PluginEventDispatcher::new(
      Arc::clone(&registry),
      receiver,
      subscriptions,
      CancellationToken::new(),
    );
    (sender, dispatcher)
  }

  impl Clone for RecordingPlugin {
    fn clone(&self) -> Self {
      // channel sender 可克隆；panic_on 一并复制
      Self {
        id: self.id,
        tx: self.tx.clone(),
        panic_on: self.panic_on,
      }
    }
  }

  /// 场景：白名单判定 + FIFO 顺序。
  /// 预期：授权插件按发射顺序收到恰为授权投影集合的标签；
  /// 未授权插件零调用。
  #[tokio::test]
  async fn whitelist_gating_and_fifo_order() {
    let (rec, rx) = RecordingPlugin::new("rec");
    let (no_sub, _rx2) = RecordingPlugin::new("no_sub");

    let mut allowed = HashSet::new();
    allowed.insert(PluginEventKind::AgentStart);
    allowed.insert(PluginEventKind::ToolExecutionEnd);
    let (sender, dispatcher) = setup(
      &[rec, no_sub],
      vec![
        ("rec".to_string(), allowed),
        ("no_sub".to_string(), HashSet::new()),
      ],
    );

    let handle = dispatcher.spawn();
    sender
      .send(AgentEvent::AgentStart)
      .expect("send agent_start");
    sender.send(AgentEvent::TurnStart).expect("send turn_start");
    sender
      .send(AgentEvent::ToolExecutionStart {
        tool_call_id: "c1".to_string(),
        tool_name: "echo".to_string(),
        args: json!({ "secret": "args-payload" }),
      })
      .expect("send tool_execution_start");
    sender
      .send(AgentEvent::ToolExecutionEnd {
        tool_call_id: "c1".to_string(),
        tool_name: "echo".to_string(),
        result: Arc::new(ra_tools::types::ToolExecutionResult::default()),
        is_error: false,
      })
      .expect("send tool_execution_end");

    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    handle.shutdown().await;

    let received: Vec<String> = rx.try_iter().collect();
    // 发射 4 个事件，仅授权的 2 个（agent_start / tool_execution_end）通过
    assert_eq!(
      received,
      vec!["agent_start".to_string(), "tool_execution_end".to_string(),],
      "授权插件应按发射顺序（FIFO）收到恰为授权投影集合的标签"
    );
  }

  /// 场景：插件 panic 隔离。
  /// 预期：panic 插件不拖垮分发 task，其余插件继续收到后续事件。
  #[tokio::test]
  async fn plugin_panic_is_isolated() {
    let (panicky, _rx1) = RecordingPlugin::panicking("panicky", "turn_start");
    let (rec, rx) = RecordingPlugin::new("rec");

    let mut allowed = HashSet::new();
    allowed.insert(PluginEventKind::TurnStart);
    let (sender, dispatcher) = setup(
      &[panicky, rec],
      vec![
        ("panicky".to_string(), allowed.clone()),
        ("rec".to_string(), allowed),
      ],
    );

    let handle = dispatcher.spawn();
    for _ in 0..2 {
      sender.send(AgentEvent::TurnStart).expect("send turn_start");
    }

    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    handle.shutdown().await;

    // panic 插件 panic 被隔离后，rec 两次事件都收到（顺序保持）
    let received: Vec<String> = rx.try_iter().collect();
    assert_eq!(
      received,
      vec!["turn_start".to_string(), "turn_start".to_string()],
      "panic 插件不得影响其他插件的事件送达与顺序"
    );
  }

  /// 场景：广播 Lagged 丢帧降级。
  /// 预期：分发 task 不 panic，收到部分事件后仍能继续处理。
  #[tokio::test]
  async fn lagged_degrades_gracefully() {
    let (rec, rx) = RecordingPlugin::new("rec");

    let mut allowed = HashSet::new();
    allowed.insert(PluginEventKind::TurnStart);
    let (sender, dispatcher) =
      setup(&[rec], vec![("rec".to_string(), allowed)]);

    // 覆盖容量：快速发射远超 broadcast 容量的事件（channel(64) 发 200 个）
    let handle = dispatcher.spawn();
    for _ in 0..200 {
      sender.send(AgentEvent::TurnStart).expect("send turn_start");
    }

    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    handle.shutdown().await;

    // 无论丢多少帧，task 存活至 shutdown（join 无 panic 即通过），
    // 且至少处理过事件（best-effort）
    let received = rx.try_iter().count();
    assert!(received > 0, "至少应收到部分事件");
  }

  /// 场景：cancel 即时生效（task 挂在 `recv().await`、无新事件时也能立刻退出）。
  /// 预期：shutdown 在远小于「阻塞 recv 等待下一事件」的时间内完成。
  #[tokio::test]
  async fn cancel_takes_effect_immediately() {
    let (rec, _rx) = RecordingPlugin::new("rec");
    let (sender, dispatcher) =
      setup(&[rec], vec![("rec".to_string(), HashSet::new())]);
    // 保留 sender：广播保持开启，task 稳定阻塞在 recv() 上——
    // 若 run 用裸 recv().await 而无 select!，本测试将超时失败
    let handle = dispatcher.spawn();
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;

    tokio::time::timeout(
      std::time::Duration::from_millis(200),
      handle.shutdown(),
    )
    .await
    .expect("cancel must break the select! loop immediately");
    drop(sender);
  }
}
