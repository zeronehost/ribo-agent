//! OpenAPI 规格：utoipa 编译期生成，`/api-docs/openapi.json` 暴露。
//!
//! 路径注解在 [`crate::handlers`] 各 handler 上，请求 schema 在
//! [`crate::payload`]、成功响应 schema 在 [`crate::response`]、错误 schema
//! 在 [`crate::error`]；本模块只做汇总与端点。

use axum::{
  Json,
  http::header,
  response::{IntoResponse, Response},
};
use utoipa::OpenApi;

/// API 规格汇总（宿主可复用 [`ApiDoc::openapi`] 自行暴露或导出）。
#[derive(OpenApi)]
#[openapi(
  info(
    title = "ribo HTTP API",
    version = env!("CARGO_PKG_VERSION"),
    description = "多用户会话隔离的 HTTP 服务模式：驱动完整回合、读取历史、订阅事件流、停止运行、运行时切模型、命名快照与回滚、用量查询、挂起运行消息注入。所有会话路由需 `Authorization: Bearer <token>` 鉴权；token → 用户映射见服务配置 `[server.tokens]`。",
    contact(name = "ribo-agent")
  ),
  paths(
    crate::handlers::message_and_events::list_sessions,
    crate::handlers::message_and_events::post_message,
    crate::handlers::message_and_events::get_messages,
    crate::handlers::message_and_events::get_events,
    crate::handlers::session_mutations::stop_session,
    crate::handlers::session_mutations::set_session_model,
    crate::handlers::usage_and_steer::get_session_model,
    crate::handlers::session_mutations::post_snapshot,
    crate::handlers::session_mutations::get_snapshots,
    crate::handlers::session_mutations::post_rollback,
    crate::handlers::session_mutations::get_usage,
    crate::handlers::usage_and_steer::post_steer,
    crate::handlers::session_mutations::post_approval,
  ),
  components(schemas(
    crate::payload::MessageBody,
    crate::payload::ModelBody,
    crate::payload::SnapshotBody,
    crate::payload::RollbackBody,
    crate::payload::SteerBody,
    crate::payload::ApprovalBody,
    crate::payload::ApprovalGrantBody,
    crate::response::MessageView,
    crate::response::StoppedResponse,
    crate::response::ModelSwitchResponse,
    crate::response::SessionModelResponse,
    crate::response::DecisionResponse,
    crate::response::SnapshotSavedResponse,
    crate::response::SnapshotEntry,
    crate::response::RollbackResponse,
    crate::response::UsageView,
    crate::response::UsageCostView,
    crate::response::ToolUsageView,
    crate::response::SessionUsageView,
    crate::response::SteeredResponse,
    crate::error::ErrorEnvelope,
    crate::error::ErrorBody,
  ))
)]
pub struct ApiDoc;

/// GET /api-docs/openapi.json：返回 OpenAPI 3.1 规格 JSON。
///
/// 公开路由：规格只描述 API 形态，不含用户数据；会话数据端点
/// 仍全部经 Bearer 鉴权。
pub async fn openapi_json() -> Json<utoipa::openapi::OpenApi> {
  Json(ApiDoc::openapi())
}

/// GET /docs：API 参考页（Scalar 渲染 `/api-docs/openapi.json`）。
///
/// 页面从公共 CDN 加载渲染器；仅需要机读规格时直接取
/// `/api-docs/openapi.json`。
pub async fn docs_page() -> Response {
  (
    [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
    DOCS_HTML,
  )
    .into_response()
}

/// Scalar 单页模板：数据源指向本服务的 openapi.json。
const DOCS_HTML: &str = r#"<!doctype html>
<html>
  <head>
    <title>ribo HTTP API Reference</title>
    <meta charset="utf-8" />
    <meta name="viewport" content="width=device-width, initial-scale=1" />
  </head>
  <body>
    <script
      id="api-reference"
      data-url="/api-docs/openapi.json"
      data-configuration='{"showDeveloperTools":"never"}'
    ></script>
    <script src="https://cdn.jsdelivr.net/npm/@scalar/api-reference"></script>
  </body>
</html>"#;
