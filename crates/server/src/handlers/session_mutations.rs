use super::*;

/// POST /v1/sessions/{key}/stop：请求取消当前运行。
#[utoipa::path(
  post,
  path = "/v1/sessions/{key}/stop",
  tag = "sessions",
  params(
    ("key" = String, Path, description = "命名空间内的逻辑会话键"),
  ),
  responses(
    (status = 200, description = "停止请求已提交（stopped 表示是否确有活动运行被打断）", body = crate::response::StoppedResponse),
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
  tracing::info!(
    actor = %actor,
    session_key = %key,
    stopped,
    "http stop requested"
  );
  Json(serde_json::json!({ "stopped": stopped })).into_response()
}

/// POST /v1/sessions/{key}/model：会话内运行时切换模型。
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
    (status = 200, description = "切换成功；temporary 恒为 true（重启回落默认）", body = crate::response::ModelSwitchResponse),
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
    Ok(display) => {
      let model = &display;
      tracing::info!(
        actor = %actor,
        session_key = %key,
        model = %model,
        "http session model switched"
      );
      Json(serde_json::json!({
        "model": display,
        "temporary": true,
      }))
      .into_response()
    }
    Err(err) => {
      tracing::warn!(
        actor = %actor,
        session_key = %key,
        error = %err.code(),
        "http session model switch failed"
      );
      ApiError::from_agent_error(&err, &key).into_response()
    }
  }
}

/// POST /v1/sessions/{key}/approvals/{request_id}：回传一次审批决策。
///
/// 隔离模型：会话键先过 `{actor}/{key}` 命名空间拼接（跨用户的逻辑键
/// 映射不到对方的挂起请求），`request_id` 归属校验由路由器的会话键
/// 比对兜底——不存在 / 已消费 / 已超时 / 跨用户的 `request_id` 统一
/// 404 + `validation.approval_not_found`，不泄露存在性。审批通道未
/// 装配时统一 404 + `approval.not_found`（通道故障语义）。
#[utoipa::path(
  post,
  path = "/v1/sessions/{key}/approvals/{request_id}",
  tag = "sessions",
  params(
    ("key" = String, Path, description = "命名空间内的逻辑会话键"),
    ("request_id" = String, Path, description = "审批请求标识（approval_request 帧的 request_id 字段）"),
  ),
  request_body = ApprovalBody,
  responses(
    (status = 200, description = "决策已送达挂起的审批请求（decided=true）", body = crate::response::DecisionResponse),
    (status = 400, description = "会话键非法或 action/args 缺失", body = crate::error::ErrorEnvelope),
    (status = 401, description = "缺少或无效 Bearer token", body = crate::error::ErrorEnvelope),
    (status = 404, description = "request_id 不存在、已超时或跨用户（同一错误码，不泄露存在性）", body = crate::error::ErrorEnvelope),
  )
)]
pub(crate) async fn post_approval(
  State(state): State<ServerState>,
  headers: HeaderMap,
  Path((key, request_id)): Path<(String, String)>,
  Json(body): Json<ApprovalBody>,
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
  let request_id = request_id.trim().to_string();
  let outcome = match approval_outcome(body) {
    Ok(outcome) => outcome,
    Err(reason) => {
      return error_response(
        StatusCode::BAD_REQUEST,
        codes::INVALID_REQUEST,
        reason,
      );
    }
  };
  let Some(approval) = state.approval.as_ref() else {
    tracing::warn!(actor = %actor, session_key = %key, "http approval channel unavailable");
    return error_response(
      StatusCode::NOT_FOUND,
      codes::APPROVAL_UNAVAILABLE,
      "approval channel not assembled",
    );
  };
  let full_key = namespaced(&actor, &key);
  if approval.decide(&full_key, &request_id, outcome) {
    Json(serde_json::json!({ "decided": true })).into_response()
  } else {
    error_response(
      StatusCode::NOT_FOUND,
      codes::APPROVAL_NOT_FOUND,
      "approval request not found for this session",
    )
  }
}

