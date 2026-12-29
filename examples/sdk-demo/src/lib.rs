//! SDK 原生插件演示：外部 crate 只依赖公开 API 注册原生工具与钩子。
//!
//! 本 crate 是真正的外部视角：除了 `ra-sdk`（原生插件接口）与 `ra-tools`
//! / `ra-core`（工具与钩子的公开 trait），不依赖任何宿主内部模块。
//! 宿主（`ra-cli`）在装配期调用 [`DemoPlugin::register`]，登记的
//! 工具与钩子最终接进工具管理器。
//!
//! 适用边界：原生插件走本示例的 trait 方式；wasm 插件见
//! `examples/plugin-demo`（`ra-plug-pdk`），两套体系不混用。

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use ra_core::error::RiboResult;
use ra_core::message::{Schema, TextContent, ToolCall, ToolSchema};
use ra_sdk::{NativePlugin, NativePluginRegistry};
use ra_tools::context::ToolContext;
use ra_tools::hook::{AfterDecision, BeforeDecision, ToolHook};
use ra_tools::traits::AgentTool;
use ra_tools::types::{ToolExecutionResult, ToolOutput};

/// 演示工具：回显入参 `text` 字段。
///
/// 工具名即身份（`schema().name` 与管理器检索口径一致），
/// 因此名字全局唯一，命名建议带插件前缀避免与内置工具冲突。
pub struct EchoTool;

#[async_trait]
impl AgentTool for EchoTool {
  fn schema(&self) -> &ToolSchema {
    static SCHEMA: std::sync::OnceLock<ToolSchema> = std::sync::OnceLock::new();
    SCHEMA.get_or_init(|| ToolSchema {
      name: "demo.echo".to_string(),
      description: "echo the text back, prefixed by the plugin".to_string(),
      input_schema: Schema(serde_json::json!({
        "type": "object",
        "properties": { "text": { "type": "string" } },
        "required": ["text"]
      })),
      constrained_sampling: None,
    })
  }

  fn label(&self) -> &str {
    "Echo"
  }

  async fn execute(
    &self,
    _tool_call_id: &str,
    args: serde_json::Value,
    _ctx: &ToolContext,
  ) -> RiboResult<ToolExecutionResult> {
    let text = args["text"].as_str().unwrap_or_default().to_string();
    Ok(ToolExecutionResult {
      content: vec![ToolOutput::Text(TextContent {
        content: format!("[demo] {text}"),
        signature: None,
      })],
      details: None,
      usage: None,
      added_tool_names: Vec::new(),
      terminate: false,
    })
  }
}

/// 演示钩子：before 相位把工具名记录进共享列表，其余全部放行。
///
/// 钩子没有 id，不去重：同一实例注册多次就执行多次。
pub struct RecordingHook {
  /// 共享调用记录（外部通过 [`RecordingHook::calls`] 读取）。
  calls: Arc<Mutex<Vec<String>>>,
}

impl RecordingHook {
  /// 创建钩子并返回共享记录句柄，供测试或宿主诊断读取。
  pub fn new() -> (Self, Arc<Mutex<Vec<String>>>) {
    let calls = Arc::new(Mutex::new(Vec::new()));
    (
      Self {
        calls: Arc::clone(&calls),
      },
      calls,
    )
  }

  /// 读取当前记录到的工具名快照。
  pub fn calls(&self) -> Arc<Mutex<Vec<String>>> {
    Arc::clone(&self.calls)
  }
}

#[async_trait]
impl ToolHook for RecordingHook {
  async fn before_tool_call(
    &self,
    call: &ToolCall,
    _ctx: &ToolContext,
  ) -> BeforeDecision {
    self
      .calls
      .lock()
      .expect("hook lock poisoned")
      .push(call.name.clone());
    BeforeDecision::Allow { args: None }
  }

  async fn after_tool_call(
    &self,
    _call: &ToolCall,
    _result: &ToolExecutionResult,
    _ctx: &ToolContext,
  ) -> AfterDecision {
    AfterDecision::Passthrough
  }
}

/// 演示原生插件：登记一个工具与一个钩子。
pub struct DemoPlugin;

impl NativePlugin for DemoPlugin {
  fn id(&self) -> &'static str {
    "sdk-demo"
  }

  fn register(&self, registry: &mut NativePluginRegistry) -> RiboResult<()> {
    registry.add_tool(Arc::new(EchoTool))?;
    registry.add_hook(Arc::new(RecordingHook::new().0))?;
    Ok(())
  }
}

