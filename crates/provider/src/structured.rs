//! 结构化输出强校验与有限次修复重试。
//!
//! 对显式声明了响应 schema（[`StreamOptions::response_format`]）的请求：
//! 在流聚合完成后提取文本、剥代码围栏、解析 JSON 并按 schema 校验；
//! 校验失败且有修复额度时，把错误摘要作为一条临时 user 消息追加到
//! 本次请求的上下文末尾重新发起请求（不改动会话历史），额度耗尽
//! 返回 `provider.invalid_response`。未声明 schema 的请求直接透传
//! 聚合结果，零额外开销。
//!
//! 适用边界：只支持 JSON Schema 约束的对象输出，不支持工具调用作为
//! 结构化输出的替代路径（那是 `prepare_arguments` 的职责）。
//!
//! 日志只记重试次数与错误码摘要，不记 schema 全文、不记模型原文、
//! 不记解析失败的字段值（字段名可记）。

use crate::{
  context::Context,
  error::{INVALID_RESPONSE, in_stream},
  gateway::Gateway,
  ids::ModelId,
  options::StreamOptions,
};

use ra_core::{
  error::RiboResult,
  message::{
    AssistantMessage, Content, Message, TextContent, UserContent, UserMessage,
  },
};

/// 结构化修复重试的默认额度（不含首次请求）。
pub const DEFAULT_FORMAT_REPAIR_ATTEMPTS: u32 = 2;

/// 结构化调用结果。
///
/// - `value`：按 schema 校验通过的解析结果；未声明 schema 时为
///   [`Option::None`]，上层无需再解析一遍消息文本。
/// - `message`：最终聚合的助手消息（与校验所用文本同源）。
#[derive(Debug, Clone)]
pub struct StructuredOutput {
  /// 校验通过的解析结果；未声明 schema 时为 `None`。
  pub value: Option<serde_json::Value>,
  /// 最终聚合的助手消息。
  pub message: AssistantMessage,
}

