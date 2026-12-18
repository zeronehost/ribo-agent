//! 决策型工具钩子：before / after 扩展点与审计事件。
//!
//! 与插件 `on_event` 是两套机制（不混用、不合并）：
//! - 插件 `on_event`：对外隔离，不 await、返回值丢弃；
//! - 本钩子：宿主开发者扩展点，await 串行链，返回值参与决策。

use std::time::Duration;

use ra_core::message::ToolCall;
use serde_json::Value;

use crate::context::ToolContext;
use crate::types::ToolExecutionResult;

/// 每钩子每相位的默认执行预算。
///
/// 可经 [`crate::manager::ToolManagerConfig::hook_timeout`] 覆盖；
/// 超时按 fail-closed 收敛（before → Deny，after → Passthrough）。
pub const DEFAULT_HOOK_TIMEOUT: Duration = Duration::from_secs(5);

/// 审计事件通道容量（有界队列；满载即丢弃，绝不阻塞执行链）。
pub const AUDIT_CHANNEL_CAPACITY: usize = 64;

/// before 相位决策：放行 / 拒绝 / 改参 / 转人工。
///
/// - `Allow { args: None }`：原样放行；
/// - `Allow { args: Some }`：改参，manager 重新过 schema 校验后，
///   **下一个 before 钩子看到改后参数**（链上最新状态）；
/// - `Deny`：拒绝执行，`reason` 进 `is_error` 结果回灌 LLM；
/// - `Ask`：转人工审批。当前按 fail-closed 拒绝处理（审计留痕），
///   接入真审批通道时只需改写实现，trait 签名不变。
#[derive(Debug, Clone)]
pub enum BeforeDecision {
  /// 放行；`Some` 为改参（重新过 schema 校验，失败按 Deny 处理）。
  Allow {
    /// 改参后的新参数；`None` = 原样放行。
    args: Option<Value>,
  },
  /// 拒绝执行；reason 回灌。
  Deny {
    /// 拒绝理由，以 `tool.denied` 错误回灌模型。
    reason: String,
  },
  /// 转人工审批（按 Deny 收敛）。
  Ask,
}

/// after 相位决策：透传 / 改写内容 / 提前终止。
///
/// - `Patch` 只覆盖 `content`；usage、details、终止标记**默认保留
///   原值**——Patch 定位是内容改写（脱敏 / 补充说明），不改执行结论；
/// - `EarlyStop` 终止本轮剩余工具批的调度（已发射的照常完成），
///   该调用自身的结果照常回灌。
#[derive(Debug, Clone)]
pub enum AfterDecision {
  /// 原样透传。
  Passthrough,
  /// 字段级覆盖结果内容（下一个 after 钩子看到改后内容）。
  Patch {
    /// 覆盖后的内容块列表。
    content: Vec<crate::types::ToolOutput>,
  },
  /// 提前终止剩余工具批调度。
  EarlyStop {
    /// 终止理由，进审计事件留痕。
    reason: String,
  },
}

/// 审计事件：钩子决策留痕，供宿主审计日志消费。
///
/// 参数只带**键名摘要**（不含值），敏感数据不入审计通道。
#[derive(Debug, Clone)]
pub struct HookAuditEvent {
  /// 工具名。
  pub tool: String,
  /// 工具调用 ID。
  pub call_id: String,
  /// 相位。
  pub phase: HookPhase,
  /// 决策（`allow` / `deny` / `ask` / `patch` / `early_stop` /
  /// `hook_timeout` / `hook_panicked`）。
  pub decision: String,
  /// 拒绝或终止理由（透传 / 放行为 `None`）。
  pub reason: Option<String>,
  /// 钩子链总耗时（毫秒）。
  pub duration_ms: u64,
  /// 参数键名摘要（顶层键，递归一层；不含值）。
  pub arg_keys: Vec<String>,
}

/// 审计事件相位。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookPhase {
  /// 执行前。
  Before,
  /// 执行后。
  After,
}

/// 决策型工具钩子 trait：宿主开发者扩展点。
///
/// 多个钩子按**注册顺序**串行执行；before 链上 `Allow { Some }` 改参
/// 后下一钩子看到改后参数，after 链上 `Patch` 后下一钩子看到改后结果。
///
/// fail-closed（manager 侧收敛，实现者无需自处理）：
/// - before 超时 / panic / `Ask` → 按 `Deny` 处理；
/// - after 超时 / panic → 按 `Passthrough` 处理（保留已执行的原结果）。
#[async_trait::async_trait]
pub trait ToolHook: Send + Sync {
  /// 工具执行前调用（schema 校验之后、实际执行之前）。
  async fn before_tool_call(
    &self,
    call: &ToolCall,
    ctx: &ToolContext,
  ) -> BeforeDecision;

  /// 工具执行成功后调用（截断层之前；执行失败路径不进入本相位）。
  async fn after_tool_call(
    &self,
    call: &ToolCall,
    result: &ToolExecutionResult,
    ctx: &ToolContext,
  ) -> AfterDecision;
}

/// 提取参数的键名摘要：顶层键 + 对象值递归一层，不含任何值。
pub fn arg_keys_digest(args: &Value) -> Vec<String> {
  let mut keys = Vec::new();
  match args {
    Value::Object(map) => {
      for (key, value) in map {
        keys.push(key.clone());
        if let Value::Object(inner) = value {
          for inner_key in inner.keys().take(8) {
            keys.push(format!("{key}.{inner_key}"));
          }
        }
      }
    }
    other => {
      // 非对象参数只记录类型形态，不取值
      keys.push(match other {
        Value::Null => "null".to_string(),
        Value::Bool(_) => "bool".to_string(),
        Value::Number(_) => "number".to_string(),
        Value::String(_) => "string".to_string(),
        Value::Array(_) => "array".to_string(),
        Value::Object(_) => unreachable!("matched above"),
      });
    }
  }
  keys
}

#[cfg(test)]
mod tests {
  use serde_json::json;

  use super::*;

  // 场景：对象参数取顶层键与一层嵌套键。
  // 预期：只含键名，不含值；键序与插入序无关（serde_json 按字典序
  // 迭代），断言前排序。
  #[test]
  fn arg_keys_digest_returns_key_names_only() {
    let args = json!({
      "path": "/etc/passwd",
      "opts": { "mode": "a", "flag": true },
      "count": 3
    });
    let mut keys = arg_keys_digest(&args);
    keys.sort();

    assert_eq!(
      keys,
      vec!["count", "opts", "opts.flag", "opts.mode", "path"]
    );
  }

  // 场景：非对象参数。
  // 预期：只记录类型形态。
  #[test]
  fn arg_keys_digest_non_object_returns_type_tag() {
    assert_eq!(arg_keys_digest(&json!("secret")), vec!["string"]);
    assert_eq!(arg_keys_digest(&json!([1, 2])), vec!["array"]);
  }

  // 场景：嵌套对象键超过 8 个。
  // 预期：嵌套摘要截断到 8 个。
  #[test]
  fn arg_keys_digest_caps_nested_keys() {
    let mut map = serde_json::Map::new();
    for i in 0..12 {
      map.insert(format!("k{i}"), json!(i));
    }
    let args = json!({ "outer": Value::Object(map) });
    let keys = arg_keys_digest(&args);

    assert_eq!(keys.len(), 9); // 顶层 1 + 嵌套 8
  }
}
