//! WASM 组件执行引擎与取消机制。
//!
//! 核心模型（组件-only）：
//!
//! - **进程级单例**：`Engine` + 唯一 epoch 推进线程 + `CompiledCache`
//!   收归 [`PluginRuntime`]（`OnceLock`），任意数量的
//!   `WasmPluginHost` 共享同一 `&'static PluginRuntime`——epoch 推进
//!   频率与 host 数量无关（多 host 各自 spawn ticker 会让 epoch
//!   翻倍推进、所有 Store 提前到期）；
//! - **Stateless Store**：每次 `execute` 新建 `Store + 组件实例`，并发
//!   调用天然隔离、无状态串台；`Component` 编译一次全局缓存（blake3 键）；
//! - **取消不推 epoch**：`engine.increment_epoch()` 只允许出现在
//!   `PluginRuntime::start` 的独立 OS 线程闭包中（实现禁令）；
//!   取消信号只经 `CancellationToken` 传播，每 Store 独立 deadline。
//!
//! `Store: !Send`——`Store::new` + `bindings.instantiate` + 执行全部在
//! `spawn_blocking` 闭包内完成，闭包边界即 `Send` 边界。
//!
//! 错误分类为「结构化 Trap + wasmtime 资源措辞」两类；ACL / 配额拒绝
//! 由 WIT `result` 类型化返回（见 `component/host`）。

use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use lru::LruCache;
use tokio_util::sync::CancellationToken;
use wasmtime::component::Component;

use crate::acl::PluginAcl;
use crate::config::PluginRuntimeConfig;
use crate::error::{
  plugin_exec_failed, plugin_internal, plugin_timeout, truncate_error,
};
use crate::wasm::hostfns::LogRateLimiter;
use crate::wasm::storage::Storage;

mod engine_and_cache;
pub(crate) use engine_and_cache::*;
pub use engine_and_cache::{
  CompiledCache, HostDenial, HostState, HostStateSnapshot, PluginRuntime,
};

mod trap_and_tool;
pub use trap_and_tool::run_tool;
#[allow(unused_imports)]
pub(crate) use trap_and_tool::*;

#[cfg(test)]
mod tests {
  use super::*;

  // 编译期契约断言

  /// `HostState` 必须 `Send + 'static`（作为 Store data 进入
  /// spawn_blocking 闭包的前提）。
  #[test]
  fn host_state_is_send_and_static() {
    fn assert_send_static<T: Send + 'static>() {}
    assert_send_static::<HostState>();
  }

