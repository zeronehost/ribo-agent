//! WASM 组件模型宿主层。
//!
//! 模块职责：
//!
//! - [`bindings`]：WIT 生成的 `Plugin` 绑定与类型；
//! - [`convert`]：WIT ↔ 宿主类型转换（含信任链钳制）；
//! - [`host`]：四个能力接口 + tool marker 的 Host trait 实现；
//! - [`plugin`]：组件 Linker 构建。
//!
//! 加载 / 执行主链路在 `wasm::host` 与 `wasm::runtime`：
//! `load_inner` 用本模块的 Linker + bindings 在加载期调
//! `plugin-id` / `list-tools`，`run_tool` 每次新建 Store 调 `execute`。

pub mod bindings;
pub mod convert;
pub mod host;
pub mod plugin;