/// 以结构化输出约束发起一次流式调用，校验失败时自动修复重试。
///
/// 流程：`gateway.stream` → 聚合取终态消息 → 提取文本（允许
/// 围栏包裹）→ 解析并按 schema 校验 → 失败且有额度则把
/// 错误摘要拼成一条临时 user 消息追加到上下文末尾重试。
///
/// 取消令牌在每次重试前检查；网络/限流重试（[`crate::options::RetryOptions`]）
/// 与格式修复重试独立计数，互不消耗。
///
/// # Examples
///
/// ```no_run
/// use ra_core::message::{Message, UserContent, UserMessage};
/// use ra_provider::{
///   context::Context,
///   ids::ModelId,
///   options::{ResponseFormat, StreamOptions},
/// };
///
/// async fn demo(
///   gateway: &ra_provider::gateway::Gateway,
/// ) -> ra_core::error::RiboResult<()> {
/// let model = ModelId::parse("main").expect("valid model id");
/// let schema = serde_json::json!({
///   "type": "object",
///   "properties": {"plan": {"type": "string"}},
///   "required": ["plan"]
/// });
/// let options = StreamOptions {
///   response_format: Some(ResponseFormat { schema, strict: true }),
///   ..StreamOptions::default()
/// };
/// let context = Context {
///   message: vec![Message::User(UserMessage {
///     visibility: None,
///     content: UserContent::Text("给我一个执行计划".to_string()),
///     timestamp: 0,
///   })],
///   ..Context::default()
/// };
/// let out = ra_provider::structured::structured_call(
///   gateway, &model, &context, options,
/// ).await?;
/// // out.value 已按 schema 校验通过，无需再解析
/// println!("plan = {}", out.value.unwrap()["plan"]);
/// Ok(())
/// }
/// ```
///
/// # Errors
///
/// - 额度耗尽仍不合规 → `INVALID_RESPONSE`，消息含最后一次校验
///   失败点（字段路径与约束类型），不含模型原文；
/// - 重试前发现取消令牌已触发 → `CANCELLED`；
/// - 建流或流内错误原样透传（网关错误码不变）。
pub async fn structured_call(
  gateway: &Gateway,
  model: &ModelId,
  context: &Context,
  options: StreamOptions,
) -> RiboResult<StructuredOutput> {
  // 未声明 schema：直接透传一次聚合结果，零校验开销。
  let Some(format) = options.response_format.clone() else {
    let message = call_once(gateway, model, context, &options).await?;
    return Ok(StructuredOutput {
      value: None,
      message,
    });
  };

  // 校验器只需编译一次；schema 由调用方保证是合法对象 schema，
  // 编译失败视为调用方契约错误（invalid_request 语义）。
  let validator = jsonschema::validator_for(&format.schema).map_err(|e| {
    in_stream(
      INVALID_RESPONSE,
      format!("invalid response schema supplied by caller: {e}"),
    )
  })?;

  let attempts = options
    .max_format_repair_attempts
    .unwrap_or(DEFAULT_FORMAT_REPAIR_ATTEMPTS);

  let mut ctx = context.clone();
  // attempt 从 1 开始计：首次请求之后每次修复重试记一次额度。
  for attempt in 0..=attempts {
    // 每次重试前检查取消；用户已 stop 就不再继续修格式。
    if attempt > 0 {
      if let Some(cancel) = options.cancel.as_ref()
        && cancel.is_cancelled()
      {
        return Err(in_stream(
          crate::error::CANCELLED,
          "structured call cancelled before repair attempt",
        ));
      }
      tracing::warn!(
        attempt = attempt,
        error_code = INVALID_RESPONSE,
        "structured output repair attempt"
      );
    }

    let message = call_once(gateway, model, &ctx, &options).await?;
    let text = extract_text(&message);
    match parse_and_validate(&text, &validator) {
      Ok(value) => {
        return Ok(StructuredOutput {
          value: Some(value),
          message,
        });
      }
      Err(summary) => {
        // 额度耗尽：带着最后一次失败点返回，不含模型原文。
        if attempt == attempts {
          return Err(in_stream(
            INVALID_RESPONSE,
            format!("response does not match requested schema: {summary}"),
          ));
        }
        // 修复提示只含失败点描述，不含模型原文；追加到本次请求的
        // 临时上下文，不改动调用方的会话历史。
        ctx.message.push(Message::User(UserMessage {
          visibility: None,
          content: UserContent::Text(repair_prompt(&summary)),
          timestamp: now_ms(),
        }));
      }
    }
  }
  // 循环内必在 attempt == attempts 分支返回，此处不可达。
  unreachable!("repair loop must return within the attempts loop")
}

/// 发起一次流式调用并等待终态消息。
///
/// 建流失败与流内错误原样透传（网关已做过候选重试与降级，
/// 这里不再重复处理）；流正常终结但未产出 `Done` 由 `result()`
/// 以流内错误收敛。
async fn call_once(
  gateway: &Gateway,
  model: &ModelId,
  context: &Context,
  options: &StreamOptions,
) -> RiboResult<AssistantMessage> {
  let stream = gateway.stream(model, context, options.clone()).await?;
  stream.result().await
}

/// 拼接助手消息里的全部文本块（思考块与工具调用块不参与校验）。
fn extract_text(message: &AssistantMessage) -> String {
  message
    .content
    .iter()
    .filter_map(|c| match c {
      Content::Text(TextContent { content, .. }) => Some(content.as_str()),
      _ => None,
    })
    .collect::<Vec<_>>()
    .join("\n")
}

/// 剥掉 ```json / ``` 代码围栏；无围栏时原样返回（已 trim）。
///
/// 只允许单个对象：围栏内的多余文本会由解析步骤报错。
fn strip_code_fence(text: &str) -> &str {
  let trimmed = text.trim();
  let Some(rest) = trimmed.strip_prefix("```") else {
    return trimmed;
  };
  // 跳过语言标记行（如 ```json）
  let Some(body) = rest.split_once('\n').map(|(_, body)| body) else {
    return trimmed;
  };
  let body = body.trim_end();
  match body.strip_suffix("```") {
    Some(inner) => inner.trim(),
    None => body,
  }
}

