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
  payload::{
    ApprovalBody, MessageBody, MessageQuery, ModelBody, RollbackBody,
    SnapshotBody, SteerBody,
  },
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
    (status = 200, description = "本次运行新增的消息数组；stream=1 时为 SSE 事件流（content-type: text/event-stream）", body = Vec<crate::response::MessageView>),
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
    Err(err) => {
      tracing::warn!(
        actor = %actor,
        session_key = %key,
        error = %err.code(),
        "http prompt failed"
      );
      ApiError::from_agent_error(&err, &key).into_response()
    }
  }
}

/// 构造审批决策回执（通道实现方落盘即席授权；此处只转换请求体）。
fn approval_outcome(
  body: ApprovalBody,
) -> Result<ra_tools::approval::ApprovalOutcome, &'static str> {
  use ra_tools::approval::{ApprovalOutcome, GrantSpec, GrantSpecKind};
  let action = body.action.as_deref().unwrap_or("");
  match action {
    "approve" => {
      // 即席授权指令：工具名缺省视为无效授权，不落盘（仅本次批准）
      let grant = body.grant.and_then(|grant| {
        let tool = grant.tool?.trim().to_string();
        if tool.is_empty() {
          return None;
        }
        let kind = match grant.kind.as_deref().unwrap_or("oneshot") {
          "session" => GrantSpecKind::Session,
          "ttl" => GrantSpecKind::Ttl {
            secs: grant.secs.unwrap_or(0),
          },
          _ => GrantSpecKind::Oneshot,
        };
        Some(GrantSpec {
          kind,
          tool,
          note: grant.note,
        })
      });
      Ok(ApprovalOutcome::Approve { grant })
    }
    "deny" => Ok(ApprovalOutcome::Deny { note: body.note }),
    "edit" => match body.args {
      Some(args) => Ok(ApprovalOutcome::Edit {
        args,
        note: body.note,
      }),
      None => Err("edit decision requires args"),
    },
    "answer" => {
      let selected = body.selected.filter(|s| !s.trim().is_empty());
      let text = body
        .answer
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| selected.clone());
      match text {
        Some(text) => {
          Ok(ApprovalOutcome::Answer(ra_tools::approval::HumanAnswer {
            selected,
            text,
          }))
        }
        None => Err("answer decision requires answer or selected"),
      }
    }
    _ => Err("action must be approve, deny, edit or answer"),
  }
}

/// 构造一条用户文本消息。
fn user_text(text: &str) -> ra_core::message::Message {
  use ra_core::message::{Message, UserContent, UserMessage};
  Message::from(UserMessage {
    visibility: None,
    content: UserContent::Text(text.to_string()),
    timestamp: ra_core::utils::time::now_ms(),
  })
}

