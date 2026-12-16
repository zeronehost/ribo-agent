//! SSE 断开取消语义集成测试：客户端断开是否取消进行中的回合，
//! 由 `ServerConfig::cancel_on_disconnect` 决定（默认取消）。
//!
//! 观察点：回合结束后转录中的助手消息终止原因。脚本为慢速事件流
//!（120ms 间隔持续产帧，模拟真实 LLM 的增量输出），取消路径的
//! 助手消息以 `Aborted` 收敛；未被取消则回放完毕正常 `Stop`。

use std::{net::SocketAddr, sync::Arc, time::Duration};

use ra_agent::{
  agent::BaseAgent,
  traits::{PassthroughContextProvider, ToolProvider},
  types::LoopDeps,
};
use ra_core::{
  error::RiboResult,
  message::{AssistantMessage, Message, StopReason, ToolSchema},
};
use ra_harness::{
  Harness, JsonlSessionStore, PersistentSessionProvider, test_util::test_dir,
};
use ra_provider::{
  adapters::mock::{MockProvider, MockStep},
  gateway::{Gateway, GatewayConfig},
  ids::{ModelId, ProviderId},
  model::Model,
  stream::ProviderEvent,
};
use ra_server::{ServerConfig, ServerLimits, ServerState, router};
use ra_tools::{
  context::ToolContext,
  types::{ToolExecutionMode, ToolExecutionResult},
};
use tokio::{
  io::AsyncWriteExt,
  net::{TcpListener, TcpStream},
};
/// 无工具边界：mock 直接 Stop，执行永不被调用。
struct NoTools;

#[async_trait::async_trait]
impl ToolProvider for NoTools {
  async fn get_tool_schemas(&self) -> Vec<ToolSchema> {
    Vec::new()
  }

  async fn execute(
    &self,
    _call: ra_core::message::ToolCall,
    _ctx: ToolContext,
  ) -> RiboResult<ToolExecutionResult> {
    unreachable!("NoTools::execute should not be called")
  }

  fn execution_mode(&self, _name: &str) -> ToolExecutionMode {
    ToolExecutionMode::Sequential
  }
}

/// 构造慢速回放脚本：25 个文本增量（120ms 间隔 ≈ 3s 持续产帧）。
///
/// 不携带终结事件：回放以 Done(Stop) 收尾。持续产帧保证客户端断开后
/// 服务端在下一次写帧时即感知连接失败，无需等待 15s keep-alive。
fn slow_events() -> Vec<ProviderEvent> {
  (0..25)
    .map(|i| ProviderEvent::TextDelta {
      index: 0,
      delta: format!("chunk{i} "),
      partial: Arc::new(AssistantMessage::empty("mock", "mock-model", 0)),
    })
    .collect()
}

/// 构造 mock Harness（脚本单步：慢速事件回放）。
fn build_harness(caller: &str) -> Arc<Harness> {
  let root = test_dir(caller);
  let store = Arc::new(JsonlSessionStore::new(root.clone()));
  let provider = Arc::new(PersistentSessionProvider::new(store.clone()));
  let provider_id = ProviderId::parse("mock").expect("mock 提供方 ID 合法");
  let model = Model::new(
    provider_id.clone(),
    ModelId::parse("mock-model").expect("mock 模型 ID 合法"),
    "Mock Model",
    "http://localhost",
  )
  .with_context_window(8192)
  .with_max_tokens(1024);
  let mock = Arc::new(
    MockProvider::new(
      provider_id,
      vec![model],
      vec![MockStep::Events(slow_events())],
    )
    .with_event_interval(Duration::from_millis(120)),
  );
  let mut gateway = Gateway::new(GatewayConfig::default());
  gateway.register(mock).expect("mock 注册成功");
  let deps = LoopDeps {
    gateway: Arc::new(gateway),
    model: ModelId::parse("mock-model").expect("mock 模型 ID 合法"),
    tools: Arc::new(NoTools),
    context_provider: Arc::new(PassthroughContextProvider::default()),
  };
  let agent = BaseAgent::new(deps, provider.clone());
  let harness = Harness::new(agent, provider, store);
  Arc::new(harness)
}

