//! 路由表、服务运行态与启动入口。

use std::sync::Arc;

use axum::{Router, routing::get, routing::post};
use ra_core::error::RiboError;
use ra_harness::Harness;

use crate::{
  config::ServerConfig,
  error::config_error,
  handlers::{
    get_events, get_messages, list_sessions, post_message, set_session_model,
    stop_session,
  },
  openapi::{docs_page, openapi_json},
};

/// 服务运行态：Harness 句柄 + 配置。
#[derive(Clone)]
pub struct ServerState {
  pub(crate) harness: Arc<Harness>,
  pub(crate) config: Arc<ServerConfig>,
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
    // OpenAPI：规格 JSON 与 API 参考页。不含用户数据，公开路由。
    .route("/api-docs/openapi.json", get(openapi_json))
    .route("/docs", get(docs_page))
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
