//! `builtin.core` 原生插件：无沙箱依赖的基础工具。

mod calculator;
#[cfg(debug_assertions)]
mod echo;
mod time;

pub use self::calculator::create_calculator_tool;
#[cfg(debug_assertions)]
pub use self::echo::create_echo_tool;

use std::sync::Arc;

use ra_core::error::RiboResult;
use ra_sdk::{NativePlugin, NativePluginContext, NativePluginRegistry};
use ra_tools::traits::AgentTool;

/// 基础工具插件：`calculator`、`current_time`，debug 构建另有 `echo`。
pub struct BuiltinCorePlugin;

impl BuiltinCorePlugin {
  /// 从宿主上下文构造插件（接口与其余内置插件统一，无需宿主能力）。
  ///
  /// # Examples
  ///
  /// ```
  /// use ra_builtin_plugins::BuiltinCorePlugin;
  /// use ra_sdk::NativePluginContext;
  ///
  /// let ctx = NativePluginContext::new(None, None);
  /// let _plugin = BuiltinCorePlugin::new(&ctx);
  /// ```
  pub fn new(_ctx: &NativePluginContext) -> Self {
    Self
  }
}

impl NativePlugin for BuiltinCorePlugin {
  fn id(&self) -> &'static str {
    "builtin.core"
  }

  fn register(&self, registry: &mut NativePluginRegistry) -> RiboResult<()> {
    let tools: Vec<Arc<dyn AgentTool>> = vec![
      #[cfg(debug_assertions)]
      create_echo_tool(),
      create_calculator_tool(),
      time::create_current_time_tool(),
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

  use super::*;

  /// 场景：从空上下文构造 core 插件并登记工具。
  ///
  /// 预期：id 为 `builtin.core`；工具集按构建配置包含或不含 `echo`。
  #[test]
  fn registers_exact_core_toolset() {
    let ctx = NativePluginContext::new(None, None);
    let plugin = BuiltinCorePlugin::new(&ctx);
    assert_eq!(plugin.id(), "builtin.core");

    let mut registry = NativePluginRegistry::default();
    plugin
      .register(&mut registry)
      .expect("core tools register cleanly");
    let (tools, hooks) = registry.into_parts();
    assert!(hooks.is_empty());
    let mut names: Vec<&str> =
      tools.iter().map(|t| t.schema().name.as_str()).collect();
    names.sort_unstable();

    let mut expected = vec!["calculator", "current_time"];
    #[cfg(debug_assertions)]
    expected.push("echo");
    expected.sort_unstable();
    assert_eq!(names, expected);
  }
}
