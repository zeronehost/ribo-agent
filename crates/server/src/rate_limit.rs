//! 全局请求速率限制：固定窗口计数 + axum 中间件。
//!
//! 超限返回 429 与 `server.rate_limited` 错误码，带 `Retry-After` 头；
//! 未配置 `rate_limit_per_minute` 时不构造限流器，零开销直通。

use std::{
  sync::Mutex,
  time::{Duration, Instant},
};

use axum::{
  Json,
  extract::{Request, State},
  http::{HeaderName, StatusCode},
  middleware::Next,
  response::{IntoResponse, Response},
};

use crate::routes::ServerState;

/// `Retry-After` 响应头名。
const RETRY_AFTER: HeaderName = HeaderName::from_static("retry-after");

/// 全局固定窗口限流器：窗口起点对齐本进程首次请求，窗口内计数
/// 超限即拒绝，窗口翻转重置计数。临界区为同步短锁，无跨 await 持有。
pub struct RateLimiter {
  limit: u32,
  window: Duration,
  inner: Mutex<Window>,
}

struct Window {
  started_at: Instant,
  count: u32,
}

impl RateLimiter {
  /// 以每窗口请求上限构造（当前窗口长度固定 1 分钟）。
  pub fn per_minute(limit: u32) -> Self {
    Self {
      limit,
      window: Duration::from_secs(60),
      inner: Mutex::new(Window {
        started_at: Instant::now(),
        count: 0,
      }),
    }
  }

  /// 尝试记一次请求；`Ok(剩余额度)` 放行，`Err(重置剩余秒数)` 超限。
  pub fn admit(&self) -> Result<u32, u64> {
    let mut window = self
      .inner
      .lock()
      .unwrap_or_else(std::sync::PoisonError::into_inner);
    let elapsed = window.started_at.elapsed();
    if elapsed >= self.window {
      // 窗口翻转：起点重置、计数归零（固定窗口不做跨窗补齐）
      window.started_at = Instant::now();
      window.count = 0;
    }
    if window.count >= self.limit {
      let remaining = self
        .window
        .saturating_sub(window.started_at.elapsed())
        .as_secs()
        .max(1);
      return Err(remaining);
    }
    window.count += 1;
    Ok(self.limit - window.count)
  }
}

/// 限流中间件：挂在路由层最外，全部请求（含鉴权失败与文档路由）
/// 都计数——限流在鉴权之前，攻击者无法用无效 token 绕过配额。
pub(crate) async fn rate_limit_middleware(
  State(state): State<ServerState>,
  request: Request,
  next: Next,
) -> Response {
  let Some(limiter) = state.rate_limiter.as_ref() else {
    return next.run(request).await;
  };
  match limiter.admit() {
    Ok(_) => next.run(request).await,
    Err(retry_after_secs) => {
      tracing::warn!(
        retry_after_secs = retry_after_secs,
        "http rate limit exceeded"
      );
      limited_response(retry_after_secs)
    }
  }
}

/// 构造 429 限流响应（统一错误 envelope + `Retry-After` 头）。
fn limited_response(retry_after_secs: u64) -> Response {
  let mut response = (
    StatusCode::TOO_MANY_REQUESTS,
    Json(crate::error::ErrorEnvelope {
      error: crate::error::ErrorBody {
        code: crate::error::codes::RATE_LIMITED.to_string(),
        message: "rate limit exceeded; retry later".to_string(),
      },
    }),
  )
    .into_response();
  response
    .headers_mut()
    .insert(RETRY_AFTER, retry_after_secs.into());
  response
}

#[cfg(test)]
mod tests {
  use super::*;

  // 场景：窗口内未达上限。
  // 预期：每次放行，剩余额度递减。
  #[test]
  fn admits_within_limit() {
    let limiter = RateLimiter::per_minute(3);
    assert_eq!(limiter.admit(), Ok(2));
    assert_eq!(limiter.admit(), Ok(1));
    assert_eq!(limiter.admit(), Ok(0));
  }

  // 场景：窗口内超限。
  // 预期：返回重置剩余秒数（至少 1），重试秒数随时间递减。
  #[test]
  fn rejects_over_limit() {
    let limiter = RateLimiter::per_minute(2);
    let _ = limiter.admit();
    let _ = limiter.admit();
    let err = limiter.admit().expect_err("应超限");
    assert!((1..=60).contains(&err), "重置秒数应在窗口范围内: {err}");
  }

  // 场景：窗口翻转重置。
  // 预期：构造 1 秒窗口的限流器（借 window 字段验证翻转逻辑），
  // 等窗口过期后再次放行且计数从头开始。
  #[tokio::test]
  async fn resets_after_window_flip() {
    let mut limiter = RateLimiter::per_minute(1);
    limiter.window = Duration::from_millis(50);
    assert!(limiter.admit().is_ok());
    assert!(limiter.admit().is_err());
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(limiter.admit().is_ok(), "窗口翻转后应重新放行");
    assert!(limiter.admit().is_err(), "新窗口内计数独立");
  }
}
