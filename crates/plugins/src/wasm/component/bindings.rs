//! 宿主侧 WASM 组件绑定：由 `bindgen!` 生成。
//!
//! `bindgen!` 在编译期消费 WIT 契约，生成：
//!
//! - `Plugin`：`ribo:plugin@1.0.0` world 的绑定结构（`instantiate` /
//!   `add_to_linker` / `call_plugin_id` / `call_list_tools` / `call_execute`）；
//! - `ribo::plugin::<iface>::Host`：四个能力接口 + `tool` 类型接口
//!   （后者是空 marker trait）的宿主实现契约，见 [`super::host`]；
//! - `ribo::plugin::tool::{ToolManifest, ToolOutcome, ToolError}` 等 WIT
//!   类型的 Rust 映射，见 [`super::convert`]。
//!
//! 本文件不重复声明任何接口形状；版本不符 / 接口缺失由 `bindgen!`
//! 的类型检查在 `instantiate` 期拒绝。

// bindgen! 展开的绑定项是生成代码，无法逐项补文档注释；missing_docs
// 只在临时严格扫描时全局开启，本 allow 仅作用于本生成模块。
#![allow(missing_docs)]

wasmtime::component::bindgen!("plugin" in "../../wit/plugin.wit");
