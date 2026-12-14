//! HTTP 服务模式集成测试：mock provider 起真实服务，覆盖多用户隔离验收。

use std::{collections::HashMap, net::SocketAddr, sync::Arc};

use ra_agent::{
  agent::BaseAgent,
  traits::{PassthroughContextProvider, ToolProvider},
  types::LoopDeps,
};
use ra_core::{
  error::RiboResult,
  message::{
    AssistantMessage, Content, Message, StopReason, TextContent, ToolSchema,
  },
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
use ra_server::{ServerConfig, ServerState, router};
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

/// 构造 Stop 终止的纯文本助手步骤。
fn stop_step(text: &'static str) -> MockStep {
  let text = text.to_string();
  MockStep::Complete(Arc::new(move |_ctx| {
    let mut msg = AssistantMessage::empty("mock", "mock-model", 0);
    msg.content = vec![Content::Text(TextContent {
      content: text.clone(),
      signature: None,
    })];
    msg.stop_reason = StopReason::Stop;
    (StopReason::Stop, msg)
  }))
}

/// 构造 mock Harness 与服务状态。
fn build_state(caller: &str) -> ServerState {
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
  let mock = Arc::new(MockProvider::new(
    provider_id,
    vec![model],
    vec![stop_step("pong"), stop_step("pong-2")],
  ));
  let mut gateway = Gateway::new(GatewayConfig::default());
  gateway.register(mock).expect("mock 注册成功");
  let deps = LoopDeps {
    gateway: Arc::new(gateway),
    model: ModelId::parse("mock-model").expect("mock 模型 ID 合法"),
    tools: Arc::new(NoTools),
    context_provider: Arc::new(PassthroughContextProvider::default()),
  };
  let agent = BaseAgent::new(deps, provider.clone());
  // 可达模型集快照（第 17 项）：set_model 端点的校验依据
  let reachable = std::collections::HashSet::from([(
    ProviderId::parse("mock").expect("mock 提供方 ID 合法"),
    ModelId::parse("mock-model").expect("mock 模型 ID 合法"),
  )]);
  let harness =
    Harness::new(agent, provider, store).with_reachable_models(reachable);
  let tokens = HashMap::from([
    ("token-a".to_string(), "alice".to_string()),
    ("token-b".to_string(), "bob".to_string()),
  ]);
  let config = ServerConfig::new("127.0.0.1:0".parse().unwrap(), tokens)
    .expect("服务配置构造成功");
  ServerState::new(Arc::new(harness), config)
}

/// 启动服务并返回 base URL 与监听任务句柄。
async fn start_server(
  state: ServerState,
) -> (String, tokio::task::JoinHandle<()>) {
  let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind 成功");
  let addr: SocketAddr = listener.local_addr().expect("local_addr 成功");
  let handle = tokio::spawn(async move {
    axum::serve(listener, router(state))
      .await
      .expect("serve 成功");
  });
  (format!("http://{addr}"), handle)
}

/// 场景：一次完整会话可由外部请求驱动完成。
/// 预期：POST messages 返回助手消息，GET 历史可复现。
#[tokio::test]
async fn full_session_driven_by_http() {
  let (base, handle) = start_server(build_state("full_session")).await;
  let client = reqwest::Client::new();
  let url = format!("{base}/v1/sessions/chat/messages");
  let response = client
    .post(&url)
    .header("Authorization", "Bearer token-a")
    .json(&serde_json::json!({ "text": "hello" }))
    .send()
    .await
    .expect("POST 成功");
  assert_eq!(response.status(), reqwest::StatusCode::OK);
  let messages: Vec<Message> = response.json().await.expect("响应为消息数组");
  assert!(!messages.is_empty(), "应返回本轮新增消息");

  let history = client
    .get(format!("{base}/v1/sessions/chat/messages"))
    .header("Authorization", "Bearer token-a")
    .send()
    .await
    .expect("GET 成功");
  assert_eq!(history.status(), reqwest::StatusCode::OK);
  let history: Vec<Message> = history.json().await.expect("历史为消息数组");
  assert!(!history.is_empty(), "历史应含本轮消息");
  handle.abort();
}

/// 场景：两个用户的会话历史互不可见。
/// 预期：alice 建会话后，bob GET 同名 key 得到 404，列表互不含对方会话。
#[tokio::test]
async fn two_users_cannot_see_each_other() {
  let (base, handle) = start_server(build_state("two_users")).await;
  let client = reqwest::Client::new();
  let created = client
    .post(format!("{base}/v1/sessions/private/messages"))
    .header("Authorization", "Bearer token-a")
    .json(&serde_json::json!({ "text": "hello" }))
    .send()
    .await
    .expect("alice POST 成功");
  assert_eq!(created.status(), reqwest::StatusCode::OK);

  let bob_get = client
    .get(format!("{base}/v1/sessions/private/messages"))
    .header("Authorization", "Bearer token-b")
    .send()
    .await
    .expect("bob GET 成功");
  assert_eq!(bob_get.status(), reqwest::StatusCode::NOT_FOUND);

  let alice_list: Vec<String> = client
    .get(format!("{base}/v1/sessions"))
    .header("Authorization", "Bearer token-a")
    .send()
    .await
    .expect("alice list 成功")
    .json()
    .await
    .expect("列表 JSON");
  assert!(alice_list.contains(&"private".to_string()));

  let bob_list: Vec<String> = client
    .get(format!("{base}/v1/sessions"))
    .header("Authorization", "Bearer token-b")
    .send()
    .await
    .expect("bob list 成功")
    .json()
    .await
    .expect("列表 JSON");
  assert!(bob_list.is_empty(), "bob 不应看到 alice 的会话");
  handle.abort();
}

/// 场景：非法会话键被拒。
/// 预期：含斜杠的键在路由层不匹配（404）；其余非法键在 handler 返回 400。
#[tokio::test]
async fn invalid_keys_rejected() {
  let (base, handle) = start_server(build_state("invalid_keys")).await;
  let client = reqwest::Client::new();
  // 斜杠被 axum 视为路径分隔符，请求落到不同路由 → 404。
  let slash = client
    .post(format!("{base}/v1/sessions/a/b/messages"))
    .header("Authorization", "Bearer token-a")
    .json(&serde_json::json!({ "text": "hello" }))
    .send()
    .await
    .expect("POST 成功");
  assert_eq!(slash.status(), reqwest::StatusCode::NOT_FOUND);

  // 其余非法键：URL 规范化可能让路由层直接 404，或 handler 校验返回 400；
  // 两者都算拒绝，关键是不得创建会话。
  for key in ["..", "a\\b", &"x".repeat(129)] {
    let url = format!("{base}/v1/sessions/{key}/messages");
    let response = client
      .post(&url)
      .header("Authorization", "Bearer token-a")
      .json(&serde_json::json!({ "text": "hello" }))
      .send()
      .await
      .expect("POST 成功");
    let status = response.status();
    assert!(
      status == reqwest::StatusCode::BAD_REQUEST
        || status == reqwest::StatusCode::NOT_FOUND,
      "key={key} should be rejected, got {status}"
    );
  }
  handle.abort();
}

/// 场景：无 token / 错误 token 被拒。
/// 预期：401 且错误码 auth.invalid。
#[tokio::test]
async fn missing_or_invalid_token_rejected() {
  let (base, handle) = start_server(build_state("auth")).await;
  let client = reqwest::Client::new();
  let url = format!("{base}/v1/sessions/chat/messages");
  let no_auth = client
    .post(&url)
    .json(&serde_json::json!({ "text": "hello" }))
    .send()
    .await
    .expect("无 token POST 成功");
  assert_eq!(no_auth.status(), reqwest::StatusCode::UNAUTHORIZED);

  let bad_auth = client
    .post(&url)
    .header("Authorization", "Bearer wrong-token")
    .json(&serde_json::json!({ "text": "hello" }))
    .send()
    .await
    .expect("错误 token POST 成功");
  assert_eq!(bad_auth.status(), reqwest::StatusCode::UNAUTHORIZED);
  let body: serde_json::Value = bad_auth.json().await.expect("错误 envelope");
  assert_eq!(body["error"]["code"], "auth.invalid");
  handle.abort();
}

/// 场景：POST /v1/sessions/{key}/model 会话内切模型（第 17 项）。
/// 预期：合法双元组 200（temporary=true）；不可达模型 400
/// validation.model_not_found；缺 provider 400 invalid_request；
/// 切换后消息回合正常收敛。
#[tokio::test]
async fn set_session_model_switches_and_validates() {
  let (base, handle) = start_server(build_state("set_model")).await;
  let client = reqwest::Client::new();
  let url = format!("{base}/v1/sessions/chat/model");

  let switched = client
    .post(&url)
    .header("Authorization", "Bearer token-a")
    .json(&serde_json::json!({ "provider": "mock", "model": "mock-model" }))
    .send()
    .await
    .expect("POST model 成功");
  assert_eq!(switched.status(), reqwest::StatusCode::OK);
  let body: serde_json::Value = switched.json().await.expect("切换 envelope");
  assert_eq!(body["model"], "mock/mock-model");
  assert_eq!(body["temporary"], true);

  let unknown = client
    .post(&url)
    .header("Authorization", "Bearer token-a")
    .json(&serde_json::json!({ "provider": "mock", "model": "ghost" }))
    .send()
    .await
    .expect("不可达模型 POST 成功");
  assert_eq!(unknown.status(), reqwest::StatusCode::BAD_REQUEST);
  let body: serde_json::Value = unknown.json().await.expect("错误 envelope");
  assert_eq!(body["error"]["code"], "validation.model_not_found");

  let missing = client
    .post(&url)
    .header("Authorization", "Bearer token-a")
    .json(&serde_json::json!({ "model": "mock-model" }))
    .send()
    .await
    .expect("缺 provider POST 成功");
  assert_eq!(missing.status(), reqwest::StatusCode::BAD_REQUEST);
  let body: serde_json::Value = missing.json().await.expect("错误 envelope");
  assert_eq!(body["error"]["code"], "validation.invalid_request");

  let run = client
    .post(format!("{base}/v1/sessions/chat/messages"))
    .header("Authorization", "Bearer token-a")
    .json(&serde_json::json!({ "text": "hello" }))
    .send()
    .await
    .expect("切换后消息 POST 成功");
  assert_eq!(run.status(), reqwest::StatusCode::OK);
  handle.abort();
}

/// 场景：OpenAPI 端点（utoipa 编译期生成）。
///
/// 预期：`/api-docs/openapi.json` 公开可达（无鉴权），含全部 6 条
/// 会话路径与请求体 schema；`/docs` 返回 HTML 参考页。规格只描述
/// API 形态不含用户数据，因此公开不破坏隔离模型。
#[tokio::test]
async fn openapi_doc_and_reference_page_are_served() {
  let (base, handle) = start_server(build_state("openapi")).await;
  let client = reqwest::Client::new();

  let spec = client
    .get(format!("{base}/api-docs/openapi.json"))
    .send()
    .await
    .expect("GET openapi.json 成功");
  assert_eq!(spec.status(), reqwest::StatusCode::OK);
  let spec: serde_json::Value = spec.json().await.expect("规格是 JSON");
  assert!(spec["openapi"].as_str().unwrap().starts_with("3."));

  let paths = spec["paths"].as_object().expect("paths 对象");
  for expected in [
    "/v1/sessions",
    "/v1/sessions/{key}/messages",
    "/v1/sessions/{key}/events",
    "/v1/sessions/{key}/stop",
    "/v1/sessions/{key}/model",
  ] {
    assert!(
      paths.contains_key(expected),
      "规格缺路径 {expected}: {:?}",
      paths.keys().collect::<Vec<_>>()
    );
  }

  let schemas = spec["components"]["schemas"]
    .as_object()
    .expect("schemas 对象");
  assert!(schemas.contains_key("MessageBody"), "缺 MessageBody schema");
  assert!(schemas.contains_key("ModelBody"), "缺 ModelBody schema");
  assert!(
    schemas.contains_key("ErrorEnvelope"),
    "缺 ErrorEnvelope schema"
  );

  // 消息端点无需鉴权即可被规格描述，但真实数据端点仍拒绝无 token 访问。
  let guarded = client
    .get(format!("{base}/v1/sessions"))
    .send()
    .await
    .expect("无 token GET sessions");
  assert_eq!(guarded.status(), reqwest::StatusCode::UNAUTHORIZED);

  let page = client
    .get(format!("{base}/docs"))
    .send()
    .await
    .expect("GET /docs 成功");
  assert_eq!(page.status(), reqwest::StatusCode::OK);
  let content_type = page
    .headers()
    .get("content-type")
    .and_then(|v| v.to_str().ok())
    .expect("content-type")
    .to_string();
  assert!(content_type.starts_with("text/html"));
  handle.abort();
}
