//! 真实提供商适配器的多候选降级示例（不使用 MockProvider）。
//!
//! 演示要点：
//!
//! 1. 组装三家真实适配器：
//!    - `chat-primary` → [`OpenAiCompatibleAdapter`](ra_provider::adapters::openai::completion::OpenAiCompatibleAdapter)
//!      （默认 OpenAI Chat Completions 端点）；
//!    - `responses-primary` → [`OpenAiResponsesAdapter`](ra_provider::adapters::openai::responses::OpenAiResponsesAdapter)
//!      （OpenAI Responses API）；
//!    - `anthropic-primary` → [`AnthropicProvider`](ra_provider::adapters::anthropic::AnthropicProvider)
//!      （Anthropic Messages API）。
//!
//!    每家适配器经 `models` 数组注册自己的**真实模型**（同时作为请求线
//!    `model` 字段）；网关查询入口由 `[routing].default` 二元组指定。
//!    降级规则写在 `[[routing.fallback]]` 列表（声明顺序即优先级）。
//! 2. 真实 API 模式：从 `gateway_fallback.toml` 读取 provider 列表与路由；
//!    任一 provider 的 `base_url` / `api_key` / `models` 缺失、`default`
//!    二元组悬空或路由引用无效，示例自动回退离线桩。
//! 3. 离线演示模式：三个本地 HTTP 桩依次返回 429（RATE_LIMITED）、402（QUOTA_EXCEEDED）、401（AUTH_FAILED）——
//!    这三种错误码都属于"可跨提供方降级"——网关沿跨链逐个尝试直到终极兜底桩返回 200 SSE 成功流。
//! 4. 运行路径不依赖 MockProvider，所有降级都由真实适配器的建流错误驱动。
//!
//! 日志：`main` 中初始化 `tracing` 订阅者（默认 INFO 级别），配置加载、
//! provider 注册、跨提供方路由、网关建流与错误分支均输出英文日志；
//! 流的逐事件内容仍用 `println!` 面向读者展示。
//!
//! # 运行
//!
//! ```text
//! cargo run -p ra-provider --example gateway_fallback
//! ```
//!
//! 真实 API 模式配置文件示例（`crates/provider/examples/gateway_fallback.toml`）：
//!
//! ```text,ignore
//! [routing]
//! default = { provider = "chat-primary", model = "glm-4.5-flash" }
//!
//! [[providers]]
//! provider_id  = "chat-primary"
//! adapter     = "openai-chat"
//! base_url    = "https://open.bigmodel.cn/api/paas/v4"
//! api_key     = "sk-..."
//!
//! [[providers.models]]
//! id = "glm-4.5-flash"
//!
//! [[routing.fallback]]
//! match = { provider = "chat-primary" }
//! targets = [{ provider = "responses-primary" }, { provider = "anthropic-primary" }]
//! ```

use std::{path::Path, sync::Arc, time::Duration};

use ra_core::message::{
  AssistantMessage, Content, Message, UserContent, UserMessage,
};
use ra_provider::{
  adapters::{
    anthropic::AnthropicProvider,
    openai::{
      completion::OpenAiCompatibleAdapter, responses::OpenAiResponsesAdapter,
    },
  },
  context::Context,
  gateway::{
    FallbackMatch, FallbackRule, FallbackTarget, Gateway, GatewayConfig,
    RouteMap,
  },
  ids::{ModelId, ProviderId},
  model::Model,
  options::StreamOptions,
  retry::RetryPolicy,
  stream::{ObservedStream, ProviderEvent},
};
use serde::Deserialize;
use tokio::{
  io::{AsyncReadExt, AsyncWriteExt},
  net::TcpListener,
};

#[path = "gateway_fallback/config.rs"]
mod config;
pub(crate) use config::*;

#[path = "gateway_fallback/offline_stubs.rs"]
mod offline_stubs;
pub(crate) use offline_stubs::*;

/// 解析示例用的提供方 ID。
pub(crate) fn pid(raw: &str) -> ProviderId {
  ProviderId::parse(raw).expect("示例提供方 ID 合法")
}

/// 解析示例用的模型 ID。
pub(crate) fn mid(raw: &str) -> ModelId {
  ModelId::parse(raw).expect("示例模型 ID 合法")
}

/// 构造满足网关注册校验的模型（上下文窗口与输出限额非零且合理）。
pub(crate) fn model(
  provider_raw: &str,
  id: &str,
  display: &str,
  base_url: String,
) -> Model {
  Model::new(pid(provider_raw), mid(id), display, base_url)
    .with_context_window(8192)
    .with_max_tokens(1024)
}

/// 零退避、零重试的网关配置：示例只演示"单次建流失败触发降级"，
/// 不在重试环路上引入等待；真实部署可按需调整。
pub(crate) fn base_config() -> GatewayConfig {
  GatewayConfig {
    retry: RetryPolicy {
      initial_backoff: Duration::ZERO,
      max_retries: 0,
      jitter_ratio: 0.,
      ..RetryPolicy::default()
    },
    ..GatewayConfig::default()
  }
}

/// 取消息中的第一段文本（示例辅助）。
pub(crate) fn first_text(message: &AssistantMessage) -> String {
  message
    .content
    .iter()
    .find_map(|c| match c {
      Content::Text(t) => Some(t.content.clone()),
      _ => None,
    })
    .unwrap_or_default()
}

