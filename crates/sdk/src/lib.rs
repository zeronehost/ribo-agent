//! 宿主侧原生扩展 SDK：装配期声明式注册工具与钩子。
//!
//! 外部 crate 只依赖本 crate 与 `ra-tools` 的公开 trait，即可为宿主
//! 提供原生工具与决策钩子；注册发生在宿主装配层（`ra-cli` 的装配
//! 入口），不需要改宿主内部模块。适用边界：原生扩展编译进宿主进程，
//! 走本 crate 的普通 trait；wasm 插件面向 guest 侧组件 ABI（见
//! `ra-plug-pdk`），两套体系不合并、不混用。
//!
//! # Examples
//!
//! 实现一个扩展并注册工具与钩子：
//!
//! ```
//! use std::sync::Arc;
//!
//! use async_trait::async_trait;
//! use ra_core::error::RiboResult;
//! use ra_core::message::{ToolCall, ToolSchema, Schema};
//! use ra_sdk::{Extension, ExtensionRegistry};
//! use ra_tools::context::ToolContext;
//! use ra_tools::hook::{AfterDecision, BeforeDecision, ToolHook};
//! use ra_tools::traits::AgentTool;
//! use ra_tools::types::{ToolExecutionResult, ToolOutput};
//!
//! // 一个回显工具：把入参里的 text 原样返回
//! struct EchoTool;
//!
//! #[async_trait]
//! impl AgentTool for EchoTool {
//!   fn schema(&self) -> &ToolSchema {
//!     static SCHEMA: std::sync::OnceLock<ToolSchema> = std::sync::OnceLock::new();
//!     SCHEMA.get_or_init(|| ToolSchema {
//!       name: "demo.echo".to_string(),
//!       description: "echo the given text".to_string(),
//!       input_schema: Schema(serde_json::json!({
//!         "type": "object",
//!         "properties": { "text": { "type": "string" } },
//!         "required": ["text"]
//!       })),
//!       constrained_sampling: None,
//!     })
//!   }
//!
//!   fn label(&self) -> &str {
//!     "Echo"
//!   }
//!
//!   async fn execute(
//!     &self,
//!     _tool_call_id: &str,
//!     args: serde_json::Value,
//!     _ctx: &ToolContext,
//!   ) -> RiboResult<ToolExecutionResult> {
//!     let text = args["text"].as_str().unwrap_or_default().to_string();
//!     Ok(ToolExecutionResult {
//!       content: vec![ToolOutput::Text(ra_core::message::TextContent {
//!         content: text,
//!         signature: None,
//!       })],
//!       details: None,
//!       usage: None,
//!       added_tool_names: Vec::new(),
//!       terminate: false,
//!     })
//!   }
//! }
//!
//! // 一个空操作钩子：只参与链路，不做决策干预
//! struct NoopHook;
//!
//! #[async_trait]
//! impl ToolHook for NoopHook {
//!   async fn before_tool_call(
//!     &self,
//!     _call: &ToolCall,
//!     _ctx: &ToolContext,
//!   ) -> BeforeDecision {
//!     BeforeDecision::Allow { args: None }
//!   }
//!
//!   async fn after_tool_call(
//!     &self,
//!     _call: &ToolCall,
//!     _result: &ToolExecutionResult,
//!     _ctx: &ToolContext,
//!   ) -> AfterDecision {
//!     AfterDecision::Passthrough
//!   }
//! }
//!
//! // 扩展本体：装配期被宿主调用一次
//! struct DemoExtension;
//!
//! impl Extension for DemoExtension {
//!   fn id(&self) -> &'static str {
//!     "demo"
//!   }
//!
//!   fn register(&self, registry: &mut ExtensionRegistry) -> RiboResult<()> {
//!     registry.add_tool(Arc::new(EchoTool))?;
//!     registry.add_hook(Arc::new(NoopHook))?;
//!     Ok(())
//!   }
//! }
//!
//! let mut registry = ExtensionRegistry::default();
//! DemoExtension.register(&mut registry).expect("extension registers cleanly");
//! assert_eq!(registry.len(), 2);
//! ```

