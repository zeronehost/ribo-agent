//! 组件宿主能力接口实现（`ribo:plugin/*` 的 Host trait）。
//!
//! ACL / 配额 / URL 策略拒绝作为 WIT `result` / `variant` 的类型化错误值
//! 返回。判定逻辑复用 `hostfns`：
//!
//! - `log`：复用 `LogRateLimiter`（超限静默丢弃 + 计数）；
//! - `storage`：复用 `Storage`（配额 / 键校验 / ACL）；
//! - `http`：复用 `host_http_get`（UrlPolicy + DNS 守卫 + no-proxy +
//!   响应体上限 + 取消 select!）。
//!
//! **取消语义**：WIT 类型化接口不承载任意 trap；纯 CPU guest 的取消由
//! epoch deadline 兜底（`classify_trap::Interrupt` → Timeout），HTTP
//! 请求内的 `select!` 响应 signal（映射为 `HttpError::Failed` 让 guest
//! 尽快结束）。`runtime::is_cancel_message` 保留 trap 通道的分类能力，
//! 供宿主内部直接构造的取消 trap 使用。

use crate::wasm::component::bindings::ribo::plugin;
use crate::wasm::hostfns::{HttpProxyError, host_http_get};
use crate::wasm::runtime::{HostDenial, HostState};
use crate::wasm::storage::StorageError;

/// 纯类型接口 `tool` 的空 marker trait：`use tool.{...}` 使该接口成为
/// world 导入，即使无函数，`bindgen!` 仍要求宿主实现它才能 `add_to_linker`。
impl plugin::tool::Host for HostState {}

impl plugin::log::Host for HostState {
  fn log(&mut self, _level: plugin::log::Level, message: String) {
    // ACL 未授予 → 静默丢弃（log 无返回通道）。
    if !self.acl.log {
      return;
    }
    // 长度预检在 host 侧：超 16KB 直接丢弃（防 guest 借 host 堆放大）。
    if message.len() > crate::wasm::hostfns::MAX_LOG_LEN {
      tracing::debug!(plugin = %self.plugin_id, "log payload too large, dropped");
      return;
    }
    if self.log_limiter.allow() {
      tracing::debug!(plugin = %self.plugin_id, tool = %self.tool_name, "{message}");
    }
  }
}

impl plugin::storage::Host for HostState {
  fn get(
    &mut self,
    key: String,
  ) -> Result<Option<String>, plugin::storage::StorageError> {
    use plugin::storage::StorageError as WitError;
    if !self.acl.storage {
      self.denial = Some(HostDenial::Forbidden("storage".into()));
      return Err(WitError::Denied);
    }
    // 长度预检与 set 对称：key 超上限归 BadKey。
    if key.len() > crate::wasm::storage::MAX_KEY_LEN {
      return Err(WitError::BadKey);
    }
    match self.storage.get(&key) {
      Ok(Some(bytes)) => String::from_utf8(bytes)
        .map(Some)
        .map_err(|_| WitError::Internal),
      Ok(None) => Ok(None),
      Err(StorageError::Denied) => Err(WitError::Denied),
      Err(StorageError::Full) => Err(WitError::Full),
      Err(StorageError::BadKey(_)) => Err(WitError::BadKey),
      Err(StorageError::Internal(_)) => Err(WitError::Internal),
    }
  }

  fn set(
    &mut self,
    key: String,
    value: String,
  ) -> Result<(), plugin::storage::StorageError> {
    use plugin::storage::StorageError as WitError;
    if !self.acl.storage {
      self.denial = Some(HostDenial::Forbidden("storage".into()));
      return Err(WitError::Denied);
    }
    // 长度预检：value 超上限归 Full（配额语义），key 超上限归 BadKey。
    if key.len() > crate::wasm::storage::MAX_KEY_LEN {
      return Err(WitError::BadKey);
    }
    if value.len() > crate::wasm::storage::MAX_VALUE_LEN {
      return Err(WitError::Full);
    }
    match self.storage.put(&key, value.as_bytes()) {
      Ok(()) => Ok(()),
      Err(StorageError::Denied) => Err(WitError::Denied),
      Err(StorageError::Full) => Err(WitError::Full),
      Err(StorageError::BadKey(_)) => Err(WitError::BadKey),
      Err(StorageError::Internal(_)) => Err(WitError::Internal),
    }
  }
}

