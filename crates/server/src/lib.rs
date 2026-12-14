//! HTTP 服务模式：多用户会话隔离与事件流。
//!
//! 复用 [`ra_harness::Harness`] 门面驱动完整会话，服务层只负责鉴权、
//! 会话键命名空间隔离与 SSE 事件转发，不绕开网关、不新增文件操作面。
//!
//! # 隔离模型
//!
//! 请求里的会话键是「用户命名空间内的逻辑键」，落盘键为 `{actor}/{key}`。
//! 所有读写在 handler 内先完成前缀拼接；跨用户的同名逻辑键映射不到对方
//! 的落盘键，一律 404，不泄露会话存在性。事件流走 Harness 的 per-session
//! 订阅，订阅方拿到的只有本会话事件。

use std::{collections::HashMap, net::SocketAddr, sync::Arc, time::Duration};

use axum::{
  Json, Router,
  extract::{Path, Query, State},
  http::{HeaderMap, StatusCode, header},
  response::{
    IntoResponse, Response,
    sse::{Event as SseEvent, Sse},
  },
  routing::{get, post},
};
use futures::stream::Stream;
use ra_agent::events::AgentEvent;
use ra_core::error::RiboError;
use ra_harness::Harness;
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

/// 服务配置：绑定地址与 token → 用户映射。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerConfig {
  /// 监听地址；命令行默认 `127.0.0.1:8080`。
  pub bind: SocketAddr,
  /// token → 用户标识；为空时服务拒绝启动（防裸奔）。
  pub tokens: HashMap<String, String>,
}

impl ServerConfig {
  /// 构造配置；`tokens` 为空返回错误（无鉴权不允许启动）。
  pub fn new(
    bind: SocketAddr,
    tokens: HashMap<String, String>,
  ) -> Result<Self, RiboError> {
    if tokens.is_empty() {
      return Err(config_error(
        "server.tokens_missing",
        "server requires at least one token; refusing to start",
      ));
    }
    Ok(Self { bind, tokens })
  }
}

/// 服务运行态：Harness 句柄 + 配置。
#[derive(Clone)]
pub struct ServerState {
  harness: Arc<Harness>,
  config: Arc<ServerConfig>,
}

/// 统一错误 envelope。
#[derive(Debug, Serialize)]
struct ErrorEnvelope {
  error: ErrorBody,
}

#[derive(Debug, Serialize)]
struct ErrorBody {
  code: &'static str,
  message: String,
}

/// 会话键查询参数（`?stream=1`）。
#[derive(Debug, Deserialize)]
struct MessageQuery {
  stream: Option<u8>,
}

/// 消息请求体。
#[derive(Debug, Deserialize)]
struct MessageBody {
  text: String,
  parent_id: Option<String>,
}

/// 模型切换请求体（第 17 项）：provider 必填（服务端不替客户端
/// 猜默认 provider，避免跨配置歧义）。字段取 `Option` 以便在
/// handler 内统一回 400 + `validation.invalid_request`（axum 的
/// `Json` 提取器对缺字段默认回 422，错误 envelope 形态会不一致）。
#[derive(Debug, Deserialize)]
struct ModelBody {
  provider: Option<String>,
  model: Option<String>,
}

/// 稳定错误码：客户端可依赖的错误分类。
mod codes {
  pub const AUTH_INVALID: &str = "auth.invalid";
  pub const SESSION_NOT_FOUND: &str = "session.not_found";
  pub const SESSION_BUSY: &str = "session.busy";
  pub const INVALID_KEY: &str = "validation.invalid_key";
  pub const INVALID_REQUEST: &str = "validation.invalid_request";
  pub const MODEL_NOT_FOUND: &str = "validation.model_not_found";
  pub const INTERNAL: &str = "server.internal";
}

fn config_error(code: &'static str, message: impl Into<String>) -> RiboError {
  RiboError::new("server", code, message)
}

