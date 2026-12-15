//! 鉴权：Bearer token 解析与常量时间比较。

use axum::http::{HeaderMap, StatusCode, header};

use crate::{config::ServerConfig, error::codes};

/// 常量时间 token 比较：以期望 token 的长度为轮数逐字节异或累积，
/// 长度差异并入比较结果——执行路径与提供方输入长度无关，
/// 不泄露 token 的前缀与长度信息。
fn token_matches(provided: &[u8], expected: &[u8]) -> bool {
  // 长度差不早退：折算为固定差异位并入同一轮比较（usize 相等性
  // 比较本身为常数时间，不构成旁路）
  let mut diff = if provided.len() == expected.len() {
    0u8
  } else {
    1
  };
  for (i, b) in expected.iter().enumerate() {
    // 超出提供长度的字节按 0 参与，比较轮数恒为期望长度
    let p = provided.get(i).copied().unwrap_or(0);
    diff |= p ^ b;
  }
  diff == 0
}

/// 鉴权：从 `Authorization: Bearer <token>` 解析用户标识。
pub fn authenticate(
  headers: &HeaderMap,
  config: &ServerConfig,
) -> Result<String, (StatusCode, &'static str)> {
  let Some(value) = headers.get(header::AUTHORIZATION) else {
    tracing::warn!(reason = "missing_header", "http auth rejected");
    return Err((StatusCode::UNAUTHORIZED, codes::AUTH_INVALID));
  };
  let Ok(raw) = value.to_str() else {
    tracing::warn!(reason = "invalid_header", "http auth rejected");
    return Err((StatusCode::UNAUTHORIZED, codes::AUTH_INVALID));
  };
  let Some(token) = raw.strip_prefix("Bearer ") else {
    tracing::warn!(reason = "not_bearer", "http auth rejected");
    return Err((StatusCode::UNAUTHORIZED, codes::AUTH_INVALID));
  };
  let token = token.trim();
  for (candidate, actor) in &config.tokens {
    if token_matches(token.as_bytes(), candidate.as_bytes()) {
      return Ok(actor.clone());
    }
  }
  tracing::warn!(reason = "token_mismatch", "http auth rejected");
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
