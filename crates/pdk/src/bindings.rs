//! guest 侧 WASM 组件绑定：由 `wit-bindgen` 生成。
//!
//! 仅 `wasm32` 目标可用：本模块生成组件导出所需的 `Guest` trait、
//! WIT 类型（`ToolManifest` / `ToolOutcome`）与四个 host import 接口
//! （`log` / `storage` / `http` / `events`）。
//!
//! `#[ribo_plugin]` 宏在插件 crate 里生成 `impl Guest` 并调用本模块
//! 导出的 `export!` 宏（跨 crate 组合，故开启 `pub_export_macro`）。

wit_bindgen::generate!({
  world: "plugin",
  path: "../../wit/plugin.wit",
  pub_export_macro: true,
});

// 稳定宏侧引用的类型路径：`ToolManifest` / `ToolOutcome` 由 `generate!`
// 直接生成在本模块根（world 的 `use tool.{...}` 会把类型提升到 world
// 模块），再 re-export 会触发 E0255；`ToolError` 仅定义在
// `ribo::plugin::tool` 子模块，这里单独转出，使 PDK 内部与宏侧都能用
// `::ra_plug_pdk::bindings::{ToolManifest, ToolOutcome, ToolError}`。
pub use ribo::plugin::tool::ToolError;

/// 把 PDK 的工具描述符转换为 WIT `tool-manifest`。
///
/// `parameters` 由宿主侧 JSON Schema 字符串直接承载（不做二次解析）；
/// `timeout_hint_ms` / `memory_limit_bytes` 的 `usize` 收窄为 `u64`
/// （宿主侧再钳制，见 component/convert.rs）。
pub fn to_wit_manifest(entry: &crate::ToolEntry) -> ToolManifest {
  ToolManifest {
    name: entry.meta.name.to_string(),
    description: entry.meta.description.to_string(),
    parameters: (entry.meta.parameters_fn)().to_string(),
    timeout_hint_ms: entry.meta.timeout_hint_ms,
    idempotent: entry.meta.idempotent,
    memory_limit_bytes: entry.meta.memory_limit_bytes.map(|b| b as u64),
  }
}

/// 把工具执行结果转换为 WIT `tool-outcome`（错误类型化直译）。
///
/// `Err` 文案按 UTF-8 边界截断（与宿主侧 `truncate_error` 同语义）。
pub fn to_wit_outcome(
  outcome: Result<serde_json::Value, String>,
) -> ToolOutcome {
  match outcome {
    Ok(value) => ToolOutcome::Ok(value.to_string()),
    Err(reason) => ToolOutcome::Error(ToolError::GuestError(
      crate::truncate_error(&reason, crate::ERROR_TRUNCATE_BYTES),
    )),
  }
}

/// 组件 `execute` 导出的共享实现：解析 args-json（宿主已透传信封）→
/// 解包 config → 派发工具 → 转 WIT outcome。由 `#[ribo_plugin]` 宏
/// 生成的 `impl Guest::execute` 直接调用。
pub fn execute(
  tools: &[crate::ToolEntry],
  name: &str,
  args_json: &str,
) -> ToolOutcome {
  let outcome = (|| -> Result<serde_json::Value, String> {
    let parsed: serde_json::Value = serde_json::from_str(args_json)
      .map_err(|e| format!("bad args json: {e}"))?;
    let (cfg, args) = crate::unwrap_envelope(parsed);
    crate::dispatch(tools, name, cfg, args)
  })();
  to_wit_outcome(outcome)
}