/// 起服务并返回监听地址与 harness 句柄。
async fn spawn_server(
  caller: &str,
  cancel_on_disconnect: bool,
) -> (SocketAddr, Arc<Harness>) {
  let harness = build_harness(caller);
  let tokens = std::collections::HashMap::from([(
    "token-a".to_string(),
    "alice".to_string(),
  )]);
  let config = ServerConfig::new(
    "127.0.0.1:0".parse().expect("bind 合法"),
    tokens,
    ServerLimits::default(),
    cancel_on_disconnect,
  )
  .expect("服务配置构造成功");
  let state = ServerState::new(harness.clone(), config);
  let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind 成功");
  let addr = listener.local_addr().expect("local_addr 成功");
  tokio::spawn(async move {
    axum::serve(listener, router(state))
      .await
      .expect("serve 成功");
  });
  (addr, harness)
}

/// 发起流式请求后立即双向关闭连接（模拟客户端关闭页面）。
///
/// 用裸 TCP 而非 reqwest：reqwest 丢弃响应后会在后台 drain 未读完的
/// 响应体，服务端永远看不到断开；裸 TCP 的 shutdown 让服务端下一次
/// 写帧即失败，断开检测确定性成立。
async fn post_stream_then_disconnect(addr: SocketAddr) {
  let mut stream = TcpStream::connect(addr).await.expect("TCP 连接成功");
  let body = r#"{"text":"hello"}"#;
  let request = format!(
    "POST /v1/sessions/chat/messages?stream=1 HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer token-a\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
    body.len()
  );
  stream
    .write_all(request.as_bytes())
    .await
    .expect("请求写入成功");
  stream.flush().await.expect("flush 成功");
  // 读到响应头即确认请求已被受理
  let mut buf = vec![0u8; 1024];
  let n = tokio::io::AsyncReadExt::read(&mut stream, &mut buf)
    .await
    .expect("读取响应成功");
  let head = String::from_utf8_lossy(&buf[..n]);
  assert!(
    head.starts_with("HTTP/1.1 200"),
    "SSE 响应应为 200，实际: {head}"
  );
  // 双向关闭：服务端下一次写帧即失败 → 响应体被丢弃 → 守卫触发取消
  stream.shutdown().await.expect("连接关闭成功");
}

/// 轮询会话历史直至出现助手消息，断言其终止原因（超时 panic）。
async fn wait_assistant_stop_reason(
  base: &str,
  expected: StopReason,
  context: &str,
) {
  let client = reqwest::Client::new();
  for _ in 0..40 {
    let history = client
      .get(format!("{base}/v1/sessions/chat/messages"))
      .header("Authorization", "Bearer token-a")
      .send()
      .await
      .expect("历史读取成功");
    if history.status() == reqwest::StatusCode::OK {
      let messages: Vec<Message> = history.json().await.expect("历史解析成功");
      if let Some(Message::Assistant(assistant)) =
        messages.iter().find(|m| matches!(m, Message::Assistant(_)))
      {
        assert_eq!(assistant.stop_reason, expected, "{context}: 终止原因不符");
        return;
      }
    }
    tokio::time::sleep(Duration::from_millis(150)).await;
  }
  panic!("{context}: 6s 内未在转录中看到助手消息");
}

// 场景：cancel_on_disconnect = true（默认），客户端断开。
// 预期：回合在事件回放期间被取消，助手消息以 Aborted 收敛。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disconnect_cancels_run_when_enabled() {
  let (addr, _harness) =
    spawn_server("disconnect_cancels_run_when_enabled", true).await;
  let base = format!("http://{addr}");

  post_stream_then_disconnect(addr).await;

  wait_assistant_stop_reason(&base, StopReason::Aborted, "断开应取消回合")
    .await;
}

// 场景：cancel_on_disconnect = false，客户端断开。
// 预期：回合不受断开影响，回放跑完为止，助手消息以 Stop 收敛。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disconnect_leaves_run_running_when_disabled() {
  let (addr, _harness) =
    spawn_server("disconnect_leaves_run_running_when_disabled", false).await;
  let base = format!("http://{addr}");

  post_stream_then_disconnect(addr).await;

  wait_assistant_stop_reason(
    &base,
    StopReason::Stop,
    "断开不应取消回合（cancel_on_disconnect = false）",
  )
  .await;
}