  /// `HostStateSnapshot` 必须 `Clone + Debug + Send + Sync`（owned 快照
  /// 在 host function 闭包内使用）。
  #[test]
  fn host_state_snapshot_derives() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<HostStateSnapshot>();
    fn assert_clone_debug<T: Clone + core::fmt::Debug>() {}
    assert_clone_debug::<HostStateSnapshot>();
  }

  /// `component::Linker<HostState>` 必须可跨线程共享：`Arc<Linker>` 跨
  /// execute 复用的前提。若失败退回每次执行构建。
  #[test]
  fn linker_is_sync() {
    fn assert_sync<S: Sync>() {}
    // component::Linker<T> 的 Store 数据约束为 T: Send + 'static
    fn f<T: Send + 'static>() {
      assert_sync::<wasmtime::component::Linker<T>>();
    }
    f::<HostState>();
  }

  /// `StoreLimits` 可用：`runtime` feature 已开启的证明。
  #[test]
  fn store_limits_available() {
    let _ = wasmtime::StoreLimitsBuilder::new();
  }

  // epoch_ticks_for（ceil）

  #[test]
  fn epoch_ticks_round_up() {
    assert_eq!(epoch_ticks_for(Duration::from_millis(15)), 2);
    assert_eq!(epoch_ticks_for(Duration::from_millis(10)), 1);
    assert_eq!(epoch_ticks_for(Duration::from_millis(1)), 1);
    assert_eq!(epoch_ticks_for(Duration::from_secs(2)), 200);
    assert_eq!(epoch_ticks_for(Duration::from_millis(0)), 1);
  }

  // trap 载荷剥离与错误分类（取消精确匹配 + 防回归）

  #[test]
  fn trap_payload_extracts_first_marker() {
    assert_eq!(trap_payload("wasm trap: cancelled"), Some("cancelled"));
    assert_eq!(
      trap_payload(
        "error while executing at wasm://...\nCaused by:\n  wasm trap: cancelled"
      ),
      Some("cancelled")
    );
    // payload 自身含 "wasm trap: " 时取第一个
    assert_eq!(
      trap_payload("wasm trap: a wasm trap: b"),
      Some("a wasm trap: b")
    );
    assert_eq!(trap_payload("no marker here"), None);
  }

  #[test]
  fn cancel_message_is_matched_exactly() {
    assert!(is_cancel_message("cancelled"));
    assert!(is_cancel_message("wasm trap: cancelled"));
    assert!(!is_cancel_message("operation cancelled by upstream"));
    assert!(!is_cancel_message("wasm trap: guest business cancelled"));
    assert!(!is_cancel_message(""));
  }

  #[test]
  fn cancel_trap_classifies_as_cancelled() {
    assert!(matches!(
      classify_wasmtime_error(wasmtime::Error::msg("cancelled")),
      WasmRuntimeError::Cancelled
    ));
    assert!(matches!(
      classify_guest_call_error(wasmtime::Error::msg("wasm trap: cancelled")),
      WasmRuntimeError::Cancelled
    ));
  }

  #[test]
  fn resource_messages_are_classified() {
    let inst = |e: wasmtime::Error| classify_wasmtime_error(e);

    // epoch / 内存超限措辞候选集合（wasmtime 50 实测措辞 + 旧版候选）→ Timeout
    for msg in [
      "wasm trap: interrupt", // wasmtime 50：epoch interruption
      "epoch deadline exceeded during yield", // 旧版措辞（保留兼容）
      "memory minimum size of 1024 pages exceeds memory limits", // wasmtime 50：StoreLimits
      "MemoryError: out of memory", // 旧版措辞（保留兼容）
    ] {
      let err = inst(wasmtime::Error::msg(msg));
      assert!(
        matches!(err, WasmRuntimeError::Timeout(_)),
        "msg `{msg}` got {err:?}"
      );
    }

    // 未识别 → Internal（保守默认）
    let err = inst(wasmtime::Error::msg("some unknown failure"));
    assert!(matches!(err, WasmRuntimeError::Internal(_)));
  }

  #[test]
  fn guest_call_trap_falls_back_to_guest_error() {
    let err =
      classify_guest_call_error(wasmtime::Error::msg("wasm trap: unreachable"));
    assert!(
      matches!(err, WasmRuntimeError::GuestError(_)),
      "got {err:?}"
    );
  }

  #[test]
  fn plugin_runtime_global_is_singleton() {
    let r1 = PluginRuntime::global().expect("runtime init");
    let r2 = PluginRuntime::global().expect("runtime init again");
    assert!(
      std::ptr::eq(r1, r2),
      "global() must return the same instance"
    );
  }

  #[test]
  fn structured_trap_classification_precedes_strings() {
    let cfg = PluginRuntimeConfig::default();
    let engine = build_engine(&cfg).expect("engine");
    let wasm = wat::parse_str(r#"(module (func (export "boom") unreachable))"#)
      .expect("valid wat");
    let module = wasmtime::Module::new(&engine, wasm).expect("module");
    let mut store = wasmtime::Store::new(&engine, ());
    // 本测试自建 Engine，但进程 ticker 仍会推进全局 epoch：默认 deadline
    // 为 0 会先于目标 trap 触发 Interrupt，需显式关闭（同 GuestBufs 测试）
    store.set_epoch_deadline(u64::MAX);
    let instance =
      wasmtime::Instance::new(&mut store, &module, &[]).expect("instance");
    let boom = instance
      .get_typed_func::<(), ()>(&mut store, "boom")
      .expect("boom export");
    let err = boom
      .call(&mut store, ())
      .expect_err("unreachable must trap");

    let structured = classify_trap(&err).expect("structured trap in chain");
    assert!(
      matches!(structured, WasmRuntimeError::GuestError(ref r) if r.contains("unreachable")),
      "got {structured:?}"
    );
    assert!(matches!(
      classify_guest_call_error(err),
      WasmRuntimeError::GuestError(_)
    ));
    // 纯字符串错误（无 Trap 载荷）仍走兜底，行为不变
    assert!(matches!(
      classify_guest_call_error(wasmtime::Error::msg("wasm trap: unreachable")),
      WasmRuntimeError::GuestError(_)
    ));
  }

  #[test]
  fn fuel_exhaustion_classifies_as_timeout() {
    let cfg = PluginRuntimeConfig {
      enable_fuel: true,
      ..PluginRuntimeConfig::default()
    };
    let engine = build_engine(&cfg).expect("fuel engine");
    let wasm = wat::parse_str(r#"(module (func (export "spin") (loop br 0)))"#)
      .expect("valid wat");
    let module = wasmtime::Module::new(&engine, wasm).expect("module");
    let mut store = wasmtime::Store::new(&engine, ());
    store.set_epoch_deadline(u64::MAX); // 隔离 ticker 干扰，只验 fuel trap
    store.set_fuel(64).expect("set fuel");
    let instance =
      wasmtime::Instance::new(&mut store, &module, &[]).expect("instance");
    let spin = instance
      .get_typed_func::<(), ()>(&mut store, "spin")
      .expect("spin export");
    let err = spin.call(&mut store, ()).expect_err("fuel must run out");

    let classified = classify_trap(&err).expect("structured fuel trap");
    assert!(
      matches!(classified, WasmRuntimeError::Timeout(ref r) if r.contains("fuel")),
      "got {classified:?}"
    );
    assert!(matches!(
      classify_wasmtime_error(err),
      WasmRuntimeError::Timeout(_)
    ));
  }

  /// 最小组件 WAT：只含一个空 core 模块，可被 `Component::new` 编译。
  fn tiny_component(seed: u8) -> Vec<u8> {
    wat::parse_str(format!(r#"(component (core module (memory {seed})))"#))
      .expect("valid component wat")
  }

  #[test]
  fn compiled_cache_evicts_least_recently_used() {
    let engine = build_engine(&PluginRuntimeConfig::default()).expect("engine");
    let cache = CompiledCache::new(2);
    let compile = |seed| {
      let wasm = tiny_component(seed);
      cache.get_or_compile(&engine, &wasm).expect("compile")
    };
    let c1 = compile(1);
    let c2 = compile(2);
    // touch c1 → c2 成为 LRU
    let c1_again = compile(1);
    assert!(Arc::ptr_eq(&c1, &c1_again));
    let _c3 = compile(3);
    assert_eq!(cache.len(), 2, "must never exceed configured capacity");
    let c2_again = compile(2);
    assert!(
      !Arc::ptr_eq(&c2, &c2_again),
      "LRU entry must have been evicted and recompiled"
    );
  }

  #[test]
  fn compiled_cache_hits_by_content_hash() {
    let runtime = PluginRuntime::global().expect("runtime init");
    let wasm1 = tiny_component(1);
    let c1 = runtime
      .compiled_cache
      .get_or_compile(&runtime.engine, &wasm1)
      .expect("compile 1");
    let c1_again = runtime
      .compiled_cache
      .get_or_compile(&runtime.engine, &wasm1)
      .expect("compile 1 again");
    assert!(
      Arc::ptr_eq(&c1, &c1_again),
      "same bytes must hit the same Component"
    );

    // 内容不同 → 缓存未命中 → 新 Component
    let wasm2 = tiny_component(2);
    let c2 = runtime
      .compiled_cache
      .get_or_compile(&runtime.engine, &wasm2)
      .expect("compile 2");
    assert!(
      !Arc::ptr_eq(&c1, &c2),
      "different bytes must not share Component"
    );
  }

  #[test]
  fn poisoned_compiled_cache_propagates_error_without_panicking() {
    let engine = build_engine(&PluginRuntimeConfig::default()).expect("engine");
    let cache = CompiledCache::new(2);
    // 制造 poison：在 scoped 线程中持锁 panic，catch_unwind 只在线程内
    // 吸收 panic，Mutex 的 poison 标记仍会被设置
    std::thread::scope(|scope| {
      scope.spawn(|| {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
          let _guard = cache.entries.lock().expect("lock");
          panic!("simulate panic inside critical section");
        }));
      });
    });
    assert!(
      cache.entries.is_poisoned(),
      "setup must poison the cache mutex"
    );

    // 这些诊断入口在 poison 状态下也不得 panic
    let _ = format!("{cache:?}");
    let _ = cache.len();

    let wasm = tiny_component(1);
    let err = cache
      .get_or_compile(&engine, &wasm)
      .expect_err("poison must propagate as Err, not panic");
    assert!(
      err.to_string().contains("poison"),
      "error should describe the poisoned mutex, got: {err}"
    );
  }
}
