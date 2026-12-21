//! 会话元数据：会话类别与首行 meta 的读侧表示。
//!
//! 落盘首行 `type=meta` 记录由 `ra-harness` 写出，读侧结构放在本 crate，
//! 与 [`Session`](crate::session::Session) / [`SessionProvider`](crate::traits::SessionProvider)
//! 同处，避免 trait 引用跨层类型。第一版只写 `User` 类别，子会话类别
//! 由后续编排层启用，格式不变。

use serde::{Deserialize, Serialize};

/// 会话类别：用户会话或子代理会话。
///
/// 序列化为小写字符串，缺字段时按 [`User`](Self::User) 处理。
///
/// # Examples
///
/// ```
/// use ra_agent::session_meta::SessionKind;
///
/// assert_eq!(serde_json::to_string(&SessionKind::User).unwrap(), "\"user\"");
/// assert_eq!(
///   serde_json::to_string(&SessionKind::Subagent).unwrap(),
///   "\"subagent\""
/// );
/// assert_eq!(SessionKind::default(), SessionKind::User);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionKind {
  /// 用户会话，第一版落盘的分类。
  User,
  /// 子代理会话，第一版不写，由编排层启用。
  Subagent,
}

impl Default for SessionKind {
  /// 缺省视为用户会话，兼容没有 `kind` 字段的旧 meta。
  fn default() -> Self {
    Self::User
  }
}

/// 会话首行元数据的读侧结构。
///
/// `key` 是不编码的原始会话键，也是文件名 hash 的权威来源；
/// `created_at` 是 Unix 毫秒时间戳。
///
/// # Examples
///
/// ```
/// use ra_agent::session_meta::{SessionKind, SessionMeta};
///
/// let meta = SessionMeta::user("s1".to_string(), 0);
/// assert_eq!(meta.key, "s1");
/// assert_eq!(meta.kind, SessionKind::User);
/// assert_eq!(meta.parent_session_key, None);
/// assert_eq!(meta.created_at, 0);
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionMeta {
  /// 原始会话键，与文件名 hash 对应。
  pub key: String,
  /// 会话类别。
  pub kind: SessionKind,
  /// 父会话键，用户会话为 `None`。
  pub parent_session_key: Option<String>,
  /// 创建时间（Unix 毫秒）。
  pub created_at: i64,
}

impl SessionMeta {
  /// 构造用户会话元数据。
  ///
  /// `created_at` 由调用方传入：落盘路径取当前毫秒时间戳，
  /// 纯内存路径传 0 占位。
  pub fn user(key: String, created_at: i64) -> Self {
    Self {
      key,
      kind: SessionKind::User,
      parent_session_key: None,
      created_at,
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  // 场景：SessionKind 序列化为 snake_case 字符串。
  // 预期：两个变体分别写出 "user" / "subagent"。
  #[test]
  fn session_kind_serializes_as_snake_case() {
    assert_eq!(
      serde_json::to_string(&SessionKind::User).expect("serialize user"),
      "\"user\""
    );
    assert_eq!(
      serde_json::to_string(&SessionKind::Subagent)
        .expect("serialize subagent"),
      "\"subagent\""
    );
  }

  // 场景：SessionKind 反序列化与缺省值。
  // 预期：字符串按变体还原，缺省为 User。
  #[test]
  fn session_kind_deserializes_and_defaults_to_user() {
    let user: SessionKind =
      serde_json::from_str("\"user\"").expect("parse user");
    let subagent: SessionKind =
      serde_json::from_str("\"subagent\"").expect("parse subagent");
    assert_eq!(user, SessionKind::User);
    assert_eq!(subagent, SessionKind::Subagent);
    assert_eq!(SessionKind::default(), SessionKind::User);
  }

  // 场景：SessionMeta::user 构造用户会话元数据。
  // 预期：kind 为 User、parent 为 None、字段值原样保留，结构可比较可打印。
  #[test]
  fn session_meta_user_builds_expected_fields() {
    let meta = SessionMeta::user("s1".to_string(), 1_234);
    let same = SessionMeta::user("s1".to_string(), 1_234);

    assert_eq!(meta.key, "s1");
    assert_eq!(meta.kind, SessionKind::User);
    assert_eq!(meta.parent_session_key, None);
    assert_eq!(meta.created_at, 1_234);
    assert_eq!(meta, same);
    assert!(!format!("{meta:?}").is_empty());
  }
}