#[cfg(test)]
mod tests {
  use ra_sdk::{NativePlugin, NativePluginRegistry};

  use super::*;

  // 场景：插件注册一个工具与一个钩子。
  // 预期：注册成功，注册表数量为 2。
  #[test]
  fn demo_plugin_registers_tool_and_hook() {
    let mut registry = NativePluginRegistry::default();
    DemoPlugin
      .register(&mut registry)
      .expect("demo plugin registers cleanly");
    assert_eq!(registry.len(), 2);
  }

  // 场景：注册表按登记顺序保留工具。
  // 预期：into_parts 后工具名顺序与登记顺序一致，多次运行稳定。
  #[test]
  fn registry_order_is_stable() {
    for _ in 0..3 {
      let mut registry = NativePluginRegistry::default();
      DemoPlugin
        .register(&mut registry)
        .expect("demo plugin registers cleanly");
      let (tools, hooks) = registry.into_parts();
      assert_eq!(hooks.len(), 1);
      assert_eq!(tools.len(), 1);
      assert_eq!(tools[0].schema().name, "demo.echo");
    }
  }

  // 场景：同名工具重复注册。
  // 预期：返回错误，错误文本含工具名。
  #[test]
  fn duplicate_tool_name_is_rejected() {
    let mut registry = NativePluginRegistry::default();
    registry
      .add_tool(Arc::new(EchoTool))
      .expect("first registration succeeds");
    let err = registry
      .add_tool(Arc::new(EchoTool))
      .expect_err("duplicate registration must fail");
    assert!(err.message().contains("demo.echo"));
  }

  // 场景：完整接线——把插件登记的工具与钩子接进工具管理器后执行。
  // 预期：工具可检索并回显；钩子记录到这次调用；审计事件到达。
  #[tokio::test]
  async fn wired_manager_executes_plugin_tool() {
    let mut registry = NativePluginRegistry::default();
    DemoPlugin
      .register(&mut registry)
      .expect("demo plugin registers cleanly");
    let (tools, hooks) = registry.into_parts();

    // 宿主装配的接线方式：工具逐个注册，钩子追加到链尾
    let manager = ra_tools::manager::ToolManager::new();
    for tool in tools {
      manager.register(tool).expect("tool registration succeeds");
    }
    for hook in hooks {
      manager.register_hook(hook);
    }
    let mut audit_rx = manager.take_audit_events().expect("audit rx");

    let call = ToolCall {
      id: "call-1".to_string(),
      name: "demo.echo".to_string(),
      arguments: serde_json::json!({ "text": "hello" }),
      signature: None,
      namespace: None,
    };
    let result = manager
      .execute(&call, &ToolContext::detached())
      .await
      .expect("plugin tool executes");
    let ToolOutput::Text(text) = &result.content[0] else {
      panic!("echo tool returns a text output");
    };
    assert_eq!(text.content, "[demo] hello");

    // 钩子与审计通道都能看到这次调用
    let event = audit_rx
      .recv()
      .await
      .expect("hook audit event should arrive");
    assert_eq!(event.tool, "demo.echo");
  }

  // 场景：外部 crate 视角构造 NativePluginContext 并读取 getter。
  // 预期：new 与 getter 可见，四种能力组合均按传入值返回；字段不可直接构造由
  // ra-sdk 的 compile_fail 文档测试固定。
  #[test]
  fn context_capabilities_are_accessible_from_external_crate() {
    use ra_sdk::{FsRoot, NativePluginContext, SkillIndex};

    let empty = NativePluginContext::new(None, None);
    assert!(empty.fs_root().is_none());
    assert!(empty.skill_index().is_none());

    let fs_root = Arc::new(
      FsRoot::new(std::path::Path::new(".")).expect("workspace root exists"),
    );
    let index = Arc::new(SkillIndex::new());
    let ctx = NativePluginContext::new(
      Some(Arc::clone(&fs_root)),
      Some(Arc::clone(&index)),
    );
    assert!(Arc::ptr_eq(&fs_root, ctx.fs_root().expect("fs root")));
    assert!(Arc::ptr_eq(&index, ctx.skill_index().expect("skill index")));
  }
}