use std::sync::Arc;

use ra_core::error::{RiboError, RiboResult};
use ra_tools::hook::ToolHook;
use ra_tools::traits::AgentTool;

/// 本 crate 产生的错误统一归属的领域。
const DOMAIN: &str = "sdk";

/// 同名工具重复注册的错误码。
const CODE_DUPLICATE_TOOL: &str = "duplicate_tool";

/// 宿主侧原生扩展：装配期一次性登记本扩展提供的工具与钩子。
///
/// 实现方持有自身 immutable 状态，`register` 在装配期被宿主调用
/// 恰好一次；运行期不会再触发注册。工具与钩子通过
/// [`ExtensionRegistry`] 登记，宿主最终把它们接进工具管理器。
///
/// 错误语义：`register` 返回 `Err` 表示扩展自身装配失败，宿主按
/// 启动致命处理，错误会带上 [`Extension::id`] 归因；工具与钩子的
/// 登记错误经 `?` 透传即可，不要吞掉。
pub trait Extension: Send + Sync {
  /// 扩展唯一标识，用于日志与错误归因。
  ///
  /// 同一宿主进程内应保持唯一；重复标识不拦截，但会让错误归属
  /// 无法区分，实现方应避免。
  fn id(&self) -> &'static str;

  /// 向注册表登记本扩展提供的工具与钩子。
  ///
  /// # Errors
  ///
  /// 工具名重复（[`ExtensionRegistry::add_tool`]）或扩展自身
  /// 初始化失败时返回错误；宿主按启动致命处理。
  fn register(&self, registry: &mut ExtensionRegistry) -> RiboResult<()>;
}

/// 注册表消费产出的类型别名：登记完成的工具与钩子列表。
pub type RegistryParts = (Vec<Arc<dyn AgentTool>>, Vec<Arc<dyn ToolHook>>);

/// 扩展注册表：装配期收集工具与钩子的纯数据容器。
///
/// 宿主在装配阶段构建并交给各扩展登记；登记完成后经
/// [`ExtensionRegistry::into_parts`] 一次性取走，接进工具管理器。
/// 本类型不持有任何运行时状态，也不是工具的长期持有者。
#[derive(Default)]
pub struct ExtensionRegistry {
  /// 已登记的工具（按登记顺序）。
  tools: Vec<Arc<dyn AgentTool>>,
  /// 已登记的钩子（按登记顺序）。
  hooks: Vec<Arc<dyn ToolHook>>,
}