/// 会话键长度上限。
const MAX_KEY_LEN: usize = 128;
/// SSE 连续 lag 上限；超过则断开慢消费者。
const MAX_SSE_LAG: usize = 10;

/// 校验命名空间内的逻辑键：非空、无 `/`、无 `..`、长度合规。
fn validate_key(key: &str) -> Result<(), (StatusCode, &'static str)> {
  if key.is_empty() || key.len() > MAX_KEY_LEN {
    return Err((StatusCode::BAD_REQUEST, codes::INVALID_KEY));
  }
  if key.contains('/') || key.contains("..") || key.contains('\\') {
    return Err((StatusCode::BAD_REQUEST, codes::INVALID_KEY));
  }
  Ok(())
}

/// 常量时间 token 比较：逐字节异或累积，避免早退泄露前缀。
fn token_matches(provided: &[u8], expected: &[u8]) -> bool {
  if provided.len() != expected.len() {
    return false;
  }
  let mut diff = 0u8;
  for (a, b) in provided.iter().zip(expected.iter()) {
    diff |= a ^ b;
  }
  diff == 0
}

/// 鉴权：从 `Authorization: Bearer <token>` 解析用户标识。
fn authenticate(
  headers: &HeaderMap,
  config: &ServerConfig,
) -> Result<String, (StatusCode, &'static str)> {
  let Some(value) = headers.get(header::AUTHORIZATION) else {
    return Err((StatusCode::UNAUTHORIZED, codes::AUTH_INVALID));
  };
  let Ok(raw) = value.to_str() else {
    return Err((StatusCode::UNAUTHORIZED, codes::AUTH_INVALID));
  };
  let Some(token) = raw.strip_prefix("Bearer ") else {
    return Err((StatusCode::UNAUTHORIZED, codes::AUTH_INVALID));
  };
  let token = token.trim();
  for (candidate, actor) in &config.tokens {
    if token_matches(token.as_bytes(), candidate.as_bytes()) {
      return Ok(actor.clone());
    }
  }
  Err((StatusCode::UNAUTHORIZED, codes::AUTH_INVALID))
}

fn error_response(
  status: StatusCode,
  code: &'static str,
  message: impl Into<String>,
) -> Response {
  (
    status,
    Json(ErrorEnvelope {
      error: ErrorBody {
        code,
        message: message.into(),
      },
    }),
  )
    .into_response()
}

impl IntoResponse for ApiError {
  fn into_response(self) -> Response {
    error_response(self.status, self.code, self.message)
  }
}

/// handler 统一错误：状态码 + 稳定错误码 + 用户可读消息。
struct ApiError {
  status: StatusCode,
  code: &'static str,
  message: String,
}

impl ApiError {
  fn not_found(key: &str) -> Self {
    Self {
      status: StatusCode::NOT_FOUND,
      code: codes::SESSION_NOT_FOUND,
      message: format!("session not found: {key}"),
    }
  }

  /// 把 Harness 错误映射为服务层状态码与稳定错误码。
  fn from_agent_error(err: &RiboError, key: &str) -> Self {
    let (status, code) = match err.code() {
      ra_agent::error::SESSION_BUSY => {
        (StatusCode::CONFLICT, codes::SESSION_BUSY)
      }
      ra_agent::error::SESSION_NOT_FOUND => {
        (StatusCode::NOT_FOUND, codes::SESSION_NOT_FOUND)
      }
      ra_agent::error::MODEL_NOT_FOUND => {
        (StatusCode::BAD_REQUEST, codes::MODEL_NOT_FOUND)
      }
      _ => (StatusCode::INTERNAL_SERVER_ERROR, codes::INTERNAL),
    };
    Self {
      status,
      code,
      message: format!("session {key}: {}", err.message()),
    }
  }
}

/// 拼接命名空间键：`{actor}/{key}`。
fn namespaced(actor: &str, key: &str) -> String {
  format!("{actor}/{key}")
}

