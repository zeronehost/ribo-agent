//! 鉴权：Bearer token 解析与摘要查表。

use axum::http::{HeaderMap, StatusCode, header};

use crate::{config::ServerConfig, error::codes};

/// 鉴权：从 `Authorization: Bearer <token>` 解析用户标识。
///
/// 对提供方 token 求 SHA-256 后查预计算摘要表：O(1)，token 表规模
/// 不影响单请求耗时；比较对象是固定 32 字节摘要，执行路径与输入
/// 长度无关，不泄露任何候选 token 的信息。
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
  if let Some(actor) =
    config.actor_by_digest(&crate::config::sha256_digest(token))
  {
    return Ok(actor.to_string());
  }
  tracing::warn!(reason = "token_mismatch", "http auth rejected");
  Err((StatusCode::UNAUTHORIZED, codes::AUTH_INVALID))
}

#[cfg(test)]
mod tests {
  use std::collections::HashMap;

  use super::*;
  use crate::config::ServerLimits;

  fn config_with_tokens(tokens: &[(&str, &str)]) -> ServerConfig {
    let map: HashMap<String, String> = tokens
      .iter()
      .map(|(token, actor)| (token.to_string(), actor.to_string()))
      .collect();
    ServerConfig::new(
      "127.0.0.1:0".parse().unwrap(),
      map,
      ServerLimits::default(),
      true,
    )
    .expect("构造成功")
  }

  fn bearer_headers(token: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
      header::AUTHORIZATION,
      format!("Bearer {token}").parse().expect("头构造成功"),
    );
    headers
  }

  // 场景：命中摘要表。
  // 预期：返回对应用户标识。
  #[test]
  fn valid_token_returns_actor() {
    let config = config_with_tokens(&[("secret", "alice")]);
    let actor = authenticate(&bearer_headers("secret"), &config)
      .expect("合法 token 应通过");
    assert_eq!(actor, "alice");
  }

  // 场景：未命中（错 token / 非 Bearer / 缺头）。
  // 预期：统一 401 与 auth.invalid，不区分失败原因给客户端可辨差异。
  #[test]
  fn invalid_auth_variants_reject() {
    let config = config_with_tokens(&[("secret", "alice")]);
    let (status, code) =
      authenticate(&bearer_headers("wrong"), &config).expect_err("应拒绝");
    assert_eq!(
      (status, code),
      (StatusCode::UNAUTHORIZED, codes::AUTH_INVALID)
    );

    let mut not_bearer = HeaderMap::new();
    not_bearer.insert(
      header::AUTHORIZATION,
      "Basic abc".parse().expect("头构造成功"),
    );
    assert!(authenticate(&not_bearer, &config).is_err());
    assert!(authenticate(&HeaderMap::new(), &config).is_err());
  }

  // 场景：token 带首尾空白。
  // 预期：trim 后正常命中。
  #[test]
  fn token_is_trimmed() {
    let config = config_with_tokens(&[("secret", "alice")]);
    let actor = authenticate(&bearer_headers("  secret  "), &config)
      .expect("空白应被剔除");
    assert_eq!(actor, "alice");
  }

  // 场景：大 token 表下查表仍然正确（摘要唯一性）。
  // 预期：多 token 各自命中对应用户。
  #[test]
  fn large_token_table_lookup() {
    let tokens: Vec<(String, String)> = (0..200)
      .map(|i| (format!("token-{i}"), format!("user-{i}")))
      .collect();
    let refs: Vec<(&str, &str)> = tokens
      .iter()
      .map(|(token, actor)| (token.as_str(), actor.as_str()))
      .collect();
    let config = config_with_tokens(&refs);
    for i in [0, 57, 199] {
      let actor = authenticate(&bearer_headers(&format!("token-{i}")), &config)
        .expect("命中");
      assert_eq!(actor, format!("user-{i}"));
    }
  }
}
