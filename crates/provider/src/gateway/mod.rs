//! 多提供方网关：统一入口，负责路由、熔断、重试与降级编排。
//!
//! 由以下子模块组成：
//!
//! - `router`：提供方注册目录（[`ProviderCatalog`] 的内存实现）；
//! - `fallback`：降级路由表（显式映射 / 同提供方链 / 跨提供方链）；
//! - `option`：网关静态配置；
//! - `utils`：注册前的提供方合法性校验。
//!
//! 每提供方熔断器复用 [`ra_core::circuit`] 的无锁三态实现
//! （Closed / Open / HalfOpen），与工具管理器（`ra-tools::manager`）
//! 共用实现。
//!
//! 请求路径：信号量准入 → 目录解析主候选 → 熔断准入 → 建流
//! （带超时与重试）→ 可降级时沿候选链切换 → 成功后以
//! [`ObservedStream`] 观察流的终结并回报熔断。

use std::sync::{
  Arc, RwLock,
  atomic::{AtomicBool, Ordering},
};

use dashmap::DashMap;
use ra_core::{
  circuit::{Admission, CircuitBreaker},
  error::{RiboError, RiboResult},
};
use tokio::sync::Semaphore;

use crate::{
  context::Context,
  error::{
    CANCELLED, CIRCUIT_OPEN, DUPLICATE_PROVIDER, INVALID_REQUEST,
    MODEL_NOT_FOUND, OVERLOADED, RETRY_PROVIDER_REFUSED, TIMEOUT, pre_stream,
  },
  ids::{ModelId, ProviderId},
  options::{ProviderOptions, StreamOptions},
  retry::{RetryDecision, sleep_backoff},
  stream::ObservedStream,
  traits::{Provider, ProviderCatalog, ProviderErrorExt},
};

pub(crate) mod fallback;
pub(crate) mod option;
pub(crate) mod router;
pub(crate) mod utils;

// `GatewayConfig` / `RouteMap` 是 `Gateway` 公开方法（`new` / `with_routes`）
// 的参数类型，定义在私有子模块中；必须在此再导出，否则 crate 外部无法命名。
pub use self::{
  fallback::{
    Candidate, CandidatesResult, DegradeReason, FallbackMatch, FallbackRule,
    FallbackTarget, RouteMap,
  },
  option::GatewayConfig,
};

use self::{router::CatalogIndex, utils::validate_provider};

mod gateway_types;
pub use gateway_types::Gateway;
pub(crate) use gateway_types::*;

mod gateway_stream;
#[allow(unused_imports)]
pub(crate) use gateway_stream::*;

mod chain_summary;
pub(crate) use chain_summary::*;