/// 解析并按 schema 校验；失败返回只含字段路径与约束类型的摘要。
fn parse_and_validate(
  text: &str,
  validator: &jsonschema::Validator,
) -> Result<serde_json::Value, String> {
  let value: serde_json::Value = serde_json::from_str(strip_code_fence(text))
    .map_err(|e| {
    // serde_json 错误信息含行列号与片段，只保留错误类别。
    format!("invalid JSON ({})", json_error_kind(&e))
  })?;
  if validator.is_valid(&value) {
    return Ok(value);
  }
  Err(summarize_errors(&value, validator))
}

/// 把 serde_json 解析错误归约为不含原文片段的错误类别。
fn json_error_kind(err: &serde_json::Error) -> String {
  format!("{:?}", err.classify())
}

/// 汇总全部校验失败点；只取字段路径与约束类型，不含字段值。
fn summarize_errors(
  value: &serde_json::Value,
  validator: &jsonschema::Validator,
) -> String {
  validator
    .iter_errors(value)
    .map(|e| {
      let path = e.instance_path().to_string();
      match e.kind() {
        jsonschema::error::ValidationErrorKind::Required { property } => {
          let name = property.as_str().unwrap_or("<unknown>");
          format!("missing required field '{name}' at '{path}'")
        }
        jsonschema::error::ValidationErrorKind::Type { kind } => {
          format!("type mismatch at '{path}' (expected {kind:?})")
        }
        _ => format!("constraint violation at '{path}'"),
      }
    })
    .collect::<Vec<_>>()
    .join("; ")
}

/// 由校验失败摘要拼修复提示（英文，供模型直接照做）。
fn repair_prompt(summary: &str) -> String {
  format!(
    "Your previous response failed schema validation: {summary}. \
     Respond again with a single JSON object that conforms to the \
     requested JSON schema. Output only the JSON object without code \
     fences or commentary."
  )
}

