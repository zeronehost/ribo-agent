//! 统一错误 envelope 与稳定错误码。

use axum::{
  Json, http::StatusCode, response::IntoResponse, response::Response,
};
use ra_core::error::RiboError;

/// 稳定错误码：客户端可依赖的错误分类。
pub mod codes {
  /// 鉴权失败（缺失或无效 token）。
  pub const AUTH_INVALID: &str = "auth.invalid";
  /// 会话不存在或不属于当前用户。
  pub const SESSION_NOT_FOUND: &str = "session.not_found";
  /// 会话正在运行，拒绝并发写入类操作。
  pub const SESSION_BUSY: &str = "session.busy";
  /// 会话键不合法（空串、含斜杠等）。
  pub const INVALID_KEY: &str = "validation.invalid_key";
  /// 请求参数不合法。
  pub const INVALID_REQUEST: &str = "validation.invalid_request";
  /// 切换目标模型不在可达模型集内。
  pub const MODEL_NOT_FOUND: &str = "validation.model_not_found";
  /// 审批请求不存在或已终态。
  pub const APPROVAL_NOT_FOUND: &str = "validation.approval_not_found";
  /// 审批通道未装配（非交互形态），无法受理决策。
  pub const APPROVAL_UNAVAILABLE: &str = "approval.not_found";
  /// 请求速率超限（`[server].rate_limit_per_minute`）。
  pub const RATE_LIMITED: &str = "server.rate_limited";
  /// 并发 SSE 连接超限（`[server].max_sse_connections`）。
  pub const SSE_LIMIT: &str = "server.sse_limit";
  /// 服务内部故障。
  pub const INTERNAL: &str = "server.internal";
}

/// 构造 server 域错误（绑定期致命错误共用）。
pub fn config_error(
  code: &'static str,
  message: impl Into<String>,
) -> RiboError {
  RiboError::new("server", code, message)
}

/// 统一错误 envelope。
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct ErrorEnvelope {
  /// 错误体（稳定错误码 + 用户可读消息）。
  pub error: ErrorBody,
}

/// 错误体：响应 JSON 的 `error` 字段。
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct ErrorBody {
  /// 稳定错误码，客户端据此分支处理。
  pub code: String,
  /// 面向用户的短消息（不含模型正文与敏感信息）。
  pub message: String,
}

/// handler 统一错误：状态码 + 稳定错误码 + 用户可读消息。
pub struct ApiError {
  /// HTTP 状态码。
  pub status: StatusCode,
  /// 稳定错误码（[`codes`] 之一）。
  pub code: &'static str,
  /// 面向用户的短消息。
  pub message: String,
}

impl ApiError {
  /// 会话不存在（404 + `session.not_found`）。
  pub fn not_found(key: &str) -> Self {
    Self {
      status: StatusCode::NOT_FOUND,
      code: codes::SESSION_NOT_FOUND,
      message: format!("session not found: {key}"),
    }
  }

  /// 把 Harness 错误映射为服务层状态码与稳定错误码。
  pub fn from_agent_error(err: &RiboError, key: &str) -> Self {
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
      // 快照/回滚的目标不存在、会话无消息等属于请求无法处理的状态，
      // 不是服务内部故障，统一回 400 由客户端修正参数。
      ra_agent::error::CONTEXT_BUILD_ERROR => {
        (StatusCode::BAD_REQUEST, codes::INVALID_REQUEST)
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

impl IntoResponse for ApiError {
  fn into_response(self) -> Response {
    error_response(self.status, self.code, self.message)
  }
}

/// 构造统一错误响应。
pub fn error_response(
  status: StatusCode,
  code: &'static str,
  message: impl Into<String>,
) -> Response {
  (
    status,
    Json(ErrorEnvelope {
      error: ErrorBody {
        code: code.to_string(),
        message: message.into(),
      },
    }),
  )
    .into_response()
}
