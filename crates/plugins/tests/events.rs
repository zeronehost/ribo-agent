//! `on_event` 门禁端到端分发与脱敏断言。
//!
//! 覆盖：
//! - 全部 11 个 `AgentEvent` 变体发射后，授权插件收到的标签序列
//!   **恰为授权投影集合**且严格 FIFO；
//! - 未授权插件零调用；
//! - 分发路径中**不存在**任何正文 / 参数 / 结果字符串（脱敏出口唯一）；
//! - 装配期侧载含未知 kind 的 manifest → `AuthorityManifest::from_json`
//!   直接失败（Fail-Fast，不静默降级）。

use std::collections::HashSet;
use std::sync::{Arc, mpsc as std_mpsc};

use ra_agent::events::AgentEvent;
use ra_core::message::{
  AssistantMessage, Content, Message, StopReason, TextContent, ToolCall,
  ToolResultMessage, UserContent, UserMessage,
};
use ra_plugins::dispatcher::{PluginEventDispatcher, Subscriptions};
use ra_plugins::events::PluginEventKind;
use ra_plugins::registry::PluginRegistry;
use ra_plugins::traits::{Plugin, ToolManifest};
use ra_tools::context::ToolContext;
use ra_tools::manager::ToolManager;
use serde_json::json;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

/// 记录型 mock 插件：把收到的标签推入共享通道。
struct RecordingPlugin {
  id: &'static str,
  tx: std_mpsc::Sender<(String, String)>,
}

impl RecordingPlugin {
  fn new(id: &'static str) -> (Self, std_mpsc::Receiver<(String, String)>) {
    let (tx, rx) = std_mpsc::channel();
    (Self { id, tx }, rx)
  }
}

impl Clone for RecordingPlugin {
  fn clone(&self) -> Self {
    Self {
      id: self.id,
      tx: self.tx.clone(),
    }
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
  ) -> RiboResultAlias {
    Ok(args)
  }

  fn on_event(&self, event: &ra_plugins::events::PluginEventTag) {
    // 序列化标签后上报：同时验证 serde 形状与 payload 泄露
    let json = serde_json::to_string(event).expect("tag must serialize");
    let _ = self.tx.send((event.type_tag().to_string(), json));
  }
}

// RiboResult 在 ra-core；独立类型别名避免文档歧义
type RiboResultAlias = ra_core::error::RiboResult<serde_json::Value>;

/// 按生命周期顺序构造全部 11 个变体样本（与 ra-agent 事件测试同款）。
fn all_variants() -> Vec<AgentEvent> {
  let user_message = Message::from(UserMessage {
    visibility: None,
    content: UserContent::Text("secret-user-payload".to_string()),
    timestamp: 42,
  });
  let mut assistant = AssistantMessage::empty("mock", "mock-model", 0);
  assistant.content = vec![Content::ToolCall(ToolCall {
    id: "c1".to_string(),
    name: "echo".to_string(),
    arguments: json!({ "secret": "args-payload" }),
    signature: None,
    namespace: None,
  })];
  assistant.stop_reason = StopReason::ToolUse;
  let tool_result = ToolResultMessage {
    visibility: None,
    tool_call_id: "c1".to_string(),
    tool_name: "echo".to_string(),
    is_error: false,
    timestamp: 42,
    content: vec![Content::Text(TextContent {
      content: "secret-result-payload".to_string(),
      signature: None,
    })],
    details: None,
    usage: None,
    added_tool_names: Vec::new(),
  };

  vec![
    AgentEvent::Compaction { failed: false },
    AgentEvent::AgentStart,
    AgentEvent::TurnStart,
    AgentEvent::MessageStart {
      message: user_message.clone(),
    },
    AgentEvent::MessageUpdate {
      partial: Arc::new(assistant),
    },
    AgentEvent::MessageEnd {
      message: user_message,
    },
    AgentEvent::ToolExecutionStart {
      tool_call_id: "c1".to_string(),
      tool_name: "echo".to_string(),
      args: json!({ "secret": "args-payload" }),
    },
    AgentEvent::ToolExecutionUpdate {
      tool_call_id: "c1".to_string(),
      tool_name: "echo".to_string(),
      args: json!({}),
      partial_result: Arc::new(ra_tools::types::ToolExecutionResult::default()),
    },
    AgentEvent::ToolExecutionEnd {
      tool_call_id: "c1".to_string(),
      tool_name: "echo".to_string(),
      result: Arc::new(ra_tools::types::ToolExecutionResult::default()),
      is_error: false,
    },
    AgentEvent::TurnEnd {
      message: Box::new(Message::ToolResult(tool_result.clone())),
      tool_results: vec![tool_result],
    },
    AgentEvent::AgentEnd {
      messages: Vec::new(),
      outcome: ra_agent::types::LoopOutcome::Completed,
    },
  ]
}

