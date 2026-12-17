//! 模型提取器：调用主模型从用户消息中提取长期记忆。
//!
//! 与规则提取器共享 [`MemoryExtractor`] 契约，`created_at` 同样填 0 占位，
//! 由投影器按 `ordinal / 1000` 回填。提取失败返回错误，投影器据此保留水位，
//! 下次启动重试，不会把「未提取成功」误记为「已投影」。

use std::{collections::HashMap, sync::Arc, time::Duration};

use async_trait::async_trait;
use ra_core::{
  error::{RiboError, RiboResult},
  message::{Content, Message, TextContent, UserContent, UserMessage},
};
use ra_provider::{
  context::Context,
  gateway::Gateway,
  ids::ModelId,
  options::{ResponseFormat, StreamOptions},
  structured::structured_call,
};
use serde::Deserialize;

use super::{
  MAX_RECORDS_PER_MESSAGE, MemoryExtractor, MemoryKind, MemoryRecord,
  memory_ordinal, memory_record_id, user_text,
};

/// 单条用户消息送入模型的字符上限，长代码 / 长文档不提取。
const MAX_INPUT_CHARS_PER_MESSAGE: usize = 500;

/// 下发模型的用户消息总字符上限。一次回合通常只有个位数用户消息，
/// 该上限防止长对话把结构化请求撑爆模型上下文。
const MAX_TOTAL_INPUT_CHARS: usize = 4000;

/// 单次提取的请求超时。后台投影不阻塞用户回合，超时后由上层告警。
const EXTRACTION_TIMEOUT: Duration = Duration::from_secs(30);

/// 提取指令。用英文，与摘要 / 规划的结构化调用保持一致，避免模型对
/// 中文指令遵循度差异影响输出结构。
const EXTRACTION_INSTRUCTION: &str = "\
Extract durable facts worth remembering across future sessions from the \
numbered user messages. Return a JSON object with one field `memories`, an \
array of objects with: index (integer, the bracketed number of the source \
message), kind (\"semantic\" for stable preferences and facts, \"episodic\" \
for identity and context-bound facts), content (one concise sentence in the \
user's language), tags (array of short keyword strings), importance (number \
from 0 to 1). Extract: stable preferences, identity facts, explicit remember \
requests, and durable project facts. Skip: transient requests, questions, \
one-off task details, and anything the user did not state as a lasting fact. \
Use the bracketed number as index. Keep content short and factual.";

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
enum ExtractedKind {
  Episodic,
  Semantic,
}

#[derive(Debug, Deserialize)]
struct ExtractedMemory {
  index: usize,
  kind: ExtractedKind,
  content: String,
  tags: Vec<String>,
  importance: f32,
}

#[derive(Debug, Deserialize)]
struct ExtractionResult {
  memories: Vec<ExtractedMemory>,
}

/// 模型驱动的记忆提取器：一次结构化调用处理整个 run 的用户消息。
///
/// 与 [`RuleExtractor`](super::RuleExtractor) 不同，它能识别未落入显式
/// 句式的偏好与事实，代价是每次投影产生一次模型调用和额外 token 成本。
#[derive(Clone)]
pub struct LlmExtractor {
  gateway: Arc<Gateway>,
  model: ModelId,
}

impl LlmExtractor {
  /// 用网关与主模型标识构造提取器。
  ///
  /// # Examples
  ///
  /// ```ignore
  /// // 需要已装配的网关与模型标识，仅示意构造形态
  /// let extractor = LlmExtractor::new(gateway, model.id);
  /// ```
  pub fn new(gateway: Arc<Gateway>, model: ModelId) -> Self {
    Self { gateway, model }
  }

  /// 把用户消息拼成带序号的输入，同时记录序号到原始消息下标的映射。
  /// 超长消息和超出总预算的消息被跳过，避免结构化请求膨胀。
  fn build_input(messages: &[Message]) -> (String, Vec<usize>) {
    let mut body = String::new();
    let mut indices = Vec::new();
    for (message_index, message) in messages.iter().enumerate() {
      let Some(text) = user_text(message) else {
        continue;
      };
      let trimmed = text.trim();
      if trimmed.is_empty()
        || trimmed.chars().count() > MAX_INPUT_CHARS_PER_MESSAGE
      {
        continue;
      }
      if body.chars().count() >= MAX_TOTAL_INPUT_CHARS {
        break;
      }
      let index = indices.len();
      body.push_str(&format!("[{index}] {trimmed}\n"));
      indices.push(message_index);
    }
    (body, indices)
  }

  /// 把模型给出的 importance 归一到 0..1。schema 已约束范围，这里是
  /// 防御性兜底：非有限值（NaN / 无穷）取中位权重。
  fn normalize_importance(raw: f32) -> f32 {
    if raw.is_finite() {
      raw.clamp(0.0, 1.0)
    } else {
      0.5
    }
  }

