use super::*;

// 离线演示模式：主链返回可跨 provider 降级的错误，兜底桩返回成功流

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

/// 构造 OpenAI Chat Completions 兼容的 SSE 成功流（两段文本增量 + 末帧用量 + `[DONE]`）。
pub(crate) fn openai_chat_sse_body() -> String {
  let frames = [
    r#"{"id":"chatcmpl-1","choices":[{"index":0,"delta":{"role":"assistant","content":"来自 chat-backup 的降级响应：Rust 的所有权让内存安全无需垃圾回收。"}}]}"#,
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

/// 离线演示：主链（chat-primary）返回 429（RATE_LIMITED，可跨 provider 降级），
/// 兜底桩（chat-backup）返回 200 SSE 成功流；随后走同一会话容器流程。
pub(crate) async fn run_offline(data_dir: &Path) -> RiboResult<()> {
  println!("===== 离线演示模式（未找到有效配置文件）=====");
  let addr_429 = serve_once(http_response(
    "429 Too Many Requests",
    r#"{"error":{"type":"rate_limit_error","message":"demo primary throttled"}}"#,
  ))
  .await;
  let addr_ok = serve_once(openai_chat_sse_body()).await;

  let primary = model(
    "chat-primary",
    "glm-4.5-flash",
    "chat-primary",
    format!("http://{addr_429}"),
  );
  let backup = model(
    "chat-backup",
    "glm-4.5-flash",
    "chat-backup",
    format!("http://{addr_ok}"),
  );
  let compactor_model = model(
    "chat-primary",
    "glm-4.5-flash",
    "chat-primary",
    format!("http://{addr_ok}"),
  );

  let mut gateway = Gateway::new(base_config());
  gateway
    .register(Arc::new(OpenAiCompatibleAdapter::new(
      pid("chat-primary"),
      vec![primary],
      reqwest::Client::new(),
      Some("demo-key".to_string()),
    )))
    .expect("register primary");
  gateway
    .register(Arc::new(OpenAiCompatibleAdapter::new(
      pid("chat-backup"),
      vec![backup],
      reqwest::Client::new(),
      Some("demo-key".to_string()),
    )))
    .expect("register backup");
  let mut routes = RouteMap::default();
  routes.insert_fallback_rules(vec![ra_provider::gateway::FallbackRule {
    match_: ra_provider::gateway::FallbackMatch {
      provider: pid("chat-primary"),
      model: None,
    },
    targets: vec![ra_provider::gateway::FallbackTarget::Provider(pid(
      "chat-backup",
    ))],
  }]);
  let gateway = Arc::new(gateway.with_routes(routes));
  tracing::info!(
    route = "chat-primary -> chat-backup",
    "cross-provider fallback route registered"
  );

  run_session(gateway, compactor_model, data_dir).await?;
  Ok(())
}