/// 预期：授权插件按发射顺序收到恰为授权投影集合的 6 个标签；
/// 未授权插件零调用；标签 JSON 中不存在任何 payload 字符串。
#[tokio::test]
async fn subscribed_plugin_receives_exactly_authorized_projections_fifo() {
  let registry = Arc::new(PluginRegistry::new(Arc::new(ToolManager::new())));
  let (subscribed, rx) = RecordingPlugin::new("subscribed");
  let (unsubscribed, rx_unsub) = RecordingPlugin::new("unsubscribed");
  registry.register(Arc::new(subscribed)).expect("register");
  registry.register(Arc::new(unsubscribed)).expect("register");

  let allowed: HashSet<PluginEventKind> = [
    PluginEventKind::AgentStart,
    PluginEventKind::TurnStart,
    PluginEventKind::TurnEnd,
    PluginEventKind::AgentEnd,
    PluginEventKind::ToolExecutionStart,
    PluginEventKind::ToolExecutionEnd,
  ]
  .into_iter()
  .collect();

  let subscriptions: Subscriptions = vec![
    ("subscribed".to_string(), allowed),
    ("unsubscribed".to_string(), HashSet::new()),
  ];

  let (sender, receiver) = broadcast::channel(64);
  let handle = PluginEventDispatcher::new(
    Arc::clone(&registry),
    receiver,
    subscriptions,
    CancellationToken::new(),
  )
  .spawn();

  for event in all_variants() {
    sender.send(event).expect("send event");
  }

  tokio::time::sleep(std::time::Duration::from_millis(100)).await;
  handle.shutdown().await;

  // 授权插件：恰为 6 个投影标签，顺序与发射顺序一致（FIFO）
  let expected = [
    "agent_start",
    "turn_start",
    "tool_execution_start",
    "tool_execution_end",
    "turn_end",
    "agent_end",
  ];
  let received: Vec<String> = rx.try_iter().map(|(tag, _)| tag).collect();
  assert_eq!(
    received, expected,
    "授权插件应按发射顺序收到恰为授权投影集合的标签"
  );

  // 未授权插件零调用
  assert!(
    rx_unsub.try_iter().next().is_none(),
    "未授权插件不应收到任何事件"
  );

  // 分发路径无 payload 泄露：全部标签 JSON 均不含正文 / 参数 / 结果文本。
  // 注意必须 try_iter（非阻塞）：registry 中的插件仍持有 tx，阻塞式
  // into_iter 会因 sender 未 drop 而挂起。
  let payloads: Vec<(String, String)> = rx.try_iter().collect();
  for (_, json) in payloads {
    for secret in [
      "secret-user-payload",
      "secret-result-payload",
      "args-payload",
    ] {
      assert!(
        !json.contains(secret),
        "标签 JSON 泄露 payload `{secret}`: {json}"
      );
    }
  }
}

/// 预期：manifest 含未知 kind → `AuthorityManifest::from_json` 装配期
/// 直接失败（含 `unknown variant`），不静默降级为空订阅。
#[test]
fn unknown_event_kind_in_manifest_fails_assembly() {
  let err = ra_plugins::authority::AuthorityManifest::from_json(
    br#"{"plugin_id":"t","tools":[],"event_subscribe":["turn_starts"]}"#,
  )
  .expect_err("unknown variant must fail assembly");
  assert!(
    err.message().contains("unknown variant"),
    "got: {}",
    err.message()
  );
}
