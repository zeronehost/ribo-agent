//! `ra-tools`：工具调用 crate。
//!
//! 提供从工具声明到执行记账的完整链路：
//!
//! 1. **声明**：[`traits::AgentTool`] trait 约定工具的 schema、展示名、
//!    执行模式与执行入口；
//! 2. **注册**：[`registry::ToolRegistry`] 维护并发安全的工具表；
//! 3. **编排**：[`manager::ToolManager`] 在注册表之上叠加入参 JSON Schema
//!    校验缓存与整体熔断（复用 [`ra_core::circuit`]）；
//! 4. **执行上下文**：[`context::ToolContext`] 携带取消信号与流式输出回调；
//! 5. **受控能力**：[`fs::FsRoot`] 提供路径解析与越界防护，
//!    [`skill::SkillIndex`] 提供技能正文的内存索引。内置工具本身由
//!    `ra-builtin-plugins` 以原生插件形态提供。
//!
//! 错误码统一以 `tool.*` 为前缀（见 [`error`]）。
//!
//! # Examples
//!
//! ```
//! use std::sync::Arc;
//!
//! use ra_tools::manager::ToolManager;
//! # use async_trait::async_trait;
//! # use ra_core::{error::RiboResult, message::ToolSchema};
//! # use ra_tools::{context::ToolContext, traits::AgentTool, types::ToolExecutionResult};
//! # struct EchoTool;
//! # #[async_trait]
//! # impl AgentTool for EchoTool {
//! #   fn schema(&self) -> &ToolSchema {
//! #     static SCHEMA: std::sync::OnceLock<ToolSchema> = std::sync::OnceLock::new();
//! #     SCHEMA.get_or_init(|| ToolSchema { name: "echo".into(), description: String::new(), input_schema: ra_core::message::Schema(serde_json::json!({"type": "object"})), constrained_sampling: None })
//! #   }
//! #   fn label(&self) -> &str { "Echo" }
//! #   async fn execute(&self, _id: &str, _args: serde_json::Value, _ctx: &ToolContext) -> RiboResult<ToolExecutionResult> {
//! #     Ok(ToolExecutionResult::default())
//! #   }
//! # }
//!
//! let manager = ToolManager::new();
//! manager.register(Arc::new(EchoTool))?;
//! for schema in manager.get_tool_schemas() {
//!   println!("{}: {}", schema.name, schema.description);
//! }
//! # Ok::<(), ra_core::error::RiboError>(())
//! ```

pub mod approval;
pub mod context;
pub mod error;
pub mod fs;
pub mod hook;
pub mod manager;
pub mod output_limit;
pub mod registry;
pub mod schema;
pub mod skill;
pub mod traits;
pub mod types;