/// 当前 Unix 毫秒时间戳。
fn now_ms() -> i64 {
  std::time::SystemTime::now()
    .duration_since(std::time::UNIX_EPOCH)
    .map(|d| d.as_millis() as i64)
    .unwrap_or(0)
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::sync::{Arc, Mutex};

  use crate::{
    adapters::mock::{MockProvider, MockStep},
    gateway::GatewayConfig,
    ids::ProviderId,
    model::Model,
    options::{CancelToken, ResponseFormat},
  };

  use ra_core::message::StopReason;

  /// 测试用对象 schema：要求 `name` 字段（string）。
  fn schema() -> serde_json::Value {
    serde_json::json!({
      "type": "object",
      "properties": {"name": {"type": "string"}},
      "required": ["name"]
    })
  }

  /// 带结构化约束的请求选项。
  fn options_with(format: Option<ResponseFormat>) -> StreamOptions {
    StreamOptions {
      response_format: format,
      ..StreamOptions::default()
    }
  }

  /// 响应格式：`{"name": "..."}`。
  fn response_format() -> ResponseFormat {
    ResponseFormat {
      schema: schema(),
      strict: true,
    }
  }

  /// 注册一个 mock provider 的网关（模型满足注册校验）。
  fn gateway_with(steps: Vec<MockStep>) -> (Gateway, Arc<MockProvider>) {
    let provider = Arc::new(MockProvider::new(
      ProviderId::parse("mock").expect("valid provider id"),
      vec![
        Model::new(
          ProviderId::parse("mock").expect("valid provider id"),
          ModelId::parse("mock-model").expect("valid model id"),
          "mock-model",
          "http://mock.local",
        )
        .with_context_window(8192)
        .with_max_tokens(1024),
      ],
      steps,
    ));
    let mut gateway = Gateway::new(GatewayConfig::default());
    gateway
      .register(provider.clone())
      .expect("register mock provider");
    (gateway, provider)
  }

  /// 产出一段文本并成功终结的脚本步骤；闭包可按本次请求上下文动态取文本。
  fn text_step(
    text: impl Fn(&Context) -> String + Send + Sync + 'static,
  ) -> MockStep {
    MockStep::Complete(Arc::new(move |ctx: &Context| {
      let msg = AssistantMessage {
        visibility: None,
        content: vec![Content::Text(TextContent {
          content: text(ctx),
          signature: None,
        })],
        ..AssistantMessage::empty("mock", "mock-model", 0)
      };
      (StopReason::Stop, msg)
    }))
  }

  /// 共享脚本状态的计数器。
  fn counter() -> Arc<Mutex<usize>> {
    Arc::new(Mutex::new(0))
  }

  /// 场景：响应文本是合法对象（含 ```json 围栏）。
  ///
  /// 预期：零重试，解析值可用。
  #[tokio::test]
  async fn valid_json_passes_without_repair() {
    let fenced = format!("```json\n{}\n```", r#"{"name":"x"}"#);
    let (gateway, provider) =
      gateway_with(vec![text_step(move |_ctx| fenced.clone())]);
    let ctx = Context::default();
    let out = structured_call(
      &gateway,
      &ModelId::parse("mock-model").expect("id"),
      &ctx,
      options_with(Some(response_format())),
    )
    .await
    .expect("structured call");
    assert_eq!(out.value.as_ref().expect("parsed")["name"], "x");
    assert_eq!(provider.record().len(), 1, "should not retry");
  }

  /// 场景：未声明 schema。
  ///
  /// 预期：任意文本原样通过，value 为 None。
  #[tokio::test]
  async fn no_response_format_skips_validation() {
    let (gateway, _provider) =
      gateway_with(vec![text_step(|_ctx| "not json at all".into())]);
    let ctx = Context::default();
    let out = structured_call(
      &gateway,
      &ModelId::parse("mock-model").expect("id"),
      &ctx,
      options_with(None),
    )
    .await
    .expect("structured call");
    assert!(out.value.is_none());
  }

  /// 场景：第一轮返回坏 JSON，第二轮返回合法对象。
  ///
  /// 预期：修复一次后成功；修复提示已追加到本次请求的上下文。
  #[tokio::test]
  async fn malformed_json_is_repaired() {
    let calls = counter();
    let saw_repair_prompt = Arc::new(Mutex::new(false));
    let saw_prompt = Arc::clone(&saw_repair_prompt);
    // 同一脚本步骤克隆两份（状态共享），供首次请求与一次修复重试。
    let step = text_step(move |ctx: &Context| {
      let mut n = calls.lock().expect("lock");
      *n += 1;
      if *n == 1 {
        "{oops".to_string()
      } else {
        // 第二轮应收到追加了修复提示的临时上下文。
        let has_prompt = ctx.message.iter().any(|m| {
          matches!(m, Message::User(u) if matches!(&u.content,
            UserContent::Text(t) if t.contains("failed schema validation")))
        });
        *saw_prompt.lock().expect("lock") = has_prompt;
        r#"{"name":"x"}"#.to_string()
      }
    });
    let (gateway, provider) = gateway_with(vec![step.clone(), step]);
    let ctx = Context::default();
    let out = structured_call(
      &gateway,
      &ModelId::parse("mock-model").expect("id"),
      &ctx,
      options_with(Some(response_format())),
    )
    .await
    .expect("repaired");
    assert_eq!(out.value.expect("parsed")["name"], "x");
    assert_eq!(provider.record().len(), 2, "one repair attempt");
  }

  /// 场景：JSON 合法但缺 required 字段，第二轮补齐。
  ///
  /// 预期：修复一次后成功。
  #[tokio::test]
  async fn schema_violation_is_repaired() {
    let calls = counter();
    let step = text_step(move |_ctx| {
      let mut n = calls.lock().expect("lock");
      *n += 1;
      if *n == 1 {
        r#"{"other":1}"#.to_string()
      } else {
        r#"{"name":"x"}"#.to_string()
      }
    });
    let (gateway, provider) = gateway_with(vec![step.clone(), step]);
    let ctx = Context::default();
    let out = structured_call(
      &gateway,
      &ModelId::parse("mock-model").expect("id"),
      &ctx,
      options_with(Some(response_format())),
    )
    .await
    .expect("repaired");
    assert_eq!(out.value.expect("parsed")["name"], "x");
    assert_eq!(provider.record().len(), 2);
  }

  /// 场景：脚本始终返回坏 JSON。
  ///
  /// 预期：默认额度 2 次用尽后返回 `provider.invalid_response`，
  /// 错误消息不含模型原文样本（"oops" 片段）。
  #[tokio::test]
  async fn repair_exhaustion_returns_invalid_response() {
    let (gateway, provider) =
      gateway_with(vec![text_step(|_ctx| "{oops".to_string())]);
    let ctx = Context::default();
    let err = structured_call(
      &gateway,
      &ModelId::parse("mock-model").expect("id"),
      &ctx,
      options_with(Some(response_format())),
    )
    .await
    .expect_err("exhausted");
    assert_eq!(err.code(), crate::error::INVALID_RESPONSE);
    assert_eq!(provider.record().len(), 3, "1 initial + 2 repairs");
    assert!(
      !err.message().contains("oops"),
      "error must not contain model text"
    );
  }

  /// 场景：修复额度为 0。
  ///
  /// 预期：脚本只被消费一次即失败。
  #[tokio::test]
  async fn zero_attempts_fail_immediately() {
    let (gateway, provider) =
      gateway_with(vec![text_step(|_ctx| "{oops".to_string())]);
    let ctx = Context::default();
    let options = StreamOptions {
      response_format: Some(response_format()),
      max_format_repair_attempts: Some(0),
      ..StreamOptions::default()
    };
    let err = structured_call(
      &gateway,
      &ModelId::parse("mock-model").expect("id"),
      &ctx,
      options,
    )
    .await
    .expect_err("no repair");
    assert_eq!(err.code(), crate::error::INVALID_RESPONSE);
    assert_eq!(provider.record().len(), 1, "no retry");
  }

  /// 场景：第一轮坏 JSON 时顺手触发取消令牌。
  ///
  /// 预期：不再发起重试，返回 `provider.cancelled`。
  #[tokio::test]
  async fn cancel_stops_repair() {
    let cancel = CancelToken::new();
    let cancel_for_closure = cancel.clone();
    let calls = counter();
    let (gateway, provider) = gateway_with(vec![text_step(move |_ctx| {
      let mut n = calls.lock().expect("lock");
      *n += 1;
      if *n == 1 {
        cancel_for_closure.cancel();
        "{oops".to_string()
      } else {
        r#"{"name":"x"}"#.to_string()
      }
    })]);
    let ctx = Context::default();
    let options = StreamOptions {
      response_format: Some(response_format()),
      cancel: Some(cancel),
      ..StreamOptions::default()
    };
    let err = structured_call(
      &gateway,
      &ModelId::parse("mock-model").expect("id"),
      &ctx,
      options,
    )
    .await
    .expect_err("cancelled");
    assert_eq!(err.code(), crate::error::CANCELLED);
    assert_eq!(provider.record().len(), 1, "no retry after cancel");
  }

  /// 场景：校验失败摘要不含模型原文值。
  ///
  /// 预期：缺 required 时摘要只含字段名；类型不符只含类型名。
  #[test]
  fn summaries_never_include_values() {
    let validator = jsonschema::validator_for(&schema()).expect("valid schema");
    let value: serde_json::Value =
      serde_json::from_str(r#"{"name":42,"extra":"secret-value"}"#)
        .expect("valid json");
    let summary = summarize_errors(&value, &validator);
    assert!(summary.contains("name"), "field name is allowed: {summary}");
    assert!(
      !summary.contains("secret-value"),
      "field values must not leak: {summary}"
    );
  }

  /// 场景：strip_code_fence 对 ```json 围栏、裸围栏与无围栏文本。
  ///
  /// 预期：围栏内容正确剥离，无围栏时 trim 原样返回。
  #[test]
  fn fence_stripping_variants() {
    assert_eq!(strip_code_fence("```json\n{\"a\":1}\n```"), r#"{"a":1}"#);
    assert_eq!(strip_code_fence("```\n{\"a\":1}\n```"), r#"{"a":1}"#);
    assert_eq!(strip_code_fence("  {\"a\":1}  "), r#"{"a":1}"#);
    assert_eq!(strip_code_fence("```json\n{\"a\":1}"), "{\"a\":1}");
  }
}