impl plugin::http::Host for HostState {
  fn get(
    &mut self,
    url: String,
  ) -> Result<plugin::http::HttpResponse, plugin::http::HttpError> {
    use plugin::http::HttpError as WitError;
    if !self.acl.http {
      self.denial = Some(HostDenial::Forbidden("http".into()));
      return Err(WitError::Denied);
    }
    // host_http_get 内部已做 UrlPolicy + DNS 守卫 + 响应体上限 + 取消。
    // 它依赖 tokio Handle::current()——本方法在 run_tool 的
    // spawn_blocking 内被调用（runtime 上下文已注入）。
    let snap = self.snapshot();
    match host_http_get(&snap, &url, "GET", None) {
      Ok(body) => Ok(plugin::http::HttpResponse { status: 200, body }),
      Err(HttpProxyError::Forbidden(_)) | Err(HttpProxyError::Policy(_)) => {
        // URL 策略拒绝 → forbidden（与 ACL 未授予的 denied 区分）
        self.denial = Some(HostDenial::Forbidden("http".into()));
        Err(WitError::Forbidden)
      }
      Err(HttpProxyError::ResponseTooLarge(_)) => {
        self.denial = Some(HostDenial::ResponseTooLarge);
        Err(WitError::TooLarge)
      }
      // 取消 / 网络失败 / 非法 URL → failed（guest 收到类型化错误尽快结束）
      Err(_) => Err(WitError::Failed),
    }
  }
}

impl plugin::events::Host for HostState {
  fn emit_event(&mut self, tag: plugin::events::EventTag) {
    // 本期宿主不向组件 guest 派发事件；guest 主动 emit 的标签只落
    // 诊断日志（脱敏契约由 WIT variant 形状保证，无 payload 泄露）。
    tracing::debug!(plugin = %self.plugin_id, event = ?tag, "component event emitted");
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::sync::Arc;

  /// 编译期契约：HostState 必须实现全部五个 Host trait
  /// （含 tool 空 marker），否则 add_to_linker 的 trait bound 不满足。
  #[test]
  fn host_state_implements_all_host_traits() {
    fn assert_all<T>()
    where
      T: plugin::tool::Host
        + plugin::log::Host
        + plugin::storage::Host
        + plugin::http::Host
        + plugin::events::Host,
    {
    }
    assert_all::<HostState>();
  }

  fn state_with_storage(storage_allowed: bool) -> HostState {
    use crate::acl::PluginAcl;
    use crate::config::PluginRuntimeConfig;
    use crate::wasm::host::PluginShared;
    use crate::wasm::storage::Storage;
    use tokio_util::sync::CancellationToken;

    let acl = PluginAcl {
      storage: storage_allowed,
      ..PluginAcl::default()
    };
    let shared = Arc::new(PluginShared {
      client: Arc::new(reqwest::Client::new()),
      storage: Arc::new(Storage::new(&PluginRuntimeConfig::default(), &acl)),
      log_limiter: Arc::new(crate::wasm::hostfns::LogRateLimiter::new(
        &PluginRuntimeConfig::default(),
      )),
      config: Arc::new(PluginRuntimeConfig::default()),
    });
    HostState::new(
      acl,
      CancellationToken::new(),
      "test".into(),
      "get".into(),
      &shared,
    )
  }

  /// storage get 的四态：miss / hit / ACL denied / bad key 必须可区分。
  #[test]
  fn storage_get_distinguishes_missing_denied_and_bad_key() {
    use plugin::storage::Host as _;
    use plugin::storage::StorageError as WitError;

    let mut state = state_with_storage(true);
    assert_eq!(state.get("k".into()), Ok(None));

    state.storage.put("k", b"v").expect("put should succeed");
    assert_eq!(state.get("k".into()), Ok(Some("v".to_string())));

    let bad_key = "x".repeat(crate::wasm::storage::MAX_KEY_LEN + 1);
    assert!(matches!(state.get(bad_key), Err(WitError::BadKey)));

    let mut denied = state_with_storage(false);
    assert!(matches!(denied.get("k".into()), Err(WitError::Denied)));
    assert!(denied.denial.is_some());
  }
}