/// POST /v1/sessions/{key}/snapshot：给会话当前末尾节点打命名快照。
#[utoipa::path(
  post,
  path = "/v1/sessions/{key}/snapshot",
  tag = "sessions",
  params(("key" = String, Path, description = "命名空间内的逻辑会话键")),
  request_body = SnapshotBody,
  responses(
    (status = 200, description = "快照已保存，返回快照名", body = crate::response::SnapshotSavedResponse),
    (status = 400, description = "会话键或快照名非法、会话无消息", body = crate::error::ErrorEnvelope),
    (status = 401, description = "缺少或无效 Bearer token", body = crate::error::ErrorEnvelope),
    (status = 404, description = "会话不存在", body = crate::error::ErrorEnvelope),
  )
)]
pub(crate) async fn post_snapshot(
  State(state): State<ServerState>,
  headers: HeaderMap,
  Path(key): Path<String>,
  Json(body): Json<SnapshotBody>,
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
  let name = body.name.as_deref().map(str::trim).unwrap_or("");
  if name.is_empty() {
    return error_response(
      StatusCode::BAD_REQUEST,
      codes::INVALID_REQUEST,
      "name must not be empty",
    );
  }
  let full_key = namespaced(&actor, &key);
  if !state.harness.session_exists(&full_key).await {
    return ApiError::not_found(&key).into_response();
  }
  match state.harness.session_snapshot(&full_key, name).await {
    Ok(()) => {
      tracing::info!(
        actor = %actor,
        session_key = %key,
        "http session snapshot created"
      );
      Json(serde_json::json!({ "name": name })).into_response()
    }
    Err(err) => {
      tracing::warn!(
        actor = %actor,
        session_key = %key,
        error = %err.code(),
        "http session snapshot failed"
      );
      ApiError::from_agent_error(&err, &key).into_response()
    }
  }
}

/// GET /v1/sessions/{key}/snapshots：列出命名快照。
///
/// 返回存储中的全部记录（允许重名，客户端可按 `line` 自行取最新），
/// 节点 id 与打标时间一并返回，便于客户端直接作为回滚目标。
#[utoipa::path(
  get,
  path = "/v1/sessions/{key}/snapshots",
  tag = "sessions",
  params(("key" = String, Path, description = "命名空间内的逻辑会话键")),
  responses(
    (status = 200, description = "快照记录数组（无快照时为空数组）", body = Vec<crate::response::SnapshotEntry>),
    (status = 400, description = "会话键非法", body = crate::error::ErrorEnvelope),
    (status = 401, description = "缺少或无效 Bearer token", body = crate::error::ErrorEnvelope),
    (status = 404, description = "会话不存在", body = crate::error::ErrorEnvelope),
    (status = 500, description = "内部错误", body = crate::error::ErrorEnvelope),
  )
)]
pub(crate) async fn get_snapshots(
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
  match state.harness.session_snapshots(&full_key).await {
    Ok(snapshots) => {
      let payload: Vec<serde_json::Value> = snapshots
        .iter()
        .map(|snapshot| {
          serde_json::json!({
            "line": snapshot.line,
            "name": snapshot.name,
            "node_id": snapshot.node_id,
            "ts": snapshot.ts,
            "run_id": snapshot.run_id,
          })
        })
        .collect();
      Json(payload).into_response()
    }
    Err(err) => {
      tracing::warn!(
        actor = %actor,
        session_key = %key,
        error = %err.code(),
        "http snapshots read failed"
      );
      ApiError::from_agent_error(&err, &key).into_response()
    }
  }
}

