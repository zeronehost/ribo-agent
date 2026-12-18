//! Context → Anthropic Messages API request body 折叠。
//!
//! 支持范围：
//! - messages：历史消息（User / Assistant / ToolResult → Anthropic 格式）
//! - tools：可用工具列表（ToolSchema → Anthropic tool format）
//! - tool_choice：工具选择策略映射
//! - system：系统提示
//!
//! 不支持：thinking blocks / 多模态 blocks（静默丢弃 + warn）。

use ra_core::message::{
  AssistantMessage, Content, Message, ToolChoice, ToolResultMessage,
  ToolSchema, UserContent, UserMessage,
};

use crate::{
  adapters::common::join_text,
  compat::CompatConfig,
  context::Context,
  model::Model,
  options::{CacheControl, CacheScope, StreamOptions},
};

/// 构建 Anthropic Messages API 请求体。
pub fn build(
  model: &Model,
  context: &Context,
  options: &StreamOptions,
  compat: &CompatConfig,
) -> serde_json::Value {
  let mut body = serde_json::json!({
    "model": model.id.as_str(),
    "max_tokens": model.max_tokens,
    "stream": true,
  });

  // messages 字段
  let messages = collect_messages(context);
  body["messages"] = messages;

  // system 字段：原文收集 + 软约束追加 + 缓存标记，三件事一处收口，
  // 避免字符串 / block 数组两种形态在多处分别处理。
  // 缓存生效判定：请求级 `options.cache_control` 显式设置时优先；
  // 未设置时按 per-provider 兼容开关 `compat.prompt_cache` 补缺省标记
  //（决策六：开关只在该 provider 生效，其他 provider 不开是正常状态）。
  let cache = options
    .cache_control
    .clone()
    .or_else(|| compat.prompt_cache.then(CacheControl::system));
  let mut system = collect_system(&context.system_prompt);

  // 结构化输出软约束
  // Anthropic 无原生 json_schema 线格式字段：把格式要求与 schema 追加到
  // 系统提示，强校验靠本地校验与修复重试（见 `structured` 模块），不靠
  // 服务端约束；`ResponseFormat::strict` 在此 adapter 无对应能力，忽略。
  if let Some(format) = options.response_format.as_ref() {
    let constraint = format!(
      "You must respond with a single JSON object that conforms to the \
       following JSON Schema. Do not include any text outside the JSON \
       object.\nJSON Schema:\n{}",
      format.schema
    );
    system = Some(match system {
      Some(existing) => format!("{existing}\n\n{constraint}"),
      None => constraint,
    });
  }

  if let Some(text) = system {
    // `cache_control` 必须落在 system content block 的 text block 上
    //（决策七）：消息顶层或字符串形态上的标记会被服务端静默忽略。
    // 无缓存标记时保持字符串形态，与未引入本特性前逐字段一致。
    match cache {
      Some(c) if c.scope == CacheScope::System => {
        body["system"] = serde_json::json!([{
          "type": "text",
          "text": text,
          "cache_control": { "type": "ephemeral" },
        }]);
      }
      _ => {
        body["system"] = serde_json::Value::String(text);
      }
    }
  }

  // tools / tool_choice
  // Anthropic 不支持 "none" 工具策略——
  // tool_choice == None 时跳过 tools 字段（等效禁用工具）。
  let tc = tool_choice_to_anthropic(&context.tool_choice);
  match tc {
    Some(Some(v)) => {
      // 正常发出 tools + tool_choice
      if !context.tools.is_empty() {
        body["tools"] = serde_json::Value::Array(
          context.tools.iter().map(tool_to_anthropic).collect(),
        );
      }
      body["tool_choice"] = v;
    }
    Some(None) | None => {
      // 发出 tools 但不发 tool_choice（auto 或缺省），
      // 或明确禁用工具（None）——后者 tools 也跳过
      if tc.is_some() && !context.tools.is_empty() {
        body["tools"] = serde_json::Value::Array(
          context.tools.iter().map(tool_to_anthropic).collect(),
        );
      }
    }
  }

  // sampling
  if let Some(t) = options.sampling.temperature {
    body["temperature"] = serde_json::Value::Number(
      serde_json::Number::from_f64(t).expect("valid f64"),
    );
  }

  // thinking 预算（Anthropic extended thinking）
  // 映射策略：取用户已配置的最高档作为 budget_tokens（预算语义是
  // 「上限」，最高档代表最强意图）；四档全空则不发 thinking 字段。
  if let Some(budgets) = options.thinking_budgets.as_ref() {
    let budget_tokens = budgets
      .high
      .or(budgets.medium)
      .or(budgets.low)
      .or(budgets.minimal);
    if let Some(tokens) = budget_tokens {
      body["thinking"] = serde_json::json!({
        "type": "enabled",
        "budget_tokens": tokens,
      });
    }
  }
  if let Some(p) = options.sampling.top_p {
    body["top_p"] = serde_json::Value::Number(
      serde_json::Number::from_f64(p as f64).expect("valid f64"),
    );
  }

  body
}

