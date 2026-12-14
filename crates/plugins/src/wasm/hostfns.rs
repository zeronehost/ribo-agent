//! 可复用的宿主能力判定逻辑（与 ABI 无关的「判定内核」）。
//!
//! 本模块只保留与 ABI 无关的判定逻辑，由 `component::host` 的 Host trait
//! 实现消费：
//!
//! - `LogRateLimiter` / `now_ms`：日志限流（单调时钟窗口）；
//! - `host_http_get` + `HttpProxyError`：UrlPolicy + DNS 守卫 + 禁重定向
//!   + 响应体上限 + 取消 `select!`；
//! - `build_http_client` / `DnsGuardResolver` / `ensure_addrs_allowed`：
//!   进程级受限 HTTP 客户端（SSRF 三层）。
//!
//! 所有 guest 可控长度在 host function 入口处先检查上限再进入业务
//! 处理（`StoreLimits` 只约束 guest 线性内存，管不到 host 堆上的 Vec）。
//! 组件模型 canonical ABI 在 lift `String` / `List` 参数时已按 guest
//! 线性内存中的长度完成 host 侧分配，入口检查无法避免该次分配；
//! 分配规模由 guest 线性内存上限（`StoreLimits`）收敛。

use std::sync::Arc;
use std::sync::{
  OnceLock,
  atomic::{AtomicU64, Ordering},
};
use std::time::Duration;

use ra_core::error::RiboResult;

use crate::config::PluginRuntimeConfig;
use crate::error::plugin_internal;
use crate::wasm::runtime::HostStateSnapshot;

// guest 可控输入长度上限（DoS 边界）
// 四条纪律：① 每个 guest 可控长度参数都必须有上限；② 上限判定必须在
// host 侧入口处；③ 判定先于业务处理（lift 分配规模由 guest 线性内存
// 上限收敛）；④ 越界 → 类型化错误 variant → 业务级失败（可回灌 LLM）。
// storage 语义的 MAX_KEY_LEN / MAX_VALUE_LEN 定义在 storage.rs，
// 本文件定义 HTTP / 日志相关常量。

/// http 请求 JSON 长度上限。
pub const MAX_REQ_LEN: usize = 64 * 1024;
/// 日志文本长度上限。
pub const MAX_LOG_LEN: usize = 16 * 1024;

/// 本 crate 私有的单调毫秒函数（限流窗口基准）。
///
/// **不要用 `ra_core::utils::time::now_ms()`**：该函数返回 i64 UTC 时间戳
/// （wall-clock 可能被 NTP / 手动校时回拨，导致限流窗口错乱）；
/// 限流窗口必须用单调时钟。毫秒精度仅作窗口起点，不需纳秒。
pub(crate) fn now_ms() -> u64 {
  static BASE: OnceLock<std::time::Instant> = OnceLock::new();
  BASE
    .get_or_init(std::time::Instant::now)
    .elapsed()
    .as_millis() as u64
}

/// 插件级日志限流器（Send + Sync，作为 `Arc` 放进 HostState）。
///
/// 每个 [`Storage`](crate::wasm::storage::Storage) / 限流器即单插件实例
/// （挂 `Arc<PluginShared>`），内部无需按 plugin_id 分表。
///
/// 实现要点：
///
/// ① 窗口滚动用 CAS（`try_update`，原 `fetch_update`），不用「load → 比较 → store」；
/// ② 计数用 `fetch_add`；**窗口一旦滚动，必须同步把 `count` 归零**
///    ——否则第二窗口起 `count` 永远 ≥ burst，限流永久失效；
/// ③ burst 内直接放行，超出后按 `rate_per_sec` 采样放行；
/// ④ 超配额**不返回错误**（调用方直接丢弃，避免插件因日志被限而报错）；
/// ⑤ 允许丢弃一个窗口的余量——限流的目的是防洪水而非精确 QoS。
#[derive(Debug)]
pub struct LogRateLimiter {
  count: AtomicU64,
  window_start: AtomicU64,
  window: Duration,
  burst: u64,
  rate_per_sec: u64,
}

impl LogRateLimiter {
  /// 以进程配置构造（burst / rate 注入，不再硬编码 200 条 / 50 per s）。
  pub fn new(cfg: &PluginRuntimeConfig) -> Self {
    Self {
      count: AtomicU64::new(0),
      window_start: AtomicU64::new(now_ms()),
      window: Duration::from_secs(1),
      burst: cfg.log_burst,
      rate_per_sec: cfg.log_rate_per_sec,
    }
  }