/// POST /v1/sessions/{key}/rollback：回滚到节点 id 或命名快照。
///
/// 运行中的会话由 Harness 内部门禁拒绝（400/409 由错误映射决定），
/// 旧分支保留；目标不存在返回 400，可用快照名见错误消息。
#[utoipa::path(
  post,
  path = "/v1/sessions/{key}/rollback",
  tag = "sessions",
  params(("key" = String, Path, description = "命名空间内的逻辑会话键")),
  request_body = RollbackBody,
  responses(
    (status = 200, description = "回滚完成，返回目标节点、放弃消息数与分支摘要", body = crate::response::RollbackResponse),
    (status = 400, description = "会话键或目标非法、目标不存在、会话无消息", body = crate::error::ErrorEnvelope),
    (status = 401, description = "缺少或无效 Bearer token", body = crate::error::ErrorEnvelope),
    (status = 404, description = "会话不存在", body = crate::error::ErrorEnvelope),
    (status = 409, description = "会话已有活动运行", body = crate::error::ErrorEnvelope),
  )
)]
pub(crate) async fn post_rollback(
  State(state): State<ServerState>,
  headers: HeaderMap,
  Path(key): Path<String>,
  Json(body): Json<RollbackBody>,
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
  let target = body.target.as_deref().map(str::trim).unwrap_or("");
  if target.is_empty() {
    return error_response(
      StatusCode::BAD_REQUEST,
      codes::INVALID_REQUEST,
      "target must not be empty",
    );
  }
  let full_key = namespaced(&actor, &key);
  if !state.harness.session_exists(&full_key).await {
    return ApiError::not_found(&key).into_response();
  }
  match state.harness.rollback(&full_key, target).await {
    Ok(outcome) => {
      tracing::info!(
        actor = %actor,
        session_key = %key,
        target_node_id = %outcome.target_node_id,
        "http session rolled back"
      );
      Json(serde_json::json!({
        "target_node_id": outcome.target_node_id,
        "via_snapshot_name": outcome.via_snapshot_name,
        "duplicate_names": outcome.duplicate_names,
        "abandoned_messages": outcome.abandoned_messages,
        "summary_text": outcome.summary_text,
      }))
      .into_response()
    }
    Err(err) => {
      tracing::warn!(
        actor = %actor,
        session_key = %key,
        error = %err.code(),
        "http session rollback failed"
      );
      ApiError::from_agent_error(&err, &key).into_response()
    }
  }
}

/// GET /v1/sessions/{key}/usage：读取会话累计用量。
///
/// 会话尚无用量时返回 JSON `null`（对应 CLI 的「—」），会话不存在
/// 仍返回 404；工具维度只含调用计数，不含 token / 费用。
#[utoipa::path(
  get,
  path = "/v1/sessions/{key}/usage",
  tag = "sessions",
  params(("key" = String, Path, description = "命名空间内的逻辑会话键")),
  responses(
    (status = 200, description = "总量 / 模型 / 工具三维用量；无用量时为 null", body = Option<crate::response::SessionUsageView>),
    (status = 400, description = "会话键非法", body = crate::error::ErrorEnvelope),
    (status = 401, description = "缺少或无效 Bearer token", body = crate::error::ErrorEnvelope),
    (status = 404, description = "会话不存在", body = crate::error::ErrorEnvelope),
  )
)]
pub(crate) async fn get_usage(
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
  match state.harness.usage_snapshot(&full_key).await {
    Some(snapshot) => {
      let by_tool: std::collections::BTreeMap<&str, serde_json::Value> =
        snapshot
          .by_tool
          .iter()
          .map(|(tool, usage)| {
            (
              tool.as_str(),
              serde_json::json!({
                "calls": usage.calls,
                "succeeded": usage.succeeded,
                "failed": usage.failed,
              }),
            )
          })
          .collect();
      Json(serde_json::json!({
        "total": &snapshot.total,
        "by_model": &snapshot.by_model,
        "by_tool": by_tool,
      }))
      .into_response()
    }
    None => Json(serde_json::Value::Null).into_response(),
  }
}
