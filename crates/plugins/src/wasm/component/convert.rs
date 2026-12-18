//! WIT 类型 ↔ 宿主类型转换层。
//!
//! 职责：
//!
//! - `tool-manifest`（WIT record）→ [`ToolManifest`]：
//!   `parameters` JSON 字符串反序列化、`timeout-hint-ms` 双向钳制、
//!   `memory-limit-bytes` 收窄到 `usize`；
//! - `tool-outcome`（WIT variant）→ `serde_json::Value`：错误类型化直译；
//! - 宿主侧载权威清单 JSON 解析（`parse_manifest`）：原 `wasm/abi.rs`
//!   的 JSON 解析平移——它与 guest ABI 无关，是宿主配置文件格式，
//!   `authority.rs` 复用其超时钳制语义。
//!
//! **信任链纪律**：guest 自述的 timeout 不可信，双向钳制到
//! [`MIN_TIMEOUT_HINT_MS`]..=[`MAX_TIMEOUT_HINT_MS`]；权威清单走同一
//! 解析函数保证两侧比较语义一致（不复制实现）。

use std::time::Duration;

use ra_core::error::RiboResult;

use crate::error::plugin_exec_failed;
use crate::traits::ToolManifest;
use crate::wasm::component::bindings::ribo::plugin::tool::{
  ToolError, ToolOutcome,
};
use crate::wasm::runtime::WasmRuntimeError;

/// `timeout_hint_ms` 下界（毫秒）：低于此值按此值生效——自述 0 会被
/// `epoch_ticks_for` 向上取整成 1 tick 立即杀死工具。
pub const MIN_TIMEOUT_HINT_MS: u64 = 100;
/// `timeout_hint_ms` 上界（毫秒）：guest 自述超时不可信（信任链）。
pub const MAX_TIMEOUT_HINT_MS: u64 = 60_000;

/// WIT `tool-manifest` 类型别名（bindgen 生成路径较长，收口在此）。
pub type WitToolManifest =
  crate::wasm::component::bindings::ribo::plugin::tool::ToolManifest;

/// WIT `tool-manifest` → 宿主 `ToolManifest`。
///
/// - `parameters`：WIT 侧为 JSON Schema 字符串，反序列化失败归
///   `plugin.plugin_exec_failed`（guest 自述问题，业务级）；
/// - `timeout_hint_ms`：双向钳制 [100, 60000] 后转 `Duration`；
/// - `memory_limit_bytes`：WIT 侧 `u64` 收窄到 `usize`（32/64 位平台
///   差异：超 `usize::MAX` 按「不覆写」处理，宿主默认上限仍兜底）。
pub fn wit_manifest_to_host(
  wit: WitToolManifest,
  plugin_id: &str,
) -> RiboResult<ToolManifest> {
  let parameters: serde_json::Value = serde_json::from_str(&wit.parameters)
    .map_err(|e| {
      plugin_exec_failed(
        plugin_id,
        "list_tools",
        &format!("bad parameters schema for tool `{}`: {e}", wit.name),
      )
    })?;
  Ok(ToolManifest {
    name: wit.name,
    description: wit.description,
    parameters,
    timeout_hint: wit.timeout_hint_ms.map(|ms| {
      Duration::from_millis(ms.clamp(MIN_TIMEOUT_HINT_MS, MAX_TIMEOUT_HINT_MS))
    }),
    idempotent: wit.idempotent,
    memory_limit_bytes: wit
      .memory_limit_bytes
      .and_then(|v| usize::try_from(v).ok())
      .filter(|&n| n > 0),
  })
}

/// WIT `tool-outcome` → 宿主 JSON 结果。
///
/// - `ok(json)`：结果字符串反序列化为 JSON；非法 JSON 归 `GuestError`
///   （guest 业务失败，可回灌 LLM）；
/// - `error(guest-error)`：guest 业务失败 → `GuestError`（可回灌）；
/// - `error(bad-request)`：guest 声明输入形状违约 → `GuestError`
///   （同码不同消息，便于诊断）。
pub(crate) fn tool_outcome_to_value(
  outcome: ToolOutcome,
) -> Result<serde_json::Value, WasmRuntimeError> {
  match outcome {
    ToolOutcome::Ok(json) => serde_json::from_str(&json).map_err(|e| {
      WasmRuntimeError::GuestError(format!("bad tool result json: {e}"))
    }),
    ToolOutcome::Error(ToolError::GuestError(msg)) => {
      Err(WasmRuntimeError::GuestError(msg))
    }
    ToolOutcome::Error(ToolError::BadRequest(msg)) => {
      Err(WasmRuntimeError::GuestError(format!("bad request: {msg}")))
    }
  }
}

/// 宿主侧载权威清单的解析结构（与 guest manifest JSON 同构：
/// `plugin_id` + `tools`）。
///
/// `ToolManifest.timeout_hint` 是 `Option<Duration>`，JSON 里是
/// `timeout_hint_ms: Option<u64>`——serde 不自动转换，显式 `From`。
#[derive(serde::Deserialize)]
struct RawToolManifest {
  name: String,
  description: String,
  parameters: serde_json::Value,
  #[serde(default)]
  timeout_hint_ms: Option<u64>,
  #[serde(default)]
  idempotent: bool,
  #[serde(default)]
  memory_limit_bytes: Option<usize>,
}

