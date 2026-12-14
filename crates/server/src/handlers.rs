//! HTTP handlers：鉴权入口、会话读写、SSE 流与模型切换。
//!
//! 每个函数对应一个路由，标注了 [`#[utoipa::path]`](::utoipa::path)，
//! OpenAPI 规格由 [`crate::openapi`] 汇总生成。

use axum::{
  Json,
  extract::{Path, Query, State},
  http::{HeaderMap, StatusCode},
  response::{IntoResponse, Response},
};

use crate::{
  auth::authenticate,
  error::{ApiError, codes, error_response},
  payload::{MessageBody, MessageQuery, ModelBody},
  routes::ServerState,
  sse::{event_stream, sse_response},
  validation::{namespaced, validate_key},
};

/// POST /v1/sessions/{key}/messages：驱动一次完整回合。
#[utoipa::path(
  post,
  path = "/v1/sessions/{key}/messages",
  tag = "sessions",
  params(
    ("key" = String, Path, description = "命名空间内的逻辑会话键"),
    ("stream" = Option<u8>, Query, description = "传 1 时以 SSE 流式返回本次运行的事件"),
  ),
  request_body = MessageBody,
  responses(
    (status = 200, description = "本次运行新增的消息（stream=1 时为 SSE 事件流）"),
    (status = 400, description = "请求体或会话键非法", body = crate::error::ErrorEnvelope),
    (status = 401, description = "缺少或无效 Bearer token", body = crate::error::ErrorEnvelope),
    (status = 409, description = "会话已有活动运行", body = crate::error::ErrorEnvelope),
    (status = 500, description = "内部错误", body = crate::error::ErrorEnvelope),
  )
)]
pub(crate) async fn post_message(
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
pub(crate) async fn stream_run(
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
  sse_response(stream)
}

/// GET /v1/sessions/{key}/events：会话级持续订阅。
#[utoipa::path(
  get,
  path = "/v1/sessions/{key}/events",
  tag = "sessions",
  params(
    ("key" = String, Path, description = "命名空间内的逻辑会话键"),
  ),
  responses(
    (status = 200, description = "会话级 SSE 事件流（持续订阅）"),
    (status = 400, description = "会话键非法", body = crate::error::ErrorEnvelope),
    (status = 401, description = "缺少或无效 Bearer token", body = crate::error::ErrorEnvelope),
    (status = 404, description = "会话不存在", body = crate::error::ErrorEnvelope),
  )
)]
pub(crate) async fn get_events(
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
  sse_response(event_stream(rx, None))
}

/// GET /v1/sessions/{key}/messages：读取会话历史。
#[utoipa::path(
  get,
  path = "/v1/sessions/{key}/messages",
  tag = "sessions",
  params(
    ("key" = String, Path, description = "命名空间内的逻辑会话键"),
  ),
  responses(
    (status = 200, description = "会话完整消息历史"),
    (status = 400, description = "会话键非法", body = crate::error::ErrorEnvelope),
    (status = 401, description = "缺少或无效 Bearer token", body = crate::error::ErrorEnvelope),
    (status = 404, description = "会话不存在", body = crate::error::ErrorEnvelope),
    (status = 500, description = "内部错误", body = crate::error::ErrorEnvelope),
  )
)]
pub(crate) async fn get_messages(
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
#[utoipa::path(
  get,
  path = "/v1/sessions",
  tag = "sessions",
  responses(
    (status = 200, description = "当前用户的会话逻辑键列表"),
    (status = 401, description = "缺少或无效 Bearer token", body = crate::error::ErrorEnvelope),
  )
)]
pub(crate) async fn list_sessions(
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
#[utoipa::path(
  post,
  path = "/v1/sessions/{key}/stop",
  tag = "sessions",
  params(
    ("key" = String, Path, description = "命名空间内的逻辑会话键"),
  ),
  responses(
    (status = 200, description = "停止请求已提交（stopped 表示是否确有活动运行被打断）"),
    (status = 400, description = "会话键非法", body = crate::error::ErrorEnvelope),
    (status = 401, description = "缺少或无效 Bearer token", body = crate::error::ErrorEnvelope),
  )
)]
pub(crate) async fn stop_session(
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
#[utoipa::path(
  post,
  path = "/v1/sessions/{key}/model",
  tag = "model",
  params(
    ("key" = String, Path, description = "命名空间内的逻辑会话键"),
  ),
  request_body = ModelBody,
  responses(
    (status = 200, description = "切换成功；temporary 恒为 true（重启回落默认）"),
    (status = 400, description = "provider/model 缺失为空或不可达", body = crate::error::ErrorEnvelope),
    (status = 401, description = "缺少或无效 Bearer token", body = crate::error::ErrorEnvelope),
    (status = 409, description = "会话已有活动运行", body = crate::error::ErrorEnvelope),
  )
)]
pub(crate) async fn set_session_model(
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
