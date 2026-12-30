//! 工具管理器：注册表 + Schema 校验缓存 + 整体熔断 + 决策钩子的编排层。

use std::{
  collections::{HashMap, HashSet},
  sync::{Arc, Mutex, PoisonError, RwLock},
  time::{Duration, Instant},
};

use futures::FutureExt;
use ra_core::{
  circuit::{Admission, CircuitBreaker},
  error::RiboResult,
  message::{ToolCall, ToolSchema},
};
use tokio::sync::mpsc;

use crate::{
  context::ToolContext,
  error::{
    CANCELLED, DENIED, already_registered, cancelled, denied,
    invalid_arguments, not_found, rate_limited,
  },
  hook::{
    AfterDecision, BeforeDecision, HookAuditEvent, HookPhase, ToolHook,
    arg_keys_digest,
  },
  output_limit::{ToolOutputLimit, limit_for, truncate_outputs, truncate_text},
  registry::ToolRegistry,
  schema::{self, CompiledValidator},
  traits::AgentTool,
  types::ToolExecutionResult,
};

mod manager_types;
pub(crate) use manager_types::*;
pub use manager_types::{ToolManager, ToolManagerConfig};

mod registration;
#[allow(unused_imports)]
pub(crate) use registration::*;

mod before_hooks;
#[allow(unused_imports)]
pub(crate) use before_hooks::*;

mod execution;
#[allow(unused_imports)]
pub(crate) use execution::*;

mod markup_detection;
pub(crate) use markup_detection::*;

#[cfg(test)]
mod tests {
  use std::{sync::Arc, time::Duration};

  use ra_core::message::{Schema, TextContent, ToolCall, ToolSchema, Usage};
  use serde_json::json;
  use tokio_util::sync::CancellationToken;

  use super::*;
  use crate::{
    error::{
      ALREADY_REGISTERED, CANCELLED, DENIED, EXEC_FAILED, INVALID_ARGUMENTS,
      NOT_FOUND, RATE_LIMITED, exec_failed, invalid_arguments,
    },
    types::ToolOutput,
  };

  // 测试辅助

  /// 测试工具的执行行为。
  #[derive(Clone, Copy)]
  enum Behavior {
    /// execute 返回成功文本 "ok"。
    Succeed,
    /// execute 返回业务失败（`tool.exec_failed`）。
    Fail,
    /// execute 返回指定错误码的自定义域失败（用于白名单语义测试）。
    FailWithCode(&'static str),
    /// execute 返回指定字节数的超长成功文本（截断层测试）。
    LongText(usize),
    /// execute 返回指定字节数的超长错误文本（截断层测试）。
    FailLongMessage(usize),
  }

  /// 可控测试工具：入参声明必填字符串字段 `x`，execute 按注入的
  /// 行为返回，可开启 prepare_arguments 失败注入。
  struct TestTool {
    /// 构造期固化的工具声明。
    schema: ToolSchema,
    /// execute 行为。
    behavior: Behavior,
    /// 是否注入 prepare_arguments 失败。
    prepare_fails: bool,
  }

  impl TestTool {
    /// 构造可控测试工具并装箱为 trait 对象。
    fn boxed(
      name: &str,
      behavior: Behavior,
      prepare_fails: bool,
    ) -> Arc<dyn AgentTool> {
      Arc::new(Self {
        schema: ToolSchema {
          name: name.to_string(),
          description: "controllable test tool".to_string(),
          input_schema: Schema(json!({
            "type": "object",
            "properties": { "x": { "type": "string" } },
            "required": ["x"],
            "additionalProperties": false
          })),
          constrained_sampling: None,
        },
        behavior,
        prepare_fails,
      })
    }

    /// 可控行为工具（参数预处理正常透传）。
    fn controlled(name: &str, behavior: Behavior) -> Arc<dyn AgentTool> {
      Self::boxed(name, behavior, false)
    }

    /// 注入 prepare_arguments 失败的工具。
    fn prepare_failing(name: &str) -> Arc<dyn AgentTool> {
      Self::boxed(name, Behavior::Succeed, true)
    }
  }

  #[async_trait::async_trait]
  impl AgentTool for TestTool {
    fn schema(&self) -> &ToolSchema {
      &self.schema
    }

    fn label(&self) -> &str {
      "Test"
    }

    fn prepare_arguments(
      &self,
      args: serde_json::Value,
    ) -> RiboResult<serde_json::Value> {
      // 注入预处理失败：模拟入参形态问题（语义上不应计入熔断记账）
      if self.prepare_fails {
        return Err(invalid_arguments(
          self.schema.name.as_str(),
          "injected prepare failure",
        ));
      }
      Ok(args)
    }

    async fn execute(
      &self,
      _tool_call_id: &str,
      _args: serde_json::Value,
      _ctx: &ToolContext,
    ) -> RiboResult<ToolExecutionResult> {
      match self.behavior {
        Behavior::Succeed => Ok(ToolExecutionResult {
          content: vec![ToolOutput::Text(TextContent {
            content: "ok".to_string(),
            signature: None,
          })],
          ..Default::default()
        }),
        Behavior::Fail => Err(exec_failed(
          self.schema.name.as_str(),
          "injected business failure",
        )),
        // 自定义域错误码：domain = "plugin"，模拟插件域错误（如
        // plugin.plugin_timeout），验证 non_counting_codes 白名单语义
        Behavior::FailWithCode(code) => Err(
          ra_core::error::RiboError::new(
            "plugin",
            code,
            format!("injected failure with code {code}"),
          )
          .with_context("tool_name", self.schema.name.as_str()),
        ),
        Behavior::LongText(bytes) => Ok(ToolExecutionResult {
          content: vec![ToolOutput::Text(TextContent {
            content: "x".repeat(bytes),
            signature: None,
          })],
          ..Default::default()
        }),
        Behavior::FailLongMessage(bytes) => {
          Err(exec_failed(self.schema.name.as_str(), "E".repeat(bytes)))
        }
      }
    }
  }

  /// 构造一次工具调用（默认入参为合法字符串字段 `x`）。
  fn call(name: &str, args: serde_json::Value) -> ToolCall {
    ToolCall {
      id: "call-1".to_string(),
      name: name.to_string(),
      arguments: args,
      signature: None,
      namespace: None,
    }
  }

  /// 小阈值熔断配置：threshold 可调，冷却 20ms（用真实短睡眠推进）。
  fn config(threshold: u64) -> ToolManagerConfig {
    ToolManagerConfig {
      failure_threshold: threshold,
      cooldown: Duration::from_millis(20),
      // 测试默认关注「失败是否记账」，保留默认白名单（取消 / 入参错）
      ..ToolManagerConfig::default()
    }
  }

  /// 取结果首个文本块内容。
  fn first_text(result: &ToolExecutionResult) -> &str {
    match &result.content[0] {
      ToolOutput::Text(t) => &t.content,
      ToolOutput::Image(_) => panic!("expected text output"),
    }
  }

  /// 构造已取消的执行上下文。
  fn cancelled_ctx() -> ToolContext {
    let token = CancellationToken::new();
    token.cancel();
    ToolContext::new(token, Arc::new(|_| {}))
  }

  // 用例

