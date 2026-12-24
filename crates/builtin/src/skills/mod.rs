//! `builtin.skills` 原生插件：按名读取装配期技能索引的工具。

mod skill_read;

use std::sync::Arc;

use ra_core::error::RiboResult;
use ra_sdk::{NativePlugin, NativePluginContext, NativePluginRegistry};
use ra_tools::skill::SkillIndex;

/// 技能读取插件：持有宿主注入的只读技能索引快照。
pub struct BuiltinSkillsPlugin {
  /// 装配期构造的技能索引。
  index: Arc<SkillIndex>,
}

impl BuiltinSkillsPlugin {
  /// 从宿主上下文构造插件。
  ///
  /// 由装配层保证 `NativePluginContext` 的 `skill_index` 为 `Some`；
  /// 直接以 `None` 构造会 panic（空技能集仍传 `Some(SkillIndex::new())`，
  /// 使 `skill_read` 工具存在而执行报 `skill_not_found`）。
  ///
  /// # Panics
  ///
  /// `ctx.skill_index()` 返回 `None` 时 panic。
  ///
  /// # Examples
  ///
  /// ```
  /// use std::sync::Arc;
  ///
  /// use ra_builtin_plugins::BuiltinSkillsPlugin;
  /// use ra_sdk::NativePluginContext;
  /// use ra_tools::skill::SkillIndex;
  ///
  /// let ctx = NativePluginContext::new(None, Some(Arc::new(SkillIndex::new())));
  /// let _plugin = BuiltinSkillsPlugin::new(&ctx);
  /// ```
  pub fn new(ctx: &NativePluginContext) -> Self {
    let index = Arc::clone(
      ctx
        .skill_index()
        .expect("builtin.skills requires skill_index"),
    );
    Self { index }
  }
}

impl NativePlugin for BuiltinSkillsPlugin {
  fn id(&self) -> &'static str {
    "builtin.skills"
  }

  fn register(&self, registry: &mut NativePluginRegistry) -> RiboResult<()> {
    registry
      .add_tool(skill_read::create_skill_read_tool(Arc::clone(&self.index)))
  }
}

#[cfg(test)]
mod tests {
  use ra_sdk::NativePluginContext;

  use super::*;

  /// 场景：以空技能索引构造插件并登记工具。
  ///
  /// 预期：`skill_read` 工具仍注册，空技能集语义不变。
  #[test]
  fn registers_skill_read_even_with_empty_index() {
    let ctx = NativePluginContext::new(None, Some(Arc::new(SkillIndex::new())));
    let plugin = BuiltinSkillsPlugin::new(&ctx);
    assert_eq!(plugin.id(), "builtin.skills");

    let mut registry = NativePluginRegistry::default();
    plugin
      .register(&mut registry)
      .expect("skill tool registers cleanly");
    let (tools, hooks) = registry.into_parts();
    assert!(hooks.is_empty());
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].schema().name, "skill_read");
  }

  /// 场景：构造上下文时未提供 `skill_index`。
  ///
  /// 预期：`BuiltinSkillsPlugin::new` 按文档约定 panic。
  #[test]
  #[should_panic(expected = "builtin.skills requires skill_index")]
  fn panics_when_skill_index_is_missing() {
    let ctx = NativePluginContext::new(None, None);
    let _ = BuiltinSkillsPlugin::new(&ctx);
  }

  /// 场景：从上下文取到的 `Arc<SkillIndex>` 与装配层共享所有权。
  ///
  /// 预期：插件持有的 Arc 与上下文来自同一实例。
  #[test]
  fn shares_skill_index_arc_with_context() {
    let index = Arc::new(SkillIndex::new());
    let ctx = NativePluginContext::new(None, Some(Arc::clone(&index)));
    let plugin = BuiltinSkillsPlugin::new(&ctx);
    assert!(Arc::ptr_eq(&index, &plugin.index));
  }
}