  /// 判定本条日志是否放行：窗口内计数 < burst 直接放行；超出后按
  /// `rate_per_sec` 采样。窗口滚动成功者负责把 count 清零：**滚动必须重置计数**，否则第二窗口起限流永久失效。
  pub fn allow(&self) -> bool {
    let window_ms = self.window.as_millis() as u64;
    let now = now_ms();
    // ① 窗口滚动（CAS：仅当窗口确实过期才前进）；只有滚动成功的线程
    //    负责把 count 清零（两步间竞态可接受，限流非热路径）
    let rolled = self
      .window_start
      .try_update(Ordering::Relaxed, Ordering::Relaxed, |start| {
        if now.saturating_sub(start) >= window_ms {
          Some(now)
        } else {
          None
        }
      })
      .is_ok();
    if rolled {
      self.count.store(0, Ordering::Relaxed);
    }
    // ② 计数自增
    let count = self.count.fetch_add(1, Ordering::Relaxed);
    // ③ burst 内直接放行
    if count < self.burst {
      return true;
    }
    // ④ 超出 burst 后按 rate_per_sec 采样放行
    self.rate_per_sec > 0 && count.is_multiple_of(self.rate_per_sec)
  }
}

// http-proxy（sync/async 桥接 + SSRF 三层的前两层）

/// host function 内部私有错误。组件模型下由 `component/host.rs` 统一
/// 映射为 WIT 类型化 `result`（`HttpError::Forbidden` / `Failed` 等），
/// 不再经文本 trap 前缀传递。`Display` 仍保留用于宿主日志。
#[derive(Debug, thiserror::Error)]
pub(crate) enum HttpProxyError {
  /// ACL 未授权 → WIT `HttpError::Forbidden`。
  #[error("denied capability {0}")]
  Forbidden(String),
  /// UrlPolicy 拒绝 → `Forbidden("url_policy")`。
  #[error("url policy rejected: {0}")]
  Policy(String),
  /// URL 解析失败 → GuestError（业务级）。
  #[error("bad url: {0}")]
  BadUrl(String),
  /// HTTP 方法非法 → GuestError。
  #[error("bad method: {0}")]
  BadMethod(String),
  /// 请求执行失败 → GuestError。
  #[error("request failed: {0}")]
  Request(String),
  /// 取消 → `tool.cancelled`。
  #[error("cancelled")]
  Cancelled,
  /// 响应体超 [`MAX_RESP_BYTES`] → GuestError（可回灌 LLM 改小请求）。
  #[error("response too large ({0} bytes)")]
  ResponseTooLarge(usize),
}

/// http 响应体大小上限（4MB，DoS 边界）。
///
/// `StoreLimits` 只约束 guest 线性内存，不约束 host 堆上的 Vec——
/// 异常服务端返回超大响应即可打爆 host。**即使只面向受控 URL，
/// 内网里的异常服务同样能打垮 host**，故该上限必须存在。
pub const MAX_RESP_BYTES: usize = 4 * 1024 * 1024;

// `host_http_get` 内 `?` 需要 url::ParseError / reqwest::Error
// 的 From 实现，缺失编译不过。reqwest 0.13 不再 re-export `http` 模块，
// `From<reqwest::http::method::InvalidMethod>` 无法成立——
// `Method::from_bytes` 的错误在调用点以 `map_err` 就地映射为
// `HttpProxyError::BadMethod`（不引入 http 直接依赖）。
impl From<url::ParseError> for HttpProxyError {
  fn from(e: url::ParseError) -> Self {
    HttpProxyError::BadUrl(e.to_string())
  }
}

impl From<reqwest::Error> for HttpProxyError {
  fn from(e: reqwest::Error) -> Self {
    HttpProxyError::Request(e.to_string())
  }
}

