//! 服务配置：绑定地址、token → 用户映射、公网防护上限与 SSE 断开语义。

use std::collections::HashMap;
use std::net::SocketAddr;

use ra_core::error::RiboError;
use sha2::{Digest, Sha256};

/// 公网防护上限：速率限制与并发 SSE 连接数。
///
/// 两项均默认不限（本地单机场景）；公网部署时按需配置。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ServerLimits {
  /// 全局每分钟最大请求数（`None` = 不限）。
  ///
  /// 计数为全局固定窗口，含鉴权失败的请求；超限返回 429 与
  /// `server.rate_limited` 错误码，并带 `Retry-After` 头。
  pub rate_limit_per_minute: Option<u32>,
  /// 并发 SSE 连接上限（`None` = 不限）。
  ///
  /// 覆盖单次运行流（`?stream=1`）与会话级订阅（`/events`）；
  /// 占满后新连接返回 429 与 `server.sse_limit` 错误码。
  pub max_sse_connections: Option<usize>,
}

/// 服务配置：绑定地址、token → 用户映射、防护上限与 SSE 断开语义。
#[derive(Debug, Clone)]
pub struct ServerConfig {
  /// 监听地址；命令行默认 `127.0.0.1:8080`。
  pub bind: SocketAddr,
  /// token → 用户标识（配置记录；运行时鉴权走预计算摘要表）。
  pub tokens: HashMap<String, String>,
  /// 公网防护上限（默认不限）。
  pub limits: ServerLimits,
  /// SSE 客户端断开时是否取消进行中的回合（`?stream=1` 的单次运行）。
  ///
  /// 默认 `true`：断开即调用 `harness.stop`，已产出消息仍落盘，省去
  /// 无人观看时的 token 消耗；置 `false` 则回合跑完为止，适合
  /// 「发起后关闭连接、稍后读历史」的用法。仅作用于单次运行流；
  /// 会话级持续订阅（`/events`）无运行可取消，不受影响。
  pub cancel_on_disconnect: bool,
  /// token SHA-256 摘要 → 用户标识。启动时预计算，鉴权为一次
  /// 摘要计算 + O(1) 查表，token 表规模不影响单请求耗时；
  /// 比较对象是固定 32 字节摘要，执行路径与输入长度无关。
  token_digests: HashMap<[u8; 32], String>,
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
    limits: ServerLimits,
    cancel_on_disconnect: bool,
  ) -> Result<Self, RiboError> {
    if tokens.is_empty() {
      return Err(crate::error::config_error(
        "server.tokens_missing",
        "server requires at least one token; refusing to start",
      ));
    }
    // 预计算摘要表：SHA-256 碰撞抗性保证摘要 → token 单射；
    // 鉴权时只需对提供方 token 求一次摘要再查表。
    let token_digests = tokens
      .iter()
      .map(|(token, actor)| (sha256_digest(token), actor.clone()))
      .collect();
    Ok(Self {
      bind,
      tokens,
      limits,
      cancel_on_disconnect,
      token_digests,
    })
  }

  /// 按摘要查 token 对应的用户标识；未命中返回 `None`。
  pub(crate) fn actor_by_digest(&self, digest: &[u8; 32]) -> Option<&str> {
    self.token_digests.get(digest).map(String::as_str)
  }
}

/// 计算 token 的 SHA-256 摘要。
pub(crate) fn sha256_digest(token: &str) -> [u8; 32] {
  let mut hasher = Sha256::new();
  hasher.update(token.as_bytes());
  hasher.finalize().into()
}

#[cfg(test)]
mod tests {
  use std::collections::HashMap;

  use super::*;

  // 场景：空 token 表。
  // 预期：拒绝构造（防呆，不允许无鉴权服务）。
  #[test]
  fn empty_tokens_refuse_config() {
    let err = ServerConfig::new(
      "127.0.0.1:0".parse().unwrap(),
      HashMap::new(),
      ServerLimits::default(),
      true,
    )
    .expect_err("empty tokens must fail");
    assert_eq!(err.code(), "server.tokens_missing");
  }

  // 场景：断开取消开关与防护上限的传递。
  // 预期：两种取值都按传入值落位，默认语义由调用方决定。
  #[test]
  fn options_round_trip() {
    let tokens = HashMap::from([("t".to_string(), "u".to_string())]);
    let on = ServerConfig::new(
      "127.0.0.1:0".parse().unwrap(),
      tokens.clone(),
      ServerLimits {
        rate_limit_per_minute: Some(60),
        max_sse_connections: Some(8),
      },
      true,
    )
    .expect("构造成功");
    let off = ServerConfig::new(
      "127.0.0.1:0".parse().unwrap(),
      tokens,
      ServerLimits::default(),
      false,
    )
    .expect("构造成功");
    assert!(on.cancel_on_disconnect);
    assert_eq!(
      on.limits,
      ServerLimits {
        rate_limit_per_minute: Some(60),
        max_sse_connections: Some(8)
      }
    );
    assert!(!off.cancel_on_disconnect);
    assert_eq!(off.limits, ServerLimits::default());
  }

  // 场景：摘要表预计算与查表。
  // 预期：命中返回对应用户，未命中返回 None；摘要确定性可复现。
  #[test]
  fn digest_lookup_round_trip() {
    let tokens = HashMap::from([
      ("token-a".to_string(), "alice".to_string()),
      ("token-b".to_string(), "bob".to_string()),
    ]);
    let config = ServerConfig::new(
      "127.0.0.1:0".parse().unwrap(),
      tokens,
      ServerLimits::default(),
      true,
    )
    .expect("构造成功");
    assert_eq!(
      config.actor_by_digest(&sha256_digest("token-a")),
      Some("alice")
    );
    assert_eq!(
      config.actor_by_digest(&sha256_digest("token-b")),
      Some("bob")
    );
    assert_eq!(config.actor_by_digest(&sha256_digest("nope")), None);
  }
}