impl ExtensionRegistry {
  /// 登记一个工具。
  ///
  /// 工具身份取 `tool.schema().name`（工具名即身份，与工具管理器
  /// 既有检索口径一致）；同名工具重复登记返回错误，不做覆盖。
  ///
  /// # Errors
  ///
  /// 同名工具已登记 → `sdk.duplicate_tool`，错误文本含工具名。
  ///
  /// # Examples
  ///
  /// ```
  /// use std::sync::Arc;
  ///
  /// use async_trait::async_trait;
  /// use ra_core::message::ToolSchema;
  /// use ra_sdk::ExtensionRegistry;
  /// use ra_tools::traits::AgentTool;
  ///
  /// struct StubTool;
  ///
  /// #[async_trait]
  /// impl AgentTool for StubTool {
  ///   fn schema(&self) -> &ToolSchema {
  ///     static SCHEMA: std::sync::OnceLock<ToolSchema> = std::sync::OnceLock::new();
  ///     SCHEMA.get_or_init(|| ToolSchema {
  ///       name: "stub".to_string(),
  ///       description: String::new(),
  ///       input_schema: Default::default(),
  ///       constrained_sampling: None,
  ///     })
  ///   }
  ///
  ///   fn label(&self) -> &str {
  ///     "Stub"
  ///   }
  ///
  ///   async fn execute(
  ///     &self,
  ///     _tool_call_id: &str,
  ///     _args: serde_json::Value,
  ///     _ctx: &ra_tools::context::ToolContext,
  ///   ) -> ra_core::error::RiboResult<ra_tools::types::ToolExecutionResult> {
  ///     unimplemented!("registration demo only")
  ///   }
  /// }
  ///
  /// let mut registry = ExtensionRegistry::default();
  /// registry.add_tool(Arc::new(StubTool)).expect("first register succeeds");
  /// // 同名工具重复登记被拒绝
  /// assert!(registry.add_tool(Arc::new(StubTool)).is_err());
  /// ```
  pub fn add_tool(&mut self, tool: Arc<dyn AgentTool>) -> RiboResult<()> {
    let name = tool.schema().name.clone();
    // 工具名即身份：重复登记直接拒绝，避免装配期掩盖命名冲突
    if self.tools.iter().any(|t| t.schema().name == name) {
      tracing::warn!(tool = %name, "duplicate tool registration rejected");
      return Err(RiboError::new(
        DOMAIN,
        CODE_DUPLICATE_TOOL,
        format!("tool \"{name}\" is already registered"),
      ));
    }
    self.tools.push(tool);
    Ok(())
  }

  /// 追加一个钩子。
  ///
  /// [`ToolHook`] trait 没有 id 方法，钩子不去重、按登记顺序执行；
  /// 同一钩子实例登记多次就是执行多次，这是语义而非缺陷。本方法
  /// 不会失败，返回 [`RiboResult`] 只为与 [`ExtensionRegistry::add_tool`]
  /// 形态一致，便于扩展注册流程统一用 `?` 透传。
  ///
  /// # Errors
  ///
  /// 恒返回 `Ok`。
  pub fn add_hook(&mut self, hook: Arc<dyn ToolHook>) -> RiboResult<()> {
    self.hooks.push(hook);
    Ok(())
  }

  /// 已登记的工具与钩子总数（0 表示空）。
  #[must_use]
  pub fn len(&self) -> usize {
    self.tools.len() + self.hooks.len()
  }

  /// 注册表是否为空。
  #[must_use]
  pub fn is_empty(&self) -> bool {
    self.len() == 0
  }

  /// 一次性取走全部工具与钩子（顺序与登记顺序一致）。
  ///
  /// 消费接口：宿主装配层取走后接进工具管理器；取走后注册表归空，
  /// 不可重复消费。
  #[must_use]
  pub fn into_parts(self) -> RegistryParts {
    (self.tools, self.hooks)
  }
}

#[cfg(test)]
mod tests {
  use std::sync::Mutex;

  use async_trait::async_trait;
  use ra_core::message::{ToolCall, ToolSchema};
  use ra_tools::context::ToolContext;
  use ra_tools::hook::{AfterDecision, BeforeDecision, ToolHook};
  use ra_tools::types::ToolExecutionResult;

  use super::*;

  /// 测试桩工具：名字可指定，执行不做任何事。
  struct StubTool {
    schema: ToolSchema,
  }

  impl StubTool {
    fn new(name: &'static str) -> Arc<Self> {
      Arc::new(Self {
        schema: ToolSchema {
          name: name.to_string(),
          description: String::new(),
          input_schema: Default::default(),
          constrained_sampling: None,
        },
      })
    }
  }

  #[async_trait]
  impl AgentTool for StubTool {
    fn schema(&self) -> &ToolSchema {
      &self.schema
    }

    fn label(&self) -> &str {
      "Stub"
    }

    async fn execute(
      &self,
      _tool_call_id: &str,
      _args: serde_json::Value,
      _ctx: &ToolContext,
    ) -> RiboResult<ToolExecutionResult> {
      unimplemented!("registration tests never execute tools")
    }
  }