  #[tokio::test]
  async fn execute_success_returns_content_and_keeps_circuit_closed() {
    let manager = ToolManager::new();
    manager
      .register(TestTool::controlled("calm", Behavior::Succeed))
      .expect("register calm tool");

    let result = manager
      .execute(&call("calm", json!({ "x": "v" })), &ToolContext::detached())
      .await
      .expect("first execution should succeed");
    assert_eq!(first_text(&result), "ok");

    // 连续多次成功：若熔断被误记账，这里会以 rate_limited 失败
    for _ in 0..5 {
      manager
        .execute(&call("calm", json!({ "x": "v" })), &ToolContext::detached())
        .await
        .expect("circuit should stay closed on success");
    }
  }

  #[tokio::test]
  async fn unregistered_tool_returns_not_found() {
    let manager = ToolManager::new();

    let err = manager
      .execute(&call("ghost", json!({})), &ToolContext::detached())
      .await
      .unwrap_err();
    assert_eq!(err.code(), NOT_FOUND);
  }

  #[tokio::test]
  async fn invalid_arguments_do_not_trip_breaker() {
    // 阈值 2：连续 3 次入参错误若被记账必然打开熔断
    let manager = ToolManager::with_config(config(2));
    manager
      .register(TestTool::prepare_failing("prep_fail"))
      .expect("register prep_fail tool");
    manager
      .register(TestTool::controlled("typed", Behavior::Succeed))
      .expect("register typed tool");

    // 预处理失败连续 3 次（超过阈值 2）
    for _ in 0..3 {
      let err = manager
        .execute(
          &call("prep_fail", json!({ "x": "v" })),
          &ToolContext::detached(),
        )
        .await
        .unwrap_err();
      assert_eq!(err.code(), INVALID_ARGUMENTS);
    }

    // Schema 校验失败（类型错误）连续 3 次
    for _ in 0..3 {
      let err = manager
        .execute(
          &call("typed", json!({ "x": 123 })),
          &ToolContext::detached(),
        )
        .await
        .unwrap_err();
      assert_eq!(err.code(), INVALID_ARGUMENTS);
    }

    // 熔断仍闭合——合法调用成功
    let result = manager
      .execute(
        &call("typed", json!({ "x": "v" })),
        &ToolContext::detached(),
      )
      .await
      .expect("circuit should stay closed: argument errors are not counted");
    assert_eq!(first_text(&result), "ok");
  }

  #[tokio::test]
  async fn consecutive_failures_open_circuit_and_reject() {
    let manager = ToolManager::with_config(config(2));
    manager
      .register(TestTool::controlled("boom", Behavior::Fail))
      .expect("register boom tool");
    manager
      .register(TestTool::controlled("calm", Behavior::Succeed))
      .expect("register calm tool");
    let ctx = ToolContext::detached();

    // 两次业务失败达到阈值
    for _ in 0..2 {
      let err = manager
        .execute(&call("boom", json!({ "x": "v" })), &ctx)
        .await
        .unwrap_err();
      assert_eq!(err.code(), EXEC_FAILED);
    }

    // 冷却期内一律拒绝（含原本会成功的工具）
    for name in ["boom", "calm"] {
      let err = manager
        .execute(&call(name, json!({ "x": "v" })), &ctx)
        .await
        .unwrap_err();
      assert_eq!(err.code(), RATE_LIMITED);
    }
  }

  #[tokio::test]
  async fn half_open_probe_success_recovers_circuit() {
    let manager = ToolManager::with_config(config(2));
    manager
      .register(TestTool::controlled("boom", Behavior::Fail))
      .expect("register boom tool");
    manager
      .register(TestTool::controlled("calm", Behavior::Succeed))
      .expect("register calm tool");
    let ctx = ToolContext::detached();

    // 打满失败 → 熔断打开
    for _ in 0..2 {
      manager
        .execute(&call("boom", json!({ "x": "v" })), &ctx)
        .await
        .unwrap_err();
    }

    // 等待冷却期满进入半开
    tokio::time::sleep(Duration::from_millis(60)).await;

    // 半开探测成功 → 闭合
    let result = manager
      .execute(&call("calm", json!({ "x": "v" })), &ctx)
      .await
      .expect("probe should be admitted after cooldown and succeed");
    assert_eq!(first_text(&result), "ok");

    // 恢复闭合后继续正常放行
    manager
      .execute(&call("calm", json!({ "x": "v" })), &ctx)
      .await
      .expect("circuit should be closed after successful probe");
  }

  #[tokio::test]
  async fn half_open_probe_failure_reopens_circuit() {
    let manager = ToolManager::with_config(config(2));
    manager
      .register(TestTool::controlled("boom", Behavior::Fail))
      .expect("register boom tool");
    manager
      .register(TestTool::controlled("calm", Behavior::Succeed))
      .expect("register calm tool");
    let ctx = ToolContext::detached();

    // 打满失败 → 打开 → 冷却期满进入半开
    for _ in 0..2 {
      manager
        .execute(&call("boom", json!({ "x": "v" })), &ctx)
        .await
        .unwrap_err();
    }
    tokio::time::sleep(Duration::from_millis(60)).await;

    // 探测失败 → 立即重新打开
    let err = manager
      .execute(&call("boom", json!({ "x": "v" })), &ctx)
      .await
      .unwrap_err();
    assert_eq!(err.code(), EXEC_FAILED);

    // 新冷却期内拒绝一切请求
    let err = manager
      .execute(&call("calm", json!({ "x": "v" })), &ctx)
      .await
      .unwrap_err();
    assert_eq!(err.code(), RATE_LIMITED);
  }

  #[tokio::test]
  async fn cancelled_request_is_not_counted_as_failure() {
    let manager = ToolManager::with_config(config(1));
    manager
      .register(TestTool::controlled("calm", Behavior::Succeed))
      .expect("register calm tool");

    let err = manager
      .execute(&call("calm", json!({ "x": "v" })), &cancelled_ctx())
      .await
      .unwrap_err();
    assert_eq!(err.code(), CANCELLED);

    // 取消未记账：阈值 1 下若计入失败，这里会被 rate_limited 拒绝
    let result = manager
      .execute(&call("calm", json!({ "x": "v" })), &ToolContext::detached())
      .await
      .expect("cancellation must not count as circuit failure");
    assert_eq!(first_text(&result), "ok");
  }

  #[tokio::test]
  async fn cancelled_probe_returns_probe_eligibility() {
    let manager = ToolManager::with_config(config(1));
    manager
      .register(TestTool::controlled("boom", Behavior::Fail))
      .expect("register boom tool");
    manager
      .register(TestTool::controlled("calm", Behavior::Succeed))
      .expect("register calm tool");

    // 单次失败即打开熔断（阈值 1）
    let err = manager
      .execute(&call("boom", json!({ "x": "v" })), &ToolContext::detached())
      .await
      .unwrap_err();
    assert_eq!(err.code(), EXEC_FAILED);

    // 冷却期满进入半开，用已取消的 ctx 发探测请求
    tokio::time::sleep(Duration::from_millis(60)).await;
    let err = manager
      .execute(&call("boom", json!({ "x": "v" })), &cancelled_ctx())
      .await
      .unwrap_err();
    assert_eq!(err.code(), CANCELLED);

    // 探测资格已归还——新请求可探测并成功闭合
    let result = manager
      .execute(&call("calm", json!({ "x": "v" })), &ToolContext::detached())
      .await
      .expect("probe eligibility should be returned after cancellation");
    assert_eq!(first_text(&result), "ok");
  }

