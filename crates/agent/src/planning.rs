//! 按需规划工具与反思阶段的共用预算判定。
//!
//! `plan` 工具由模型按任务自行决定是否调用，不设回合前强制规划阶段；
//! 调用参数按固定 schema 校验，渲染为目标与步骤的 Markdown 后作为工具
//! 结果回灌，后续轮次自然可见。历史转录中的纯文本计划仍被进度注入与
//! 反思路径识别，保证既有会话平滑过渡。

use ra_core::{
  error::RiboResult,
  message::{Content, Message, Schema, TextContent, ToolSchema},
};
use ra_tools::{
  context::ToolContext,
  traits::AgentTool,
  types::{ToolExecutionResult, ToolOutput},
};

use crate::types::{LoopConfig, LoopDeps};

/// `plan` 工具名。
pub const PLAN_TOOL_NAME: &str = "plan";

/// 计划 Markdown 的目标段标记（进度注入与反思判定依赖该标记）。
pub const PLAN_MARKER_GOAL: &str = "## 目标\n\n";
/// 计划 Markdown 的步骤段标记。
pub const PLAN_MARKER_STEPS: &str = "## 步骤\n\n";

/// 结构化增强路径的预算预留阈值（token）：任一受限 token 维度剩余额度
/// 低于该值时跳过反思（不限额维度不参与判定）。
///
/// 模块常量、不开放配置。语义：只保证「增强调用本身不会把预算烧穿」，
/// 不保证后续循环能完成——预算不足时循环轮首检查仍会熔断。
pub(crate) const PLAN_BUDGET_RESERVE_TOKENS: i64 = 1000;

/// `plan` 工具的入参 schema。字段固定：goal 一句目标，steps 有序步骤文本；
/// `maxLength` 是低成本防呆，防止超长计划文本挤占上下文。
/// 刻意不绑工具名——计划只描述目标与步骤，工具选择留在工具循环。
pub(crate) const PLAN_SCHEMA: &str = r#"{
  "type": "object",
  "properties": {
    "goal": { "type": "string", "maxLength": 200 },
    "steps": {
      "type": "array",
      "items": { "type": "string", "maxLength": 200 },
      "minItems": 1
    }
  },
  "required": ["goal", "steps"],
  "additionalProperties": false
}"#;

/// 结构化增强路径的公共预算判定：任一受限 token 维度剩余低于
/// [`PLAN_BUDGET_RESERVE_TOKENS`] 时跳过（不限额维度不参与判定）。
///
/// 读与轮首熔断相同的 usage 快照，但轮首查「已超」，此处查「剩余不足」。
/// 预算不足只记录英文 warn，不中断回合。
pub(crate) fn budget_below_reserve(
  deps: &LoopDeps,
  config: &LoopConfig,
) -> bool {
  if config.budget.is_unlimited() {
    return false;
  }
  let snapshot = config.usage.snapshot();
  let session_tokens = snapshot.total.context_tokens();
  let session_short = config.budget.session_max_tokens > 0
    && config.budget.session_max_tokens - session_tokens
      < PLAN_BUDGET_RESERVE_TOKENS;
  let model_used = snapshot
    .by_model
    .get(deps.model.as_str())
    .map(ra_core::message::Usage::context_tokens)
    .unwrap_or(0);
  let model_short = config.budget.model_max_tokens > 0
    && config.budget.model_max_tokens - model_used < PLAN_BUDGET_RESERVE_TOKENS;
  if session_short || model_short {
    tracing::warn!(
      model = %deps.model.as_str(),
      session_max_tokens = config.budget.session_max_tokens,
      session_tokens,
      model_max_tokens = config.budget.model_max_tokens,
      model_used,
      "structured enhancement skipped: budget below reserve threshold"
    );
    return true;
  }
  false
}

/// 把结构化输出的助手消息重写为单文本块纯文本消息（反思路径使用）。
///
/// 反思消息为纯文本：schema 不约束消息结构，`message` 可能携带工具调用
/// 块，残留会让工具循环把它当待执行调用处理。
pub(crate) fn into_plain_assistant_message(
  mut message: ra_core::message::AssistantMessage,
  rendered: String,
) -> Message {
  message.content = vec![Content::Text(TextContent {
    content: rendered,
    signature: None,
  })];
  Message::Assistant(message)
}

