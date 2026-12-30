use super::*;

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
pub(crate) fn approval_outcome(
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
pub(crate) fn user_text(text: &str) -> ra_core::message::Message {
  use ra_core::message::{Message, UserContent, UserMessage};
  Message::from(UserMessage {
    visibility: None,
    content: UserContent::Text(text.to_string()),
    timestamp: ra_core::utils::time::now_ms(),
  })
}

/// 内层运行任务 panic 的折叠：`JoinError` 映射为 `server.internal`。
pub(crate) fn join_error(
  join: tokio::task::JoinError,
) -> ra_core::error::RiboError {
  ra_core::error::RiboError::new(
    "server",
    crate::error::codes::INTERNAL,
    format!("run task failed: {join}"),
  )
}

/// 生成本次请求的关联 ID（仅用于日志，不输出给客户端）。
pub(crate) fn new_request_id() -> String {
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
pub(crate) async fn acquire_sse_permit(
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
pub(crate) fn sse_limit_response() -> Response {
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
