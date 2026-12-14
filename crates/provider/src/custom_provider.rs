//! 自定义 provider 示例（第 17 项）：演示宿主如何实现
//! [`Provider`](crate::traits::Provider) 并注册进 Gateway。
//!
//! 协议是自造的「行式 mock 流」：一次请求回放预置的文本块序列，
//! 逐块推送 `TextDelta` 事件并以 `Done` 终结，usage 在终结消息上
//! 上报。真实宿主的实现方式与此同构：把上游字节流（SSE / NDJSON /
//! gRPC 均可）解析成 `ProviderEvent` 推给生产端，契约见 trait 文档
//! （建流失败走 `Err`，流内失败走 `producer.error`，实现内部不重试）。
//!
//! 注册路径：SDK 入口调用
//! `ra_cli::config::assemble::assemble_with_extensions`，把本类型
//! 的 `Arc` 实例传入——注册发生在装配层，Gateway 是唯一持有者，
//! Agent 只见 Gateway（D2 边界）。

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use ra_core::{
  error::RiboResult,
  message::{AssistantMessage, StopReason},
  utils::time::now_ms,
};

use crate::{
  ids::ProviderId,
  model::Model,
  options::ProviderOptions,
  stream::{ProviderEvent, ProviderEventStream, ProviderEventStreamProducer},
  traits::Provider,
};

/// 行式 mock provider：每次 `stream` 回放一条预置回复。
///
/// `replies` 按 `stream` 调用次序消费（与 `MockStep` 的队列语义
/// 一致）；每条回复按空白拆成多个 chunk 逐段推送，模拟流式到达。
pub struct LineProtocolProvider {
  id: ProviderId,
  models: Vec<Model>,
  replies: Mutex<VecDeque<String>>,
}

impl LineProtocolProvider {
  /// 构造示例 provider：模型列表非空（网关注册校验要求），
  /// `replies` 为按调用次序回放的预置回复。
  pub fn new(id: ProviderId, models: Vec<Model>, replies: Vec<String>) -> Self {
    Self {
      id,
      models,
      replies: Mutex::new(replies.into()),
    }
  }
}

#[async_trait::async_trait]
impl Provider for LineProtocolProvider {
  fn id(&self) -> &ProviderId {
    &self.id
  }

  fn models(&self) -> &[Model] {
    &self.models
  }

  async fn stream(
    &self,
    options: ProviderOptions<'_>,
  ) -> RiboResult<ProviderEventStream> {
    let reply = self
      .replies
      .lock()
      .expect("replies lock")
      .pop_front()
      .unwrap_or_default();
    let model = options.model.id.as_str().to_string();
    let (producer, stream) = ProviderEventStreamProducer::build();

    // 建流成功：推送 Start 后逐 chunk 解析上游「字节流」（此处为
    // 预置回复的空白分块），每个 chunk 一个 TextDelta 事件。
    let partial =
      Arc::new(AssistantMessage::empty(self.id.as_str(), &model, now_ms()));
    producer.push(ProviderEvent::Start {
      partial: partial.clone(),
    });

    let mut accumulated = String::new();
    for (index, chunk) in reply.split_whitespace().enumerate() {
      accumulated.push_str(chunk);
      accumulated.push(' ');
      producer.push(ProviderEvent::TextDelta {
        index,
        delta: chunk.to_string(),
        partial: Arc::new(AssistantMessage::empty(
          self.id.as_str(),
          &model,
          now_ms(),
        )),
      });
    }

    // 终结：完整消息（归属 = 实际执行的 provider/model）+ usage 上报。
    let mut message = AssistantMessage::terminal(
      self.id.as_str(),
      &model,
      StopReason::Stop,
      "",
      now_ms(),
    );
    message.usage.output = accumulated.len() as i64;
    message.usage.total_tokens = message.usage.output;
    producer.done(StopReason::Stop, message);
    Ok(stream)
  }
}

#[cfg(test)]
mod tests {
  use std::sync::Arc;

  use super::*;
  use crate::{
    context::Context,
    gateway::{Gateway, GatewayConfig},
    ids::ModelId,
    options::StreamOptions,
  };

