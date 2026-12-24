//! 敏感内容脱敏纯函数：结构化键名判定与纯文本窄值级凭据替换。
//!
//! - [`redact_sensitive`] 按键名判定，值替换为 `<redacted>`：审计摘要
//!   （`ra-cli`）与输入侧脱敏（`ra-harness`）共用同一份敏感键判定，避免
//!   两套口径漂移。判定规则：键名归一（小写、连字符归一为下划线）后
//!   包含 `password` / `token` / `secret` / `api_key` / `credential`
//!   任一敏感词即命中。
//! - [`redact_text`] 按 R1 / R2 / R3 窄值级规则替换纯文本中的高置信度
//!   凭据值为 `[REDACTED]`：输入侧防护、工具失败经验、反思诊断与修订
//!   步骤共用同一口径，避免模型输出与错误文本把凭据带回上下文。
//!
//! 已知边界：键名判定只匹配键名，值里裸写的敏感内容（没有敏感键名
//! 包裹）不会被替换；纯文本脱敏只匹配三类高置信度凭据形态，不覆盖
//! 通用口令与手机号，且超过 [`MAX_TEXT_SCAN_BYTES`] 的文本块跳过扫描。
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

/// 单个文本块的最大扫描长度（UTF-8 字节数）。超限跳过脱敏并记 warn，
/// 避免大工具输出或超长模型输出拖慢回合；被跳过的块不脱敏。
pub const MAX_TEXT_SCAN_BYTES: usize = 64 * 1024;

/// 高置信度凭据值的窄值级模式，按 R1 → R2 → R3 顺序应用。
/// 只匹配凭据形态，不做手机号、通用数字或宽松关键词，以压低误判。
static REDACT_RULES: std::sync::LazyLock<[(regex::Regex, &'static str); 3]> =
  std::sync::LazyLock::new(|| {
    [
      // R1：sk- / pk- 前缀长随机串，整串替换
      (
        regex::Regex::new(r"(?i)\b(sk|pk)-[A-Za-z0-9_-]{20,128}\b")
          .expect("valid R1 regex"),
        "[REDACTED]",
      ),
      // R2：Bearer 后跟 token，只替换第 2 组并保留 "Bearer " 前缀
      (
        regex::Regex::new(r"(?i)\b(Bearer\s+)([A-Za-z0-9._~+/=-]{16,256})")
          .expect("valid R2 regex"),
        "${1}[REDACTED]",
      ),
      // R3：四个独立键名的显式赋值，只替换值；前置字符类排除带前缀的键
      (
        regex::Regex::new(
          r#"(?i)(^|[^A-Za-z0-9_.-])(x-token|api_key|password|token)=([^\s"',;]{8,256})"#,
        )
        .expect("valid R3 regex"),
        "${1}${2}=[REDACTED]",
      ),
    ]
  });

/// 对纯文本做窄值级凭据脱敏（原地修改），返回是否发生替换。
///
/// 按 R1 → R2 → R3 顺序替换，只替换值不替换键；超过
/// [`MAX_TEXT_SCAN_BYTES`] 的块跳过扫描并记 warn（只记块长度不记正文）。
/// 供输入侧脱敏、工具失败经验、反思诊断与修订步骤共用。
///
/// # Examples
///
/// ```
/// use ra_core::redact::redact_text;
///
/// let mut text = String::from("api_key=sk-abcdefghijklmnopqrstuvwxyz");
/// assert!(redact_text(&mut text));
/// assert_eq!(text, "api_key=[REDACTED]");
/// ```
pub fn redact_text(text: &mut String) -> bool {
  if text.len() > MAX_TEXT_SCAN_BYTES {
    tracing::warn!(
      bytes = text.len(),
      limit = MAX_TEXT_SCAN_BYTES,
      "skip credential redaction for oversized text block"
    );
    return false;
  }
  // 逐条规则顺序替换，R1 / R2 先于 R3，保证 `api_key=sk-<长串>` 输出幂等。
  let mut changed = false;
  for (regex, replacement) in REDACT_RULES.iter() {
    if let std::borrow::Cow::Owned(next) =
      regex.replace_all(text.as_str(), *replacement)
      && next != *text
    {
      *text = next;
      changed = true;
    }
  }
  changed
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

  // 场景：纯文本含三类高置信度凭据值。
  // 预期：R1/R2/R3 只替换值不替换键，返回 true。
  #[test]
  fn redact_text_replaces_credential_values() {
    let mut text = concat!(
      "api_key=sk-abcdefghijklmnopqrstuvwxyz\n",
      "Authorization: Bearer exampletoken123456\n",
      "x-token=secret1234 token=secret5678"
    )
    .to_string();
    assert!(redact_text(&mut text));
    assert_eq!(
      text,
      concat!(
        "api_key=[REDACTED]\n",
        "Authorization: Bearer [REDACTED]\n",
        "x-token=[REDACTED] token=[REDACTED]"
      )
    );
    // 幂等：已替换文本再次脱敏不再变化
    assert!(!redact_text(&mut text));
  }

  // 场景：阈值、前置边界与已接受误判的边界固定。
  // 预期：短串与带前缀键不替换；长示例值按规则打码；
  // "Bearer <token>" 因尖括号不在字符集内不匹配。
  #[test]
  fn redact_text_thresholds_and_boundaries() {
    let mut text = concat!(
      "api_key=short\n",
      "foo-token=secret1234 foo_api_key=secret1234 foo.api_key=secret1234\n",
      "Bearer <token>\n",
      "api_key=example_value_12345678\n",
      "Bearer exampletoken123456"
    )
    .to_string();
    assert!(redact_text(&mut text));
    assert_eq!(
      text,
      concat!(
        "api_key=short\n",
        "foo-token=secret1234 foo_api_key=secret1234 foo.api_key=secret1234\n",
        "Bearer <token>\n",
        "api_key=[REDACTED]\n",
        "Bearer [REDACTED]"
      )
    );
  }

  // 场景：超长文本块跳过扫描（性能边界，不写成全量覆盖）。
  // 预期：正文原样保留、返回 false。
  #[test]
  fn redact_text_oversized_block_skips() {
    let mut text =
      format!("api_key=secret1234 {}", "x".repeat(MAX_TEXT_SCAN_BYTES));
    let before = text.clone();
    assert!(!redact_text(&mut text));
    assert_eq!(text, before);
  }
}
