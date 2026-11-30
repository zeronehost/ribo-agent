//! WASM 宿主层（组件-only）。
//!
//! 模块职责：
//!
//! - [`runtime`]：`PluginRuntime` 进程级单例（Engine + 唯一 epoch ticker +
//!   `CompiledCache`）、`HostState` / `HostStateSnapshot`、`run_tool` 组件
//!   执行引擎与取消 / 错误分类机制；
//! - [`component`]：WIT 组件模型宿主层（bindings / convert / host / plugin）；
//! - [`hostfns`]：可复用的能力判定逻辑（限流 / HTTP 三层 SSRF 守卫 / 客户端
//!   构建）——组件 Host impl 在 `component::host` 中消费这些判定；
//! - [`storage`]：插件级进程内 storage（DoS 边界常量所在）；
//! - [`host`]：`WasmPluginHost`（加载组件为 `Plugin`）与 `WasmPlugin`（Stateless
//!   Store + config args 信封）。
//!
//! 宿主侧载 manifest 的 JSON 解析在 `component::convert`。

pub mod component;
pub mod host;
pub mod hostfns;
pub mod runtime;
pub mod storage;

#[cfg(test)]
mod tests;
