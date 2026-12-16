//! HTTP 服务模式：多用户会话隔离与事件流。
//!
//! 复用 [`ra_harness::Harness`] 门面驱动完整会话，服务层只负责鉴权、
//! 会话键命名空间隔离与 SSE 事件转发，不绕开网关、不新增文件操作面。
//! 本文件只做模块声明与出口；实现按职责分文件：
//!
//! - [`config`]：服务配置（bind / tokens / 防护上限 / SSE 断开语义）
//! - [`auth`]：Bearer 鉴权与摘要查表
//! - [`validation`]：会话键校验与 `{actor}/{key}` 命名空间
//! - [`error`]：统一错误 envelope 与稳定错误码
//! - [`payload`]：请求体 / 查询参数模型（OpenAPI schema 来源）
//! - [`response`]：200 成功响应体模型（OpenAPI schema 来源）
//! - [`rate_limit`]：全局固定窗口限流（中间件）
//! - [`approval`]：HTTP 审批路由（通知经会话事件中心广播、决策经审批端点）
//! - [`handlers`]：各路由 handler（含 utoipa 路径注解）
//! - [`sse`]：broadcast 订阅 → SSE 帧桥接（事件流内合并审批通知帧）
//! - [`routes`]：路由表、服务运行态与启动入口
//! - [`openapi`]：OpenAPI 规格汇总与 `/api-docs`、`/docs` 端点
//!
//! # 隔离模型
//!
//! 请求里的会话键是「用户命名空间内的逻辑键」，落盘键为 `{actor}/{key}`。
//! 所有读写在 handler 内先完成前缀拼接；跨用户的同名逻辑键映射不到对方
//! 的落盘键，一律 404，不泄露会话存在性。事件流走 Harness 的 per-session
//! 订阅，订阅方拿到的只有本会话事件。

pub mod approval;
pub mod auth;
pub mod config;
pub mod error;
pub mod handlers;
pub mod openapi;
pub mod payload;
pub mod rate_limit;
pub mod response;
pub mod routes;
pub mod sse;
pub mod validation;

pub use approval::HttpApprovalRouter;
pub use config::{ServerConfig, ServerLimits};
pub use openapi::ApiDoc;
pub use routes::{ServerState, router, serve, serve_state, server_state};
pub use validation::MAX_KEY_LEN;
