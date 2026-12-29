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
use ra_server::{
  HttpApprovalRouter, ServerConfig, ServerLimits, ServerState, router,
};
use ra_tools::{
  approval::ApprovalRequest,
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
  ServerState::new(build_harness(caller), build_config())
}

/// 构造 mock Harness（服务状态与审批路由共用同一事件中心）。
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
  // 可达模型集快照：set_model 端点的校验依据
  let reachable = std::collections::HashSet::from([(
    ProviderId::parse("mock").expect("mock 提供方 ID 合法"),
    ModelId::parse("mock-model").expect("mock 模型 ID 合法"),
  )]);
  let harness =
    Harness::new(agent, provider, store).with_reachable_models(reachable);
  Arc::new(harness)
}

/// 构造服务配置（双用户 token）。
fn build_config() -> ServerConfig {
  let tokens = HashMap::from([
    ("token-a".to_string(), "alice".to_string()),
    ("token-b".to_string(), "bob".to_string()),
  ]);
  ServerConfig::new(
    "127.0.0.1:0".parse().unwrap(),
    tokens,
    ServerLimits::default(),
    true,
  )
  .expect("服务配置构造成功")
}

/// 构造带审批路由的服务状态，并返回路由句柄（挂起请求注册用）。
///
/// 路由的通知出口与 Harness 共享同一会话事件中心，SSE 事件流据此
/// 合并 `approval_request` 帧。
fn build_approval_state(caller: &str) -> (ServerState, HttpApprovalRouter) {
  let harness = build_harness(caller);
  let router = HttpApprovalRouter::new(harness.session_event_hub());
  let state = ServerState::new(harness, build_config())
    .with_approval_router(router.clone());
  (state, router)
}

/// 注册一条挂起审批请求（后台发起，等待注册完成后返回句柄）。
async fn spawn_pending_request(
  router: &HttpApprovalRouter,
  request_id: &str,
  session_key: &str,
) -> tokio::task::JoinHandle<Option<ra_tools::approval::ApprovalOutcome>> {
  let channel: Arc<dyn ra_tools::approval::ApprovalChannel> =
    Arc::new(router.clone());
  let request = ApprovalRequest {
    request_id: request_id.to_string(),
    session_key: session_key.to_string(),
    run_id: None,
    tool: "fs.write".to_string(),
    call_id: "c1".to_string(),
    args_display: "{}".to_string(),
    suggested_edit: None,
    reason: String::new(),
    question: None,
  };
  let handle = tokio::spawn(async move { channel.request(request).await });
  while !router.is_pending(request_id) {
    tokio::task::yield_now().await;
  }
  handle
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

/// 场景：POST /v1/sessions/{key}/model 会话内切模型。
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
/// 预期：`/api-docs/openapi.json` 公开可达（无鉴权），含全部会话
/// 路径、请求体 schema 与各端点 200 成功响应体 schema；`/docs` 返回 HTML
/// 参考页。规格只描述 API 形态不含用户数据，因此公开不破坏隔离模型。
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
    "/v1/sessions/{key}/snapshot",
    "/v1/sessions/{key}/snapshots",
    "/v1/sessions/{key}/rollback",
    "/v1/sessions/{key}/usage",
    "/v1/sessions/{key}/steer",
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
    schemas.contains_key("SnapshotBody"),
    "缺 SnapshotBody schema"
  );
  assert!(
    schemas.contains_key("RollbackBody"),
    "缺 RollbackBody schema"
  );
  assert!(schemas.contains_key("SteerBody"), "缺 SteerBody schema");
  assert!(
    schemas.contains_key("ErrorEnvelope"),
    "缺 ErrorEnvelope schema"
  );

  // 200 成功响应体：所有响应 DTO 均注册。
  for dto in [
    "MessageView",
    "StoppedResponse",
    "ModelSwitchResponse",
    "SessionModelResponse",
    "DecisionResponse",
    "SnapshotSavedResponse",
    "SnapshotEntry",
    "RollbackResponse",
    "UsageView",
    "UsageCostView",
    "ToolUsageView",
    "SessionUsageView",
    "SteeredResponse",
  ] {
    assert!(schemas.contains_key(dto), "缺 {dto} 响应 schema");
  }

  // MessageView 字段名须与实际 JSON 一致：assistant 消息用 camelCase
  //（role 标签的 rename_all 只作用于变体名，字段需单独 rename）。
  let message_view = schemas["MessageView"].to_string();
  for field in [
    "stopReason",
    "responseModel",
    "responseId",
    "errorMessage",
    "rawStopReason",
    "endTurn",
    "toolCallId",
    "toolName",
    "isError",
    "addedToolNames",
  ] {
    assert!(
      message_view.contains(&format!("\"{field}\"")),
      "MessageView schema 缺 camelCase 字段 {field}"
    );
  }

  // 每条路径的 200 响应都带上了数据结构（schema 引用或 SSE 流声明）。
  for (method, path, hint) in [
    ("get", "/v1/sessions", "array"),
    ("post", "/v1/sessions/{key}/messages", "MessageView"),
    ("get", "/v1/sessions/{key}/messages", "MessageView"),
    ("get", "/v1/sessions/{key}/events", "text/event-stream"),
    ("post", "/v1/sessions/{key}/stop", "StoppedResponse"),
    ("post", "/v1/sessions/{key}/model", "ModelSwitchResponse"),
    ("get", "/v1/sessions/{key}/model", "SessionModelResponse"),
    (
      "post",
      "/v1/sessions/{key}/snapshot",
      "SnapshotSavedResponse",
    ),
    ("get", "/v1/sessions/{key}/snapshots", "SnapshotEntry"),
    ("post", "/v1/sessions/{key}/rollback", "RollbackResponse"),
    ("get", "/v1/sessions/{key}/usage", "SessionUsageView"),
    ("post", "/v1/sessions/{key}/steer", "SteeredResponse"),
    (
      "post",
      "/v1/sessions/{key}/approvals/{request_id}",
      "DecisionResponse",
    ),
  ] {
    let response = paths[path][method]["responses"]["200"].to_string();
    assert!(
      response.contains(hint),
      "{method} {path} 的 200 响应缺 {hint}: {response}"
    );
  }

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