impl From<RawToolManifest> for ToolManifest {
  fn from(r: RawToolManifest) -> Self {
    ToolManifest {
      name: r.name,
      description: r.description,
      parameters: r.parameters,
      timeout_hint: r.timeout_hint_ms.map(|ms| {
        Duration::from_millis(
          ms.clamp(MIN_TIMEOUT_HINT_MS, MAX_TIMEOUT_HINT_MS),
        )
      }),
      idempotent: r.idempotent,
      memory_limit_bytes: r.memory_limit_bytes,
    }
  }
}

/// 权威清单 JSON 顶层结构。
#[derive(serde::Deserialize)]
struct RawPluginManifest {
  plugin_id: String,
  tools: Vec<RawToolManifest>,
}

/// 宿主侧载清单的解析结果（plugin_id + 工具清单）。
pub struct PluginManifest {
  /// 插件唯一 id（重复加载检测与审计留痕使用）。
  pub plugin_id: String,
  /// 插件自述的工具清单（名称、描述、超时等）。
  pub tools: Vec<ToolManifest>,
}

/// 解析宿主侧载 manifest JSON（权威清单 / 开发期配置）。
///
/// # Errors
///
/// - JSON 结构非法 / `plugin_id` 缺失 → `plugin.plugin_exec_failed`；
/// - 单工具超时自述超 60s → 钳制为 60s（不报错）。
pub fn parse_manifest(json: &[u8]) -> RiboResult<PluginManifest> {
  let raw: RawPluginManifest = serde_json::from_slice(json).map_err(|e| {
    plugin_exec_failed(
      "<unknown>",
      "manifest",
      &format!("bad manifest json: {e}"),
    )
  })?;
  Ok(PluginManifest {
    plugin_id: raw.plugin_id,
    tools: raw.tools.into_iter().map(ToolManifest::from).collect(),
  })
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::error::PLUGIN_EXEC_FAILED;

  #[test]
  fn timeout_hint_is_clamped_both_ways() {
    let mk = |ms: u64| WitToolManifest {
      name: "t".into(),
      description: "d".into(),
      parameters: "{}".into(),
      timeout_hint_ms: Some(ms),
      idempotent: false,
      memory_limit_bytes: None,
    };
    let low = wit_manifest_to_host(mk(0), "p").expect("low");
    assert_eq!(low.timeout_hint, Some(Duration::from_millis(100)));
    let high = wit_manifest_to_host(mk(600_000), "p").expect("high");
    assert_eq!(high.timeout_hint, Some(Duration::from_millis(60_000)));
    let ok = wit_manifest_to_host(mk(1500), "p").expect("ok");
    assert_eq!(ok.timeout_hint, Some(Duration::from_millis(1500)));
  }

  #[test]
  fn memory_limit_bytes_drops_none_zero_and_unrepresentable() {
    let limit = |v: Option<u64>| {
      let wit = WitToolManifest {
        name: "t".into(),
        description: "d".into(),
        parameters: "{}".into(),
        timeout_hint_ms: None,
        idempotent: false,
        memory_limit_bytes: v,
      };
      wit_manifest_to_host(wit, "p")
        .expect("manifest")
        .memory_limit_bytes
    };
    assert_eq!(limit(None), None);
    assert_eq!(limit(Some(0)), None);
    assert_eq!(limit(Some(4096)), Some(4096));
    // usize 窄于 u64 时，越界值同样被丢弃
    if usize::BITS < u64::BITS {
      assert_eq!(limit(Some(u64::MAX)), None);
    }
  }

  #[test]
  fn bad_parameters_schema_is_rejected() {
    let wit = WitToolManifest {
      name: "t".into(),
      description: "d".into(),
      parameters: "not json".into(),
      timeout_hint_ms: None,
      idempotent: false,
      memory_limit_bytes: None,
    };
    let err = wit_manifest_to_host(wit, "p").expect_err("bad schema");
    // plugins 域构造函数传入带前缀常量 PLUGIN_EXEC_FAILED，code() 原样返回；
    // 项目记忆中「裸 code」约定仅适用于传入裸 code 的域（如 config），不可泛化。
    assert_eq!(err.code(), PLUGIN_EXEC_FAILED);
  }

  #[test]
  fn tool_outcome_variants_map_to_results() {
    let ok =
      tool_outcome_to_value(ToolOutcome::Ok(r#"{"x":1}"#.into())).expect("ok");
    assert_eq!(ok["x"], 1);
    assert!(matches!(
      tool_outcome_to_value(ToolOutcome::Error(ToolError::GuestError("boom".into()))),
      Err(WasmRuntimeError::GuestError(ref s)) if s == "boom"
    ));
    assert!(matches!(
      tool_outcome_to_value(ToolOutcome::Error(ToolError::BadRequest("shape".into()))),
      Err(WasmRuntimeError::GuestError(ref s)) if s.contains("bad request")
    ));
    assert!(matches!(
      tool_outcome_to_value(ToolOutcome::Ok("bad json".into())),
      Err(WasmRuntimeError::GuestError(_))
    ));
  }

  #[test]
  fn authority_manifest_json_clamps_timeout() {
    let json = br#"{"plugin_id":"p","tools":[{"name":"t","description":"d","parameters":{},"timeout_hint_ms":999999}]}"#;
    let m = parse_manifest(json).expect("manifest");
    assert_eq!(m.plugin_id, "p");
    assert_eq!(m.tools[0].timeout_hint, Some(Duration::from_millis(60_000)));
  }
}