/// 按需规划工具：模型认为任务需要显式计划时调用，输出渲染后的计划文本。
///
/// 工具本身不发起额外的 LLM 请求；入参 schema 由 `ToolManager` 统一校验，
/// 结果与普通工具结果一样进会话转录与后续请求上下文。
pub struct PlanTool {
  schema: ToolSchema,
}

impl PlanTool {
  /// 构造按需规划工具。
  pub fn new() -> Self {
    Self {
      schema: ToolSchema {
        name: PLAN_TOOL_NAME.to_string(),
        description: "Record a structured plan for a multi-step task. \
Call this only when the task benefits from an explicit goal and ordered \
steps; simple requests do not need a plan. The rendered plan stays in the \
conversation as your working plan."
          .to_string(),
        input_schema: Schema(
          serde_json::from_str(PLAN_SCHEMA)
            .expect("built-in plan schema must be valid"),
        ),
        constrained_sampling: None,
      },
    }
  }
}

impl Default for PlanTool {
  fn default() -> Self {
    Self::new()
  }
}

#[async_trait::async_trait]
impl AgentTool for PlanTool {
  fn schema(&self) -> &ToolSchema {
    &self.schema
  }

  fn label(&self) -> &str {
    "Plan"
  }

  async fn execute(
    &self,
    _tool_call_id: &str,
    args: serde_json::Value,
    ctx: &ToolContext,
  ) -> RiboResult<ToolExecutionResult> {
    // schema 已由 ToolManager 校验；此处再解析一次作为防御，避免直接调用失效。
    let goal = args.get("goal").and_then(serde_json::Value::as_str);
    let steps = args
      .get("steps")
      .and_then(serde_json::Value::as_array)
      .and_then(|items| {
        items
          .iter()
          .map(|item| item.as_str().map(str::to_string))
          .collect::<Option<Vec<_>>>()
      });
    let (Some(goal), Some(steps)) = (goal, steps) else {
      return Err(ra_tools::error::invalid_arguments(
        PLAN_TOOL_NAME,
        "goal and non-empty string steps are required",
      ));
    };
    if steps.is_empty() {
      return Err(ra_tools::error::invalid_arguments(
        PLAN_TOOL_NAME,
        "steps must contain at least one item",
      ));
    }

    tracing::info!(
      session_key = ?ctx.session_key(),
      run_id = ?ctx.run_id(),
      "plan tool executed"
    );
    Ok(ToolExecutionResult {
      content: vec![ToolOutput::Text(TextContent {
        content: render_plan_steps(goal, &steps),
        signature: None,
      })],
      ..Default::default()
    })
  }
}

/// 从一条消息中提取计划 Markdown 文本（供进度注入与反思共用）。
///
/// 兼容两种来源：模型主动调用 `plan` 工具产生的成功工具结果，以及旧转录
/// 中以纯文本助手消息落库的历史计划。其他工具输出不参与判定。
pub fn plan_markdown_text(message: &Message) -> Option<String> {
  let joined: String = match message {
    Message::Assistant(assistant) => assistant
      .content
      .iter()
      .filter_map(|block| match block {
        Content::Text(text) => Some(text.content.as_str()),
        _ => None,
      })
      .collect(),
    Message::ToolResult(result)
      if result.tool_name == PLAN_TOOL_NAME && !result.is_error =>
    {
      result
        .content
        .iter()
        .filter_map(|block| match block {
          Content::Text(text) => Some(text.content.as_str()),
          _ => None,
        })
        .collect()
    }
    _ => return None,
  };
  (joined.contains(PLAN_MARKER_GOAL) && joined.contains(PLAN_MARKER_STEPS))
    .then_some(joined)
}

/// 按计划的既定格式渲染目标与编号步骤列表（进度注入与反思判定依赖该标记）。
pub(crate) fn render_plan_steps(goal: &str, steps: &[String]) -> String {
  let mut out = String::from(PLAN_MARKER_GOAL);
  out.push_str(goal);
  out.push_str("\n\n");
  out.push_str(PLAN_MARKER_STEPS);
  for (index, step) in steps.iter().enumerate() {
    out.push_str(&format!("{}. {step}\n", index + 1));
  }
  out
}

#[cfg(test)]
mod tests {
  use ra_core::message::{ToolResultMessage, UserContent, UserMessage};

  use super::*;

  /// 合法计划入参。
  fn plan_args() -> serde_json::Value {
    serde_json::json!({
      "goal": "整理目录",
      "steps": ["列出文件", "归类移动"]
    })
  }