/// POST /v1/sessions/{key}/messages：驱动一次完整回合。
async fn post_message(
  State(state): State<ServerState>,
  headers: HeaderMap,
  Path(key): Path<String>,
  Query(query): Query<MessageQuery>,
  Json(body): Json<MessageBody>,
) -> Response {
  let actor = match authenticate(&headers, &state.config) {
    Ok(actor) => actor,
    Err((status, code)) => {
      return error_response(status, code, "missing or invalid bearer token");
    }
  };
  if let Err((status, code)) = validate_key(&key) {
    return error_response(status, code, "invalid session key");
  }
  if body.text.trim().is_empty() {
    return error_response(
      StatusCode::BAD_REQUEST,
      codes::INVALID_REQUEST,
      "text must not be empty",
    );
  }
  let full_key = namespaced(&actor, &key);

  if query.stream == Some(1) {
    return stream_run(state, full_key, body, actor).await;
  }

  tracing::info!(
    actor = %actor,
    session_key = %key,
    request_id = %new_request_id(),
    "http prompt started"
  );
  let parent = body.parent_id.as_deref();
  match state
    .harness
    .prompt_messages_from(&full_key, parent, vec![user_text(&body.text)])
    .await
  {
    Ok(messages) => Json(messages).into_response(),
    Err(err) => ApiError::from_agent_error(&err, &key).into_response(),
  }
}

/// 构造一条用户文本消息。
fn user_text(text: &str) -> ra_core::message::Message {
  use ra_core::message::{Message, UserContent, UserMessage};
  Message::from(UserMessage {
    content: UserContent::Text(text.to_string()),
    timestamp: ra_core::utils::time::now_ms(),
  })
}

/// 生成本次请求的关联 ID（仅用于日志，不输出给客户端）。
fn new_request_id() -> String {
  use std::sync::atomic::{AtomicU64, Ordering};
  static NEXT: AtomicU64 = AtomicU64::new(1);
  format!(
    "r{:x}-{:x}",
    ra_core::utils::time::now_ms(),
    NEXT.fetch_add(1, Ordering::Relaxed)
  )
}

/// 单次运行的 SSE 流：先订阅再发起 prompt，避免漏事件。
async fn stream_run(
  state: ServerState,
  full_key: String,
  body: MessageBody,
  actor: String,
) -> Response {
  let rx = state.harness.subscribe_session(&full_key);
  tracing::info!(actor = %actor, session_key = %full_key, "streaming prompt started");
  let run = tokio::spawn(async move {
    let parent = body.parent_id.as_deref();
    state
      .harness
      .prompt_messages_from(&full_key, parent, vec![user_text(&body.text)])
      .await
  });

  let stream = event_stream(rx, Some(run));
  Sse::new(stream)
    .keep_alive(
      axum::response::sse::KeepAlive::new()
        .interval(Duration::from_secs(15))
        .text("keep-alive"),
    )
    .into_response()
}

/// GET /v1/sessions/{key}/events：会话级持续订阅。
async fn get_events(
  State(state): State<ServerState>,
  headers: HeaderMap,
  Path(key): Path<String>,
) -> Response {
  let actor = match authenticate(&headers, &state.config) {
    Ok(actor) => actor,
    Err((status, code)) => {
      return error_response(status, code, "missing or invalid bearer token");
    }
  };
  if let Err((status, code)) = validate_key(&key) {
    return error_response(status, code, "invalid session key");
  }
  let full_key = namespaced(&actor, &key);
  if !state.harness.session_exists(&full_key).await {
    return ApiError::not_found(&key).into_response();
  }
  let rx = state.harness.subscribe_session(&full_key);
  Sse::new(event_stream(rx, None))
    .keep_alive(
      axum::response::sse::KeepAlive::new()
        .interval(Duration::from_secs(15))
        .text("keep-alive"),
    )
    .into_response()
}

