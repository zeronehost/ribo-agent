//! 服务配置：绑定地址与 token → 用户映射。

use std::collections::HashMap;
use std::net::SocketAddr;

use ra_core::error::RiboError;

/// 服务配置：绑定地址与 token → 用户映射。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerConfig {
  /// 监听地址；命令行默认 `127.0.0.1:8080`。
  pub bind: SocketAddr,
  /// token → 用户标识；为空时服务拒绝启动（防裸奔）。
  pub tokens: HashMap<String, String>,
}

impl ServerConfig {
  /// 构造配置；`tokens` 为空返回错误（无鉴权不允许启动）。
  ///
  /// # Errors
  ///
  /// `tokens` 为空返回 `server.tokens_missing`。
  pub fn new(
    bind: SocketAddr,
    tokens: HashMap<String, String>,
  ) -> Result<Self, RiboError> {
    if tokens.is_empty() {
      return Err(crate::error::config_error(
        "server.tokens_missing",
        "server requires at least one token; refusing to start",
      ));
    }
    Ok(Self { bind, tokens })
  }
}

#[cfg(test)]
mod tests {
  use std::collections::HashMap;

  use super::*;

  // 场景：空 token 表。
  // 预期：拒绝构造（防呆，不允许无鉴权服务）。
  #[test]
  fn empty_tokens_refuse_config() {
    let err = ServerConfig::new("127.0.0.1:0".parse().unwrap(), HashMap::new())
      .expect_err("empty tokens must fail");
    assert_eq!(err.code(), "server.tokens_missing");
  }
}
