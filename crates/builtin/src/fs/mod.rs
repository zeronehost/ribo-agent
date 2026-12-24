//! `builtin.fs` 原生插件：受限沙箱内的文件系统工具族。
//!
//! 十个工具共享宿主注入的 [`FsRoot`] 沙箱根，所有路径在沙箱内解析，
//! 越界即拒绝。

mod constants;
mod copy;
mod edit;
mod glob;
mod grep;
mod ls;
mod mkdir;
mod move_;
mod read;
mod rm;
mod write;

use std::sync::Arc;

use ra_core::error::RiboResult;
use ra_sdk::{NativePlugin, NativePluginContext, NativePluginRegistry};
use ra_tools::{fs::FsRoot, traits::AgentTool};

pub use self::{
  copy::create_copy_tool, edit::create_edit_tool, glob::create_glob_tool,
  grep::create_grep_tool, ls::create_ls_tool, mkdir::create_mkdir_tool,
  move_::create_move_tool, read::create_read_tool, rm::create_rm_tool,
  write::create_write_tool,
};

/// 文件系统工具族插件。
pub struct BuiltinFsPlugin {
  /// 宿主注入的沙箱根。
  root: Arc<FsRoot>,
}

impl BuiltinFsPlugin {
  /// 从宿主上下文构造插件。
  ///
  /// 由装配层保证 `NativePluginContext` 的 `fs_root` 为 `Some`；
  /// 直接以 `None` 构造会 panic（配置错误属于装配缺陷，不作运行时降级）。
  ///
  /// # Panics
  ///
  /// `ctx.fs_root()` 返回 `None` 时 panic。
  ///
  /// # Examples
  ///
  /// ```
  /// use std::{path::Path, sync::Arc};
  ///
  /// use ra_sdk::{NativePlugin, NativePluginContext, NativePluginRegistry};
  /// use ra_builtin_plugins::BuiltinFsPlugin;
  /// use ra_tools::fs::FsRoot;
  ///
  /// let root = FsRoot::new(Path::new("."))?;
  /// let ctx = NativePluginContext::new(Some(Arc::new(root)), None);
  /// let plugin = BuiltinFsPlugin::new(&ctx);
  /// let mut registry = NativePluginRegistry::default();
  /// plugin.register(&mut registry)?;
  /// assert_eq!(registry.len(), 10);
  /// # Ok::<(), ra_core::error::RiboError>(())
  /// ```
  pub fn new(ctx: &NativePluginContext) -> Self {
    let root = Arc::clone(ctx.fs_root().expect("builtin.fs requires fs_root"));
    Self { root }
  }
}

impl NativePlugin for BuiltinFsPlugin {
  fn id(&self) -> &'static str {
    "builtin.fs"
  }

  fn register(&self, registry: &mut NativePluginRegistry) -> RiboResult<()> {
    let tools: Vec<Arc<dyn AgentTool>> = vec![
      create_read_tool(&self.root),
      create_write_tool(&self.root),
      create_edit_tool(&self.root),
      create_ls_tool(&self.root),
      create_glob_tool(&self.root),
      create_grep_tool(&self.root),
      create_mkdir_tool(&self.root),
      create_rm_tool(&self.root),
      create_move_tool(&self.root),
      create_copy_tool(&self.root),
    ];
    for tool in tools {
      registry.add_tool(tool)?;
    }
    Ok(())
  }
}

#[cfg(test)]
mod tests {
  use ra_sdk::NativePluginContext;
  use ra_tools::fs::FsRoot;

  use super::*;
  use crate::test_support::TempRoot;

  /// 场景：以完整上下文构造 fs 插件并登记工具。
  ///
  /// 预期：id 为 `builtin.fs`，工具集恰为 10 个 fs 工具，名称与迁移前一致。
  #[test]
  fn registers_exact_fs_toolset() {
    let tmp = TempRoot::new("builtin-fs-plugin");
    let root = Arc::new(FsRoot::new(tmp.path()).expect("valid temp root"));
    let ctx = NativePluginContext::new(Some(root), None);
    let plugin = BuiltinFsPlugin::new(&ctx);
    assert_eq!(plugin.id(), "builtin.fs");

    let mut registry = NativePluginRegistry::default();
    plugin
      .register(&mut registry)
      .expect("fs tools register cleanly");
    let (tools, hooks) = registry.into_parts();
    assert!(hooks.is_empty());
    let mut names: Vec<&str> =
      tools.iter().map(|t| t.schema().name.as_str()).collect();
    names.sort_unstable();
    assert_eq!(
      names,
      vec![
        "copy", "edit", "glob", "grep", "ls", "mkdir", "move", "read", "rm",
        "write"
      ]
    );
  }

  /// 场景：构造上下文时未提供 `fs_root`。
  ///
  /// 预期：`BuiltinFsPlugin::new` 按文档约定 panic。
  #[test]
  #[should_panic(expected = "builtin.fs requires fs_root")]
  fn panics_when_fs_root_is_missing() {
    let ctx = NativePluginContext::new(None, None);
    let _ = BuiltinFsPlugin::new(&ctx);
  }

  /// 场景：从上下文取到的 `Arc<FsRoot>` 与装配层共享所有权。
  ///
  /// 预期：插件持有的 Arc 与上下文来自同一实例（强计数大于 1）。
  #[test]
  fn shares_fs_root_arc_with_context() {
    let tmp = TempRoot::new("builtin-fs-arc");
    let root = Arc::new(FsRoot::new(tmp.path()).expect("valid temp root"));
    let ctx = NativePluginContext::new(Some(Arc::clone(&root)), None);
    let plugin = BuiltinFsPlugin::new(&ctx);
    assert!(Arc::ptr_eq(&root, &plugin.root));
  }
}
