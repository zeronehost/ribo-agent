//! 轮次中的人类参与工具：`ask_user`。
//!
//! 当模型对方案选择、需求边界或决策依据不确定时，可主动调用本工具向
//! 用户提问：
//!
//! - `options` 为空 → 弹出自由输入提问框；
//! - `options` 非空 → 弹出选项卡片，宿主**强制**在末尾追加
//!   [`CUSTOM_OPTION`]（「自定义（输入你的需求）」），用户也可键入自己的需求。
//!
//! 通道复用 [`ra_tools::approval::ApprovalChannel::ask`]：交互宿主（TUI
//! Modal / CLI REPL / HTTP SSE）挂起回合等待回答；非交互形态无通道时
//! 返回「自行决策」文本，不触发失败熔断。回答作为 `ToolResult` 回灌模型；
//! 若当前上下文已有计划且 `planning` 开启，主循环会在结果末尾追加重新
//! 规划指令（见 [`REPLAN_INSTRUCTION`]）。

use ra_core::{
  error::RiboResult,
  message::{Content, Schema, TextContent, ToolResultMessage, ToolSchema},
};
use ra_tools::{
  approval::{
    ApprovalRequest, CUSTOM_OPTION, DEFAULT_APPROVAL_TIMEOUT, HumanAnswer,
    HumanQuestion, MAX_HUMAN_OPTIONS, next_request_id,
  },
  context::ToolContext,
  traits::AgentTool,
  types::{ToolExecutionMode, ToolExecutionResult, ToolOutput},
};

/// 人类参与工具名。
pub const ASK_USER_TOOL_NAME: &str = "ask_user";

/// `ToolResultMessage.details` 中标记「已收到人工回答」的键；
/// 供主循环判定是否需要触发计划重规划（details 不进入模型上下文）。
pub const HUMAN_ANSWERED_DETAILS_KEY: &str = "human_answered";

/// 已有计划时追加到 `ask_user` 结果末尾的重新规划指令。
pub const REPLAN_INSTRUCTION: &str = "用户已就上述问题给出回答。当前会话已有既定计划，请据此调用 plan 工具重新规划并提交完整步骤与最新状态，再继续执行。";

/// 问题正文字符上限（与 schema `maxLength` 对齐）。
const MAX_QUESTION_CHARS: usize = 1000;
/// 单条选项字符上限（与 schema `maxLength` 对齐）。
const MAX_OPTION_CHARS: usize = 200;

/// `ask_user` 入参 schema：`question` 必填；`options` 可选，
/// 1..=9 条去重非空字符串（界面另强制追加自定义项）。
pub(crate) const ASK_USER_SCHEMA: &str = r#"{
  "type": "object",
  "properties": {
    "question": { "type": "string", "minLength": 1, "maxLength": 1000 },
    "options": {
      "type": "array",
      "items": { "type": "string", "minLength": 1, "maxLength": 200 },
      "minItems": 1,
      "maxItems": 9
    }
  },
  "required": ["question"],
  "additionalProperties": false
}"#;

/// 人类参与提问工具：由模型按任务自行决定是否调用。
pub struct AskUserTool {
  schema: ToolSchema,
}

impl AskUserTool {
  /// 构造人类参与工具。
  pub fn new() -> Self {
    Self {
      schema: ToolSchema {
        name: ASK_USER_TOOL_NAME.to_string(),
        description: "Ask the human user for a decision when you are unsure \
how to proceed or when a choice depends on their preference. Provide a clear \
question. You may provide 1-9 concise options; the UI always appends a \
custom option so the user can type their own requirement. Do not call this \
tool for routine questions you can resolve yourself; when no interactive \
human channel is available, decide autonomously and continue."
          .to_string(),
        input_schema: Schema(
          serde_json::from_str(ASK_USER_SCHEMA)
            .expect("built-in ask_user schema must be valid"),
        ),
        constrained_sampling: None,
      },
    }
  }
}

impl Default for AskUserTool {
  fn default() -> Self {
    Self::new()
  }
}

#[async_trait::async_trait]
impl AgentTool for AskUserTool {
  fn schema(&self) -> &ToolSchema {
    &self.schema
  }