  /// JSON Schema：约束模型输出固定的五字段结构，`structured_call` 据此
  /// 校验并在不合规时修复重试。
  fn response_schema() -> serde_json::Value {
    serde_json::json!({
      "type": "object",
      "required": ["memories"],
      "properties": {
        "memories": {
          "type": "array",
          "items": {
            "type": "object",
            "required": ["index", "kind", "content", "tags", "importance"],
            "properties": {
              "index":     { "type": "integer", "minimum": 0 },
              "kind":      { "type": "string", "enum": ["episodic", "semantic"] },
              "content":   { "type": "string" },
              "tags":      { "type": "array", "items": { "type": "string" } },
              "importance": { "type": "number", "minimum": 0, "maximum": 1 }
            }
          }
        }
      }
    })
  }

  /// 发起一次结构化调用并把返回值解析为提取结果。
  async fn request(&self, input: &str) -> RiboResult<ExtractionResult> {
    let context = Context {
      system_prompt: vec![Content::Text(TextContent {
        content: EXTRACTION_INSTRUCTION.to_string(),
        signature: None,
      })],
      message: vec![Message::User(UserMessage {
        visibility: None,
        content: UserContent::Text(input.to_string()),
        timestamp: 0,
      })],
      ..Context::default()
    };
    let options = StreamOptions {
      timeout: Some(EXTRACTION_TIMEOUT),
      response_format: Some(ResponseFormat {
        schema: Self::response_schema(),
        strict: true,
      }),
      ..StreamOptions::default()
    };
    let out =
      structured_call(&self.gateway, &self.model, &context, options).await?;
    let value = out.value.ok_or_else(|| {
      RiboError::new(
        "memory",
        "extraction_failed",
        "structured memory extraction returned no value",
      )
    })?;
    serde_json::from_value(value).map_err(|err| {
      RiboError::new(
        "memory",
        "extraction_failed",
        format!("structured memory extraction returned malformed data: {err}"),
      )
    })
  }
}

#[async_trait]
impl MemoryExtractor for LlmExtractor {
  /// 一次调用提取整个 run 的用户消息。模型输出的 `index` 是下发时的用户
  /// 序号，本地映射回原始消息下标以生成正确的 `ordinal`；越界条目跳过。
  /// 同一序号的多条记录按出现顺序递增 `record_index`。
  /// `created_at` 填 0 占位，由投影器按 `ordinal / 1000` 回填。
  async fn extract(
    &self,
    session_key: &str,
    run_id: &str,
    messages: &[Message],
  ) -> RiboResult<Vec<MemoryRecord>> {
    let (input, indices) = Self::build_input(messages);
    if input.is_empty() {
      return Ok(Vec::new());
    }
    tracing::info!(
      session_key = %session_key,
      run_id = %run_id,
      user_messages = indices.len(),
      "llm memory extraction started"
    );
    let result = self.request(&input).await?;
    let mut per_message: HashMap<usize, usize> = HashMap::new();
    let mut records = Vec::new();
    for item in result.memories {
      let Some(original_index) = indices.get(item.index).copied() else {
        tracing::warn!(
          session_key = %session_key,
          run_id = %run_id,
          index = item.index,
          "llm memory extraction index out of range; skipped"
        );
        continue;
      };
      let content = item.content.trim();
      if content.is_empty() {
        continue;
      }
      let record_index = per_message.entry(item.index).or_default();
      if *record_index >= MAX_RECORDS_PER_MESSAGE {
        tracing::warn!(
          session_key = %session_key,
          run_id = %run_id,
          index = item.index,
          "llm memory extraction record limit reached; skipped"
        );
        continue;
      }
      let ordinal = memory_ordinal(original_index, *record_index)?;
      *record_index += 1;
      let kind = match item.kind {
        ExtractedKind::Episodic => MemoryKind::Episodic,
        ExtractedKind::Semantic => MemoryKind::Semantic,
      };
      let importance = Self::normalize_importance(item.importance);
      records.push(MemoryRecord {
        id: memory_record_id(session_key, run_id, ordinal),
        ordinal,
        kind,
        session_key: session_key.to_string(),
        content: content.to_string(),
        tags: item.tags,
        source_run_id: run_id.to_string(),
        created_at: 0,
        importance,
      });
    }
    tracing::info!(
      session_key = %session_key,
      run_id = %run_id,
      records = records.len(),
      "llm memory extraction finished"
    );
    Ok(records)
  }
}

#[cfg(test)]
mod tests {
  use std::sync::Arc;

  use ra_agent::traits::user_text_message;
  use ra_core::message::{AssistantMessage, StopReason};
  use ra_provider::{
    adapters::mock::{MockProvider, MockStep},
    gateway::{Gateway, GatewayConfig},
    ids::ProviderId,
    model::Model,
    stream::ProviderEvent,
  };

  use super::*;