// 内部辅助：messages 收集

fn collect_messages(context: &Context) -> serde_json::Value {
  let mut out: Vec<serde_json::Value> = Vec::new();
  for msg in &context.message {
    match msg {
      Message::User(u) => {
        if let Some(v) = user_to_anthropic(u) {
          out.push(v);
        }
      }
      Message::Assistant(a) => {
        if let Some(v) = assistant_to_anthropic(a) {
          out.push(v);
        }
      }
      Message::ToolResult(t) => {
        out.push(tool_result_to_anthropic(t));
      }
    }
  }
  serde_json::Value::Array(out)
}

fn collect_system(prompts: &[Content]) -> Option<String> {
  let mut text = String::new();
  for c in prompts {
    if let Content::Text(t) = c {
      text.push_str(&t.content);
    }
  }
  if text.is_empty() { None } else { Some(text) }
}

fn user_to_anthropic(u: &UserMessage) -> Option<serde_json::Value> {
  let content = match &u.content {
    UserContent::Text(t) => {
      vec![serde_json::json!({
        "type": "text",
        "text": t.as_str(),
      })]
    }
    UserContent::Blocks(blocks) => collect_text_blocks(blocks),
  };
  if content.is_empty() {
    return None;
  }
  Some(serde_json::json!({
    "role": "user",
    "content": serde_json::Value::Array(content),
  }))
}

fn assistant_to_anthropic(a: &AssistantMessage) -> Option<serde_json::Value> {
  let mut content: Vec<serde_json::Value> = Vec::new();
  for c in &a.content {
    match c {
      Content::Text(t) => {
        if !t.content.is_empty() {
          content.push(serde_json::json!({
            "type": "text",
            "text": t.content,
          }));
        }
      }
      Content::ToolCall(call) => {
        content.push(serde_json::json!({
          "type": "tool_use",
          "id": call.id,
          "name": call.name,
          "input": call.arguments,
        }));
      }
      Content::Thinking(_) => {
        tracing::warn!(
          "anthropic build_params: dropping thinking block (stage 1 text-only)"
        );
      }
      _ => {}
    }
  }
  if content.is_empty() {
    return None;
  }
  Some(serde_json::json!({
    "role": "assistant",
    "content": serde_json::Value::Array(content),
  }))
}

fn tool_result_to_anthropic(t: &ToolResultMessage) -> serde_json::Value {
  let text = join_text(&t.content);

  serde_json::json!({
    "role": "user",
    "content": [{
      "type": "tool_result",
      "tool_use_id": t.tool_call_id,
      "content": text,
      "is_error": t.is_error,
    }],
  })
}

fn collect_text_blocks(blocks: &[Content]) -> Vec<serde_json::Value> {
  let mut out = Vec::new();
  for b in blocks {
    match b {
      Content::Text(t) => {
        out.push(serde_json::json!({
          "type": "text",
          "text": t.content,
        }));
      }
      _ => {
        tracing::warn!(
          "anthropic build_params: dropping non-text block (stage 1 text-only)"
        );
      }
    }
  }
  out
}

// 工具映射

fn tool_to_anthropic(tool: &ToolSchema) -> serde_json::Value {
  serde_json::json!({
    "name": tool.name,
    "description": tool.description,
    "input_schema": tool.input_schema,
  })
}

