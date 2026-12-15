//! 服务配置：绑定地址、token → 用户映射与 SSE 断开语义。

use std::collections::HashMap;
use std::net::SocketAddr;

use ra_core::error::RiboError;

/// 服务配置：绑定地址、token → 用户映射与 SSE 断开语义。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerConfig {
  /// 监听地址；命令行默认 `127.0.0.1:8080`。
  pub bind: SocketAddr,
  /// token → 用户标识；为空时服务拒绝启动（防裸奔）。
  pub tokens: HashMap<String, String>,
  /// SSE 客户端断开时是否取消进行中的回合（`?stream=1` 的单次运行）。
  ///
  /// 默认 `true`：断开即调用 `harness.stop`，已产出消息仍落盘，省去
  /// 无人观看时的 token 消耗；置 `false` 则回合跑完为止，适合
  /// 「发起后关闭连接、稍后读历史」的用法。仅作用于单次运行流；
  /// 会话级持续订阅（`/events`）无运行可取消，不受影响。
  pub cancel_on_disconnect: bool,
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
    cancel_on_disconnect: bool,
  ) -> Result<Self, RiboError> {
    if tokens.is_empty() {
      return Err(crate::error::config_error(
        "server.tokens_missing",
        "server requires at least one token; refusing to start",
      ));
    }
    Ok(Self {
      bind,
      tokens,
      cancel_on_disconnect,
    })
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
    let err =
      ServerConfig::new("127.0.0.1:0".parse().unwrap(), HashMap::new(), true)
        .expect_err("empty tokens must fail");
    assert_eq!(err.code(), "server.tokens_missing");
  }

  // 场景：断开取消开关的传递。
  // 预期：两种取值都按传入值落位，默认语义由调用方决定。
  #[test]
  fn cancel_on_disconnect_round_trips() {
    let tokens = HashMap::from([("t".to_string(), "u".to_string())]);
    let on =
      ServerConfig::new("127.0.0.1:0".parse().unwrap(), tokens.clone(), true)
        .expect("构造成功");
    let off = ServerConfig::new("127.0.0.1:0".parse().unwrap(), tokens, false)
      .expect("构造成功");
    assert!(on.cancel_on_disconnect);
    assert!(!off.cancel_on_disconnect);
  }
}