/// GET /v1/sessions/{key}/messages：读取会话历史。
async fn get_messages(
  State(state): State<ServerState>,
  headers: HeaderMap,
  Path(key): Path<String>,
) -> Response {
  let actor = match authenticate(&headers, &state.config) {
    Ok(actor) => actor,
    Err((status, code)) => {
      return error_response(status, code, "missing or invalid bearer token");
    }
  };
  if let Err((status, code)) = validate_key(&key) {
    return error_response(status, code, "invalid session key");
  }
  let full_key = namespaced(&actor, &key);
  if !state.harness.session_exists(&full_key).await {
    return ApiError::not_found(&key).into_response();
  }
  match state.harness.session_messages(&full_key).await {
    Ok(messages) => Json(messages).into_response(),
    Err(err) => ApiError::from_agent_error(&err, &key).into_response(),
  }
}

/// GET /v1/sessions：列出该 token 可见的会话（逻辑键，不含命名空间前缀）。
async fn list_sessions(
  State(state): State<ServerState>,
  headers: HeaderMap,
) -> Response {
  let actor = match authenticate(&headers, &state.config) {
    Ok(actor) => actor,
    Err((status, code)) => {
      return error_response(status, code, "missing or invalid bearer token");
    }
  };
  let prefix = format!("{actor}/");
  let keys: Vec<String> = state
    .harness
    .list_sessions()
    .await
    .into_iter()
    .filter_map(|key| key.strip_prefix(&prefix).map(str::to_string))
    .collect();
  Json(keys).into_response()
}

/// POST /v1/sessions/{key}/stop：请求取消当前运行。
async fn stop_session(
  State(state): State<ServerState>,
  headers: HeaderMap,
  Path(key): Path<String>,
) -> Response {
  let actor = match authenticate(&headers, &state.config) {
    Ok(actor) => actor,
    Err((status, code)) => {
      return error_response(status, code, "missing or invalid bearer token");
    }
  };
  if let Err((status, code)) = validate_key(&key) {
    return error_response(status, code, "invalid session key");
  }
  let full_key = namespaced(&actor, &key);
  let stopped = state.harness.stop(&full_key).await;
  Json(serde_json::json!({ "stopped": stopped })).into_response()
}

/// POST /v1/sessions/{key}/model：会话内运行时切换模型（第 17 项）。
///
/// 切换为临时语义：只影响本会话后续回合，服务进程重启后回落
/// 装配默认。可达模型集校验与运行中拒绝由 Harness 承担
/// （`agent.model_not_found` → 400 / `agent.session_busy` → 409）。
async fn set_session_model(
  State(state): State<ServerState>,
  headers: HeaderMap,
  Path(key): Path<String>,
  Json(body): Json<ModelBody>,
) -> Response {
  let actor = match authenticate(&headers, &state.config) {
    Ok(actor) => actor,
    Err((status, code)) => {
      return error_response(status, code, "missing or invalid bearer token");
    }
  };
  if let Err((status, code)) = validate_key(&key) {
    return error_response(status, code, "invalid session key");
  }
  let provider = body.provider.as_deref().map(str::trim).unwrap_or("");
  let model = body.model.as_deref().map(str::trim).unwrap_or("");
  if provider.is_empty() || model.is_empty() {
    return error_response(
      StatusCode::BAD_REQUEST,
      codes::INVALID_REQUEST,
      "provider and model must not be empty",
    );
  }
  let full_key = namespaced(&actor, &key);
  match state
    .harness
    .set_session_model(&full_key, provider, model)
    .await
  {
    Ok(display) => Json(serde_json::json!({
      "model": display,
      "temporary": true,
    }))
    .into_response(),
    Err(err) => ApiError::from_agent_error(&err, &key).into_response(),
  }
}