/// 受限的出站 HTTP 请求（sync host function 内经 `block_on` 桥接 async）。
///
/// 先同步做 ACL + UrlPolicy 校验，再 `block_on` 发送请求
/// 与取消竞争（`tokio::select!`），响应体分块读取并累计上限
/// （`Content-Length` 不可信，只信预检等于没设防）。
///
/// **调用约束**：本函数依赖
/// `tokio::runtime::Handle::current()`——仅在 `run_tool` 的
/// `spawn_blocking` 路径（runtime 上下文已注入）或 `#[tokio::test]`
/// 内调用；无 runtime 时 `Handle::current()` 会 panic。
pub(crate) fn host_http_get(
  state: &HostStateSnapshot,
  url: &str,
  method: &str,
  body: Option<Vec<u8>>,
) -> Result<Vec<u8>, HttpProxyError> {
  // ACL + SSRF 校验（同步）
  if !state.acl.http {
    return Err(HttpProxyError::Forbidden("http".into()));
  }
  let parsed = reqwest::Url::parse(url)?;
  state
    .acl
    .url_policy
    .as_ref()
    .ok_or(HttpProxyError::Policy("url policy missing".into()))?
    .check_url(&parsed)
    .map_err(|e| HttpProxyError::Policy(e.to_string()))?;

  // sync host function 内桥接 async
  tokio::runtime::Handle::current().block_on(async {
    // Method::from_bytes 的错误类型（InvalidMethod）不经 From 自动转换：
    // 就地 map_err（reqwest 0.13 不再 re-export `http` 模块）
    let method = reqwest::Method::from_bytes(method.as_bytes())
      .map_err(|e| HttpProxyError::BadMethod(e.to_string()))?;
    let base = state.client.request(method, parsed.clone());
    let req = if let Some(b) = body {
      base.body(b)
    } else {
      base
    };

    tokio::select! {
      res = req.send() => {
        let mut res = res?;
        // ① Content-Length 预检（不可信，仅用于快速失败）
        if let Some(len) = res.content_length().filter(|&l| l > MAX_RESP_BYTES as u64) {
          return Err(HttpProxyError::ResponseTooLarge(len as usize));
        }
        // ② 分块读取 + 累计（防 Content-Length 撒谎 / chunked / 无长度头）
        let mut buf: Vec<u8> = Vec::new();
        while let Some(chunk) = res
          .chunk()
          .await
          .map_err(|e| HttpProxyError::Request(e.to_string()))?
        {
          if buf.len() + chunk.len() > MAX_RESP_BYTES {
            return Err(HttpProxyError::ResponseTooLarge(MAX_RESP_BYTES));
          }
          buf.extend_from_slice(&chunk);
        }
        Ok(buf)
      }
      _ = state.signal.cancelled() => Err(HttpProxyError::Cancelled),
    }
  })
}

/// 构建受限 HTTP 客户端：禁用重定向（SSRF 第 2 层）+ DNS 解析结果
/// IP 复检（SSRF 第 3 层）。
///
/// # Errors
///
/// 客户端构建失败 → `plugin.plugin_internal`（不引入第二套对外错误类型）。
pub fn build_http_client() -> RiboResult<reqwest::Client> {
  // 生产路径：系统解析外包 DNS 守卫（SSRF 第 3 层）
  build_http_client_with_resolver(Arc::new(DnsGuardResolver::new(Arc::new(
    SystemResolver,
  ))))
}

/// 显式注入解析器的构造：生产路径走 [`SystemResolver`]；测试用静态
/// 解析表复现「白名单域名解析到私网 IP」的 DNS rebinding 场景。
///
/// # Errors
///
/// 同 [`build_http_client`]。
pub(crate) fn build_http_client_with_resolver(
  resolver: Arc<dyn reqwest::dns::Resolve>,
) -> RiboResult<reqwest::Client> {
  reqwest::Client::builder()
    .redirect(reqwest::redirect::Policy::none())
    // 强制直连（不走系统代理）：SSRF 第 3 层依赖本地解析并复检 IP——
    // 走代理时解析发生在代理侧，DNS 守卫与保留段拦截全部被旁路。
    // 插件通道的出站策略完全由宿主白名单承担，不继承进程级代理。
    .no_proxy()
    .dns_resolver(resolver)
    .build()
    .map_err(|e| plugin_internal("http client build", e))
}

/// 系统默认解析（getaddrinfo），与 reqwest 无自定义 resolver 时的行为
/// 等价——包一层以便 [`DnsGuardResolver`] 统一持有 `Arc<dyn Resolve>`。
struct SystemResolver;

impl reqwest::dns::Resolve for SystemResolver {
  fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
    let host = name.as_str().to_string();
    Box::pin(async move {
      use std::net::ToSocketAddrs;
      // port 0 占位：reqwest 以连接目标真实端口替换地址端口，仅取 IP
      let addrs: Vec<std::net::SocketAddr> =
        (host.as_str(), 0).to_socket_addrs()?.collect();
      Ok(Box::new(addrs.into_iter()) as reqwest::dns::Addrs)
    })
  }
}