  #[tokio::test]
  async fn duplicate_register_is_rejected() {
    let manager = ToolManager::new();
    manager
      .register(TestTool::controlled("dup", Behavior::Succeed))
      .expect("first registration");

    let err = manager
      .register(TestTool::controlled("dup", Behavior::Succeed))
      .unwrap_err();
    assert_eq!(err.code(), ALREADY_REGISTERED);
  }

  #[tokio::test]
  async fn execute_after_unregister_returns_not_found() {
    let manager = ToolManager::new();
    manager
      .register(TestTool::controlled("gone", Behavior::Succeed))
      .expect("register gone tool");
    manager.unregister("gone").expect("unregister gone tool");

    let err = manager
      .execute(&call("gone", json!({ "x": "v" })), &ToolContext::detached())
      .await
      .unwrap_err();
    assert_eq!(err.code(), NOT_FOUND);
  }

  // 测试用例

  #[test]
  fn register_batch_is_atomic_on_conflict() {
    let manager = ToolManager::new();
    manager
      .register(TestTool::controlled("existing", Behavior::Succeed))
      .expect("register existing tool");

    let batch = vec![
      TestTool::controlled("fresh_1", Behavior::Succeed),
      TestTool::controlled("fresh_2", Behavior::Succeed),
      TestTool::controlled("existing", Behavior::Succeed), // 第 3 个冲突
    ];
    let err = manager.register_batch(batch).unwrap_err();
    assert_eq!(err.code(), ALREADY_REGISTERED);

    // 零写入：fresh_1 / fresh_2 均未注册
    assert!(manager.get("fresh_1").is_none());
    assert!(manager.get("fresh_2").is_none());
    assert_eq!(manager.list().len(), 1);
  }

  #[test]
  fn register_batch_rejects_internal_duplicates() {
    let manager = ToolManager::new();
    let batch = vec![
      TestTool::controlled("dup", Behavior::Succeed),
      TestTool::controlled("dup", Behavior::Succeed),
    ];
    let err = manager.register_batch(batch).unwrap_err();
    assert_eq!(err.code(), ALREADY_REGISTERED);
    assert!(manager.get("dup").is_none());
  }

  #[tokio::test]
  async fn register_batch_success_registers_all() {
    let manager = ToolManager::new();
    let batch = vec![
      TestTool::controlled("t1", Behavior::Succeed),
      TestTool::controlled("t2", Behavior::Succeed),
      TestTool::controlled("t3", Behavior::Succeed),
    ];
    manager.register_batch(batch).expect("batch registration");

    for name in ["t1", "t2", "t3"] {
      let result = manager
        .execute(&call(name, json!({ "x": "v" })), &ToolContext::detached())
        .await
        .expect("batch-registered tool should execute");
      assert_eq!(first_text(&result), "ok");
    }
  }

  #[tokio::test]
  async fn whitelisted_plugin_timeout_does_not_trip_breaker() {
    let mut cfg = config(5);
    cfg.non_counting_codes.push("plugin.plugin_timeout");
    let manager = ToolManager::with_config(cfg);
    manager
      .register(TestTool::controlled(
        "slow",
        Behavior::FailWithCode("plugin.plugin_timeout"),
      ))
      .expect("register slow tool");
    manager
      .register(TestTool::controlled("calm", Behavior::Succeed))
      .expect("register calm tool");

    // 连续 6 次超时（超过阈值 5）：若被记账，熔断必然打开
    for _ in 0..6 {
      let err = manager
        .execute(&call("slow", json!({ "x": "v" })), &ToolContext::detached())
        .await
        .unwrap_err();
      assert_eq!(err.code(), "plugin.plugin_timeout");
    }

    // 熔断仍闭合：内置工具正常调用
    let result = manager
      .execute(&call("calm", json!({ "x": "v" })), &ToolContext::detached())
      .await
      .expect("circuit must stay closed: whitelisted codes are not counted");
    assert_eq!(first_text(&result), "ok");
  }

  #[tokio::test]
  async fn whitelisted_plugin_forbidden_does_not_trip_breaker() {
    let mut cfg = config(5);
    cfg.non_counting_codes.push("plugin.plugin_forbidden");
    let manager = ToolManager::with_config(cfg);
    manager
      .register(TestTool::controlled(
        "noacl",
        Behavior::FailWithCode("plugin.plugin_forbidden"),
      ))
      .expect("register noacl tool");
    manager
      .register(TestTool::controlled("calm", Behavior::Succeed))
      .expect("register calm tool");

    for _ in 0..6 {
      manager
        .execute(
          &call("noacl", json!({ "x": "v" })),
          &ToolContext::detached(),
        )
        .await
        .unwrap_err();
    }

    let result = manager
      .execute(&call("calm", json!({ "x": "v" })), &ToolContext::detached())
      .await
      .expect("circuit must stay closed for forbidden codes");
    assert_eq!(first_text(&result), "ok");
  }

  #[tokio::test]
  async fn non_whitelisted_code_still_trips_breaker() {
    let mut cfg = config(2);
    cfg.non_counting_codes.push("plugin.plugin_timeout"); // 只加超时
    let manager = ToolManager::with_config(cfg);
    manager
      .register(TestTool::controlled(
        "broken",
        Behavior::FailWithCode("plugin.plugin_internal"),
      ))
      .expect("register broken tool");
    manager
      .register(TestTool::controlled("calm", Behavior::Succeed))
      .expect("register calm tool");

    for _ in 0..2 {
      manager
        .execute(
          &call("broken", json!({ "x": "v" })),
          &ToolContext::detached(),
        )
        .await
        .unwrap_err();
    }

    // 未入白名单的 plugin.plugin_internal 被记账：熔断打开
    let err = manager
      .execute(&call("calm", json!({ "x": "v" })), &ToolContext::detached())
      .await
      .unwrap_err();
    assert_eq!(err.code(), RATE_LIMITED);
  }

  #[test]
  fn unregister_by_prefix_removes_only_matching_tools() {
    let manager = ToolManager::new();
    for name in ["a__echo", "a__calc", "b__echo"] {
      manager
        .register(TestTool::controlled(name, Behavior::Succeed))
        .expect("register tool");
    }

    let removed = manager.unregister_by_prefix("a__");
    assert_eq!(removed, 2);
    assert!(manager.get("a__echo").is_none());
    assert!(manager.get("a__calc").is_none());
    assert!(manager.get("b__echo").is_some(), "non-matching tools stay");

    // 前缀不命中：返回 0
    assert_eq!(manager.unregister_by_prefix("zzz__"), 0);
  }

  #[test]
  fn default_config_whitelist_contains_existing_non_counting_codes() {
    let cfg = ToolManagerConfig::default();
    assert!(cfg.non_counting_codes.contains(&"tool.cancelled"));
    assert!(cfg.non_counting_codes.contains(&"tool.invalid_arguments"));
  }

