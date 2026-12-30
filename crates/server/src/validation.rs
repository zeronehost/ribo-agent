//! 会话键校验与用户命名空间拼接。

use axum::http::StatusCode;

use crate::error::codes;

/// 会话键长度上限。
pub const MAX_KEY_LEN: usize = 128;

/// 校验命名空间内的逻辑键：非空、无 `/`、无 `..`、长度合规。
pub fn validate_key(key: &str) -> Result<(), (StatusCode, &'static str)> {
  if key.is_empty() || key.len() > MAX_KEY_LEN {
    return Err((StatusCode::BAD_REQUEST, codes::INVALID_KEY));
  }
  if key.contains('/') || key.contains("..") || key.contains('\\') {
    return Err((StatusCode::BAD_REQUEST, codes::INVALID_KEY));
  }
  Ok(())
}

/// 拼接命名空间键：`{actor}/{key}`。
pub fn namespaced(actor: &str, key: &str) -> String {
  format!("{actor}/{key}")
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn validate_key_accepts_plain_rejects_escape_attempts() {
    assert!(validate_key("chat-1").is_ok());
    assert_eq!(validate_key("").unwrap_err().1, codes::INVALID_KEY);
    assert_eq!(validate_key("a/b").unwrap_err().1, codes::INVALID_KEY);
    assert_eq!(validate_key("..").unwrap_err().1, codes::INVALID_KEY);
    assert_eq!(validate_key("a\\b").unwrap_err().1, codes::INVALID_KEY);
    assert_eq!(
      validate_key(&"x".repeat(MAX_KEY_LEN + 1)).unwrap_err().1,
      codes::INVALID_KEY
    );
  }

  #[test]
  fn namespaced_keys_are_user_scoped() {
    assert_eq!(namespaced("alice", "chat"), "alice/chat");
    assert_ne!(namespaced("alice", "chat"), namespaced("bob", "chat"));
  }
}