/// 场景：审批决策端点的多用户隔离与生命周期。
///
/// 预期：bob 决策 alice 的挂起请求 → 404 `validation.approval_not_found`
/// 且条目保留；alice 决策 → 200；已消费的 request_id 再决策 → 404；
/// 未知 request_id → 404（同一错误码，不泄露存在性）。
#[tokio::test]
async fn approval_decisions_are_namespaced() {
  let (state, router) = build_approval_state("approval_ns");
  let (base, handle) = start_server(state).await;
  let client = reqwest::Client::new();
  let url = |actor_token: &str, request_id: &str| {
    (
      format!("{base}/v1/sessions/work/approvals/{request_id}"),
      format!("Bearer {actor_token}"),
    )
  };

  let pending = spawn_pending_request(&router, "req-t1", "alice/work").await;

  // 跨用户决策：bob 用同名逻辑键冒充 → 404，条目保留
  let (bob_url, bob_auth) = url("token-b", "req-t1");
  let bob_post = client
    .post(&bob_url)
    .header("Authorization", bob_auth)
    .json(&serde_json::json!({ "action": "approve" }))
    .send()
    .await
    .expect("bob 决策 POST 成功");
  assert_eq!(bob_post.status(), reqwest::StatusCode::NOT_FOUND);
  let body: serde_json::Value = bob_post.json().await.expect("错误 envelope");
  assert_eq!(body["error"]["code"], "validation.approval_not_found");
  assert!(router.is_pending("req-t1"), "跨用户决策不得消费未决条目");

  // alice 正常决策 → 200
  let (alice_url, alice_auth) = url("token-a", "req-t1");
  let alice_post = client
    .post(&alice_url)
    .header("Authorization", alice_auth)
    .json(&serde_json::json!({ "action": "deny", "note": "too risky" }))
    .send()
    .await
    .expect("alice 决策 POST 成功");
  assert_eq!(alice_post.status(), reqwest::StatusCode::OK);
  assert_eq!(
    alice_post
      .json::<serde_json::Value>()
      .await
      .expect("决策 envelope")["decided"],
    true
  );
  let outcome = pending.await.expect("no panic");
  assert!(
    matches!(
      outcome,
      Some(ra_tools::approval::ApprovalOutcome::Deny { note: Some(ref n) }) if n == "too risky"
    ),
    "决策应按备注送达: {outcome:?}"
  );

  // 已消费的 request_id 再决策 → 404
  let (alice_url, alice_auth) = url("token-a", "req-t1");
  let replay = client
    .post(&alice_url)
    .header("Authorization", alice_auth)
    .json(&serde_json::json!({ "action": "approve" }))
    .send()
    .await
    .expect("重放 POST 成功");
  assert_eq!(replay.status(), reqwest::StatusCode::NOT_FOUND);

  // 未知 request_id → 404（与已消费同一错误码，不泄露存在性）
  let (alice_url, alice_auth) = url("token-a", "req-ghost");
  let ghost = client
    .post(&alice_url)
    .header("Authorization", alice_auth)
    .json(&serde_json::json!({ "action": "approve" }))
    .send()
    .await
    .expect("未知 id POST 成功");
  assert_eq!(ghost.status(), reqwest::StatusCode::NOT_FOUND);
  let body: serde_json::Value = ghost.json().await.expect("错误 envelope");
  assert_eq!(body["error"]["code"], "validation.approval_not_found");
  handle.abort();
}