  #[tokio::test]
  async fn manager_truncates_execution_result() {
    let cfg = ToolManagerConfig {
      default_output_limit: crate::output_limit::ToolOutputLimit {
        max_lines: 1000,
        max_bytes: 64,
        strategy: crate::output_limit::TruncateStrategy::Head,
      },
      ..ToolManagerConfig::default()
    };
    let manager = ToolManager::with_config(cfg);
    manager
      .register(TestTool::boxed("verbose", Behavior::LongText(4096), false))
      .expect("register");
    let result = manager
      .execute(
        &call("verbose", json!({ "x": "y" })),
        &ToolContext::new(
          tokio_util::sync::CancellationToken::new(),
          Arc::new(|_| {}),
        ),
      )
      .await
      .expect("execute");
    let text = first_text(&result);
    assert!(text.len() < 4096, "output must be truncated");
    assert!(text.contains("[... truncated:"));
    assert!(result.details.is_none());
  }

  #[tokio::test]
  async fn error_result_is_truncated_too() {
    let cfg = ToolManagerConfig {
      default_output_limit: crate::output_limit::ToolOutputLimit {
        max_lines: 1000,
        max_bytes: 64,
        strategy: crate::output_limit::TruncateStrategy::Head,
      },
      ..ToolManagerConfig::default()
    };
    let manager = ToolManager::with_config(cfg);
    manager
      .register(TestTool::boxed(
        "badtool",
        Behavior::FailLongMessage(4096),
        false,
      ))
      .expect("register");
    let err = manager
      .execute(
        &call("badtool", json!({ "x": "y" })),
        &ToolContext::new(
          tokio_util::sync::CancellationToken::new(),
          Arc::new(|_| {}),
        ),
      )
      .await
      .expect_err("must fail");
    assert_eq!(err.code(), "tool.exec_failed");
    assert!(
      err.message().len() < 4096,
      "error message must be truncated"
    );
    assert!(err.context().is_some(), "context must be preserved");
  }

  // ---- 钩子链测试 ----

  /// 计数工具：记录每次执行的参数，返回成功文本与用量。
  struct CountingTool {
    schema: ToolSchema,
    executed: Arc<Mutex<Vec<serde_json::Value>>>,
  }

  impl CountingTool {
    /// 构造计数工具；`require_x` 为 true 时声明必填字符串字段 `x`。
    fn boxed(
      name: &str,
      require_x: bool,
    ) -> (Arc<dyn AgentTool>, Arc<Mutex<Vec<serde_json::Value>>>) {
      let executed = Arc::new(Mutex::new(Vec::new()));
      let input_schema = if require_x {
        json!({
          "type": "object",
          "properties": { "x": { "type": "string" } },
          "required": ["x"],
          "additionalProperties": false
        })
      } else {
        json!({ "type": "object", "properties": {} })
      };
      let tool = Arc::new(Self {
        schema: ToolSchema {
          name: name.to_string(),
          description: "counting test tool".to_string(),
          input_schema: Schema(input_schema),
          constrained_sampling: None,
        },
        executed: Arc::clone(&executed),
      });
      (tool, executed)
    }
  }

  #[async_trait::async_trait]
  impl AgentTool for CountingTool {
    fn schema(&self) -> &ToolSchema {
      &self.schema
    }

    fn label(&self) -> &str {
      "Counting"
    }

    async fn execute(
      &self,
      _tool_call_id: &str,
      args: serde_json::Value,
      _ctx: &ToolContext,
    ) -> RiboResult<ToolExecutionResult> {
      self.executed.lock().expect("counter lock").push(args);
      Ok(ToolExecutionResult {
        content: vec![ToolOutput::Text(TextContent {
          content: "ok".to_string(),
          signature: None,
        })],
        usage: Some(Usage::default()),
        ..ToolExecutionResult::default()
      })
    }
  }

  /// 脚本化测试钩子的动作。
  enum HookAction {
    /// before：拒绝。
    Deny(String),
    /// before：转人工（按拒绝收敛）。
    Ask,
    /// before：改参。
    ModifyArgs(serde_json::Value),
    /// before/after：执行期间 panic。
    Panic,
    /// before/after：执行期间延迟（超时测试用）。
    Delay(Duration),
    /// after：改写内容为给定文本块。
    Patch(Vec<String>),
    /// after：提前终止。
    EarlyStop(String),
  }

  /// 脚本化测试钩子：按注入动作决策并记录执行序。
  struct ScriptHook {
    tag: String,
    before: Option<HookAction>,
    after: Option<HookAction>,
    log: Arc<Mutex<Vec<String>>>,
  }

  impl ScriptHook {
    fn boxed(
      tag: &str,
      before: Option<HookAction>,
      after: Option<HookAction>,
    ) -> (Arc<dyn ToolHook>, Arc<Mutex<Vec<String>>>) {
      let log = Arc::new(Mutex::new(Vec::new()));
      let hook = Arc::new(Self {
        tag: tag.to_string(),
        before,
        after,
        log: Arc::clone(&log),
      });
      (hook, log)
    }

    fn record(&self, entry: &str) {
      self
        .log
        .lock()
        .expect("hook log lock")
        .push(format!("{}:{entry}", self.tag));
    }
  }

  #[async_trait::async_trait]
  impl ToolHook for ScriptHook {
    async fn before_tool_call(
      &self,
      _call: &ToolCall,
      _ctx: &ToolContext,
    ) -> BeforeDecision {
      self.record("before");
      match &self.before {
        None => BeforeDecision::Allow { args: None },
        Some(HookAction::Deny(reason)) => BeforeDecision::Deny {
          reason: reason.clone(),
        },
        Some(HookAction::Ask) => BeforeDecision::Ask,
        Some(HookAction::ModifyArgs(args)) => BeforeDecision::Allow {
          args: Some(args.clone()),
        },
        Some(HookAction::Panic) => panic!("injected before panic"),
        Some(HookAction::Delay(d)) => {
          tokio::time::sleep(*d).await;
          BeforeDecision::Allow { args: None }
        }
        Some(HookAction::Patch(_)) | Some(HookAction::EarlyStop(_)) => {
          unreachable!("after-only action in before phase")
        }
      }
    }

    async fn after_tool_call(
      &self,
      _call: &ToolCall,
      result: &ToolExecutionResult,
      _ctx: &ToolContext,
    ) -> AfterDecision {
      // 记录本钩子看到的内容首块（链式语义断言用）
      let seen = result.content.first().map(|o| match o {
        ToolOutput::Text(t) => t.content.clone(),
        ToolOutput::Image(_) => "<image>".to_string(),
      });
      self.record(&format!("after(seen={:?})", seen));
      match &self.after {
        None => AfterDecision::Passthrough,
        Some(HookAction::Patch(texts)) => AfterDecision::Patch {
          content: texts
            .iter()
            .map(|t| {
              ToolOutput::Text(TextContent {
                content: t.clone(),
                signature: None,
              })
            })
            .collect(),
        },
        Some(HookAction::EarlyStop(reason)) => AfterDecision::EarlyStop {
          reason: reason.clone(),
        },
        Some(HookAction::Panic) => panic!("injected after panic"),
        Some(HookAction::Delay(d)) => {
          tokio::time::sleep(*d).await;
          AfterDecision::Passthrough
        }
        Some(HookAction::Deny(_))
        | Some(HookAction::Ask)
        | Some(HookAction::ModifyArgs(_)) => {
          unreachable!("before-only action in after phase")
        }
      }
    }
  }

  /// 构造带计数工具与短超时的管理器。
  fn counting_manager(
    require_x: bool,
  ) -> (ToolManager, Arc<Mutex<Vec<serde_json::Value>>>) {
    let manager = ToolManager::new();
    let (tool, executed) = CountingTool::boxed("counting", require_x);
    manager.register(tool).expect("register");
    (manager, executed)
  }