/// ToolChoice → Anthropic 三态：
/// - `None`（明确禁用工具）→ `None`（同时跳过 tools + tool_choice）
/// - `Some(None)`（auto 或缺省）→ 省略 tool_choice（Anthropic 自己决定）
/// - `Some(Some(v))`（Required/Named）→ 发出 tool_choice 值
fn tool_choice_to_anthropic(
  tc: &ToolChoice,
) -> Option<Option<serde_json::Value>> {
  match tc {
    ToolChoice::None => None,
    ToolChoice::Auto => Some(None),
    ToolChoice::Required => Some(Some(serde_json::json!({"type": "any"}))),
    ToolChoice::Named(n) => Some(Some(serde_json::json!({
      "type": "tool",
      "name": n,
    }))),
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::ids::{ModelId, ProviderId};
  use crate::model::Model;
  use crate::{
    compat::CompatConfig,
    options::{CacheControl, CacheScope},
    test_support::init,
  };
  use ra_core::message::{
    Content, Message, TextContent, UserContent, UserMessage,
  };

  fn model() -> Model {
    Model::new(
      ProviderId::parse("anthropic").expect("valid"),
      ModelId::parse("anthropic/claude-3-haiku-20240307").expect("valid"),
      "claude-3-haiku-20240307",
      "https://api.anthropic.com",
    )
  }

  fn user_text(text: &str) -> UserMessage {
    UserMessage {
      visibility: None,
      content: UserContent::Text(text.to_string()),
      timestamp: 0,
    }
  }

  fn context_with_user(text: &str) -> Context {
    Context {
      message: vec![Message::User(user_text(text))],
      ..Default::default()
    }
  }

  #[test]
  fn build_serializes_messages_and_optional_params() {
    init();
    let body = build(
      &model(),
      &context_with_user("hello"),
      &StreamOptions::default(),
      &CompatConfig::default(),
    );
    assert_eq!(body["model"], "anthropic/claude-3-haiku-20240307");
    assert_eq!(body["stream"], true);
    let messages = body["messages"].as_array().expect("messages array");
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0]["role"], "user");
    assert_eq!(messages[0]["content"][0]["type"], "text");
    assert_eq!(messages[0]["content"][0]["text"], "hello");
  }

  /// 场景：thinking 预算注入（Anthropic extended thinking 专属字段）。
  ///
  /// 预期：取用户已配置的最高档作为 budget_tokens（medium 8192 胜过
  /// minimal 1024）；`thinking_budgets` 为 None（默认）时不发 thinking 字段。
  #[test]
  fn build_thinking_budget_uses_highest_configured_tier() {
    init();
    let options = StreamOptions {
      thinking_budgets: Some(crate::model::ThinkingBudgets {
        minimal: Some(1024),
        low: None,
        medium: Some(8192),
        high: None,
      }),
      ..StreamOptions::default()
    };

    let body = build(
      &model(),
      &context_with_user("hi"),
      &options,
      &CompatConfig::default(),
    );
    assert_eq!(body["thinking"]["type"], "enabled");
    assert_eq!(body["thinking"]["budget_tokens"], 8192, "应取最高已配置档");

    // 默认选项：thinking_budgets 为 None，不发 thinking 字段
    let body = build(
      &model(),
      &context_with_user("hi"),
      &StreamOptions::default(),
      &CompatConfig::default(),
    );
    assert!(
      body.get("thinking").is_none(),
      "未配置预算时不应携带 thinking 字段"
    );
  }

  #[test]
  fn build_omits_tools_when_no_tool_choice() {
    init();
    let mut ctx = context_with_user("hi");
    ctx.tool_choice = ToolChoice::None;
    let body = build(
      &model(),
      &ctx,
      &StreamOptions::default(),
      &CompatConfig::default(),
    );
    assert!(body.get("tools").is_none(), "None 策略应跳过 tools 字段");
    assert!(
      body.get("tool_choice").is_none(),
      "None 策略应跳过 tool_choice 字段"
    );
  }

  #[test]
  fn build_required_maps_to_any() {
    init();
    let mut ctx = context_with_user("hi");
    ctx.tool_choice = ToolChoice::Required;
    let body = build(
      &model(),
      &ctx,
      &StreamOptions::default(),
      &CompatConfig::default(),
    );
    let tc = body["tool_choice"].as_object().expect("object");
    assert_eq!(tc["type"], "any");
  }

  /// 场景：显式声明响应 schema 时以软约束追加到 system；未声明时不写。
  #[test]
  fn build_appends_schema_soft_constraint_when_requested() {
    init();
    let schema = serde_json::json!({"type": "object"});

    let with_format = StreamOptions {
      response_format: Some(crate::options::ResponseFormat {
        schema,
        strict: true,
      }),
      ..StreamOptions::default()
    };
    let body = build(
      &model(),
      &context_with_user("hi"),
      &with_format,
      &CompatConfig::default(),
    );
    let system = body["system"].as_str().expect("system 应为字符串");
    assert!(
      system.contains("JSON Schema"),
      "应包含格式要求说明: {system}"
    );
    assert!(
      system.contains(r#""type":"object""#),
      "应包含 schema 本身: {system}"
    );
    // strict 无原生字段，不产出任何 strict 键
    assert!(body.get("response_format").is_none());

    // 已有系统提示时追加而非覆盖
    let mut ctx = context_with_user("hi");
    ctx.system_prompt = vec![Content::Text(TextContent {
      content: "base prompt".to_string(),
      signature: None,
    })];
    let body = build(&model(), &ctx, &with_format, &CompatConfig::default());
    let system = body["system"].as_str().expect("system 应为字符串");
    assert!(system.starts_with("base prompt"), "追加而非覆盖: {system}");

    let body = build(
      &model(),
      &context_with_user("hi"),
      &StreamOptions::default(),
      &CompatConfig::default(),
    );
    assert!(body.get("system").is_none());
  }

  fn context_with_system(text: &str) -> Context {
    let mut ctx = context_with_user("hi");
    ctx.system_prompt = vec![Content::Text(TextContent {
      content: text.to_string(),
      signature: None,
    })];
    ctx
  }

  fn compat_with_prompt_cache() -> CompatConfig {
    CompatConfig {
      prompt_cache: true,
      ..CompatConfig::default()
    }
  }

  /// 场景：compat.prompt_cache 开启（per-provider 缓存开关）。
  ///
  /// 预期：system 从字符串变为 content block 数组，`cache_control`
  /// 落在 text block 内（决策七：消息顶层或字符串形态会被服务端
  /// 静默忽略，所以断言必须走 JSON 路径，不能只看字段存在）。
  #[test]
  fn build_prompt_cache_marks_system_text_block() {
    init();
    let body = build(
      &model(),
      &context_with_system("long system prompt"),
      &StreamOptions::default(),
      &compat_with_prompt_cache(),
    );
    let blocks = body["system"].as_array().expect("system 应为 block 数组");
    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0]["type"], "text");
    assert_eq!(blocks[0]["text"], "long system prompt");
    assert_eq!(blocks[0]["cache_control"]["type"], "ephemeral");
    // 标记不在消息顶层（顶层标记会被忽略）
    assert!(body.get("cache_control").is_none());
  }

  /// 场景：默认 compat（缓存关闭）。
  ///
  /// 预期：system 保持字符串形态，与未引入缓存特性前一致
  ///（零行为变化基线）。
  #[test]
  fn build_without_cache_keeps_string_system() {
    init();
    let body = build(
      &model(),
      &context_with_system("plain system"),
      &StreamOptions::default(),
      &CompatConfig::default(),
    );
    assert_eq!(body["system"], "plain system");
  }

  /// 场景：缓存开关开启但没有 system prompt。
  ///
  /// 预期：不发 system 字段（空提示没有可缓存的段）。
  #[test]
  fn build_prompt_cache_without_system_omits_field() {
    init();
    let body = build(
      &model(),
      &context_with_user("hi"),
      &StreamOptions::default(),
      &compat_with_prompt_cache(),
    );
    assert!(body.get("system").is_none());
  }

  /// 场景：请求级 `options.cache_control` 显式设置（compat 关闭）。
  ///
  /// 预期：请求级设置优先生效，system 进入 block 数组形态；
  /// 请求级未设置时回退 compat 开关（见 prompt_cache 用例）。
  #[test]
  fn build_request_level_cache_control_takes_precedence() {
    init();
    let options = StreamOptions {
      cache_control: Some(CacheControl::system()),
      ..StreamOptions::default()
    };
    let body = build(
      &model(),
      &context_with_system("cached via request option"),
      &options,
      &CompatConfig::default(),
    );
    assert_eq!(
      body["system"][0]["cache_control"]["type"], "ephemeral",
      "请求级设置优先于 compat 开关"
    );
    assert_eq!(body["system"][0]["text"], "cached via request option");
    assert_eq!(CacheControl::system().scope, CacheScope::System);
  }
}