  /// 示例 provider + 其 Model 元信息（ProviderOptions 需要 &Model）。
  fn fixture() -> (LineProtocolProvider, Model) {
    let provider_id =
      ProviderId::parse("line-proto").expect("示例 provider ID 合法");
    let model = Model::new(
      provider_id.clone(),
      ModelId::parse("line-model").expect("示例模型 ID 合法"),
      "Line Protocol Model",
      "http://localhost",
    )
    .with_context_window(8192)
    .with_max_tokens(1024);
    let provider = LineProtocolProvider::new(
      provider_id,
      vec![model.clone()],
      vec!["hello streaming world".to_string()],
    );
    (provider, model)
  }

  // 场景：自定义 provider 注册进 Gateway 并按模型路由选中。
  // 预期：注册成功（模型归属一致），gateway.stream 按模型解析到
  // 本 provider 并成功建流。
  #[tokio::test]
  async fn custom_provider_registers_into_gateway() {
    let (provider, _model) = fixture();
    let mut gateway = Gateway::new(GatewayConfig::default());
    gateway
      .register(Arc::new(provider) as Arc<dyn Provider>)
      .expect("示例 provider 注册应成功");

    let model = ModelId::parse("line-model").expect("合法模型 ID");
    let mut stream = gateway
      .stream(&model, &Context::default(), StreamOptions::default())
      .await
      .expect("注册后应可按模型路由建流");
    while let Some(event) = stream.next().await {
      if let ProviderEvent::Done { message, .. } = event {
        assert_eq!(message.provider, "line-proto");
        break;
      }
    }
  }

  // 场景：流式解析跑通 mock 行协议。
  // 预期：Start → 三个 TextDelta → Done；终态消息归属正确、
  // usage.output 为分块累计字节数、停止原因 Stop。
  #[tokio::test]
  async fn custom_provider_streams_mock() {
    let (provider, model) = fixture();
    let options = ProviderOptions {
      model: &model,
      context: &Context::default(),
      options: &StreamOptions::default(),
    };
    let mut stream = provider.stream(options).await.expect("建流应成功");

    let mut deltas = Vec::new();
    let mut terminal = None;
    while let Some(event) = stream.next().await {
      match event {
        ProviderEvent::TextDelta { delta, .. } => deltas.push(delta),
        ProviderEvent::Done { message, .. } => terminal = Some(message),
        ProviderEvent::Error { .. } => panic!("示例流不应报错"),
        _ => {}
      }
    }
    assert_eq!(deltas, vec!["hello", "streaming", "world"]);

    let message = terminal.expect("流应以 Done 终结");
    assert_eq!(message.provider, "line-proto");
    assert_eq!(message.model, "line-model");
    assert_eq!(message.stop_reason, StopReason::Stop);
    let expected: i64 = "hello streaming world"
      .split_whitespace()
      .map(|c| c.len() as i64 + 1)
      .sum();
    assert_eq!(message.usage.output, expected, "output = 分块累计字节数");
  }

  // 场景：回复耗尽的兜底行为。
  // 预期：不 panic 不挂起，以空文本 Done(Stop) 收敛（与 mock 脚本
  // 耗尽报错不同——本示例定位是演示，耗尽按空回复处理）。
  #[tokio::test]
  async fn exhausted_replies_return_empty_done() {
    let (provider, model) = fixture();
    let options = ProviderOptions {
      model: &model,
      context: &Context::default(),
      options: &StreamOptions::default(),
    };
    // 第一次调用消费唯一回复
    let _ = provider.stream(options).await.expect("第一次建流");
    let mut stream = provider.stream(options).await.expect("第二次建流");

    let mut terminal = None;
    while let Some(event) = stream.next().await {
      if let ProviderEvent::Done { message, .. } = event {
        terminal = Some(message);
      }
    }
    let message = terminal.expect("耗尽后仍应以 Done 收敛");
    assert_eq!(message.stop_reason, StopReason::Stop);
    assert!(message.usage.output == 0);
  }
}
