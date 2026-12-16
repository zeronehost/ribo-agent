//! 路由表、服务运行态与启动入口。

use std::sync::Arc;

use axum::{Router, middleware, routing::get, routing::post};
use ra_core::error::RiboError;
use ra_harness::Harness;
use tokio::sync::Semaphore;

use crate::{
  approval::HttpApprovalRouter,
  config::ServerConfig,
  error::config_error,
  handlers::{
    get_events, get_messages, get_session_model, get_snapshots, get_usage,
    list_sessions, post_approval, post_message, post_rollback, post_snapshot,
    post_steer, set_session_model, stop_session,
  },
  openapi::{docs_page, openapi_json},
  rate_limit::{RateLimiter, rate_limit_middleware},
};

/// 服务运行态：Harness 句柄 + 配置 + 防护上限 + 审批路由（可选）。
#[derive(Clone)]
pub struct ServerState {
  pub(crate) harness: Arc<Harness>,
  pub(crate) config: Arc<ServerConfig>,
  /// 全局限流器（`None` = 未配置速率限制，直通）。
  pub(crate) rate_limiter: Option<Arc<RateLimiter>>,
  /// 并发 SSE 连接信号量（`None` = 未配置上限）。
  pub(crate) sse_permits: Option<Arc<Semaphore>>,
  /// HTTP 审批路由（装配层在服务模式启用审批时注入；`None` = 审批
  /// 通道未装配，审批端点统一回 `approval.not_found`）。
  pub(crate) approval: Option<HttpApprovalRouter>,
}

impl ServerState {
  /// 构造服务状态（供入口装配与集成测试共用）。
  pub fn new(harness: Arc<Harness>, config: ServerConfig) -> Self {
    let rate_limiter = config
      .limits
      .rate_limit_per_minute
      .map(|limit| Arc::new(RateLimiter::per_minute(limit)));
    let sse_permits = config
      .limits
      .max_sse_connections
      .map(|max| Arc::new(Semaphore::new(max)));
    Self {
      harness,
      config: Arc::new(config),
      rate_limiter,
      sse_permits,
      approval: None,
    }
  }

  /// 注入 HTTP 审批路由（builder 风格，消费并返回自身）。
  pub fn with_approval_router(mut self, approval: HttpApprovalRouter) -> Self {
    self.approval = Some(approval);
    self
  }
}

/// 构造服务状态。
pub fn server_state(
  harness: Arc<Harness>,
  config: ServerConfig,
) -> ServerState {
  ServerState::new(harness, config)
}

/// 构造路由表（供集成测试直接注入 State）。
///
/// 限流中间件挂在最外层覆盖全部路由（含鉴权失败与文档路由）：
/// 计数先于鉴权，无效 token 无法绕过配额；未配置速率限制时直通。
pub fn router(state: ServerState) -> Router {
  Router::new()
    .route("/v1/sessions", get(list_sessions))
    .route(
      "/v1/sessions/{key}/messages",
      get(get_messages).post(post_message),
    )
    .route("/v1/sessions/{key}/events", get(get_events))
    .route("/v1/sessions/{key}/stop", post(stop_session))
    .route(
      "/v1/sessions/{key}/model",
      get(get_session_model).post(set_session_model),
    )
    .route("/v1/sessions/{key}/snapshot", post(post_snapshot))
    .route("/v1/sessions/{key}/snapshots", get(get_snapshots))
    .route("/v1/sessions/{key}/rollback", post(post_rollback))
    .route("/v1/sessions/{key}/usage", get(get_usage))
    .route("/v1/sessions/{key}/steer", post(post_steer))
    .route(
      "/v1/sessions/{key}/approvals/{request_id}",
      post(post_approval),
    )
    // OpenAPI：规格 JSON 与 API 参考页。不含用户数据，公开路由。
    .route("/api-docs/openapi.json", get(openapi_json))
    .route("/docs", get(docs_page))
    .layer(middleware::from_fn_with_state(
      state.clone(),
      rate_limit_middleware,
    ))
    .with_state(state)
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
  serve_state(server_state(harness, config)).await
}

/// 以预构建的服务状态启动 HTTP 服务（审批路由已注入的装配形态）。
///
/// # Errors
///
/// 端口绑定失败返回 `server.bind_failed`。
pub async fn serve_state(state: ServerState) -> Result<(), RiboError> {
  let bind = state.config.bind;
  let listener = tokio::net::TcpListener::bind(bind).await.map_err(|err| {
    config_error("server.bind_failed", format!("bind {bind} failed: {err}"))
  })?;
  let address = listener.local_addr().map_err(|err| {
    config_error(
      "server.bind_failed",
      format!("read bound address failed: {err}"),
    )
  })?;
  println!("HTTP server listening on http://{address}");
  tracing::info!(address = %address, "http server listening");
  axum::serve(listener, router(state))
    .await
    .map_err(|err| config_error("server.serve_failed", err.to_string()))
}