  fn label(&self) -> &str {
    "Ask User"
  }

  fn execution_mode(&self) -> ToolExecutionMode {
    // 弹框是模态资源：同一工具批内串行提问，避免并发抢占输入层。
    ToolExecutionMode::Sequential
  }

  async fn execute(
    &self,
    tool_call_id: &str,
    args: serde_json::Value,
    ctx: &ToolContext,
  ) -> RiboResult<ToolExecutionResult> {
    let Some((question, options)) = parse_question(&args) else {
      return Err(ra_tools::error::invalid_arguments(
        ASK_USER_TOOL_NAME,
        "question (1..=1000 chars) and optional 1..=9 unique non-empty options required",
      ));
    };
    let had_options = !options.is_empty();
    let Some(channel) = ctx.approval() else {
      return Ok(text_result(format!(
        "当前为非交互模式，无法向用户提问（问题：{question}）。请自行决策并继续，不要重复调用 {ASK_USER_TOOL_NAME}。"
      )));
    };
    let req = ApprovalRequest {
      request_id: next_request_id(),
      session_key: ctx.session_key().unwrap_or_default().to_string(),
      run_id: ctx.run_id().map(str::to_string),
      tool: ASK_USER_TOOL_NAME.to_string(),
      call_id: tool_call_id.to_string(),
      args_display: format!(
        "问题：{question}\n选项：{}",
        if had_options {
          options.join(" | ")
        } else {
          "（自由输入）".to_string()
        }
      ),
      suggested_edit: None,
      reason: String::new(),
      question: Some(HumanQuestion {
        question: question.clone(),
        options,
      }),
    };
    let answered = tokio::select! {
      biased;
      _ = ctx.signal().cancelled() => {
        return Err(ra_tools::error::cancelled(ASK_USER_TOOL_NAME));
      }
      outcome = tokio::time::timeout(DEFAULT_APPROVAL_TIMEOUT, channel.ask(req)) => outcome,
    };
    let Some(answer) = answered.ok().flatten() else {
      tracing::warn!(
        tool = ASK_USER_TOOL_NAME,
        "human question timed out or channel unavailable; model should decide autonomously"
      );
      return Ok(text_result(format!(
        "等待用户回答失败（超时或人工通道不可用，问题：{question}）。请自行决策并继续，不要重复调用 {ASK_USER_TOOL_NAME}。"
      )));
    };
    if answer.text.trim().is_empty() {
      return Ok(text_result(
        "用户未填写有效回答，请自行决策并继续。".to_string(),
      ));
    }
    tracing::info!(
      tool = ASK_USER_TOOL_NAME,
      selected = ?answer.selected,
      "human question answered"
    );
    let mut result =
      text_result(format_answer(&question, &answer, had_options));
    result.details = Some(serde_json::json!({
      HUMAN_ANSWERED_DETAILS_KEY: true,
    }));
    Ok(result)
  }
}

/// 防御性解析 `question` 与去重后的 `options`；schema 已先由 manager 校验。
pub fn parse_question(
  args: &serde_json::Value,
) -> Option<(String, Vec<String>)> {
  let question = args.get("question")?.as_str()?.trim();
  if question.is_empty() || question.chars().count() > MAX_QUESTION_CHARS {
    return None;
  }
  let mut options = Vec::new();
  if let Some(value) = args.get("options") {
    let items = value.as_array()?;
    if items.is_empty() || items.len() > MAX_HUMAN_OPTIONS {
      return None;
    }
    for item in items {
      let text = item.as_str()?.trim();
      if text.is_empty()
        || text.chars().count() > MAX_OPTION_CHARS
        || options.iter().any(|existing: &String| existing == text)
      {
        return None;
      }
      options.push(text.to_string());
    }
  }
  Some((question.to_string(), options))
}

fn text_result(text: String) -> ToolExecutionResult {
  ToolExecutionResult {
    content: vec![ToolOutput::Text(TextContent {
      content: text,
      signature: None,
    })],
    ..Default::default()
  }
}