/// 场景：审批决策请求体校验。
///
/// 预期：非法 action 与 edit 缺 args → 400 `validation.invalid_request`；
/// approve 携带即席授权指令时按授权种类送达（oneshot 缺省）。
#[tokio::test]
async fn approval_endpoint_validates_request_body() {
  let (state, router) = build_approval_state("approval_body");
  let (base, handle) = start_server(state).await;
  let client = reqwest::Client::new();
  let url = format!("{base}/v1/sessions/work/approvals/req-b1");

  let pending = spawn_pending_request(&router, "req-b1", "alice/work").await;

  let bad_action = client
    .post(&url)
    .header("Authorization", "Bearer token-a")
    .json(&serde_json::json!({ "action": "sudo" }))
    .send()
    .await
    .expect("非法 action POST 成功");
  assert_eq!(bad_action.status(), reqwest::StatusCode::BAD_REQUEST);
  assert_eq!(
    bad_action
      .json::<serde_json::Value>()
      .await
      .expect("错误 envelope")["error"]["code"],
    "validation.invalid_request"
  );

  let edit_missing_args = client
    .post(&url)
    .header("Authorization", "Bearer token-a")
    .json(&serde_json::json!({ "action": "edit" }))
    .send()
    .await
    .expect("edit 缺 args POST 成功");
  assert_eq!(edit_missing_args.status(), reqwest::StatusCode::BAD_REQUEST);

  // 带即席授权的批准：TTL 种类随决策送达
  let approve = client
    .post(&url)
    .header("Authorization", "Bearer token-a")
    .json(&serde_json::json!({
      "action": "approve",
      "grant": { "kind": "ttl", "secs": 300, "tool": "fs.write", "note": "reviewed" }
    }))
    .send()
    .await
    .expect("approve POST 成功");
  assert_eq!(approve.status(), reqwest::StatusCode::OK);
  let outcome = pending.await.expect("no panic");
  match outcome {
    Some(ra_tools::approval::ApprovalOutcome::Approve {
      grant: Some(spec),
    }) => {
      assert!(matches!(
        spec.kind,
        ra_tools::approval::GrantSpecKind::Ttl { secs: 300 }
      ));
      assert_eq!(spec.tool, "fs.write");
    }
    other => panic!("expected Approve with grant, got {other:?}"),
  }
  handle.abort();
}

/// 场景：审批通道未装配时端点的降级行为。
///
/// 预期：404 `approval.not_found`（通道故障语义，与 request_id 无关）。
#[tokio::test]
async fn approval_endpoint_degrades_without_router() {
  let (base, handle) = start_server(build_state("approval_off")).await;
  let client = reqwest::Client::new();
  let response = client
    .post(format!("{base}/v1/sessions/work/approvals/req-x"))
    .header("Authorization", "Bearer token-a")
    .json(&serde_json::json!({ "action": "approve" }))
    .send()
    .await
    .expect("无路由 POST 成功");
  assert_eq!(response.status(), reqwest::StatusCode::NOT_FOUND);
  let body: serde_json::Value = response.json().await.expect("错误 envelope");
  assert_eq!(body["error"]["code"], "approval.not_found");
  handle.abort();
}