/// 构造路由表（供集成测试直接注入 State）。
pub fn router(state: ServerState) -> Router {
  Router::new()
    .route("/v1/sessions", get(list_sessions))
    .route(
      "/v1/sessions/{key}/messages",
      get(get_messages).post(post_message),
    )
    .route("/v1/sessions/{key}/events", get(get_events))
    .route("/v1/sessions/{key}/stop", post(stop_session))
    .route("/v1/sessions/{key}/model", post(set_session_model))
    .with_state(state)
}

impl ServerState {
  /// 构造服务状态（供入口装配与集成测试共用）。
  pub fn new(harness: Arc<Harness>, config: ServerConfig) -> Self {
    Self {
      harness,
      config: Arc::new(config),
    }
  }
}

/// 构造服务状态。
pub fn server_state(
  harness: Arc<Harness>,
  config: ServerConfig,
) -> ServerState {
  ServerState::new(harness, config)
}

/// 启动 HTTP 服务直到进程退出。
///
/// # Errors
///
/// 端口绑定失败返回 `server.bind_failed`。
pub async fn serve(
  harness: Arc<Harness>,
  config: ServerConfig,
) -> Result<(), RiboError> {
  let bind = config.bind;
  let state = server_state(harness, config);
  let listener = tokio::net::TcpListener::bind(bind).await.map_err(|err| {
    config_error("server.bind_failed", format!("bind {bind} failed: {err}"))
  })?;
  tracing::info!(address = %bind, "http server listening");
  axum::serve(listener, router(state))
    .await
    .map_err(|err| config_error("server.serve_failed", err.to_string()))
}

/// SSE 事件流状态：会话订阅端 + 单次运行任务 + 连续 lag 计数。
struct EventStreamState {
  rx: broadcast::Receiver<AgentEvent>,
  run: Option<
    tokio::task::JoinHandle<Result<Vec<ra_core::message::Message>, RiboError>>,
  >,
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
fn event_stream(
  rx: broadcast::Receiver<AgentEvent>,
  run: Option<
    tokio::task::JoinHandle<Result<Vec<ra_core::message::Message>, RiboError>>,
  >,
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

#[cfg(test)]
mod tests {
  use super::*;

  // 场景：合法键与非法键（空、含 /、含 ..、含 \、超长）。
  // 预期：只有合法键通过校验；非法键一律返回 400 错误码。
  #[test]
  fn validate_key_accepts_plain_rejects_escape_attempts() {
    assert!(validate_key("chat-1").is_ok());
    assert_eq!(validate_key("").unwrap_err().1, codes::INVALID_KEY);
    assert_eq!(validate_key("a/b").unwrap_err().1, codes::INVALID_KEY);
    assert_eq!(validate_key("..").unwrap_err().1, codes::INVALID_KEY);
    assert_eq!(validate_key("a\\b").unwrap_err().1, codes::INVALID_KEY);
    assert_eq!(
      validate_key(&"x".repeat(MAX_KEY_LEN + 1)).unwrap_err().1,
      codes::INVALID_KEY
    );
  }

  // 场景：空 token 表。
  // 预期：拒绝构造（防呆，不允许无鉴权服务）。
  #[test]
  fn empty_tokens_refuse_config() {
    let err = ServerConfig::new("127.0.0.1:0".parse().unwrap(), HashMap::new())
      .expect_err("empty tokens must fail");
    assert_eq!(err.code(), "server.tokens_missing");
  }

  // 场景：token 常量时间比较。
  // 预期：相同返回 true，长度不同 / 内容不同返回 false。
  #[test]
  fn token_comparison_is_exact() {
    assert!(token_matches(b"secret", b"secret"));
    assert!(!token_matches(b"secret", b"secre"));
    assert!(!token_matches(b"secret", b"secrex"));
  }

  // 场景：命名空间拼接。
  // 预期：不同用户同名逻辑键得到不同落盘键。
  #[test]
  fn namespaced_keys_are_user_scoped() {
    assert_eq!(namespaced("alice", "chat"), "alice/chat");
    assert_ne!(namespaced("alice", "chat"), namespaced("bob", "chat"));
  }
}