/// 消费观察流：逐事件打印后取终态消息。
pub(crate) async fn consume(mut stream: ObservedStream, tag: &str) {
  while let Some(event) = stream.next().await {
    match event {
      ProviderEvent::Start { partial } => {
        tracing::info!(
          tag = %tag,
          provider = %partial.provider,
          model = %partial.model,
          "stream started"
        );
        println!(
          "[{tag}] start: provider={} model={}",
          partial.provider, partial.model
        );
      }
      ProviderEvent::TextDelta { delta, .. } => {
        println!("[{tag}] text-delta: {delta}");
      }
      ProviderEvent::Done { reason, .. } => {
        tracing::info!(tag = %tag, reason = ?reason, "stream done");
        println!("[{tag}] done: reason={reason:?}");
      }
      ProviderEvent::Error { code, message, .. } => {
        tracing::warn!(tag = %tag, code = ?code, "stream error event");
        println!(
          "[{tag}] error: code={code:?} msg={}",
          message.error_message.as_deref().unwrap_or("(no message)")
        );
      }
      _ => {}
    }
  }
  let message = stream.result().await.expect("终态消息应可用");
  tracing::info!(
    tag = %tag,
    stop_reason = ?message.stop_reason,
    "stream finalized"
  );
  println!(
    "[{tag}] final: stop_reason={:?} text={:?}",
    message.stop_reason,
    first_text(&message)
  );
}

/// 示例查询上下文（真实 API 与离线桩共用）。
pub(crate) fn query_context() -> Context {
  Context {
    message: vec![Message::User(UserMessage {
      visibility: None,
      content: UserContent::Text(
        "用一句话介绍 Rust 的所有权机制。".to_string(),
      ),
      timestamp: 0,
    })],
    ..Context::default()
  }
}

/// 从 TOML 配置组装网关并发起一次请求。
pub(crate) async fn run_real(cfg: RealConfig) {
  println!(
    "===== 真实 API 模式：已注册 {} 个 provider =====",
    cfg.providers.len()
  );
  for p in &cfg.providers {
    println!(
      "  - {} ({}) → {}",
      p.provider_id,
      p.adapter,
      p.models
        .iter()
        .map(|m| m.id.as_str())
        .collect::<Vec<_>>()
        .join(", ")
    );
  }
  tracing::info!(providers = cfg.providers.len(), "real api mode");

  // 注册适配器
  let mut gateway = Gateway::new(base_config());
  for entry in &cfg.providers {
    let adapter = build_adapter(entry);
    gateway
      .register(adapter)
      .expect("配置文件里的 provider_id 应当通过注册校验");
    tracing::info!(
      provider = %entry.provider_id,
      adapter = %entry.adapter,
      "provider registered"
    );
  }

  // 跨 provider 降级路由（统一 fallback 规则）
  let mut routes = RouteMap::default();
  let rules: Vec<FallbackRule> = cfg
    .routing
    .fallback
    .iter()
    .map(|r| FallbackRule {
      match_: FallbackMatch {
        provider: pid(&r.match_rule.provider),
        model: r.match_rule.model.as_ref().map(|m| mid(m)),
      },
      targets: r
        .targets
        .iter()
        .map(|t| match &t.model {
          Some(m) => FallbackTarget::Model {
            provider: pid(&t.provider),
            model: mid(m),
          },
          None => FallbackTarget::Provider(pid(&t.provider)),
        })
        .collect(),
    })
    .collect();
  routes.insert_fallback_rules(rules);
  tracing::info!("fallback rules registered");
  gateway = gateway.with_routes(routes);

  // 构造上下文并发起请求
  let ctx = Context {
    message: vec![Message::User(UserMessage {
      visibility: None,
      content: UserContent::Text(
        "用一句话介绍 Rust 的所有权机制。".to_string(),
      ),
      timestamp: 0,
    })],
    ..Context::default()
  };
  // 网关查询入口取配置里的 default 二元组（load_config 已校验）。
  let default = cfg.routing.default.as_ref().expect("default 已校验");
  let target = mid(&default.model);
  tracing::info!(
    model = %target.as_str(),
    provider = %default.provider,
    "gateway stream requested"
  );
  match gateway
    .stream(&target, &ctx, StreamOptions::default())
    .await
  {
    Ok(stream) => consume(stream, "real").await,
    Err(e) => {
      tracing::warn!(
        code = %e.code(),
        error = %e.message(),
        "gateway stream failed"
      );
      println!("[建流失败] code={} message={}", e.code(), e.message());
    }
  }
}

/// 初始化 `tracing` 订阅者：示例默认输出 INFO 及以上级别的英文日志。
fn init_tracing() {
  tracing_subscriber::fmt()
    .with_timer(
      tracing_subscriber::fmt::time::OffsetTime::local_rfc_3339()
        .unwrap_or_else(|_| {
          tracing_subscriber::fmt::time::OffsetTime::new(
            time::UtcOffset::UTC,
            time::format_description::well_known::Rfc3339,
          )
        }),
    )
    .with_max_level(tracing::Level::INFO)
    .init();
}

#[tokio::main]
async fn main() {
  init_tracing();
  tracing::info!("gateway_fallback example starting");
  match load_config() {
    Some(cfg) => run_real(cfg).await,
    None => run_offline().await,
  }
  tracing::info!("gateway_fallback example finished");
}