fn format_answer(
  question: &str,
  answer: &HumanAnswer,
  had_options: bool,
) -> String {
  let source = match (&answer.selected, had_options) {
    (Some(option), _) => format!("选项「{option}」"),
    (None, true) => format!("自定义项「{CUSTOM_OPTION}」"),
    (None, false) => "自由输入".to_string(),
  };
  format!("问题：{question}\n用户回答（{source}）：{}", answer.text)
}

/// 判断一条工具结果是否为「已收到人工回答」。
pub fn is_human_answered_result(result: &ToolResultMessage) -> bool {
  result.tool_name == ASK_USER_TOOL_NAME
    && !result.is_error
    && result.details.as_ref().is_some_and(|details| {
      details
        .get(HUMAN_ANSWERED_DETAILS_KEY)
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
    })
}

/// 若工具结果已收到人工回答且当前上下文已有计划，追加重新规划指令。
///
/// 直接在结果文本上追加（而非临时注入 `context.messages`），使得该指令
/// 随转录持久化，且回合内重建上下文（`turns > 1`）后不会丢失。
pub fn append_replan_instruction_to_results(
  results: &mut [ToolResultMessage],
  has_plan: bool,
) {
  if !has_plan {
    return;
  }
  for result in results.iter_mut() {
    if !is_human_answered_result(result) {
      continue;
    }
    let joined: String = result
      .content
      .iter()
      .filter_map(|block| match block {
        Content::Text(text) => Some(text.content.as_str()),
        _ => None,
      })
      .collect();
    if !joined.contains(REPLAN_INSTRUCTION) {
      result.content.push(Content::Text(TextContent {
        content: format!("\n\n{REPLAN_INSTRUCTION}"),
        signature: None,
      }));
    }
  }
}

#[cfg(test)]
mod tests {
  use std::sync::Arc;

  use ra_core::message::{Message, ToolResultMessage};
  use ra_tools::{
    approval::{ApprovalChannel, ApprovalOutcome},
    schema::{compile_validator, validate_arguments},
  };
  use serde_json::json;

  use super::*;
  use crate::planning::{PLAN_MARKER_GOAL, PLAN_MARKER_STEPS};

  /// 记录请求并返回预设回答的测试通道。
  struct MockHumanChannel {
    answer: HumanAnswer,
    seen: std::sync::Mutex<Option<HumanQuestion>>,
  }

  #[async_trait::async_trait]
  impl ApprovalChannel for MockHumanChannel {
    async fn request(&self, _req: ApprovalRequest) -> Option<ApprovalOutcome> {
      None
    }

    async fn ask(&self, req: ApprovalRequest) -> Option<HumanAnswer> {
      *self.seen.lock().expect("lock") = req.question.clone();
      Some(self.answer.clone())
    }
  }

  // 场景：schema 编译与校验。
  // 预期：自由问题与 1..=9 选项通过；超量选项、空问题、重复选项被拒。
  #[test]
  fn ask_user_schema_validator() {
    let schema = AskUserTool::new().schema;
    let validator = compile_validator(&schema.input_schema)
      .expect("ask_user schema 应可编译");
    let check = |args: serde_json::Value| {
      validate_arguments(ASK_USER_TOOL_NAME, &validator, &args).is_ok()
    };
    assert!(check(json!({"question": "选哪个方案？"})));
    assert!(check(
      json!({"question": "选哪个？", "options": ["A", "B"]})
    ));
    assert!(!check(json!({"question": ""})));
    assert!(!check(json!({"options": ["A"]})));
    assert!(!check(json!({
      "question": "选哪个？",
      "options": (1..=10).map(|i| format!("选项{i}")).collect::<Vec<_>>()
    })));
  }

