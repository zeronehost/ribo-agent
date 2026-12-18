//! 敏感字段脱敏纯函数：按键名判定，值替换为 `<redacted>`。
//!
//! 审计摘要（`ra-cli`）与输入侧脱敏（`ra-harness`）共用同一份敏感键
//! 判定，避免两套口径漂移。判定规则：键名归一（小写、连字符归一为
//! 下划线）后包含 `password` / `token` / `secret` / `api_key` /
//! `credential` 任一敏感词即命中。
//!
//! 已知边界：只按键名匹配，值里裸写的敏感内容（没有敏感键名包裹）
//! 不会被替换；不扫描纯文本正文。
//!
//! # Examples
//!
//! ```
//! use ra_core::redact::redact_sensitive;
//! use serde_json::json;
//!
//! let mut value = json!({ "path": "/tmp/a.txt", "api_key": "sk-abc" });
//! redact_sensitive(&mut value);
//! assert_eq!(value["path"], "/tmp/a.txt");
//! assert_eq!(value["api_key"], "<redacted>");
//! ```

/// 敏感词集合：归一键名包含任一词即判为敏感。
const SENSITIVE_WORDS: [&str; 5] =
  ["password", "token", "secret", "api_key", "credential"];

/// 敏感键判定：键名归一（小写、连字符→下划线）后含敏感词即命中。
///
/// # Examples
///
/// ```
/// use ra_core::redact::is_sensitive_key;
///
/// assert!(is_sensitive_key("api_key"));
/// assert!(is_sensitive_key("X-Api-Token"));
/// assert!(!is_sensitive_key("path"));
/// ```
pub fn is_sensitive_key(key: &str) -> bool {
  let normalized = key.to_lowercase().replace('-', "_");
  SENSITIVE_WORDS.iter().any(|word| normalized.contains(word))
}

/// 对结构化值做敏感字段脱敏（原地修改）。
///
/// 递归遍历对象与数组，敏感键对应值替换为 `<redacted>`；其余结构与
/// 值原样保留——不折叠类型、不哈希、不改键名，对象形状与键集合
/// 不变（工具参数 schema 校验针对的是未脱敏的原对象，与展示副本
/// 互不影响）。
///
/// # Examples
///
/// ```
/// use ra_core::redact::redact_sensitive;
/// use serde_json::json;
///
/// let mut value = json!({
///   "opts": { "user_password": "hunter2", "deep": { "more": 1 } }
/// });
/// redact_sensitive(&mut value);
/// assert_eq!(value["opts"]["user_password"], "<redacted>");
/// assert_eq!(value["opts"]["deep"]["more"], 1);
/// ```
pub fn redact_sensitive(value: &mut serde_json::Value) {
  match value {
    serde_json::Value::Object(map) => {
      for (key, item) in map.iter_mut() {
        if is_sensitive_key(key) {
          *item = serde_json::Value::String("<redacted>".into());
        } else {
          redact_sensitive(item);
        }
      }
    }
    serde_json::Value::Array(items) => {
      for item in items.iter_mut() {
        redact_sensitive(item);
      }
    }
    _ => {}
  }
}

#[cfg(test)]
mod tests {
  use serde_json::json;

  use super::*;

  // 场景：顶层敏感键脱敏，非敏感值原样保留。
  // 预期：api_key / user_password / x-token → <redacted>；path /
  // 数字 / 布尔 / 数组结构不变。
  #[test]
  fn redacts_sensitive_keys_and_keeps_shape() {
    let mut value = json!({
      "api_key": "sk-abc123",
      "user_password": "hunter2",
      "x-token": "bearer-xyz",
      "path": "/tmp/a.txt",
      "count": 3,
      "flag": true,
      "items": [1, 2]
    });
    redact_sensitive(&mut value);
    assert_eq!(value["api_key"], "<redacted>");
    assert_eq!(value["user_password"], "<redacted>");
    assert_eq!(value["x-token"], "<redacted>");
    assert_eq!(value["path"], "/tmp/a.txt");
    assert_eq!(value["count"], 3);
    assert_eq!(value["flag"], true);
    assert_eq!(value["items"], json!([1, 2]));
  }

  // 场景：嵌套对象与数组内对象递归脱敏，深层结构保留。
  // 预期：嵌套敏感键 <redacted>；deep.more 数字原样。
  #[test]
  fn redacts_nested_and_array_items_recursively() {
    let mut value = json!({
      "opts": { "secret_value": "s3cr3t", "deep": { "more": 1 } },
      "rows": [{ "access_token": "t1", "ok": true }, { "name": "n" }]
    });
    redact_sensitive(&mut value);
    assert_eq!(value["opts"]["secret_value"], "<redacted>");
    assert_eq!(value["opts"]["deep"]["more"], 1);
    assert_eq!(value["rows"][0]["access_token"], "<redacted>");
    assert_eq!(value["rows"][0]["ok"], true);
    assert_eq!(value["rows"][1]["name"], "n");
  }

  // 场景：键名归一——大小写与连字符变体均命中；子串语义与
  // 审计侧一致（如 tokenize 含 token 也命中，误报代价仅是值脱敏）。
  #[test]
  fn key_normalization_matches_variants() {
    assert!(is_sensitive_key("PASSWORD"));
    assert!(is_sensitive_key("x-auth-token"));
    assert!(is_sensitive_key("AwsSecretAccessKey"));
    assert!(is_sensitive_key("tokenize"));
    assert!(!is_sensitive_key("path"));
  }

  // 场景：非对象标量原样保留（无键名可判定）。
  #[test]
  fn scalars_are_untouched() {
    let mut value = json!("plain string");
    redact_sensitive(&mut value);
    assert_eq!(value, json!("plain string"));
  }
}
