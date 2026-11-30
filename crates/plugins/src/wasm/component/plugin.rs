//! 组件 Linker 构建。
//!
//! 宿主只接受组件二进制；非法字节由 `Component::new` 原生报错。

use ra_core::error::RiboResult;

use crate::wasm::component::bindings::Plugin;
use crate::wasm::runtime::HostState;

use wasmtime::component::{HasSelf, Linker};

/// 构建组件 `Linker<HostState>`：一次性注册四个能力接口 + tool marker，
/// 由 `WasmPluginHost` 构建一次并以 `Arc` 复用（`instantiate` 只读）。
///
/// # Errors
///
/// 接口注册失败 → `plugin.plugin_internal`。
pub fn build_component_linker(
  engine: &wasmtime::Engine,
) -> RiboResult<Linker<HostState>> {
  let mut linker = Linker::new(engine);
  Plugin::add_to_linker::<_, HasSelf<_>>(&mut linker, |state| state)
    .map_err(|e| crate::error::plugin_internal("component linker", e))?;
  Ok(linker)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn component_linker_builds() {
    let mut config = wasmtime::Config::new();
    config.wasm_component_model(true);
    let engine = wasmtime::Engine::new(&config).expect("engine");
    let linker = build_component_linker(&engine).expect("linker");
    let _ = linker;
  }
}
