//! 统一错误模型。
//!
//! 本模块为整个工作空间提供一套结构化错误设施，包含三个公开项：
//!
//! - [`RiboError`]：错误载体，按「领域 + 错误码 + 消息」组织，并附带严重程度、
//!   结构化上下文与可选的上游错误链。
//! - [`Severity`]：五级严重程度枚举，可比较、可排序、可序列化。
//! - [`RiboResult`]：错误侧固定为 [`RiboError`] 的 `Result` 别名；
//! - [`for_error`]：把底层错误映射为「中文结论 + 可操作建议」，供 CLI/TUI 展示。
//!
//! # 关键设计
//!
//! ## 上游错误用 `Arc` 持有
//!
//! `source` 字段类型为 `Arc<dyn Error + Send + Sync>`。`dyn Error` 本身不可 `Clone`，
//! 若用 `Box` 持有，[`RiboError`] 就无法派生 `Clone`；改用 `Arc` 后克隆只增加引用计数，
//! 同一份错误可以同时用于日志、指标上报与向上传播。`Send + Sync` 约束则保证错误可以
//! 自由跨线程移动与共享。
//!
//! ## `Display` 只呈现三要素
//!
//! [`RiboError`] 的 `Display` 输出固定为 `[domain] code: message`。严重程度与上下文
//! 只能通过 [`RiboError::severity`]、[`RiboError::context`] 显式读取，避免上下文中的
//! 敏感信息被无意拼进用户可见的文本。
//!
//! ## `source` 不参与序列化
//!
//! trait object 没有通用的序列化形式，因此 `source` 标注 `#[serde(skip)]`；
//! 反序列化时该字段取 `Option` 的默认值 `None`。错误链不会跨越进程边界。
//!
//! ## `source()` 的两条解析路径
//!
//! 结构体派生了 `thiserror::Error` 且包含名为 `source` 的字段，thiserror 会据此生成
//! `Error::source()`。同时本模块又定义了同名固有方法 [`RiboError::source`]。
//! 直接调用 `err.source()` 走固有方法；以 `Error::source(&err)` 形式调用走 trait 方法，
//! 两者返回同一个上游错误。
//!
//! # 序列化契约
//!
//! JSON 形状如下，跨进程通信（HTTP、RPC 等）的双方都应以该形状为准：
//!
//! ```text
//! {
//!   "domain": "provider",
//!   "code": "request_failed",
//!   "severity": "critical",
//!   "message": "server is down",
//!   "context": { "attempt": "3" }
//! }
//! ```
//!
//! 注意三点：
//!
//! 1. `severity` 序列化为变体名的**小写**形式（[`Severity`] 标注了
//!    `#[serde(rename_all = "lowercase")]`），例如 `"critical"` 而非 `"Critical"`。
//! 2. `context` 未设置时整字段缺省，读取方需要处理字段不存在的情况。
//! 3. `source` 被跳过，对端反序列化后错误链为空；需要传递原因时应显式写入 `context`。
//!
//! # 使用建议
//!
//! - 跨越 crate 或模块边界、需要被上层或用户感知的错误，统一使用 [`RiboError`]，
//!   调用方可以依据 `domain` 与 `code` 做稳定分支判断。
//! - 仅在函数内部临时使用、不会外泄的错误，可直接保留原始错误类型，
//!   避免包装过程中丢失信息。
//!
//! # Examples
//!
//! ```
//! use ra_core::error::{RiboError, Severity};
//!
//! let err = RiboError::new("provider", "upstream_unavailable", "server is down")
//!   .with_severity(Severity::Critical)
//!   .with_context("attempt", "3");
//!
//! assert_eq!(
//!   err.to_string(),
//!   "[provider] upstream_unavailable: server is down"
//! );
//! assert_eq!(err.severity(), &Severity::Critical);
//! ```

use std::{collections::HashMap, sync::Arc};

pub mod user_facing;

pub use user_facing::{UserFacingError, for_code, for_error};

mod error_model;
pub use error_model::{RiboError, RiboResult, Severity};

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn error_test() {
    let err = RiboError::new("test", "test_error", "test error");
    assert!(err.context().is_none());
    assert_eq!(err.severity(), &Severity::default());
    assert_eq!(err.domain(), "test");
    assert_eq!(err.code(), "test_error");
  }

  #[test]
  fn error_with_severity_test() {
    let err = RiboError::new("test", "test_error", "test error")
      .with_severity(Severity::Debug);
    assert_eq!(err.severity(), &Severity::Debug);
  }

  #[test]
  fn error_with_context_test() {
    let err = RiboError::new("test", "test_error", "test error")
      .with_context("test", "test");
    assert!(err.context().is_some());
    assert_eq!(
      err.context().and_then(|c| c.get("test")),
      Some(&"test".to_string())
    );
  }

  #[test]
  fn severity_serde_lowercase_test() {
    let serialized = serde_json::to_string(&Severity::Critical)
      .expect("severity should serialize");
    assert_eq!(serialized, "\"critical\"");

    let deserialized: Severity = serde_json::from_str("\"critical\"")
      .expect("lowercase should deserialize");
    assert_eq!(deserialized, Severity::Critical);

    assert!(serde_json::from_str::<Severity>("\"Critical\"").is_err());
  }

  #[test]
  fn error_with_source_and_display_test() {
    let err = RiboError::new("config", "load_failed", "cannot load config")
      .with_source(std::io::Error::new(
        std::io::ErrorKind::NotFound,
        "missing file",
      ));

    assert_eq!(
      err.source().map(ToString::to_string).as_deref(),
      Some("missing file")
    );
    assert_eq!(
      core::error::Error::source(&err)
        .map(ToString::to_string)
        .as_deref(),
      Some("missing file")
    );
    assert_eq!(err.to_string(), "[config] load_failed: cannot load config");
  }

  #[test]
  fn error_without_source_returns_none_test() {
    let err = RiboError::new("config", "load_failed", "cannot load config");

    assert!(err.source().is_none());
    assert!(core::error::Error::source(&err).is_none());
  }

  #[test]
  fn severity_display_and_ordering_test() {
    let levels = [
      (Severity::Debug, "debug"),
      (Severity::Warning, "warning"),
      (Severity::Error, "error"),
      (Severity::Critical, "critical"),
      (Severity::Fatal, "fatal"),
    ];
    for (level, expected) in levels {
      assert_eq!(level.to_string(), expected);
    }

    assert!(Severity::Debug < Severity::Warning);
    assert!(Severity::Critical < Severity::Fatal);
  }
}