  /// 构造注册了 mock 提供方的网关，脚本按给定 JSON 文本回放。
  fn make_extractor(json: &str) -> LlmExtractor {
    let provider_id = ProviderId::parse("mock").expect("valid provider id");
    let model = Model::new(
      provider_id.clone(),
      ModelId::parse("mock-model").expect("valid model id"),
      "Mock Model",
      "http://localhost",
    )
    .with_context_window(8192)
    .with_max_tokens(1024);
    let mut partial = AssistantMessage::empty("mock", "mock-model", 0);
    partial.content = vec![Content::Text(TextContent {
      content: json.to_string(),
      signature: None,
    })];
    partial.stop_reason = StopReason::Stop;
    let step = MockStep::Events(vec![ProviderEvent::TextDelta {
      index: 0,
      delta: json.to_string(),
      partial: Arc::new(partial),
    }]);
    let mock = Arc::new(MockProvider::new(
      provider_id,
      vec![model.clone()],
      vec![step],
    ));
    let mut gateway = Gateway::new(GatewayConfig::default());
    gateway.register(mock).expect("mock 提供方注册成功");
    LlmExtractor::new(Arc::new(gateway), model.id)
  }

  /// 场景：模型返回两条合法记忆，分别标注用户消息序号 0 和 1。
  /// 预期：按序号映射回原始消息下标生成 ordinal，字段完整且 created_at 占位。
  #[tokio::test]
  async fn extracts_memories_with_source_index() {
    let json = serde_json::json!({
      "memories": [
        {
          "index": 0,
          "kind": "semantic",
          "content": "用户偏好简洁回复",
          "tags": ["偏好", "简洁"],
          "importance": 0.8
        },
        {
          "index": 1,
          "kind": "episodic",
          "content": "用户的名字是小明",
          "tags": ["身份"],
          "importance": 0.9
        }
      ]
    })
    .to_string();
    let extractor = make_extractor(&json);
    let messages = vec![
      user_text_message("请简洁一些"),
      user_text_message("我叫小明"),
    ];
    let records = extractor
      .extract("sess-a", "run-1", &messages)
      .await
      .expect("extract");
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].ordinal, 0);
    assert_eq!(records[1].ordinal, 1000);
    assert_eq!(records[0].kind, MemoryKind::Semantic);
    assert_eq!(records[1].kind, MemoryKind::Episodic);
    assert_eq!(records[0].content, "用户偏好简洁回复");
    assert_eq!(records[0].importance, 0.8);
    assert_eq!(records[0].created_at, 0);
    assert_eq!(records[0].id, memory_record_id("sess-a", "run-1", 0));
  }

  /// 场景：模型返回的 index 越界（输入只有一条用户消息）。
  /// 预期：越界条目跳过，只剩合法条目。
  #[tokio::test]
  async fn skips_out_of_range_index() {
    let json = serde_json::json!({
      "memories": [
        {
          "index": 0,
          "kind": "semantic",
          "content": "合法记忆",
          "tags": [],
          "importance": 0.7
        },
        {
          "index": 7,
          "kind": "episodic",
          "content": "越界记忆",
          "tags": [],
          "importance": 0.5
        }
      ]
    })
    .to_string();
    let extractor = make_extractor(&json);
    let records = extractor
      .extract("s1", "r1", std::slice::from_ref(&user_text_message("测试")))
      .await
      .expect("extract");
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].content, "合法记忆");
  }

  /// 场景：importance 归一化，覆盖正常值、非有限值与边界。
  /// 预期：有限值钳制到 0..1，NaN 与无穷取中位 0.5。
  #[test]
  fn normalizes_importance() {
    assert_eq!(LlmExtractor::normalize_importance(0.7), 0.7);
    assert_eq!(LlmExtractor::normalize_importance(-0.2), 0.0);
    assert_eq!(LlmExtractor::normalize_importance(1.5), 1.0);
    assert_eq!(LlmExtractor::normalize_importance(f32::NAN), 0.5);
    assert_eq!(LlmExtractor::normalize_importance(f32::INFINITY), 0.5);
  }

  /// 场景：run 内没有用户消息（只有助手消息）。
  /// 预期：不发起模型调用，返回空记录。
  #[tokio::test]
  async fn empty_user_input_returns_no_records() {
    let extractor = make_extractor("{\"memories\":[]}");
    let assistant =
      Message::Assistant(AssistantMessage::empty("mock", "mock-model", 0));
    let records = extractor
      .extract("s1", "r1", std::slice::from_ref(&assistant))
      .await
      .expect("extract");
    assert!(records.is_empty());
  }

  /// 场景：输入构造把超长文本与空白文本排除，序号连续。
  /// 预期：indices 对应原始消息下标，超长消息不进入输入。
  #[test]
  fn build_input_skips_long_and_blank_messages() {
    let messages = vec![
      user_text_message("短文本"),
      user_text_message("   "),
      user_text_message("x".repeat(MAX_INPUT_CHARS_PER_MESSAGE + 1)),
      user_text_message("另一条"),
    ];
    let (input, indices) = LlmExtractor::build_input(&messages);
    assert_eq!(indices, vec![0, 3]);
    assert!(input.contains("[0] 短文本"));
    assert!(input.contains("[1] 另一条"));
  }
}