/// 内层运行任务 panic 的折叠：`JoinError` 映射为 `server.internal`。
fn join_error(join: tokio::task::JoinError) -> ra_core::error::RiboError {
  ra_core::error::RiboError::new(
    "server",
    crate::error::codes::INTERNAL,
    format!("run task failed: {join}"),
  )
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
///
/// 审批通知订阅与事件订阅同期建立：运行期间发起的审批请求以
/// `approval_request` 帧插入事件流，回合在决策到达前保持挂起。
///
/// 断开取消（`cancel_on_disconnect = true`，默认开）：流被丢弃
///（客户端断开）时守卫触发令牌，后台任务据此调用 `harness.stop`
/// 终止回合——回合按既有失败路径收尾（消息写回转录、状态复位），
/// 不直接 abort。
pub(crate) async fn stream_run(
  state: ServerState,
  full_key: String,
  body: MessageBody,
  actor: String,
) -> Response {
  // 并发 SSE 上限：许可随流状态存活，流结束或断开时归还。
  let sse_permit = match acquire_sse_permit(&state).await {
    Ok(permit) => permit,
    Err(()) => return sse_limit_response(),
  };
  let rx = state.harness.subscribe_session(&full_key);
  let notes = state.harness.subscribe_session_notifications(&full_key);
  tracing::info!(actor = %actor, session_key = %full_key, "streaming prompt started");

  // 断开取消令牌：开关关闭时不构造（守卫与监听都缺席）。
  let cancel = state
    .config
    .cancel_on_disconnect
    .then(tokio_util::sync::CancellationToken::new);
  let run_token = cancel.clone();
  let run_actor = actor;
  let run_key = full_key.clone();
  let run_state = state;
  let stop_state = run_state.clone();
  let run = tokio::spawn(async move {
    // 内层任务驱动回合，外层监听断开令牌；取消后走 `harness.stop`
    // 并继续等待内层按既有失败路径收尾（消息写回转录、状态复位），
    // 不直接 abort 内层任务。
    let mut prompt = tokio::spawn(async move {
      let parent = body.parent_id.as_deref();
      run_state
        .harness
        .prompt_messages_from(&full_key, parent, vec![user_text(&body.text)])
        .await
    });
    // 已完成的产出经 select 取回；取消分支胜出时句柄未被 poll，
    // 之后再安全 await（回合被 stop 唤醒收尾）。已完成句柄不可
    // 二次 poll，故不能两条分支都直接 await。
    let mut completed = None;
    if let Some(token) = run_token.as_ref() {
      tokio::select! {
        biased;
        _ = token.cancelled() => {
          tracing::info!(
            actor = %run_actor,
            session_key = %run_key,
            "sse client disconnected; cancelling run"
          );
          // 断开可能早于回合注册取消根：此时 stop 是 no-op（会话未
          // 运行或不存在）。限次重试直到生效；回合已自行收尾则不再
          // 重试（stop 对空闲会话永远 false，避免空转满额度）。
          for _ in 0..100 {
            if prompt.is_finished() {
              break;
            }
            if stop_state.harness.stop(&run_key).await {
              break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
          }
        }
        result = &mut prompt => {
          completed = Some(result);
        }
      }
    }
    // 内层任务 panic 折叠为 server.internal，由 SSE 层补发 run_error 帧。
    let result = match completed {
      Some(Ok(result)) => result,
      Some(Err(join)) => Err(join_error(join)),
      None => match prompt.await {
        Ok(result) => result,
        Err(join) => Err(join_error(join)),
      },
    };
    if let Err(err) = &result {
      tracing::warn!(
        actor = %run_actor,
        session_key = %run_key,
        error = %err.code(),
        "streaming prompt failed"
      );
    }
    result
  });

  // 守卫随流状态存放：客户端断开（响应体被丢弃）时触发取消。
  let guard = cancel.map(crate::sse::DisconnectGuard::new);
  let stream = event_stream(rx, Some(notes), Some(run), guard, sse_permit);
  sse_response(stream)
}

/// GET /v1/sessions/{key}/events：会话级持续订阅。
///
/// 事件流内合并审批通知：审批请求以 `approval_request` 帧推送
///（观察副本，决策走审批端点），跨用户的会话键不可见。
#[utoipa::path(
  get,
  path = "/v1/sessions/{key}/events",
  tag = "sessions",
  params(
    ("key" = String, Path, description = "命名空间内的逻辑会话键"),
  ),
  responses(
    (status = 200, description = "会话级 SSE 事件流（持续订阅；含 approval_request 审批通知帧），content-type: text/event-stream", body = String, content_type = "text/event-stream"),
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
  tracing::info!(actor = %actor, session_key = %key, "http event stream subscribed");
  // 并发 SSE 上限：许可随流状态存活，流结束或断开时归还。
  let sse_permit = match acquire_sse_permit(&state).await {
    Ok(permit) => permit,
    Err(()) => return sse_limit_response(),
  };
  let rx = state.harness.subscribe_session(&full_key);
  let notes = state.harness.subscribe_session_notifications(&full_key);
  sse_response(event_stream(rx, Some(notes), None, None, sse_permit))
}

/// 获取并发 SSE 连接许可；未配置上限时返回 `None`，占满时返回
/// `Err`（调用方构造 429 + `server.sse_limit` 错误响应）。
async fn acquire_sse_permit(
  state: &ServerState,
) -> Result<Option<tokio::sync::OwnedSemaphorePermit>, ()> {
  let Some(permits) = state.sse_permits.as_ref() else {
    return Ok(None);
  };
  match permits.clone().try_acquire_owned() {
    Ok(permit) => Ok(Some(permit)),
    Err(_) => {
      let max = state.config.limits.max_sse_connections.unwrap_or(0);
      tracing::warn!(max_sse_connections = max, "sse connection limit reached");
      Err(())
    }
  }
}

/// 构造 SSE 连接上限的 429 错误响应。
fn sse_limit_response() -> Response {
  error_response(
    StatusCode::TOO_MANY_REQUESTS,
    codes::SSE_LIMIT,
    "too many concurrent sse connections",
  )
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
    (status = 200, description = "会话完整消息历史", body = Vec<crate::response::MessageView>),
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
    Err(err) => {
      tracing::warn!(
        actor = %actor,
        session_key = %key,
        error = %err.code(),
        "http history read failed"
      );
      ApiError::from_agent_error(&err, &key).into_response()
    }
  }
}

/// GET /v1/sessions：列出该 token 可见的会话（逻辑键，不含命名空间前缀）。
#[utoipa::path(
  get,
  path = "/v1/sessions",
  tag = "sessions",
  responses(
    (status = 200, description = "当前用户的会话逻辑键列表", body = Vec<String>),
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

#[cfg(test)]
mod tests {
  use ra_tools::approval::{ApprovalOutcome, HumanAnswer};

  use super::*;

  // 场景：answer 决策支持选中预设项与自定义文本；缺文本拒绝。
  #[test]
  fn approval_outcome_parses_answer_action() {
    let chosen: ApprovalBody = serde_json::from_value(serde_json::json!({
      "action": "answer",
      "selected": "方案 B"
    }))
    .expect("body");
    assert!(matches!(
      approval_outcome(chosen).expect("valid"),
      ApprovalOutcome::Answer(HumanAnswer { selected, text })
        if selected.as_deref() == Some("方案 B") && text == "方案 B"
    ));

    let custom: ApprovalBody = serde_json::from_value(serde_json::json!({
      "action": "answer",
      "answer": "保留旧接口"
    }))
    .expect("body");
    assert!(matches!(
      approval_outcome(custom).expect("valid"),
      ApprovalOutcome::Answer(HumanAnswer { selected: None, text })
        if text == "保留旧接口"
    ));

    let empty: ApprovalBody = serde_json::from_value(serde_json::json!({
      "action": "answer"
    }))
    .expect("body");
    assert!(approval_outcome(empty).is_err());
  }
}
