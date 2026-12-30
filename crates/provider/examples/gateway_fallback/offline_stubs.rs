use super::*;

// 离线演示模式：三个本地桩依次返回可跨 provider 降级的错误

/// 启动一次性本地 HTTP 服务：读取请求后返回 `response` 并关闭。
pub(crate) async fn serve_once(response: String) -> std::net::SocketAddr {
  let listener = TcpListener::bind("127.0.0.1:0")
    .await
    .expect("绑定本地端口");
  let addr = listener.local_addr().expect("读取本地地址");
  tracing::info!(addr = %addr, "offline stub listening");
  tokio::spawn(async move {
    let (mut socket, _) = listener.accept().await.expect("接受连接");
    let mut request = [0u8; 8192];
    let _ = socket.read(&mut request).await;
    let _ = socket.write_all(response.as_bytes()).await;
    let _ = socket.shutdown().await;
  });
  addr
}

/// 构造固定 Content-Length 的 HTTP 响应。
pub(crate) fn http_response(status_line: &str, body: &str) -> String {
  format!(
    "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
    body.len()
  )
}

/// 构造一个"返回 HTTP 错误"的桩（错误码 + 错误体 → OpenAI / Anthropic 兼容错误体）。
///
/// 错误码映射必须是**可跨 provider 降级**的（RATE_LIMITED / QUOTA_EXCEEDED / AUTH_FAILED），
/// 否则 Gateway 不会继续沿跨链走。
pub(crate) async fn serve_error(
  status_line: &str,
  body: &str,
) -> std::net::SocketAddr {
  serve_once(http_response(status_line, body)).await
}

/// 构造 OpenAI Chat Completions 兼容的 SSE 成功流（两段文本增量 + 末帧用量 + `[DONE]`）。
pub(crate) fn openai_chat_sse_body() -> String {
  let frames = [
    r#"{"id":"chatcmpl-1","choices":[{"index":0,"delta":{"role":"assistant","content":"来自 chat-backup-success 的降级响应："}}]}"#,
    r#"{"id":"chatcmpl-1","choices":[{"index":0,"delta":{"content":"三家真实适配器全挂了才轮到我兜底。"}}]}"#,
    r#"{"id":"chatcmpl-1","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":6,"completion_tokens":18,"total_tokens":24}}"#,
  ];
  let mut body = String::new();
  for frame in frames {
    body.push_str("data: ");
    body.push_str(frame);
    body.push_str("\n\n");
  }
  body.push_str("data: [DONE]\n\n");
  http_response("200 OK", &body)
}

/// 构造指向本地桩的适配器（provider_id / 模型展示名按示例命名）。
pub(crate) fn chat_adapter_for(
  addr: std::net::SocketAddr,
) -> OpenAiCompatibleAdapter {
  OpenAiCompatibleAdapter::new(
    pid("chat-primary"),
    vec![model(
      "chat-primary",
      "glm-4.5-flash",
      "chat-primary",
      format!("http://{addr}"),
    )],
    reqwest::Client::new(),
    Some("demo-key".to_string()),
  )
}
pub(crate) fn responses_adapter_for(
  addr: std::net::SocketAddr,
) -> OpenAiResponsesAdapter {
  OpenAiResponsesAdapter::new(
    pid("responses-primary"),
    vec![model(
      "responses-primary",
      "glm-4.5-flash",
      "responses-primary",
      format!("http://{addr}"),
    )],
    reqwest::Client::new(),
    Some("demo-key".to_string()),
  )
}
pub(crate) fn anthropic_adapter_for(
  addr: std::net::SocketAddr,
) -> AnthropicProvider {
  AnthropicProvider::new(
    pid("anthropic-primary"),
    vec![model(
      "anthropic-primary",
      "glm-4.5-flash",
      "anthropic-primary",
      format!("http://{addr}"),
    )],
    reqwest::Client::new(),
    Some("demo-key".to_string()),
  )
}
pub(crate) fn chat_backup_adapter_for(
  addr: std::net::SocketAddr,
) -> OpenAiCompatibleAdapter {
  OpenAiCompatibleAdapter::new(
    pid("chat-backup-success"),
    vec![model(
      "chat-backup-success",
      "glm-4.5-flash",
      "chat-backup-success",
      format!("http://{addr}"),
    )],
    reqwest::Client::new(),
    Some("demo-key".to_string()),
  )
}

