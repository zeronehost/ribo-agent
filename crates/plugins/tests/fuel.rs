//! fuel 模式独立进程用例。
//!
//! `PluginRuntime` 是 `OnceLock` 单例，`Engine` 的 `consume_fuel` 在进程
//! 初始化时固化——同一测试进程无法先跑默认配置再切 fuel 配置。本文件
//! 作为**独立集成测试二进制**运行，在进程最早处设置启动期环境变量，
//! 从而验证「改配置 + 重启进程」这条启用路径：
//!
//! 1. `enable_fuel` 通过 env 生效；
//! 2. `OnceLock` 语义不变（两次 `global()` 同一指针）；
//! 3. fuel 耗尽的死循环 guest 被中断，错误码为 `plugin.plugin_timeout`
//!    （结构化 `Trap::OutOfFuel` → Timeout，而不是 guest/宿主错误）。
//!
//! guest 用 plugin-demo 的 `spin`（无限循环），core wasm 经
//! `ComponentEncoder` 封装为组件后交给宿主。

use std::path::Path;
use std::process::Command;

use ra_plugins::acl::PluginAcl;
use ra_plugins::error::PLUGIN_TIMEOUT;
use ra_plugins::wasm::host::WasmPluginHost;
use ra_plugins::wasm::runtime::PluginRuntime;
use ra_tools::context::ToolContext;

/// 构建 plugin-demo guest 并封装为组件。
fn build_demo_component() -> Vec<u8> {
  let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
    .parent()
    .and_then(Path::parent)
    .expect("ra-plugins must live under the workspace root");
  let guest_manifest = workspace_root
    .join("examples")
    .join("plugin-demo")
    .join("Cargo.toml");
  let output = Command::new(env!("CARGO"))
    .arg("build")
    .arg("--manifest-path")
    .arg(&guest_manifest)
    .arg("--target")
    .arg("wasm32-unknown-unknown")
    .output()
    .expect("spawn guest build");
  assert!(
    output.status.success(),
    "guest build failed:\n{}",
    String::from_utf8_lossy(&output.stderr)
  );

  let core = workspace_root
    .join("target")
    .join("wasm32-unknown-unknown")
    .join("debug")
    .join("plugin_demo.wasm");
  let bytes = std::fs::read(&core)
    .unwrap_or_else(|e| panic!("read guest artifact {}: {e}", core.display()));
  let mut encoder = wit_component::ComponentEncoder::default();
  encoder
    .module(&bytes)
    .expect("guest must carry component-type metadata (wit-bindgen export!)");
  encoder.encode().expect("encode guest component")
}

#[tokio::test]
async fn fuel_enabled_process_interrupts_infinite_guest() {
  // SAFETY: 集成测试二进制内只有本文件一个用例，且在首次调用
  // PluginRuntime::global() 之前设置；无其它线程并发读取这些变量。
  unsafe {
    std::env::set_var("RIBO_PLUGINS_ENABLE_FUEL", "1");
    // 加载期也要花 fuel，死循环又要在 100ms epoch 到期前先烧完，
    // trap_reason 才会是 "fuel" 而不是 "epoch"。
    std::env::set_var("RIBO_PLUGINS_FUEL_LIMIT", "1000000");
  }

  let runtime = PluginRuntime::global().expect("fuel runtime init");
  assert!(runtime.cfg.enable_fuel, "fuel must be enabled from env");
  assert_eq!(runtime.cfg.fuel_limit, 1_000_000);
  let again = PluginRuntime::global().expect("runtime init again");
  assert!(
    std::ptr::eq(runtime, again),
    "OnceLock must keep the same runtime instance"
  );

  let wasm = build_demo_component();
  let host = WasmPluginHost::new().expect("host");
  let plugin = host
    .load(&wasm, None, &PluginAcl::default())
    .expect("load must succeed with fuel budget in list_tools store");
  let err = plugin
    .execute("spin", serde_json::json!({}), &ToolContext::detached())
    .await
    .expect_err("fuel must abort the infinite guest");
  assert_eq!(err.code(), PLUGIN_TIMEOUT, "got: {err}");
  let reason = err
    .context()
    .and_then(|ctx| ctx.get("trap_reason"))
    .expect("trap_reason context must be set by plugin_timeout");
  assert!(
    reason.to_lowercase().contains("fuel"),
    "structured OutOfFuel reason must reach the caller: {reason}"
  );
}