  /// 构造一条工具结果消息（用于验证计划文本识别）。
  fn tool_result(tool_name: &str, text: &str, is_error: bool) -> Message {
    Message::ToolResult(ToolResultMessage {
      tool_call_id: "call_1".to_string(),
      tool_name: tool_name.to_string(),
      is_error,
      timestamp: 0,
      content: vec![Content::Text(TextContent {
        content: text.to_string(),
        signature: None,
      })],
      details: None,
      usage: None,
      added_tool_names: Vec::new(),
      visibility: None,
    })
  }

  // 场景：模型按需调用 plan 工具并给出合法 goal + steps。
  // 预期：输出单文本块 Markdown（目标 + 编号步骤），无附加细节。
  #[tokio::test]
  async fn plan_tool_renders_markdown() {
    let tool = PlanTool::new();
    let result = tool
      .execute("call_1", plan_args(), &ToolContext::detached())
      .await
      .expect("合法入参应成功");
    assert_eq!(result.content.len(), 1);
    let ToolOutput::Text(text) = &result.content[0] else {
      panic!("计划输出应为文本块");
    };
    assert_eq!(
      text.content,
      "## 目标\n\n整理目录\n\n## 步骤\n\n1. 列出文件\n2. 归类移动\n"
    );
    assert!(result.details.is_none());
  }

  // 场景：工具声明的 schema 约束 goal 与 steps。
  // 预期：必填字段、非空步骤、附加字段禁止均在 schema 中锁定。
  #[test]
  fn plan_tool_schema_binds_goal_and_steps() {
    let schema = PlanTool::new().schema;
    assert_eq!(schema.name, PLAN_TOOL_NAME);
    let value = &schema.input_schema.0;
    assert_eq!(value["required"], serde_json::json!(["goal", "steps"]));
    assert_eq!(value["additionalProperties"], serde_json::json!(false));
    assert_eq!(value["properties"]["goal"]["maxLength"], 200);
    assert_eq!(value["properties"]["steps"]["minItems"], 1);
    assert_eq!(value["properties"]["steps"]["items"]["maxLength"], 200);
  }

  // 场景：绕过 ToolManager 直接传非法入参。
  // 预期：返回 tool.invalid_arguments（防御路径，不计熔断）。
  #[tokio::test]
  async fn plan_tool_rejects_invalid_arguments() {
    let tool = PlanTool::new();
    let ctx = ToolContext::detached();
    for args in [
      serde_json::json!({"goal": "整理目录"}),
      serde_json::json!({"goal": "整理目录", "steps": []}),
      serde_json::json!({"goal": "整理目录", "steps": [1]}),
      serde_json::json!({"steps": ["列出文件"]}),
    ] {
      let err = tool
        .execute("call_1", args, &ctx)
        .await
        .expect_err("非法入参应被拒绝");
      assert_eq!(err.code(), ra_tools::error::INVALID_ARGUMENTS);
    }
  }

  // 场景：进度注入与反思共用 plan_markdown_text 识别计划。
  // 预期：成功的 plan 工具结果与历史纯文本助手计划均可识别；
  // 其他工具输出、失败工具结果、普通助手回复不识别。
  #[test]
  fn plan_markdown_text_recognizes_tool_result_and_assistant() {
    let plan = "## 目标\n\n整理目录\n\n## 步骤\n\n1. 列出文件\n";
    assert_eq!(
      plan_markdown_text(&tool_result(PLAN_TOOL_NAME, plan, false)).as_deref(),
      Some(plan)
    );
    let assistant = Message::Assistant(ra_core::message::AssistantMessage {
      content: vec![Content::Text(TextContent {
        content: plan.to_string(),
        signature: None,
      })],
      ..ra_core::message::AssistantMessage::empty("mock-model", "mock-model", 0)
    });
    assert_eq!(plan_markdown_text(&assistant).as_deref(), Some(plan));
    assert!(plan_markdown_text(&tool_result("ls", plan, false)).is_none());
    assert!(
      plan_markdown_text(&tool_result(PLAN_TOOL_NAME, plan, true)).is_none()
    );
    assert!(
      plan_markdown_text(&tool_result(PLAN_TOOL_NAME, "ok", false)).is_none()
    );

    let user = Message::User(UserMessage {
      visibility: None,
      content: UserContent::Text(plan.to_string()),
      timestamp: 0,
    });
    assert!(plan_markdown_text(&user).is_none());
  }
}
