//! 结构化输出强校验示例：模型输出坏 JSON，自动修复重试一次拿到合规结果。
//!
//! 零密钥、零网络：mock provider 按脚本供给两段输出——第一段是格式
//! 错乱的 JSON，第二段才是合法对象。[`structured_call`] 在流聚合后剥
//! 代码围栏、按 schema 校验，失败时把只含字段路径的错误摘要作为临时
//! user 消息追加到本次请求重试（不动会话历史）。
//!
//! 运行（无需任何密钥）：
//!
//! ```bash,ignore
//! cargo run -p ra-provider --example structured_output
//! ```

use std::sync::Arc;

use ra_core::message::{AssistantMessage, Content, StopReason, TextContent};
use ra_provider::{
  adapters::mock::{MockProvider, MockStep},
  context::Context,
  gateway::{Gateway, GatewayConfig},
  ids::{ModelId, ProviderId},
  model::Model,
  options::{ResponseFormat, StreamOptions},
  structured::structured_call,
};

#[tokio::main]
async fn main() -> ra_core::error::RiboResult<()> {
  // 期望的响应结构：必须有 answer 字段（string）。
  let schema = serde_json::json!({
    "type": "object",
    "properties": {"answer": {"type": "string"}},
    "required": ["answer"]
  });

  // 两段脚本：第一段缺 required 字段，第二段合规。
  // 闭包能拿到本次请求的上下文，可观察追加进来的修复提示。
  let steps = vec![
    bad_step(r#"{"answer": 42}"#, "first attempt (type violation)"),
    bad_step(
      r#"{"answer": "forty-two"}"#,
      "second attempt (valid, after repair prompt)",
    ),
  ];

  let provider_id = ProviderId::parse("mock").expect("valid provider id");
  let model_id = ModelId::parse("mock-model").expect("valid model id");
  let model = Model::new(
    provider_id.clone(),
    model_id.clone(),
    "Mock Model",
    "http://localhost",
  )
  .with_context_window(4096)
  .with_max_tokens(512);
  let mock = Arc::new(MockProvider::new(provider_id, vec![model], steps));
  let mut gateway = Gateway::new(GatewayConfig::default());
  gateway
    .register(mock.clone())
    .expect("register mock provider");

  let context = Context {
    message: vec![ra_core::message::Message::User(
      ra_core::message::UserMessage {
        visibility: None,
        content: ra_core::message::UserContent::Text("How many?".to_string()),
        timestamp: 0,
      },
    )],
    ..Context::default()
  };
  let options = StreamOptions {
    response_format: Some(ResponseFormat {
      schema,
      strict: true,
    }),
    ..StreamOptions::default()
  };

  let out = structured_call(&gateway, &model_id, &context, options).await?;

  println!(
    "parsed value: {}",
    serde_json::to_string_pretty(&out.value).expect("serialize value")
  );
  let final_text = out
    .message
    .content
    .iter()
    .filter_map(|c| match c {
      Content::Text(t) => Some(t.content.as_str()),
      _ => None,
    })
    .collect::<Vec<_>>()
    .join("\n");
  println!("final text: {final_text}");
  println!("structured_output completed successfully");
  Ok(())
}

/// 产出一段文本回复的脚本步骤；第二轮会收到追加了修复提示的上下文。
fn bad_step(text: &'static str, label: &'static str) -> MockStep {
  MockStep::Complete(Arc::new(move |ctx: &Context| {
    println!("--- {label} ---");
    let repair = ctx.message.iter().any(|m| {
      matches!(m, ra_core::message::Message::User(u) if matches!(&u.content,
        ra_core::message::UserContent::Text(t) if t.contains("failed schema validation")))
    });
    if repair {
      println!(
        "(request carried the repair prompt injected by structured_call)"
      );
    }
    let msg = AssistantMessage {
      visibility: None,
      content: vec![Content::Text(TextContent {
        content: text.to_string(),
        signature: None,
      })],
      ..AssistantMessage::empty("mock", "mock-model", 0)
    };
    (StopReason::Stop, msg)
  }))
}