/// 构造带 Bearer 鉴权的会话子路径请求（下列新端点测试共用）。
fn authed_session(
  client: &reqwest::Client,
  base: &str,
  method: reqwest::Method,
  path: &str,
  token: &str,
) -> reqwest::RequestBuilder {
  client
    .request(method, format!("{base}/v1/sessions/chat/{path}"))
    .header("Authorization", format!("Bearer {token}"))
}

/// 场景：打快照 → 再跑一轮 → 回滚到快照的完整生命周期。
/// 预期：列表含快照及其节点 id；回滚返回目标节点与放弃计数
///（目标为当前叶的直系祖先时按 Harness 语义记 0）；未知目标与
/// 空白快照名均被 400 拒绝。
#[tokio::test]
async fn snapshot_and_rollback_roundtrip() {
  let (base, handle) = start_server(build_state("snapshot_roundtrip")).await;
  let client = reqwest::Client::new();
  use reqwest::Method;

  let first =
    authed_session(&client, &base, Method::POST, "messages", "token-a")
      .json(&serde_json::json!({ "text": "first" }))
      .send()
      .await
      .expect("first POST 成功");
  assert_eq!(first.status(), reqwest::StatusCode::OK);

  let snap =
    authed_session(&client, &base, Method::POST, "snapshot", "token-a")
      .json(&serde_json::json!({ "name": "checkpoint" }))
      .send()
      .await
      .expect("snapshot POST 成功");
  assert_eq!(snap.status(), reqwest::StatusCode::OK);
  let snap_body: serde_json::Value =
    snap.json().await.expect("snapshot 响应 JSON");
  assert_eq!(snap_body["name"], "checkpoint");

  let listed: serde_json::Value =
    authed_session(&client, &base, Method::GET, "snapshots", "token-a")
      .send()
      .await
      .expect("snapshots GET 成功")
      .json()
      .await
      .expect("snapshots 响应 JSON");
  let listed = listed.as_array().expect("快照列表为数组");
  let checkpoint = listed
    .iter()
    .find(|snapshot| snapshot["name"] == "checkpoint")
    .expect("列表含新建快照");
  let node_id = checkpoint["node_id"]
    .as_str()
    .expect("快照带 node_id")
    .to_string();

  let second =
    authed_session(&client, &base, Method::POST, "messages", "token-a")
      .json(&serde_json::json!({ "text": "second" }))
      .send()
      .await
      .expect("second POST 成功");
  assert_eq!(second.status(), reqwest::StatusCode::OK);

  let rolled: serde_json::Value =
    authed_session(&client, &base, Method::POST, "rollback", "token-a")
      .json(&serde_json::json!({ "target": "checkpoint" }))
      .send()
      .await
      .expect("rollback POST 成功")
      .json()
      .await
      .expect("rollback 响应 JSON");
  assert_eq!(rolled["target_node_id"], node_id);
  assert_eq!(rolled["via_snapshot_name"], "checkpoint");
  assert!(
    rolled["abandoned_messages"].is_number(),
    "回滚结果应带放弃消息计数"
  );

  let unknown =
    authed_session(&client, &base, Method::POST, "rollback", "token-a")
      .json(&serde_json::json!({ "target": "ghost" }))
      .send()
      .await
      .expect("未知目标 POST 成功");
  assert_eq!(unknown.status(), reqwest::StatusCode::BAD_REQUEST);
  let body: serde_json::Value = unknown.json().await.expect("错误 envelope");
  assert_eq!(body["error"]["code"], "validation.invalid_request");

  let blank_name =
    authed_session(&client, &base, Method::POST, "snapshot", "token-a")
      .json(&serde_json::json!({ "name": "  " }))
      .send()
      .await
      .expect("空白名 POST 成功");
  assert_eq!(blank_name.status(), reqwest::StatusCode::BAD_REQUEST);
  handle.abort();
}