#[cfg(test)]
mod tests {
  use std::{
    collections::VecDeque,
    sync::{
      Mutex,
      atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
  };

  use ra_core::message::{AssistantMessage, StopReason};

  use super::*;
  use crate::{
    error::{
      AUTH_FAILED, CANCELLED, CIRCUIT_OPEN, DUPLICATE_PROVIDER,
      INVALID_REQUEST, MODEL_NOT_FOUND, OVERLOADED, RATE_LIMITED,
      RETRY_PROVIDER_REFUSED, SERVER_ERROR, TIMEOUT,
    },
    model::Model,
    options::{CancelToken, RetryOptions},
    retry::RetryPolicy,
    stream::{ProviderEventStream, ProviderEventStreamProducer},
  };

  /// 可编排建流结果的测试桩：按队列依次返回结果并统计调用次数。
  struct StubProvider {
    id: ProviderId,
    models: Vec<Model>,
    outcomes: Mutex<VecDeque<RiboResult<ProviderEventStream>>>,
    calls: AtomicUsize,
    retrying: bool,
    /// 建流前的模拟耗时；用于触发网关建流超时。
    delay: Option<Duration>,
  }

  impl StubProvider {
    fn new(
      id: &str,
      models: Vec<Model>,
      outcomes: Vec<RiboResult<ProviderEventStream>>,
    ) -> Self {
      Self {
        id: provider(id),
        models,
        outcomes: Mutex::new(outcomes.into()),
        calls: AtomicUsize::new(0),
        retrying: false,
        delay: None,
      }
    }

    fn retrying(mut self) -> Self {
      self.retrying = true;
      self
    }

    /// 让建流调用先等待指定时长，用于构造超时场景。
    fn slow(mut self, delay: Duration) -> Self {
      self.delay = Some(delay);
      self
    }

    fn calls(&self) -> usize {
      self.calls.load(Ordering::SeqCst)
    }
  }

  #[async_trait::async_trait]
  impl Provider for StubProvider {
    fn id(&self) -> &ProviderId {
      &self.id
    }
    fn models(&self) -> &[Model] {
      &self.models
    }
    fn is_retrying_provider(&self) -> bool {
      self.retrying
    }
    async fn stream(
      &self,
      _options: ProviderOptions<'_>,
    ) -> RiboResult<ProviderEventStream> {
      self.calls.fetch_add(1, Ordering::SeqCst);
      if let Some(delay) = self.delay {
        tokio::time::sleep(delay).await;
      }
      self
        .outcomes
        .lock()
        .expect("测试桩锁不应中毒")
        .pop_front()
        .expect("编排结果已耗尽——出现计划外的额外调用")
    }
  }

  fn provider(raw: &str) -> ProviderId {
    ProviderId::parse(raw).expect("测试提供方 ID 合法")
  }

  fn model(provider_raw: &str, id: &str) -> Model {
    Model::new(
      provider(provider_raw),
      ModelId::parse(id).expect("测试模型 ID 合法"),
      id,
      "http://stub.local",
    )
    .with_context_window(8192)
    .with_max_tokens(1024)
  }

  fn ok_stream() -> ProviderEventStream {
    let (producer, stream) = ProviderEventStreamProducer::build();
    producer.done(
      StopReason::Stop,
      AssistantMessage::terminal("p1", "m1", StopReason::Stop, "", 0),
    );
    stream
  }

  /// 零退避策略，避免测试依赖真实等待。
  fn instant_policy(max_retries: u32) -> RetryPolicy {
    RetryPolicy {
      initial_backoff: Duration::ZERO,
      max_retries,
      jitter_ratio: 0.,
      ..RetryPolicy::default()
    }
  }

  fn config(max_retries: u32) -> GatewayConfig {
    crate::test_support::init();
    GatewayConfig {
      retry: instant_policy(max_retries),
      ..GatewayConfig::default()
    }
  }

  fn model_id(raw: &str) -> ModelId {
    ModelId::parse(raw).expect("测试模型 ID 合法")
  }

  #[test]
  fn rejects_duplicate_provider_id() {
    let mut gateway = Gateway::new(config(0));
    let models = vec![model("p1", "m1")];
    gateway
      .register(Arc::new(StubProvider::new("p1", models.clone(), vec![])))
      .expect("首次注册应成功");

    let err = gateway
      .register(Arc::new(StubProvider::new("p1", models, vec![])))
      .expect_err("重复 ID 应被拒绝");
    assert_eq!(err.code(), DUPLICATE_PROVIDER);
  }

  #[test]
  fn rejects_retrying_provider() {
    let mut gateway = Gateway::new(config(0));
    let stub =
      StubProvider::new("p1", vec![model("p1", "m1")], vec![]).retrying();

    let err = gateway
      .register(Arc::new(stub))
      .expect_err("自带重试的提供方应被拒绝");
    assert_eq!(err.code(), RETRY_PROVIDER_REFUSED);
  }

  #[test]
  fn rejects_invalid_provider() {
    let mut gateway = Gateway::new(config(0));
    let stub = StubProvider::new("p1", vec![], vec![]);

    let err = gateway
      .register(Arc::new(stub))
      .expect_err("空模型列表应被拒绝");
    assert_eq!(err.code(), INVALID_REQUEST);
  }

  #[tokio::test]
  async fn returns_model_not_found_when_catalog_empty() {
    let gateway = Gateway::new(config(0));
    let context = Context::default();

    let err = gateway
      .stream(&model_id("missing"), &context, StreamOptions::default())
      .await
      .err()
      .expect("未注册模型应报错");
    assert_eq!(err.code(), MODEL_NOT_FOUND);
  }

  #[tokio::test]
  async fn returns_overloaded_when_no_in_flight_quota() {
    let gateway = Gateway::new(GatewayConfig {
      max_in_flight: 0,
      ..config(0)
    });
    let context = Context::default();

    let err = gateway
      .stream(&model_id("m1"), &context, StreamOptions::default())
      .await
      .err()
      .expect("无配额应被拒绝");
    assert_eq!(err.code(), OVERLOADED);
  }

  #[tokio::test]
  async fn rejects_request_exceeding_candidate_window() {
    let stub = Arc::new(StubProvider::new(
      "p1",
      vec![model("p1", "m1")],
      vec![Ok(ok_stream())],
    ));
    let mut gateway = Gateway::new(config(0));
    gateway.register(stub.clone()).expect("注册应成功");

    // ~30K ASCII 字符 ≈ 7500 token；加输出预留 1024 与余量 1024 后
    // 超过 8192 窗口
    let big = "x".repeat(30_000);
    let context = Context {
      message: vec![ra_core::message::Message::User(
        ra_core::message::UserMessage {
          visibility: None,
          content: ra_core::message::UserContent::Text(big.clone()),
          timestamp: 0,
        },
      )],
      ..Context::default()
    };

    let err = gateway
      .stream(&model_id("m1"), &context, StreamOptions::default())
      .await
      .err()
      .expect("超限请求应被门禁拒绝");
    assert_eq!(err.code(), INVALID_REQUEST);
    assert_eq!(stub.calls(), 0, "超限候选不得建流");
    assert!(
      !err.to_string().contains("xxxx"),
      "错误信息不得携带 prompt 正文"
    );
  }

  #[tokio::test]
  async fn retries_transient_failure_then_succeeds() {
    let stub = Arc::new(StubProvider::new(
      "p1",
      vec![model("p1", "m1")],
      vec![
        Err(pre_stream(RATE_LIMITED, "rate limited")),
        Ok(ok_stream()),
      ],
    ));
    let mut gateway = Gateway::new(config(1));
    gateway.register(stub.clone()).expect("注册应成功");
    let context = Context::default();

    gateway
      .stream(&model_id("m1"), &context, StreamOptions::default())
      .await
      .expect("重试后应成功");
    assert_eq!(stub.calls(), 2);
  }

  #[tokio::test]
  async fn exhausted_without_fallback_returns_last_error() {
    let stub = Arc::new(StubProvider::new(
      "p1",
      vec![model("p1", "m1")],
      vec![Err(pre_stream(SERVER_ERROR, "boom"))],
    ));
    let mut gateway = Gateway::new(config(0));
    gateway.register(stub.clone()).expect("注册应成功");
    let context = Context::default();

    let err = gateway
      .stream(&model_id("m1"), &context, StreamOptions::default())
      .await
      .err()
      .expect("无备选时应上抛错误");
    assert_eq!(err.code(), SERVER_ERROR);
    assert!(err.message().contains("fallback chain"));
    assert_eq!(stub.calls(), 1);
  }

  #[tokio::test]
  async fn falls_back_to_same_provider_alternate() {
    let stub = Arc::new(StubProvider::new(
      "p1",
      vec![model("p1", "m1"), model("p1", "m2")],
      vec![Err(pre_stream(SERVER_ERROR, "boom")), Ok(ok_stream())],
    ));
    let mut route = RouteMap::default();
    route.insert_same_provider(model_id("m1"), vec![model_id("m2")]);
    let mut gateway = Gateway::new(config(0)).with_routes(route);
    gateway.register(stub.clone()).expect("注册应成功");
    let context = Context::default();

    gateway
      .stream(&model_id("m1"), &context, StreamOptions::default())
      .await
      .expect("备选候选应成功");
    assert_eq!(stub.calls(), 2);
  }

  #[tokio::test]
  async fn fatal_error_short_circuits() {
    let stub = Arc::new(StubProvider::new(
      "p1",
      vec![model("p1", "m1")],
      vec![Err(pre_stream(INVALID_REQUEST, "bad request"))],
    ));
    let mut gateway = Gateway::new(config(3));
    gateway.register(stub.clone()).expect("注册应成功");
    let context = Context::default();

    let err = gateway
      .stream(&model_id("m1"), &context, StreamOptions::default())
      .await
      .err()
      .expect("致命错误应直接返回");
    assert_eq!(err.code(), INVALID_REQUEST);
    assert_eq!(stub.calls(), 1);
  }

  #[tokio::test]
  async fn open_circuit_rejects_subsequent_request() {
    let stub = Arc::new(StubProvider::new(
      "p1",
      vec![model("p1", "m1")],
      vec![Err(pre_stream(SERVER_ERROR, "boom"))],
    ));
    let mut gateway = Gateway::new(GatewayConfig {
      circuit_threshold: 1,
      ..config(0)
    });
    gateway.register(stub.clone()).expect("注册应成功");
    let context = Context::default();

    let first = gateway
      .stream(&model_id("m1"), &context, StreamOptions::default())
      .await
      .err()
      .expect("首次请求应失败");
    assert_eq!(first.code(), SERVER_ERROR);
    assert_eq!(stub.calls(), 1);

    let second = gateway
      .stream(&model_id("m1"), &context, StreamOptions::default())
      .await
      .err()
      .expect("熔断打开后应拒绝");
    assert_eq!(second.code(), CIRCUIT_OPEN);
    assert_eq!(stub.calls(), 1, "熔断打开后不应再调用提供方");
  }

  #[tokio::test]
  async fn cancellation_before_attempt_returns_cancelled() {
    let stub = Arc::new(StubProvider::new(
      "p1",
      vec![model("p1", "m1")],
      vec![Ok(ok_stream())],
    ));
    let mut gateway = Gateway::new(config(0));
    gateway.register(stub.clone()).expect("注册应成功");
    let context = Context::default();

    let cancel = CancelToken::new();
    cancel.cancel();
    let options = StreamOptions {
      cancel: Some(cancel),
      ..StreamOptions::default()
    };

    let err = gateway
      .stream(&model_id("m1"), &context, options)
      .await
      .err()
      .expect("取消后应返回错误");
    assert_eq!(err.code(), CANCELLED);
    assert_eq!(stub.calls(), 0);
  }

  #[tokio::test(start_paused = true)]
  async fn cancelled_probe_releases_admission() {
    let stub = Arc::new(StubProvider::new(
      "p1",
      vec![model("p1", "m1")],
      vec![Err(pre_stream(SERVER_ERROR, "boom")), Ok(ok_stream())],
    ));
    let mut gateway = Gateway::new(GatewayConfig {
      circuit_threshold: 1,
      circuit_cooldown: Duration::from_secs(30),
      ..config(0)
    });
    gateway.register(stub.clone()).expect("注册应成功");
    let context = Context::default();

    // 首次失败打开熔断。
    gateway
      .stream(&model_id("m1"), &context, StreamOptions::default())
      .await
      .err()
      .expect("首次请求应失败");

    // 冷却期满进入半开。
    tokio::time::advance(Duration::from_secs(30)).await;

    // 探测请求在首次尝试前被取消。
    let cancel = CancelToken::new();
    cancel.cancel();
    let cancelled_options = StreamOptions {
      cancel: Some(cancel),
      ..StreamOptions::default()
    };
    let err = gateway
      .stream(&model_id("m1"), &context, cancelled_options)
      .await
      .err()
      .expect("探测请求应被取消");
    assert_eq!(err.code(), CANCELLED);

    // 探测资格应已归还，第三次请求可正常建流。
    gateway
      .stream(&model_id("m1"), &context, StreamOptions::default())
      .await
      .expect("探测资格归还后应可再次准入");
    assert_eq!(stub.calls(), 2);
  }

  #[tokio::test]
  async fn request_options_can_disable_retries() {
    let stub = Arc::new(StubProvider::new(
      "p1",
      vec![model("p1", "m1")],
      vec![Err(pre_stream(SERVER_ERROR, "boom"))],
    ));
    let mut gateway = Gateway::new(config(3));
    gateway.register(stub.clone()).expect("注册应成功");
    let context = Context::default();
    let options = StreamOptions {
      retry: RetryOptions {
        max_retries: Some(0),
        ..RetryOptions::default()
      },
      ..StreamOptions::default()
    };

    let err = gateway
      .stream(&model_id("m1"), &context, options)
      .await
      .err()
      .expect("禁用重试后应直接失败");
    assert_eq!(err.code(), SERVER_ERROR);
    assert_eq!(stub.calls(), 1);
  }

  #[tokio::test]
  async fn cross_provider_error_without_route_returns_original() {
    let stub = Arc::new(StubProvider::new(
      "p1",
      vec![model("p1", "m1")],
      vec![Err(pre_stream(AUTH_FAILED, "unauthorized"))],
    ));
    let mut gateway = Gateway::new(config(0));
    gateway.register(stub.clone()).expect("注册应成功");
    let context = Context::default();

    let err = gateway
      .stream(&model_id("m1"), &context, StreamOptions::default())
      .await
      .err()
      .expect("无跨提供方路由时应返回原错误");
    assert_eq!(err.code(), AUTH_FAILED);
    assert_eq!(stub.calls(), 1);
  }

  #[tokio::test(start_paused = true)]
  async fn fatal_error_on_probe_records_failure() {
    let stub = Arc::new(StubProvider::new(
      "p1",
      vec![model("p1", "m1")],
      vec![Err(pre_stream(INVALID_REQUEST, "bad request"))],
    ));
    let mut gateway = Gateway::new(GatewayConfig {
      circuit_threshold: 1,
      circuit_cooldown: Duration::from_secs(30),
      ..config(0)
    });
    gateway.register(stub.clone()).expect("注册应成功");
    // 直接打开熔断，再推进到半开。
    let breaker = gateway.breaker_for(&provider("p1"));
    breaker.record_failure();
    tokio::time::advance(Duration::from_secs(30)).await;
    let context = Context::default();

    let err = gateway
      .stream(&model_id("m1"), &context, StreamOptions::default())
      .await
      .err()
      .expect("探测请求应失败");

    assert_eq!(err.code(), INVALID_REQUEST);
    assert_eq!(breaker.state(), ra_core::circuit::CircuitState::Open);
    assert_eq!(stub.calls(), 1);
  }

  #[tokio::test(start_paused = true)]
  async fn cancelled_probe_during_backoff_releases_admission() {
    let stub = Arc::new(StubProvider::new(
      "p1",
      vec![model("p1", "m1")],
      vec![Err(pre_stream(SERVER_ERROR, "boom")), Ok(ok_stream())],
    ));
    let mut gateway = Gateway::new(GatewayConfig {
      circuit_threshold: 1,
      circuit_cooldown: Duration::from_secs(30),
      retry: RetryPolicy {
        initial_backoff: Duration::from_secs(3600),
        max_retries: 3,
        jitter_ratio: 0.,
        ..RetryPolicy::default()
      },
      ..config(0)
    });
    gateway.register(stub.clone()).expect("注册应成功");
    gateway.breaker_for(&provider("p1")).record_failure();
    tokio::time::advance(Duration::from_secs(30)).await;
    let context = Context::default();

    let cancel = CancelToken::new();
    let canceller = {
      let cancel = cancel.clone();
      tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(10)).await;
        cancel.cancel();
      })
    };
    let options = StreamOptions {
      cancel: Some(cancel),
      ..StreamOptions::default()
    };

    let err = gateway
      .stream(&model_id("m1"), &context, options)
      .await
      .err()
      .expect("退避期取消应返回错误");
    canceller.await.expect("取消任务不应 panic");

    assert_eq!(err.code(), CANCELLED);
    assert_eq!(stub.calls(), 1, "取消后不得再发起尝试");

    // 探测失败已重新打开熔断，冷却期满后再次进入半开。
    tokio::time::advance(Duration::from_secs(30)).await;
    gateway
      .stream(&model_id("m1"), &context, StreamOptions::default())
      .await
      .expect("探测资格归还后应可重新准入");
    assert_eq!(stub.calls(), 2);
  }

  #[tokio::test(start_paused = true)]
  async fn build_timeout_records_failure_and_returns_timeout() {
    let stub = Arc::new(
      StubProvider::new("p1", vec![model("p1", "m1")], vec![])
        .slow(Duration::from_secs(3600)),
    );
    let mut gateway = Gateway::new(GatewayConfig {
      default_timeout: Duration::from_millis(10),
      ..config(1)
    });
    gateway.register(stub.clone()).expect("注册应成功");
    let context = Context::default();

    let err = gateway
      .stream(&model_id("m1"), &context, StreamOptions::default())
      .await
      .err()
      .expect("建流超时应失败");

    assert_eq!(err.code(), TIMEOUT);
    assert!(err.message().contains("fallback chain"));
    assert_eq!(stub.calls(), 2, "超时可重试，应调用两次");
  }

  #[tokio::test(start_paused = true)]
  async fn cancelled_probe_during_timeout_backoff_releases_admission() {
    let stub = Arc::new(
      StubProvider::new("p1", vec![model("p1", "m1")], vec![])
        .slow(Duration::from_secs(3600)),
    );
    let mut gateway = Gateway::new(GatewayConfig {
      default_timeout: Duration::from_millis(10),
      circuit_threshold: 1,
      circuit_cooldown: Duration::from_secs(30),
      retry: RetryPolicy {
        initial_backoff: Duration::from_secs(3600),
        max_retries: 3,
        jitter_ratio: 0.,
        ..RetryPolicy::default()
      },
      ..config(0)
    });
    gateway.register(stub.clone()).expect("注册应成功");
    gateway.breaker_for(&provider("p1")).record_failure();
    tokio::time::advance(Duration::from_secs(30)).await;
    let context = Context::default();

    let cancel = CancelToken::new();
    let canceller = {
      let cancel = cancel.clone();
      tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(1)).await;
        cancel.cancel();
      })
    };
    let options = StreamOptions {
      cancel: Some(cancel),
      ..StreamOptions::default()
    };

    let err = gateway
      .stream(&model_id("m1"), &context, options)
      .await
      .err()
      .expect("退避期取消应返回错误");
    canceller.await.expect("取消任务不应 panic");

    assert_eq!(err.code(), CANCELLED);
    assert_eq!(stub.calls(), 1);
  }

  #[test]
  fn with_chain_summary_handles_error_without_context() {
    let err = ra_core::error::RiboError::new("provider", SERVER_ERROR, "boom");
    assert!(err.context().is_none());

    let out = with_chain_summary(err, &["p1 timeout".to_string()], None);

    assert_eq!(out.code(), SERVER_ERROR);
    assert!(out.message().contains("fallback chain: p1 timeout"));
    assert!(out.context().is_some());
  }

  #[tokio::test]
  async fn explicit_request_timeout_is_used() {
    let stub = Arc::new(StubProvider::new(
      "p1",
      vec![model("p1", "m1")],
      vec![Ok(ok_stream())],
    ));
    let mut gateway = Gateway::new(config(0));
    gateway.register(stub).expect("注册应成功");
    let context = Context::default();
    let options = StreamOptions {
      timeout: Some(Duration::from_secs(5)),
      ..StreamOptions::default()
    };

    gateway
      .stream(&model_id("m1"), &context, options)
      .await
      .expect("显式超时下应成功");
  }

  #[tokio::test(start_paused = true)]
  async fn cancellation_during_backoff_without_probe() {
    let stub = Arc::new(StubProvider::new(
      "p1",
      vec![model("p1", "m1")],
      vec![Err(pre_stream(SERVER_ERROR, "boom"))],
    ));
    let mut gateway = Gateway::new(GatewayConfig {
      retry: RetryPolicy {
        initial_backoff: Duration::from_secs(3600),
        max_retries: 3,
        jitter_ratio: 0.,
        ..RetryPolicy::default()
      },
      ..config(0)
    });
    gateway.register(stub.clone()).expect("注册应成功");
    let context = Context::default();

    let cancel = CancelToken::new();
    let canceller = {
      let cancel = cancel.clone();
      tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(1)).await;
        cancel.cancel();
      })
    };
    let options = StreamOptions {
      cancel: Some(cancel),
      ..StreamOptions::default()
    };

    let err = gateway
      .stream(&model_id("m1"), &context, options)
      .await
      .err()
      .expect("退避期取消应返回错误");
    canceller.await.expect("取消任务不应 panic");

    assert_eq!(err.code(), CANCELLED);
    assert_eq!(stub.calls(), 1);
  }

  #[tokio::test(start_paused = true)]
  async fn cancellation_during_timeout_backoff_without_probe() {
    let stub = Arc::new(
      StubProvider::new("p1", vec![model("p1", "m1")], vec![])
        .slow(Duration::from_secs(3600)),
    );
    let mut gateway = Gateway::new(GatewayConfig {
      default_timeout: Duration::from_millis(10),
      retry: RetryPolicy {
        initial_backoff: Duration::from_secs(3600),
        max_retries: 3,
        jitter_ratio: 0.,
        ..RetryPolicy::default()
      },
      ..config(0)
    });
    gateway.register(stub.clone()).expect("注册应成功");
    let context = Context::default();

    let cancel = CancelToken::new();
    let canceller = {
      let cancel = cancel.clone();
      tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(1)).await;
        cancel.cancel();
      })
    };
    let options = StreamOptions {
      cancel: Some(cancel),
      ..StreamOptions::default()
    };

    let err = gateway
      .stream(&model_id("m1"), &context, options)
      .await
      .err()
      .expect("超时退避期取消应返回错误");
    canceller.await.expect("取消任务不应 panic");

    assert_eq!(err.code(), CANCELLED);
    assert_eq!(stub.calls(), 1);
  }

  #[tokio::test]
  async fn fallback_candidates_all_fail() {
    let stub = Arc::new(StubProvider::new(
      "p1",
      vec![model("p1", "m1"), model("p1", "m2")],
      vec![
        Err(pre_stream(SERVER_ERROR, "boom")),
        Err(pre_stream(SERVER_ERROR, "boom again")),
      ],
    ));
    let mut route = RouteMap::default();
    route.insert_same_provider(model_id("m1"), vec![model_id("m2")]);
    let mut gateway = Gateway::new(config(0)).with_routes(route);
    gateway.register(stub.clone()).expect("注册应成功");
    let context = Context::default();

    let err = gateway
      .stream(&model_id("m1"), &context, StreamOptions::default())
      .await
      .err()
      .expect("备选也应失败");

    assert_eq!(err.code(), SERVER_ERROR);
    assert_eq!(stub.calls(), 2);
  }

  #[tokio::test(start_paused = true)]
  async fn all_candidates_timeout() {
    let stub = Arc::new(
      StubProvider::new(
        "p1",
        vec![model("p1", "m1"), model("p1", "m2")],
        vec![],
      )
      .slow(Duration::from_secs(3600)),
    );
    let mut route = RouteMap::default();
    route.insert_same_provider(model_id("m1"), vec![model_id("m2")]);
    let mut gateway = Gateway::new(GatewayConfig {
      default_timeout: Duration::from_millis(10),
      ..config(0)
    })
    .with_routes(route);
    gateway.register(stub.clone()).expect("注册应成功");
    let context = Context::default();

    let err = gateway
      .stream(&model_id("m1"), &context, StreamOptions::default())
      .await
      .err()
      .expect("两个候选均应超时");

    assert_eq!(err.code(), TIMEOUT);
    assert_eq!(stub.calls(), 2);
  }
}