  /// 测试桩钩子：调用时把自身标签追加进共享记录。
  struct TagHook {
    tag: &'static str,
    calls: Arc<Mutex<Vec<&'static str>>>,
  }

  #[async_trait]
  impl ToolHook for TagHook {
    async fn before_tool_call(
      &self,
      _call: &ToolCall,
      _ctx: &ToolContext,
    ) -> BeforeDecision {
      self.calls.lock().expect("lock poisoned").push(self.tag);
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

  // 场景：登记一个工具与一个钩子后查询数量。
  // 预期：len 为 2；空注册表 len 为 0 且 is_empty 为真。
  #[test]
  fn len_counts_tools_and_hooks() {
    let mut registry = ExtensionRegistry::default();
    assert!(registry.is_empty());
    registry
      .add_tool(StubTool::new("a"))
      .expect("register tool");
    let calls = Arc::new(Mutex::new(Vec::new()));
    registry
      .add_hook(Arc::new(TagHook {
        tag: "h",
        calls: Arc::clone(&calls),
      }))
      .expect("register hook");
    assert_eq!(registry.len(), 2);
    assert!(!registry.is_empty());
  }

  // 场景：同名工具重复登记。
  // 预期：返回错误，错误文本含工具名与 sdk 领域错误码。
  #[test]
  fn duplicate_tool_name_is_rejected() {
    let mut registry = ExtensionRegistry::default();
    registry
      .add_tool(StubTool::new("dup"))
      .expect("first register");
    let err = registry
      .add_tool(StubTool::new("dup"))
      .expect_err("duplicate");
    assert_eq!(err.domain(), "sdk");
    assert_eq!(err.code(), "duplicate_tool");
    assert!(err.message().contains("dup"));
  }

  // 场景：不同名工具连续登记。
  // 预期：全部成功，不误伤。
  #[test]
  fn distinct_tool_names_all_accepted() {
    let mut registry = ExtensionRegistry::default();
    registry.add_tool(StubTool::new("a")).expect("register a");
    registry.add_tool(StubTool::new("b")).expect("register b");
    assert_eq!(registry.len(), 2);
  }

  // 场景：into_parts 后的顺序与登记顺序一致。
  // 预期：工具按 a、b、c 顺序返回，钩子为空。
  #[test]
  fn into_parts_preserves_registration_order() {
    let mut registry = ExtensionRegistry::default();
    registry.add_tool(StubTool::new("a")).expect("register a");
    registry.add_tool(StubTool::new("b")).expect("register b");
    registry.add_tool(StubTool::new("c")).expect("register c");
    assert_eq!(registry.len(), 3);
    let (tools, hooks) = registry.into_parts();
    let names: Vec<&str> =
      tools.iter().map(|t| t.schema().name.as_str()).collect();
    assert_eq!(names, vec!["a", "b", "c"]);
    assert!(hooks.is_empty());
  }

  // 场景：钩子不去重，同一实例登记两次。
  // 预期：登记成功且 into_parts 返回两个钩子；按序调用时记录两次。
  #[tokio::test]
  async fn duplicate_hook_instances_are_kept_in_order() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut registry = ExtensionRegistry::default();
    let hook: Arc<dyn ToolHook> = Arc::new(TagHook {
      tag: "same",
      calls: Arc::clone(&calls),
    });
    registry.add_hook(Arc::clone(&hook)).expect("first hook");
    registry.add_hook(Arc::clone(&hook)).expect("second hook");
    let (tools, hooks) = registry.into_parts();
    assert!(tools.is_empty());
    assert_eq!(hooks.len(), 2);
    let ctx = ToolContext::detached();
    let call = ToolCall {
      id: "call-1".to_string(),
      name: "stub".to_string(),
      arguments: serde_json::json!({}),
      signature: None,
      namespace: None,
    };
    for hook in &hooks {
      hook.before_tool_call(&call, &ctx).await;
    }
    assert_eq!(*calls.lock().expect("lock poisoned"), vec!["same", "same"]);
  }
}
