//! WASM 宿主层单元测试。
//!
//! - 组件层的类型转换 / Linker 构建 / 缓存 / 错误分类由各模块单测覆盖；
//! - 端到端测试在 `examples/plugin-demo/tests/e2e.rs`，用真实组件 guest；
//! - 与 ABI 无关的判定逻辑测试（DNS 守卫 / 限流）在此。

use crate::wasm::hostfns::ensure_addrs_allowed;

/// 场景（单元级）：解析结果命中保留段（RFC1918 / 元数据端点）
/// 被拒（错误文案含 `blocked address` 与具体 IP）；保留段外放行。
#[test]
fn dns_guard_rejects_private_resolutions() {
  let addrs: Vec<std::net::SocketAddr> = vec![
    "192.168.1.5:80".parse().expect("addr"),
    "169.254.169.254:80".parse().expect("addr"),
  ];
  let err = ensure_addrs_allowed(addrs.into_iter())
    .expect_err("private resolution must be blocked");
  assert!(err.to_string().contains("blocked address"), "got: {err}");

  let public: Vec<std::net::SocketAddr> =
    vec!["93.184.216.34:80".parse().expect("addr")];
  assert!(
    ensure_addrs_allowed(public.into_iter()).is_ok(),
    "non-reserved addresses must pass the guard"
  );
}