/// SSRF 第 3 层：DNS 解析结果 IP 复检守卫。
///
/// [`UrlPolicy`] 检查的是 URL 字符串的 host，防不了「白名单域名解析到
/// 私网 IP」的 DNS rebinding——本守卫在解析结果上复用
/// [`crate::acl::is_blocked_ip`]，命中保留段即拒绝连接（错误进入
/// reqwest 的 transport 路径 → `plugin.plugin_exec_failed`）。
pub(crate) struct DnsGuardResolver {
  inner: Arc<dyn reqwest::dns::Resolve>,
}

impl DnsGuardResolver {
  /// 以显式内层解析器构造守卫（生产 = 系统解析；测试 = 静态解析表）。
  pub(crate) fn new(inner: Arc<dyn reqwest::dns::Resolve>) -> Self {
    Self { inner }
  }
}

/// 解析结果 IP 复检（纯函数，便于单测）：命中保留段即拒绝，错误文案
/// 含 `blocked address` 与具体 IP（供诊断与断言）。
pub(crate) fn ensure_addrs_allowed(
  addrs: impl Iterator<Item = std::net::SocketAddr>,
) -> std::io::Result<Vec<std::net::SocketAddr>> {
  let mut allowed = Vec::new();
  for addr in addrs {
    if crate::acl::is_blocked_ip(addr.ip()) {
      return Err(std::io::Error::new(
        std::io::ErrorKind::PermissionDenied,
        format!("dns resolved to blocked address: {}", addr.ip()),
      ));
    }
    allowed.push(addr);
  }
  Ok(allowed)
}

impl reqwest::dns::Resolve for DnsGuardResolver {
  fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
    let inner = Arc::clone(&self.inner);
    Box::pin(async move {
      let addrs = inner.resolve(name).await?;
      let allowed = ensure_addrs_allowed(addrs)?;
      Ok(Box::new(allowed.into_iter()) as reqwest::dns::Addrs)
    })
  }
}

#[cfg(test)]
mod tests {
  use std::time::Duration;

  use super::*;
  use crate::config::PluginRuntimeConfig;

  /// 场景：限流器窗口语义——burst 内全放行；burst 后按 rate 采样；
  /// **窗口滚动后 count 必须重置、burst 重新可用**（防回归：
  /// 旧版只滚动 window_start 不重置 count，第二窗口起限流永久失效）。
  #[test]
  fn rate_limiter_resets_count_on_window_roll() {
    let cfg = PluginRuntimeConfig {
      log_burst: 3,
      log_rate_per_sec: 0, // 超出 burst 后全丢弃，语义更可断言
      ..PluginRuntimeConfig::default()
    };
    let limiter = LogRateLimiter::new(&cfg);

    // burst 3 内全放行
    assert!(limiter.allow());
    assert!(limiter.allow());
    assert!(limiter.allow());
    // 第 4 条起：rate=0 → 全部丢弃
    assert!(!limiter.allow());

    // 缩小窗口并等真实时间推进超过窗口长度 → 自然触发滚动
    // （now_ms() 起点接近 0，无法向历史回拨，故缩短窗口而非回拨时钟）
    let mut limiter2 = LogRateLimiter::new(&cfg);
    limiter2.window = Duration::from_millis(1);
    assert!(limiter2.allow());
    assert!(limiter2.allow());
    assert!(limiter2.allow());
    assert!(!limiter2.allow());
    std::thread::sleep(Duration::from_millis(5));

    // 窗口滚动后 count 已重置：burst 重新可用（这条不测，bug 藏身）
    assert!(
      limiter2.allow(),
      "burst must be available again after window roll"
    );
    assert!(limiter2.allow());
    assert!(limiter2.allow());
    assert!(!limiter2.allow(), "new window must enforce burst again");
    let _ = limiter; // 原 limiter 仅验证 burst 基线
  }

  /// 场景：`now_ms()` 单调递增（限流窗口基准不回拨）。
  #[test]
  fn now_ms_is_monotonic() {
    let t1 = now_ms();
    std::thread::sleep(std::time::Duration::from_millis(2));
    let t2 = now_ms();
    assert!(t2 >= t1);
  }
}