/// 场景：用量与模型查看端点，以及无活动运行时的 steer。
/// 预期：有消息后 usage 返回三维对象；model 初始未覆盖、切换后可查回；
/// steer 返回 injected=false（尽力而为，不是失败）。
#[tokio::test]
async fn usage_and_model_reads() {
  let (base, handle) = start_server(build_state("usage_model_reads")).await;
  let client = reqwest::Client::new();
  use reqwest::Method;

  let run = authed_session(&client, &base, Method::POST, "messages", "token-a")
    .json(&serde_json::json!({ "text": "hello" }))
    .send()
    .await
    .expect("messages POST 成功");
  assert_eq!(run.status(), reqwest::StatusCode::OK);

  let usage: serde_json::Value =
    authed_session(&client, &base, Method::GET, "usage", "token-a")
      .send()
      .await
      .expect("usage GET 成功")
      .json()
      .await
      .expect("usage 响应 JSON");
  assert!(usage["total"].is_object(), "用量应含 total 维度");
  assert!(usage["by_model"].is_object());
  assert!(usage["by_tool"].is_object());

  let before: serde_json::Value =
    authed_session(&client, &base, Method::GET, "model", "token-a")
      .send()
      .await
      .expect("model GET 成功")
      .json()
      .await
      .expect("model 响应 JSON");
  assert_eq!(before["overridden"], false);
  assert!(before["provider"].is_null());

  let switched =
    authed_session(&client, &base, Method::POST, "model", "token-a")
      .json(&serde_json::json!({ "provider": "mock", "model": "mock-model" }))
      .send()
      .await
      .expect("model POST 成功");
  assert_eq!(switched.status(), reqwest::StatusCode::OK);

  let after: serde_json::Value =
    authed_session(&client, &base, Method::GET, "model", "token-a")
      .send()
      .await
      .expect("model GET 成功")
      .json()
      .await
      .expect("model 响应 JSON");
  assert_eq!(after["overridden"], true);
  assert_eq!(after["provider"], "mock");
  assert_eq!(after["model"], "mock-model");

  let steered: serde_json::Value =
    authed_session(&client, &base, Method::POST, "steer", "token-a")
      .json(&serde_json::json!({ "text": "follow up" }))
      .send()
      .await
      .expect("steer POST 成功")
      .json()
      .await
      .expect("steer 响应 JSON");
  assert_eq!(steered["injected"], false, "无活动运行时不应注入");
  handle.abort();
}

/// 场景：新增端点继承命名空间隔离与鉴权。
/// 预期：bob 读 alice 的快照/用量/模型一律 404，写操作同样 404；
/// 无 token 访问 usage 返回 401。
#[tokio::test]
async fn new_endpoints_are_namespaced() {
  let (base, handle) = start_server(build_state("new_endpoints_ns")).await;
  let client = reqwest::Client::new();
  use reqwest::Method;

  let created =
    authed_session(&client, &base, Method::POST, "messages", "token-a")
      .json(&serde_json::json!({ "text": "hello" }))
      .send()
      .await
      .expect("alice POST 成功");
  assert_eq!(created.status(), reqwest::StatusCode::OK);
  let snap =
    authed_session(&client, &base, Method::POST, "snapshot", "token-a")
      .json(&serde_json::json!({ "name": "private" }))
      .send()
      .await
      .expect("alice snapshot 成功");
  assert_eq!(snap.status(), reqwest::StatusCode::OK);

  for path in ["snapshots", "usage", "model"] {
    let response = authed_session(&client, &base, Method::GET, path, "token-b")
      .send()
      .await
      .expect("bob GET 成功");
    assert_eq!(
      response.status(),
      reqwest::StatusCode::NOT_FOUND,
      "bob 不应读到 alice 的 {path}"
    );
  }

  for (path, body) in [
    ("rollback", serde_json::json!({ "target": "private" })),
    ("snapshot", serde_json::json!({ "name": "hijack" })),
    ("steer", serde_json::json!({ "text": "intrude" })),
  ] {
    let response =
      authed_session(&client, &base, Method::POST, path, "token-b")
        .json(&body)
        .send()
        .await
        .expect("bob POST 成功");
    assert_eq!(
      response.status(),
      reqwest::StatusCode::NOT_FOUND,
      "bob 不应写入 alice 的 {path}"
    );
  }

  let no_token = client
    .get(format!("{base}/v1/sessions/chat/usage"))
    .send()
    .await
    .expect("无 token GET 成功");
  assert_eq!(no_token.status(), reqwest::StatusCode::UNAUTHORIZED);
  handle.abort();
}
