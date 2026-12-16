//! 公网防护上限集成测试：全局请求速率限制与并发 SSE 连接上限。
//!
//! 验收点：超限返回 429 与稳定错误码（`server.rate_limited` /
//! `server.sse_limit`）而非挂死；限流响应带 `Retry-After` 头；
//! 上限未配置时行为与旧版完全一致（直通）。

use std::{collections::HashMap, net::SocketAddr, sync::Arc, time::Duration};

use ra_agent::{
  agent::BaseAgent,
  traits::{PassthroughContextProvider, ToolProvider},
  types::LoopDeps,
};
use ra_core::{
  error::RiboResult,
  message::{Content, StopReason, TextContent, ToolSchema},
};
use ra_harness::{
  Harness, JsonlSessionStore, PersistentSessionProvider, test_util::test_dir,
};
use ra_provider::{
  adapters::mock::{MockProvider, MockStep},
  gateway::{Gateway, GatewayConfig},
  ids::{ModelId, ProviderId},
  model::Model,
};
use ra_server::{ServerConfig, ServerLimits, ServerState, router};
use ra_tools::{
  context::ToolContext,
  types::{ToolExecutionMode, ToolExecutionResult},
};
use tokio::net::TcpListener;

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

/// 构造 Stop 终止的纯文本助手步骤（即时完成，不产事件流）。
fn stop_step(text: &'static str) -> MockStep {
  MockStep::Complete(Arc::new(move |_ctx| {
    let mut msg =
      ra_core::message::AssistantMessage::empty("mock", "mock-model", 0);
    msg.content = vec![Content::Text(TextContent {
      content: text.to_string(),
      signature: None,
    })];
    msg.stop_reason = StopReason::Stop;
    (StopReason::Stop, msg)
  }))
}

/// 构造 mock Harness（脚本单步：即时文本回执）。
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
    MockProvider::new(provider_id, vec![model], vec![stop_step("ok")])
      .with_event_interval(Duration::from_millis(1)),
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

/// 起服务并返回监听地址。
async fn spawn_server(caller: &str, limits: ServerLimits) -> SocketAddr {
  let harness = build_harness(caller);
  let tokens = HashMap::from([("token-a".to_string(), "alice".to_string())]);
  let config = ServerConfig::new(
    "127.0.0.1:0".parse().expect("bind 合法"),
    tokens,
    limits,
    true,
  )
  .expect("服务配置构造成功");
  let state = ServerState::new(harness, config);
  let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind 成功");
  let addr = listener.local_addr().expect("local_addr 成功");
  tokio::spawn(async move {
    axum::serve(listener, router(state))
      .await
      .expect("serve 成功");
  });
  addr
}

/// 断言 429 响应的错误码（envelope 的 error.code 字段）。
async fn assert_limited_code(response: reqwest::Response, expected: &str) {
  assert_eq!(response.status(), reqwest::StatusCode::TOO_MANY_REQUESTS);
  let envelope: serde_json::Value =
    response.json().await.expect("错误 envelope 解析成功");
  assert_eq!(
    envelope["error"]["code"].as_str().expect("code 字段存在"),
    expected
  );
}

// 场景：rate_limit_per_minute = 2，连续请求超出窗口配额。
// 预期：前两笔 200，第三笔 429 + server.rate_limited + Retry-After 头。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rate_limit_returns_429_when_exceeded() {
  let addr = spawn_server(
    "rate_limit_returns_429_when_exceeded",
    ServerLimits {
      rate_limit_per_minute: Some(2),
      max_sse_connections: None,
    },
  )
  .await;
  let base = format!("http://{addr}");
  let client = reqwest::Client::new();

  for _ in 0..2 {
    let response = client
      .get(format!("{base}/v1/sessions"))
      .header("Authorization", "Bearer token-a")
      .send()
      .await
      .expect("请求成功");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
  }

  let response = client
    .get(format!("{base}/v1/sessions"))
    .header("Authorization", "Bearer token-a")
    .send()
    .await
    .expect("请求成功");
  let retry_after = response
    .headers()
    .get("retry-after")
    .and_then(|value| value.to_str().ok())
    .map(str::to_string)
    .expect("限流响应应带 Retry-After 头");
  assert!(retry_after.parse::<u64>().is_ok(), "Retry-After 应为秒数");
  assert_limited_code(response, "server.rate_limited").await;
}

// 场景：鉴权失败的请求同样计入配额（限流在鉴权之前）。
// 预期：无效 token 的请求消耗配额，合法请求随后被 429 拒绝。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rate_limit_counts_unauthenticated_requests() {
  let addr = spawn_server(
    "rate_limit_counts_unauthenticated_requests",
    ServerLimits {
      rate_limit_per_minute: Some(1),
      max_sse_connections: None,
    },
  )
  .await;
  let base = format!("http://{addr}");
  let client = reqwest::Client::new();

  // 无效 token：消耗配额（401，但计数已发生）
  let response = client
    .get(format!("{base}/v1/sessions"))
    .header("Authorization", "Bearer wrong-token")
    .send()
    .await
    .expect("请求成功");
  assert_eq!(response.status(), reqwest::StatusCode::UNAUTHORIZED);

  // 合法请求：配额已耗尽 → 429
  let response = client
    .get(format!("{base}/v1/sessions"))
    .header("Authorization", "Bearer token-a")
    .send()
    .await
    .expect("请求成功");
  assert_limited_code(response, "server.rate_limited").await;
}

// 场景：max_sse_connections = 1，先建一条会话级订阅占住名额。
// 预期：第二条 SSE 连接 429 + server.sse_limit。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sse_limit_rejects_when_saturated() {
  let addr = spawn_server(
    "sse_limit_rejects_when_saturated",
    ServerLimits {
      rate_limit_per_minute: None,
      max_sse_connections: Some(1),
    },
  )
  .await;
  let base = format!("http://{addr}");
  let client = reqwest::Client::new();

  // 先以非流式请求创建会话（/events 要求会话存在）
  let response = client
    .post(format!("{base}/v1/sessions/chat/messages"))
    .header("Authorization", "Bearer token-a")
    .json(&serde_json::json!({ "text": "hello" }))
    .send()
    .await
    .expect("prompt 成功");
  assert_eq!(response.status(), reqwest::StatusCode::OK);

  // 第一条会话级订阅：持有响应不丢弃（占住唯一的 SSE 名额）
  let first = client
    .get(format!("{base}/v1/sessions/chat/events"))
    .header("Authorization", "Bearer token-a")
    .send()
    .await
    .expect("订阅成功");
  assert_eq!(
    first.status(),
    reqwest::StatusCode::OK,
    "第一条 SSE 连接应放行"
  );

  // 第二条连接：名额已占满 → 429
  let second = client
    .get(format!("{base}/v1/sessions/chat/events"))
    .header("Authorization", "Bearer token-a")
    .send()
    .await
    .expect("请求成功");
  assert_limited_code(second, "server.sse_limit").await;

  // 释放第一条连接后名额应归还（流状态被丢弃 → 许可归还）
  drop(first);
  tokio::time::sleep(Duration::from_millis(300)).await;
  let third = client
    .get(format!("{base}/v1/sessions/chat/events"))
    .header("Authorization", "Bearer token-a")
    .send()
    .await
    .expect("请求成功");
  assert_eq!(
    third.status(),
    reqwest::StatusCode::OK,
    "释放后新连接应放行"
  );
}