  /// 取走审计接收端并组装断言辅助。
  fn take_audit(
    manager: &ToolManager,
  ) -> tokio::sync::mpsc::Receiver<crate::hook::HookAuditEvent> {
    manager.take_audit_events().expect("audit receiver")
  }

  #[tokio::test]
  async fn before_deny_blocks_execution() {
    let (manager, executed) = counting_manager(false);
    let (hook, _log) = ScriptHook::boxed(
      "h1",
      Some(HookAction::Deny("path out of sandbox".to_string())),
      None,
    );
    manager.register_hook(hook);

    let err = manager
      .execute(&call("counting", json!({})), &ToolContext::detached())
      .await
      .expect_err("deny must produce error");

    assert_eq!(err.code(), DENIED);
    assert!(err.message().contains("path out of sandbox"));
    assert!(
      executed.lock().expect("counter").is_empty(),
      "工具不得被执行"
    );
  }

  #[tokio::test]
  async fn before_deny_short_circuits_chain() {
    let (manager, _executed) = counting_manager(false);
    let (h1, _l1) = ScriptHook::boxed(
      "h1",
      Some(HookAction::Deny("first says no".to_string())),
      None,
    );
    let (h2, l2) = ScriptHook::boxed("h2", None, None);
    manager.register_hook(h1);
    manager.register_hook(h2);

    let err = manager
      .execute(&call("counting", json!({})), &ToolContext::detached())
      .await
      .expect_err("deny must produce error");
    assert_eq!(err.code(), DENIED);

    let log = l2.lock().expect("hook log");
    assert!(log.is_empty(), "后续钩子不得执行，实际: {log:?}");
  }

  #[tokio::test]
  async fn after_chain_sees_patched_result() {
    let (manager, _executed) = counting_manager(false);
    let (h1, _l1) = ScriptHook::boxed(
      "h1",
      None,
      Some(HookAction::Patch(vec!["patched".to_string()])),
    );
    let (h2, l2) = ScriptHook::boxed("h2", None, None);
    manager.register_hook(h1);
    manager.register_hook(h2);

    let result = manager
      .execute(&call("counting", json!({})), &ToolContext::detached())
      .await
      .expect("execute must succeed");

    // 最终回灌内容为 Patch 值
    let first = match &result.content[0] {
      ToolOutput::Text(t) => t.content.clone(),
      ToolOutput::Image(_) => unreachable!(),
    };
    assert_eq!(first, "patched");

    // 第二个钩子看到的是 Patch 后内容（链式语义）
    let log = l2.lock().expect("hook log");
    assert!(
      log.iter().any(|e| e.contains("patched")),
      "第二钩子应看到改后内容，实际: {log:?}"
    );
  }

  #[tokio::test]
  async fn after_early_stop_halts_later_after_hooks() {
    let (manager, _executed) = counting_manager(false);
    let (h1, _l1) = ScriptHook::boxed(
      "h1",
      None,
      Some(HookAction::EarlyStop("danger detected".to_string())),
    );
    let (h2, l2) = ScriptHook::boxed("h2", None, None);
    manager.register_hook(h1);
    manager.register_hook(h2);

    let result = manager
      .execute(&call("counting", json!({})), &ToolContext::detached())
      .await
      .expect("execute must succeed");

    let first = match &result.content[0] {
      ToolOutput::Text(t) => t.content.clone(),
      ToolOutput::Image(_) => unreachable!(),
    };
    assert_eq!(first, "ok", "EarlyStop 不改当前调用结果");

    let log = l2.lock().expect("hook log");
    assert!(
      !log.iter().any(|e| e.contains("after")),
      "EarlyStop 后的 after 钩子不得执行，实际: {log:?}"
    );
  }

  #[tokio::test]
  async fn before_modify_args_passes_schema() {
    // 合法改参：x 由 "a" 改为 "rewritten"
    let (manager, executed) = counting_manager(true);
    let (hook, _log) = ScriptHook::boxed(
      "h1",
      Some(HookAction::ModifyArgs(json!({ "x": "rewritten" }))),
      None,
    );
    manager.register_hook(hook);
    let result = manager
      .execute(
        &call("counting", json!({ "x": "a" })),
        &ToolContext::detached(),
      )
      .await
      .expect("modified args must pass schema");
    assert_eq!(result.content.len(), 1);
    {
      // 作用域内断言并释放锁（clippy await_holding_lock）
      let seen = executed.lock().expect("counter");
      assert_eq!(seen.as_slice(), [json!({ "x": "rewritten" })]);
    }

    // 非法改参：缺必填字段 → Deny 收敛
    let (manager, executed) = counting_manager(true);
    let (hook, _log) =
      ScriptHook::boxed("h1", Some(HookAction::ModifyArgs(json!({}))), None);
    manager.register_hook(hook);
    let err = manager
      .execute(
        &call("counting", json!({ "x": "a" })),
        &ToolContext::detached(),
      )
      .await
      .expect_err("invalid modified args must be denied");
    assert_eq!(err.code(), DENIED);
    assert!(err.message().contains("schema validation"));
    assert!(executed.lock().expect("counter").is_empty());
  }

  #[tokio::test]
  async fn after_patch_rewrites_result() {
    let (manager, _executed) = counting_manager(false);
    let (hook, _log) = ScriptHook::boxed(
      "h1",
      None,
      Some(HookAction::Patch(vec!["redacted".to_string()])),
    );
    manager.register_hook(hook);

    let result = manager
      .execute(&call("counting", json!({})), &ToolContext::detached())
      .await
      .expect("execute must succeed");

    let first = match &result.content[0] {
      ToolOutput::Text(t) => t.content.clone(),
      ToolOutput::Image(_) => unreachable!(),
    };
    assert_eq!(first, "redacted");
    assert!(result.usage.is_some(), "usage 必须保留原值");
  }

  #[tokio::test]
  async fn hooks_run_in_registration_order() {
    let (manager, _executed) = counting_manager(false);
    let (h1, l1) = ScriptHook::boxed("h1", None, None);
    let (h2, l2) = ScriptHook::boxed("h2", None, None);
    manager.register_hook(h1);
    manager.register_hook(h2);

    manager
      .execute(&call("counting", json!({})), &ToolContext::detached())
      .await
      .expect("execute must succeed");

    let first = l1.lock().expect("hook log");
    assert_eq!(
      first.as_slice(),
      ["h1:before", "h1:after(seen=Some(\"ok\"))"]
    );
    let second = l2.lock().expect("hook log");
    assert_eq!(
      second.as_slice(),
      ["h2:before", "h2:after(seen=Some(\"ok\"))"]
    );
  }

  #[tokio::test]
  async fn hook_panic_fails_closed() {
    let (manager, executed) = counting_manager(false);
    let (hook, _log) = ScriptHook::boxed("h1", Some(HookAction::Panic), None);
    manager.register_hook(hook);

    let err = manager
      .execute(&call("counting", json!({})), &ToolContext::detached())
      .await
      .expect_err("panic must be denied");
    assert_eq!(err.code(), DENIED);
    assert!(err.message().contains("panicked"));
    assert!(executed.lock().expect("counter").is_empty());
  }