  // 场景：选项模式回答。
  // 预期：问题与选项送达通道，回答文本与来源回灌，details 标记成功。
  #[tokio::test]
  async fn ask_user_returns_chosen_option() {
    let channel = Arc::new(MockHumanChannel {
      answer: HumanAnswer::chosen("方案 B"),
      seen: std::sync::Mutex::new(None),
    });
    let ctx = ToolContext::detached().with_approval(channel.clone());
    let result = AskUserTool::new()
      .execute(
        "call_1",
        json!({"question": "选哪个方案？", "options": ["方案 A", "方案 B"]}),
        &ctx,
      )
      .await
      .expect("合法入参");
    let ToolOutput::Text(text) = &result.content[0] else {
      panic!("应为文本输出");
    };
    assert!(text.content.contains("用户回答（选项「方案 B」）：方案 B"));
    assert_eq!(
      result.details.as_ref().unwrap()[HUMAN_ANSWERED_DETAILS_KEY],
      true
    );
    let seen = channel.seen.lock().expect("lock").clone().expect("seen");
    assert_eq!(seen.question, "选哪个方案？");
    assert_eq!(seen.display_options().last().unwrap(), CUSTOM_OPTION);
  }

  // 场景：自由输入与非交互降级。
  // 预期：自由输入标记正确；无通道时不报错，提示模型自行决策。
  #[tokio::test]
  async fn ask_user_free_form_and_no_channel() {
    let channel = Arc::new(MockHumanChannel {
      answer: HumanAnswer::custom("希望保留旧接口"),
      seen: std::sync::Mutex::new(None),
    });
    let ctx = ToolContext::detached().with_approval(channel);
    let result = AskUserTool::new()
      .execute("call_1", json!({"question": "有什么偏好？"}), &ctx)
      .await
      .expect("自由输入合法");
    let ToolOutput::Text(text) = &result.content[0] else {
      panic!("应为文本输出");
    };
    assert!(
      text
        .content
        .contains("用户回答（自由输入）：希望保留旧接口")
    );

    let fallback = AskUserTool::new()
      .execute(
        "call_2",
        json!({"question": "选哪个？"}),
        &ToolContext::detached(),
      )
      .await
      .expect("非交互降级不报错");
    let ToolOutput::Text(text) = &fallback.content[0] else {
      panic!("应为文本输出");
    };
    assert!(text.content.contains("非交互模式"));
    assert!(fallback.details.is_none());
  }

  // 场景：已有计划时追加重规划指令；无计划、无人工回答时不追加。
  #[test]
  fn replan_instruction_only_when_human_answered_and_planned() {
    let plan_text = format!(
      "{PLAN_MARKER_GOAL}整理目录{PLAN_MARKER_STEPS}1. [pending] 列出文件\n"
    );
    let plan = Message::ToolResult(ToolResultMessage {
      tool_call_id: "p1".into(),
      tool_name: crate::planning::PLAN_TOOL_NAME.into(),
      is_error: false,
      timestamp: 0,
      content: vec![Content::Text(TextContent {
        content: plan_text,
        signature: None,
      })],
      details: None,
      usage: None,
      added_tool_names: Vec::new(),
      visibility: None,
    });
    assert!(crate::planning::plan_markdown_text(&plan).is_some());

    let answered = ToolResultMessage {
      tool_call_id: "c1".into(),
      tool_name: ASK_USER_TOOL_NAME.into(),
      is_error: false,
      timestamp: 0,
      content: vec![Content::Text(TextContent {
        content: "用户回答：方案 B".into(),
        signature: None,
      })],
      details: Some(json!({ HUMAN_ANSWERED_DETAILS_KEY: true })),
      usage: None,
      added_tool_names: Vec::new(),
      visibility: None,
    };
    let mut results = vec![answered.clone()];
    append_replan_instruction_to_results(&mut results, true);
    let joined: String = results[0]
      .content
      .iter()
      .filter_map(|c| match c {
        Content::Text(t) => Some(t.content.as_str()),
        _ => None,
      })
      .collect();
    assert!(joined.contains(REPLAN_INSTRUCTION));
    assert!(is_human_answered_result(&answered));

    // 无计划时不追加
    let mut no_plan = vec![answered.clone()];
    append_replan_instruction_to_results(&mut no_plan, false);
    assert_eq!(no_plan[0].content.len(), 1);

    // 幂等：重复调用不重复追加
    append_replan_instruction_to_results(&mut results, true);
    assert_eq!(results[0].content.len(), 2);
  }
}
