use super::*;

/// GET /v1/sessions/{key}/model：读取会话内模型覆盖。
///
/// `overridden = false` 表示未设置会话级覆盖，运行使用装配默认；服务
/// 状态不持有装配元数据，因此不返回默认 provider/model 的名称。
#[utoipa::path(
  get,
  path = "/v1/sessions/{key}/model",
  tag = "model",
  params(("key" = String, Path, description = "命名空间内的逻辑会话键")),
  responses(
    (status = 200, description = "会话内模型覆盖；未覆盖时 provider/model 为 null", body = crate::response::SessionModelResponse),
    (status = 400, description = "会话键非法", body = crate::error::ErrorEnvelope),
    (status = 401, description = "缺少或无效 Bearer token", body = crate::error::ErrorEnvelope),
    (status = 404, description = "会话不存在", body = crate::error::ErrorEnvelope),
  )
)]
pub(crate) async fn get_session_model(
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
  match state.harness.session_model_override(&full_key).await {
    Some((provider, model)) => Json(serde_json::json!({
      "provider": provider.to_string(),
      "model": model.to_string(),
      "overridden": true,
    }))
    .into_response(),
    None => Json(serde_json::json!({
      "provider": serde_json::Value::Null,
      "model": serde_json::Value::Null,
      "overridden": false,
    }))
    .into_response(),
  }
}

/// POST /v1/sessions/{key}/steer：向挂起运行注入一条消息。
///
/// 与 CLI 的「挂起审批期间普通输入自动转 steer」对应；HTTP 无「正在
/// 输入」概念，故显式成端点。`injected = false` 表示会话当前没有可
/// 接收注入的运行（注入是尽力而为，不是失败）。
#[utoipa::path(
  post,
  path = "/v1/sessions/{key}/steer",
  tag = "sessions",
  params(("key" = String, Path, description = "命名空间内的逻辑会话键")),
  request_body = SteerBody,
  responses(
    (status = 200, description = "注入已尝试；injected 表示是否确有运行接收", body = crate::response::SteeredResponse),
    (status = 400, description = "会话键或文本非法", body = crate::error::ErrorEnvelope),
    (status = 401, description = "缺少或无效 Bearer token", body = crate::error::ErrorEnvelope),
    (status = 404, description = "会话不存在", body = crate::error::ErrorEnvelope),
  )
)]
pub(crate) async fn post_steer(
  State(state): State<ServerState>,
  headers: HeaderMap,
  Path(key): Path<String>,
  Json(body): Json<SteerBody>,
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
  let text = body.text.as_deref().map(str::trim).unwrap_or("");
  if text.is_empty() {
    return error_response(
      StatusCode::BAD_REQUEST,
      codes::INVALID_REQUEST,
      "text must not be empty",
    );
  }
  let full_key = namespaced(&actor, &key);
  if !state.harness.session_exists(&full_key).await {
    return ApiError::not_found(&key).into_response();
  }
  let injected = state.harness.steer(&full_key, text).await;
  tracing::info!(
    actor = %actor,
    session_key = %key,
    injected,
    "http steer injection attempted"
  );
  Json(serde_json::json!({ "injected": injected })).into_response()
}