  #[tokio::test]
  async fn hook_timeout_fails_closed() {
    let cfg = ToolManagerConfig {
      hook_timeout: Duration::from_millis(50),
      ..ToolManagerConfig::default()
    };
    let manager = ToolManager::with_config(cfg);
    let (tool, executed) = CountingTool::boxed("counting", false);
    manager.register(tool).expect("register");
    let (hook, _log) = ScriptHook::boxed(
      "h1",
      Some(HookAction::Delay(Duration::from_millis(300))),
      None,
    );
    manager.register_hook(hook);

    let err = manager
      .execute(&call("counting", json!({})), &ToolContext::detached())
      .await
      .expect_err("timeout must be denied");
    assert_eq!(err.code(), DENIED);
    assert!(err.message().contains("timed out"));
    assert!(executed.lock().expect("counter").is_empty());
  }

  #[tokio::test]
  async fn after_hook_panic_keeps_original_result() {
    let (manager, _executed) = counting_manager(false);
    let mut audit = take_audit(&manager);
    let (hook, _log) = ScriptHook::boxed("h1", None, Some(HookAction::Panic));
    manager.register_hook(hook);

    let result = manager
      .execute(&call("counting", json!({})), &ToolContext::detached())
      .await
      .expect("after panic must keep original result");

    let first = match &result.content[0] {
      ToolOutput::Text(t) => t.content.clone(),
      ToolOutput::Image(_) => unreachable!(),
    };
    assert_eq!(first, "ok", "after panic 不得改写已执行结果");

    // before 相位先发一条 allow 事件；目标事件是其后的 hook_panicked
    let allow = audit.recv().await.expect("before allow event");
    assert_eq!(allow.decision, "allow");
    let event = audit.recv().await.expect("audit event");
    assert_eq!(event.decision, "hook_panicked");
    assert_eq!(event.phase, crate::hook::HookPhase::After);
  }

  #[tokio::test]
  async fn after_hook_timeout_keeps_original_result() {
    let cfg = ToolManagerConfig {
      hook_timeout: Duration::from_millis(50),
      ..ToolManagerConfig::default()
    };
    let manager = ToolManager::with_config(cfg);
    let (tool, _executed) = CountingTool::boxed("counting", false);
    manager.register(tool).expect("register");
    let mut audit = take_audit(&manager);
    let (hook, _log) = ScriptHook::boxed(
      "h1",
      None,
      Some(HookAction::Delay(Duration::from_millis(300))),
    );
    manager.register_hook(hook);

    let result = manager
      .execute(&call("counting", json!({})), &ToolContext::detached())
      .await
      .expect("after timeout must keep original result");
    let first = match &result.content[0] {
      ToolOutput::Text(t) => t.content.clone(),
      ToolOutput::Image(_) => unreachable!(),
    };
    assert_eq!(first, "ok");

    // before 相位的 allow 事件先出队，目标是其后的事件
    let allow = audit.recv().await.expect("before allow event");
    assert_eq!(allow.decision, "allow");
    let event = audit.recv().await.expect("audit event");
    assert_eq!(event.decision, "hook_timeout");
  }

  #[tokio::test]
  async fn ask_fails_closed_in_p2() {
    let (manager, executed) = counting_manager(false);
    let mut audit = take_audit(&manager);
    let (hook, _log) = ScriptHook::boxed("h1", Some(HookAction::Ask), None);
    manager.register_hook(hook);

    let err = manager
      .execute(&call("counting", json!({})), &ToolContext::detached())
      .await
      .expect_err("ask must be denied without interactive channel");
    assert_eq!(err.code(), DENIED);
    assert!(err.message().contains("fail-closed"));
    assert!(executed.lock().expect("counter").is_empty());

    let event = audit.recv().await.expect("audit event");
    // 非交互模式：请求未发出，只留单条 approval_deny（fail-closed）
    assert_eq!(event.decision, "approval_deny");
    assert_eq!(event.phase, crate::hook::HookPhase::Before);
    assert!(
      event
        .reason
        .unwrap_or_default()
        .contains("no interactive channel")
    );
  }

  #[tokio::test]
  async fn audit_event_carries_digest_not_values() {
    let (manager, _executed) = counting_manager(false);
    let mut audit = take_audit(&manager);
    let (hook, _log) = ScriptHook::boxed("h1", None, None);
    manager.register_hook(hook);
    manager
      .execute(
        &call("counting", json!({ "secret": "hunter2" })),
        &ToolContext::detached(),
      )
      .await
      .expect("execute must succeed");

    let event = audit.recv().await.expect("audit event");
    assert_eq!(event.tool, "counting");
    assert_eq!(event.call_id, "call-1");
    assert_eq!(event.decision, "allow");
    assert_eq!(event.arg_keys, vec!["secret"]);
    assert!(
      !format!("{event:?}").contains("hunter2"),
      "审计事件不得携带参数值"
    );
  }

  /// mock 通道的单步决策。
  enum MockDecision {
    /// 返回指定回执（`None` = 通道故障）。
    Give(Option<crate::approval::ApprovalOutcome>),
    /// 永久挂起（测审批超时路径）。
    Hang,
  }

  /// 可编排决策序列的 mock 审批通道：按调用次序弹出决策；记录
  /// 收到的请求供断言（request_id、展示视图、预填建议）。
  struct MockChannel {
    decisions: std::sync::Mutex<std::collections::VecDeque<MockDecision>>,
    requests: std::sync::Mutex<Vec<crate::approval::ApprovalRequest>>,
  }

  impl MockChannel {
    fn new(decisions: Vec<MockDecision>) -> Arc<Self> {
      Arc::new(Self {
        decisions: std::sync::Mutex::new(decisions.into()),
        requests: std::sync::Mutex::new(Vec::new()),
      })
    }

    fn taken_requests(&self) -> Vec<crate::approval::ApprovalRequest> {
      self.requests.lock().expect("requests lock").clone()
    }
  }

  #[async_trait::async_trait]
  impl crate::approval::ApprovalChannel for MockChannel {
    async fn request(
      &self,
      req: crate::approval::ApprovalRequest,
    ) -> Option<crate::approval::ApprovalOutcome> {
      self.requests.lock().expect("requests lock").push(req);
      let decision = self.decisions.lock().expect("decisions lock").pop_front();
      match decision {
        Some(MockDecision::Give(outcome)) => outcome,
        Some(MockDecision::Hang) => {
          std::future::pending::<()>().await;
          unreachable!("pending never resolves")
        }
        None => None,
      }
    }
  }

  /// before 阶段固定返回 `Ask` 的测试钩子。
  struct AskHook;

