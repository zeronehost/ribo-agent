//! 鉴权：Bearer token 解析与常量时间比较。

use axum::http::{HeaderMap, StatusCode, header};

use crate::{config::ServerConfig, error::codes};

/// 常量时间 token 比较：逐字节异或累积，避免早退泄露前缀。
fn token_matches(provided: &[u8], expected: &[u8]) -> bool {
  if provided.len() != expected.len() {
    return false;
  }
  let mut diff = 0u8;
  for (a, b) in provided.iter().zip(expected.iter()) {
    diff |= a ^ b;
  }
  diff == 0
}

/// 鉴权：从 `Authorization: Bearer <token>` 解析用户标识。
pub fn authenticate(
  headers: &HeaderMap,
  config: &ServerConfig,
) -> Result<String, (StatusCode, &'static str)> {
  let Some(value) = headers.get(header::AUTHORIZATION) else {
    return Err((StatusCode::UNAUTHORIZED, codes::AUTH_INVALID));
  };
  let Ok(raw) = value.to_str() else {
    return Err((StatusCode::UNAUTHORIZED, codes::AUTH_INVALID));
  };
  let Some(token) = raw.strip_prefix("Bearer ") else {
    return Err((StatusCode::UNAUTHORIZED, codes::AUTH_INVALID));
  };
  let token = token.trim();
  for (candidate, actor) in &config.tokens {
    if token_matches(token.as_bytes(), candidate.as_bytes()) {
      return Ok(actor.clone());
    }
  }
  Err((StatusCode::UNAUTHORIZED, codes::AUTH_INVALID))
}

#[cfg(test)]
mod tests {
  use super::*;

  // 场景：token 常量时间比较。
  // 预期：相同返回 true，长度不同 / 内容不同返回 false。
  #[test]
  fn token_comparison_is_exact() {
    assert!(token_matches(b"secret", b"secret"));
    assert!(!token_matches(b"secret", b"secre"));
    assert!(!token_matches(b"secret", b"secrex"));
  }
}
