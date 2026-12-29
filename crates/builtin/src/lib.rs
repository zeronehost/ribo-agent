//! 宿主内置原生插件：按域拆为 `builtin.core` / `builtin.fs` / `builtin.skills`。
//!
//! 三个插件都由 `ra-cli` 装配层用 [`ra_sdk::NativePluginContext`] 构造，
//! 经 [`ra_sdk::NativePluginRegistry`] 登记工具后接进 `ToolManager`；
//! 与外置原生插件共用同一注册链，不持有 `ToolManager` / `Harness` 等运行时对象。

pub mod core;
pub mod fs;
pub mod skills;

#[cfg(test)]
pub(crate) mod test_support;

pub use self::{
  core::BuiltinCorePlugin, fs::BuiltinFsPlugin, skills::BuiltinSkillsPlugin,
};