  #[async_trait::async_trait]
  impl ToolHook for AskHook {
    async fn before_tool_call(
      &self,
      _call: &ToolCall,
      _ctx: &ToolContext,
    ) -> BeforeDecision {
      BeforeDecision::Ask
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

  /// before 阶段固定放行的测试钩子（模拟「授权放行不短路链」）。
  struct AllowHook;

  #[async_trait::async_trait]
  impl ToolHook for AllowHook {
    async fn before_tool_call(
      &self,
      _call: &ToolCall,
      _ctx: &ToolContext,
    ) -> BeforeDecision {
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

  /// 闭包驱动的链尾风险策略 mock。
  type ClosureFn = dyn Fn(&str, &serde_json::Value) -> Option<crate::approval::RiskAction>
    + Send
    + Sync;
  struct ClosurePolicy(Box<ClosureFn>);

  impl crate::approval::RiskPolicy for ClosurePolicy {
    fn evaluate(
      &self,
      tool: &str,
      args: &serde_json::Value,
    ) -> Option<crate::approval::RiskAction> {
      (self.0)(tool, args)
    }
  }

  /// 构造审批测试用管理器：可调审批超时与改参上限。
  fn approval_config(
    approval_timeout: Duration,
    max_edit_retries: usize,
  ) -> ToolManagerConfig {
    ToolManagerConfig {
      approval_timeout,
      max_edit_retries,
      ..ToolManagerConfig::default()
    }
  }

  #[tokio::test]
  async fn ask_without_channel_fails_closed() {
    let manager = ToolManager::new();
    manager
      .register(TestTool::controlled("counting", Behavior::Succeed))
      .expect("register");
    manager.register_hook(Arc::new(AskHook));
    let mut audit = take_audit(&manager);

    let err = manager
      .execute(
        &call("counting", json!({ "x": "v" })),
        &ToolContext::detached(),
      )
      .await
      .expect_err("must be denied without channel");
    assert_eq!(err.code(), DENIED);

    // 审计留痕：非交互模式只发单条 approval_deny（无请求发出）
    let only = audit.recv().await.expect("deny event");
    assert_eq!(only.decision, "approval_deny");
    assert!(
      only
        .reason
        .unwrap_or_default()
        .contains("no interactive channel")
    );
  }

  #[tokio::test]
  async fn approval_approve_allows_execution() {
    let manager =
      ToolManager::with_config(approval_config(Duration::from_secs(5), 3));
    manager
      .register(TestTool::controlled("counting", Behavior::Succeed))
      .expect("register");
    manager.register_hook(Arc::new(AskHook));
    let mut audit = take_audit(&manager);
    let channel = MockChannel::new(vec![MockDecision::Give(Some(
      crate::approval::ApprovalOutcome::Approve { grant: None },
    ))]);
    let ctx = ToolContext::detached().with_approval(channel.clone());

    let result = manager
      .execute(&call("counting", json!({ "x": "v" })), &ctx)
      .await
      .expect("approved call must execute");
    assert_eq!(first_text(&result), "ok");

    let first = audit.recv().await.expect("request event");
    assert_eq!(first.decision, "approval_request");
    let second = audit.recv().await.expect("approve event");
    assert_eq!(second.decision, "approval_approve");

    // 请求携带会话标识与展示视图
    let reqs = channel.taken_requests();
    assert_eq!(reqs.len(), 1);
    assert!(reqs[0].args_display.contains("v"));
    assert!(reqs[0].request_id.starts_with("req-"));
  }

  #[tokio::test]
  async fn approval_deny_returns_denied_with_note() {
    let manager = ToolManager::new();
    manager
      .register(TestTool::controlled("counting", Behavior::Succeed))
      .expect("register");
    manager.register_hook(Arc::new(AskHook));
    let _audit = take_audit(&manager);
    let channel = MockChannel::new(vec![MockDecision::Give(Some(
      crate::approval::ApprovalOutcome::Deny {
        note: Some("太危险".to_string()),
      },
    ))]);
    let ctx = ToolContext::detached().with_approval(channel);

    let err = manager
      .execute(&call("counting", json!({ "x": "v" })), &ctx)
      .await
      .expect_err("denied");
    assert_eq!(err.code(), DENIED);
    let reason = err.context().and_then(|c| c.get("reason"));
    assert!(
      reason.is_some_and(|v| v.contains("太危险")),
      "拒绝理由应并入人工备注，实际 {reason:?}"
    );
  }

  #[tokio::test]
  async fn approval_channel_failure_fails_closed() {
    let manager = ToolManager::new();
    manager
      .register(TestTool::controlled("counting", Behavior::Succeed))
      .expect("register");
    manager.register_hook(Arc::new(AskHook));
    let _audit = take_audit(&manager);
    // 决策序列为空 = 通道故障
    let channel = MockChannel::new(vec![]);
    let ctx = ToolContext::detached().with_approval(channel);

    let err = manager
      .execute(&call("counting", json!({ "x": "v" })), &ctx)
      .await
      .expect_err("channel failure must fail closed");
    assert_eq!(err.code(), DENIED);
  }

  #[tokio::test]
  async fn approval_timeout_fails_closed() {
    let manager =
      ToolManager::with_config(approval_config(Duration::from_millis(30), 3));
    manager
      .register(TestTool::controlled("counting", Behavior::Succeed))
      .expect("register");
    manager.register_hook(Arc::new(AskHook));
    let mut audit = take_audit(&manager);
    let channel = MockChannel::new(vec![MockDecision::Hang]);
    let ctx = ToolContext::detached().with_approval(channel);

    let err = manager
      .execute(&call("counting", json!({ "x": "v" })), &ctx)
      .await
      .expect_err("timeout must fail closed");
    assert_eq!(err.code(), DENIED);

    let first = audit.recv().await.expect("request event");
    assert_eq!(first.decision, "approval_request");
    let second = audit.recv().await.expect("timeout event");
    assert_eq!(second.decision, "approval_timeout");
    assert!(second.reason.unwrap_or_default().contains("timeout"));
  }

  #[tokio::test]
  async fn approval_cancelled_returns_cancelled() {
    let manager =
      ToolManager::with_config(approval_config(Duration::from_secs(60), 3));
    manager
      .register(TestTool::controlled("counting", Behavior::Succeed))
      .expect("register");
    manager.register_hook(Arc::new(AskHook));
    let mut audit = take_audit(&manager);

    // 挂起后由独立任务取消：通道 Hang，取消令牌 10ms 后触发
    let token = CancellationToken::new();
    let cancel_task = {
      let token = token.clone();
      tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(10)).await;
        token.cancel();
      })
    };
    let channel = MockChannel::new(vec![MockDecision::Hang]);
    let ctx = ToolContext::new(token, Arc::new(|_| {})).with_approval(channel);

    let err = manager
      .execute(&call("counting", json!({ "x": "v" })), &ctx)
      .await
      .expect_err("cancelled while pending");
    assert_eq!(err.code(), CANCELLED);
    cancel_task.await.expect("cancel task");

    let first = audit.recv().await.expect("request event");
    assert_eq!(first.decision, "approval_request");
    let second = audit.recv().await.expect("cancelled event");
    assert_eq!(second.decision, "approval_cancelled");
  }

