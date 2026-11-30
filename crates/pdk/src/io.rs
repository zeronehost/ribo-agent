//! guest 侧 IO 封装：组件模型下的类型化 host import。
//!
//! `log` / `storage` / `http` / `events` 四个接口由 `bindings`
//! （wit-bindgen `generate!`）生成类型化函数，字符串 / `Vec<u8>` /
//! `option` / `result` 均由组件 ABI 编解码。
//!
//! **作者 API 表面稳定**：本模块公开函数签名不变；
//! host 侧的类型化错误（`denied` / `full` / `forbidden` / ...）在此
//! 统一映射为 `Err(String)` 文案，插件作者无感。
//!
//! **长度上限协作**：`check_len` 预检保留——超限发请求前直接返回
//! `Err`（给插件作者清晰文案），host 侧仍做兜底校验（防恶意 guest）。

use crate::{MAX_KEY_LEN, MAX_LOG_LEN, MAX_REQ_LEN, MAX_VALUE_LEN};

use crate::bindings::ribo::plugin as wit;

/// 插件级进程内存储（不持久化，配额由 host 配置）。
///
/// # 契约
///
/// - `get` 返回 `Ok(None)` = key 不存在（正常态，非错误）；
/// - key ≤ 256B、value ≤ 256KB（与宿主侧同值，发请求前本地预检）；
/// - value 必须是合法 UTF-8（组件 ABI 以 `string` 承载）；二进制先编码再写入；
/// - host 侧拒绝（ACL / 配额）经 WIT `result` 返回类型化错误，
///   本模块映射为 `Err(String)`，不经过 trap。
pub mod storage {
  use super::*;

  /// 读取 key 对应的 value；`Ok(None)` = key 不存在。
  ///
  /// # Errors
  ///
  /// 本地预检失败（key 超长）或 host 返回 `StorageError` 时返回 `Err`。
  pub fn get(key: &str) -> Result<Option<Vec<u8>>, String> {
    check_len("storage key", key.len(), MAX_KEY_LEN)?;
    wit::storage::get(key)
      .map(|opt| opt.map(String::into_bytes))
      .map_err(|e| format!("storage get failed: {e:?}"))
  }

  /// 写入 key/value；成功返回 `Ok(())`。
  ///
  /// # Errors
  ///
  /// 本地预检失败（key/value 超长、value 非 UTF-8）或 host 返回
  /// `StorageError` 时返回 `Err`。
  pub fn put(key: &str, value: &[u8]) -> Result<(), String> {
    check_len("storage key", key.len(), MAX_KEY_LEN)?;
    check_len("storage value", value.len(), MAX_VALUE_LEN)?;
    let value = String::from_utf8(value.to_vec()).map_err(|e| {
      format!(
        "storage value for key {key:?} is not valid UTF-8 (first invalid byte at {}); \
         encode binary data as base64 or hex before calling storage::put",
        e.utf8_error().valid_up_to()
      )
    })?;
    wit::storage::set(key, &value).map_err(|e| format!("storage denied: {e:?}"))
  }
}

/// 经 host 代理发起 GET 请求（`ribo.http`，受控代理）。
///
/// # Errors
///
/// 请求 URL 超长或 host 返回 `HttpError` 时返回 `Err(String)`。
pub fn http_get(url: &str) -> Result<String, String> {
  check_len("http request", url.len(), MAX_REQ_LEN)?;
  let response =
    wit::http::get(url).map_err(|e| format!("http error: {e:?}"))?;
  Ok(String::from_utf8_lossy(&response.body).into_owned())
}

/// 输出日志到宿主（限流在 host 侧）。
///
/// 超长文本静默丢弃（与 host 限流同语义，防噪声放大）。
pub fn log(message: &str) {
  if check_len("log payload", message.len(), MAX_LOG_LEN).is_err() {
    return;
  }
  wit::log::log(wit::log::Level::Info, message);
}

// 内部辅助

/// 长度预检：超过上限返回带具体数值的 `Err`（协作式报错）。
fn check_len(what: &str, len: usize, max: usize) -> Result<(), String> {
  if len > max {
    Err(format!("{what} exceeds limit ({len} > {max})"))
  } else {
    Ok(())
  }
}