/// 离线演示：三个真实适配器依次返回可跨 provider 降级的错误，
/// 终极兜底桩返回成功的 SSE 流。
///
/// 错误体统一采用 OpenAI 风格的顶层 `type` / `message`，
/// OpenAI Chat / Responses 与 Anthropic 的建流阶段 HTTP 错误解析都会命中
/// from_http 通用映射（code=RATE_LIMITED / QUOTA_EXCEEDED / AUTH_FAILED）。
pub(crate) async fn run_offline() {
  println!("gateway_fallback.toml 缺失或字段不完整，回退到离线服务桩演示。");
  tracing::info!("offline demo mode: using local stubs");

  // 1. 第一桩：429 限流 → 映射 RATE_LIMITED（可跨链）
  let addr_1 = serve_error(
    "429 Too Many Requests",
    r#"{"message":"insufficient_quota","type":"insufficient_quota"}"#,
  )
  .await;
  tracing::info!(
    provider = "chat-primary",
    status = 429,
    code = "RATE_LIMITED",
    addr = %addr_1,
    "offline stub ready"
  );
  // 2. 第二桩：402 配额用尽 → 映射 QUOTA_EXCEEDED（可跨链）
  let addr_2 = serve_error(
    "402 Payment Required",
    r#"{"message":"billing exhausted","type":"insufficient_quota"}"#,
  )
  .await;
  tracing::info!(
    provider = "responses-primary",
    status = 402,
    code = "QUOTA_EXCEEDED",
    addr = %addr_2,
    "offline stub ready"
  );
  // 3. 第三桩：401 鉴权失败 → 映射 AUTH_FAILED（可跨链）
  let addr_3 = serve_error(
    "401 Unauthorized",
    r#"{"message":"invalid api key","type":"authentication_error"}"#,
  )
  .await;
  tracing::info!(
    provider = "anthropic-primary",
    status = 401,
    code = "AUTH_FAILED",
    addr = %addr_3,
    "offline stub ready"
  );
  // 4. 终极兜底桩：200 SSE 成功流
  let addr_4 = serve_once(openai_chat_sse_body()).await;
  tracing::info!(
    provider = "chat-backup-success",
    status = 200,
    addr = %addr_4,
    "offline stub ready"
  );

  // 组装三家真实适配器 + 一个兜底
  let chat = Arc::new(chat_adapter_for(addr_1));
  let responses = Arc::new(responses_adapter_for(addr_2));
  let anthropic = Arc::new(anthropic_adapter_for(addr_3));
  let backup = Arc::new(chat_backup_adapter_for(addr_4));

  // 降级路由：统一 fallback 规则列表
  // 每条规则按声明顺序匹配；targets 按序尝试（{ provider } 形态 =
  // 同名 → 目标默认两级解析）
  let mut routes = RouteMap::default();
  routes.insert_fallback_rules(vec![
    FallbackRule {
      match_: FallbackMatch {
        provider: pid("chat-primary"),
        model: Some(mid("chat-model")),
      },
      targets: vec![
        FallbackTarget::Provider(pid("responses-primary")),
        FallbackTarget::Provider(pid("anthropic-primary")),
        FallbackTarget::Provider(pid("chat-backup-success")),
      ],
    },
    FallbackRule {
      match_: FallbackMatch {
        provider: pid("responses-primary"),
        model: Some(mid("responses-model")),
      },
      targets: vec![
        FallbackTarget::Provider(pid("anthropic-primary")),
        FallbackTarget::Provider(pid("chat-backup-success")),
      ],
    },
    FallbackRule {
      match_: FallbackMatch {
        provider: pid("anthropic-primary"),
        model: Some(mid("anthropic-model")),
      },
      targets: vec![FallbackTarget::Provider(pid("chat-backup-success"))],
    },
  ]);

  let mut gateway = Gateway::new(base_config()).with_routes(routes);
  gateway.register(chat).expect("chat-primary 应注册成功");
  gateway
    .register(responses)
    .expect("responses-primary 应注册成功");
  gateway
    .register(anthropic)
    .expect("anthropic-primary 应注册成功");
  gateway
    .register(backup)
    .expect("chat-backup-success 应注册成功");

  // 发起一次请求，沿链触发 4 次尝试
  let ctx = query_context();
  tracing::info!(query_model = "glm-4.5-flash", "gateway stream requested");
  let stream = gateway
    .stream(&mid("glm-4.5-flash"), &ctx, StreamOptions::default())
    .await
    .expect("三家真实适配器全挂后应降级到 chat-backup-success 成功");
  consume(stream, "offline-fallback").await;
}