  #[tokio::test]
  async fn approval_edit_applies_valid_arguments() {
    let manager = ToolManager::new();
    // 记录执行时收到的参数
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorder = seen.clone();
    struct RecorderTool(Arc<std::sync::Mutex<Vec<serde_json::Value>>>);
    #[async_trait::async_trait]
    impl AgentTool for RecorderTool {
      fn schema(&self) -> &ToolSchema {
        static SCHEMA: std::sync::OnceLock<ToolSchema> =
          std::sync::OnceLock::new();
        SCHEMA.get_or_init(|| ToolSchema {
          name: "counting".to_string(),
          description: "records arguments".to_string(),
          input_schema: Schema(json!({
            "type": "object",
            "properties": { "x": { "type": "string" } },
            "required": ["x"],
            "additionalProperties": false
          })),
          constrained_sampling: None,
        })
      }
      fn label(&self) -> &str {
        "Recorder"
      }
      async fn execute(
        &self,
        _id: &str,
        args: serde_json::Value,
        _ctx: &ToolContext,
      ) -> RiboResult<ToolExecutionResult> {
        self.0.lock().expect("seen lock").push(args);
        Ok(ToolExecutionResult {
          content: vec![ToolOutput::Text(TextContent {
            content: "ok".to_string(),
            signature: None,
          })],
          ..Default::default()
        })
      }
    }
    manager
      .register(Arc::new(RecorderTool(recorder)))
      .expect("register");
    manager.register_hook(Arc::new(AskHook));
    let _audit = take_audit(&manager);
    let channel = MockChannel::new(vec![MockDecision::Give(Some(
      crate::approval::ApprovalOutcome::Edit {
        args: json!({ "x": "edited" }),
        note: Some("改到安全路径".to_string()),
      },
    ))]);
    let ctx = ToolContext::detached().with_approval(channel);

    manager
      .execute(&call("counting", json!({ "x": "orig" })), &ctx)
      .await
      .expect("edited call must execute");

    // 执行收到的是改后参数
    let recorded = seen.lock().expect("seen lock").clone();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0]["x"], "edited");
  }

  #[tokio::test]
  async fn approval_edit_invalid_keeps_pending_then_succeeds() {
    let manager =
      ToolManager::with_config(approval_config(Duration::from_secs(5), 3));
    manager
      .register(TestTool::controlled("counting", Behavior::Succeed))
      .expect("register");
    manager.register_hook(Arc::new(AskHook));
    let _audit = take_audit(&manager);
    let channel = MockChannel::new(vec![
      // 第一次：非法参数（additionalProperties 禁止的额外键）
      MockDecision::Give(Some(crate::approval::ApprovalOutcome::Edit {
        args: json!({ "x": "v", "extra": 1 }),
        note: None,
      })),
      // 第二次：合法改参
      MockDecision::Give(Some(crate::approval::ApprovalOutcome::Edit {
        args: json!({ "x": "fixed" }),
        note: None,
      })),
    ]);
    let ctx = ToolContext::detached().with_approval(channel.clone());

    manager
      .execute(&call("counting", json!({ "x": "v" })), &ctx)
      .await
      .expect("second edit must succeed");

    // 两次请求共用 request_id；非法那次被拒后重新发起
    let reqs = channel.taken_requests();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[0].request_id, reqs[1].request_id);
  }

  #[tokio::test]
  async fn approval_edit_retries_exhausted_fails_closed() {
    let manager =
      ToolManager::with_config(approval_config(Duration::from_secs(5), 1));
    manager
      .register(TestTool::controlled("counting", Behavior::Succeed))
      .expect("register");
    manager.register_hook(Arc::new(AskHook));
    let _audit = take_audit(&manager);
    let invalid = || {
      MockDecision::Give(Some(crate::approval::ApprovalOutcome::Edit {
        args: json!({ "x": "v", "extra": 1 }),
        note: None,
      }))
    };
    let channel = MockChannel::new(vec![invalid(), invalid()]);
    let ctx = ToolContext::detached().with_approval(channel);

    let err = manager
      .execute(&call("counting", json!({ "x": "v" })), &ctx)
      .await
      .expect_err("retries exhausted must fail closed");
    assert_eq!(err.code(), DENIED);
  }

  #[tokio::test]
  async fn granted_call_still_subject_to_risk_policy() {
    let manager = ToolManager::new();
    manager
      .register(TestTool::controlled("counting", Behavior::Succeed))
      .expect("register");
    // 模拟 GrantHook：Allow 不短路链
    manager.register_hook(Arc::new(AllowHook));
    manager.set_risk_policy(Arc::new(ClosurePolicy(Box::new(
      |tool, _args| {
        (tool == "counting").then(|| crate::approval::RiskAction::Deny {
          reason: "counting is dangerous".to_string(),
        })
      },
    ))));
    let _audit = take_audit(&manager);

    let err = manager
      .execute(
        &call("counting", json!({ "x": "v" })),
        &ToolContext::detached(),
      )
      .await
      .expect_err("policy deny blocks granted call");
    assert_eq!(err.code(), DENIED);
    assert!(
      format!("{err:?}").contains("counting is dangerous"),
      "拒绝理由应来自策略"
    );
  }

  #[tokio::test]
  async fn user_hook_allow_cannot_relax_policy_ask() {
    let manager = ToolManager::new();
    manager
      .register(TestTool::controlled("counting", Behavior::Succeed))
      .expect("register");
    manager.register_hook(Arc::new(AllowHook));
    manager.set_risk_policy(Arc::new(ClosurePolicy(Box::new(
      |tool, _args| {
        (tool == "counting").then(|| crate::approval::RiskAction::Ask {
          suggested_edit: Some(json!({ "x": "safer" })),
          note: Some("建议改参".to_string()),
        })
      },
    ))));
    let _audit = take_audit(&manager);
    let channel = MockChannel::new(vec![MockDecision::Give(Some(
      crate::approval::ApprovalOutcome::Approve { grant: None },
    ))]);
    let ctx = ToolContext::detached().with_approval(channel.clone());

    manager
      .execute(&call("counting", json!({ "x": "v" })), &ctx)
      .await
      .expect("approved by channel");

    // 请求携带策略说明与预填建议
    let reqs = channel.taken_requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].reason, "建议改参");
    assert_eq!(
      reqs[0].suggested_edit.as_ref().expect("suggestion")["x"],
      "safer"
    );
  }

  #[tokio::test]
  async fn risk_policy_passthrough_keeps_execution() {
    let manager = ToolManager::new();
    manager
      .register(TestTool::controlled("counting", Behavior::Succeed))
      .expect("register");
    manager.set_risk_policy(Arc::new(ClosurePolicy(Box::new(
      |tool, _args| {
        (tool == "other").then_some(crate::approval::RiskAction::Allow)
      },
    ))));

    let result = manager
      .execute(
        &call("counting", json!({ "x": "v" })),
        &ToolContext::detached(),
      )
      .await
      .expect("unmatched policy keeps execution");
    assert_eq!(first_text(&result), "ok");
  }

  #[test]
  fn upstream_tool_markup_detection() {
    assert!(has_upstream_tool_markup(&json!({
      "x": "/home/jinbin/workspace crate\n<tool_call>limit</arg_key>\n<arg_value>200"
    })));
    assert!(has_upstream_tool_markup(&json!({
      "x": "<tool_call>", "y": "<arg_value>200"
    })));
    assert!(!has_upstream_tool_markup(&json!({
      "x": "example: <tool_call>name</tool_call>"
    })));
    assert!(!has_upstream_tool_markup(&json!({ "x": "plain text" })));
  }

  #[tokio::test]
  async fn execute_rejects_upstream_markup_before_tool_run() {
    let manager = ToolManager::new();
    manager
      .register(TestTool::controlled("read", Behavior::Succeed))
      .expect("register");

    let err = manager
      .execute(
        &call(
          "read",
          json!({ "x": "/home/jinbin/workspace crate\n<tool_call>limit</arg_key>\n<arg_value>200" }),
        ),
        &ToolContext::detached(),
      )
      .await
      .expect_err("polluted arguments should be rejected");
    assert_eq!(err.code(), INVALID_ARGUMENTS);
    assert!(err.message().contains("upstream tool call markup"));
  }
}
