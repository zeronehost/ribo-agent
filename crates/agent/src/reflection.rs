//! 失败触发的反思阶段（子能力 B / A2）。
//!
//! 工具批次连续失败或接近迭代上限时，在下一轮 LLM 调用前插入一次
//! `structured_call`，让模型产出诊断与计划有效性判断。诊断按纯文本
//! 助手消息落库，计划失效时按 planning 的既定格式追加修订计划（旧计划
//! 保留形成对照）。反思失败或预算不足一律降级直通循环；取消经 `Err`
//! 透传，由调用方走统一的取消终态路径。

use ra_core::{
  error::RiboResult,
  message::{Message, Usage},
};
use ra_provider::{
  options::{CancelToken, ResponseFormat, StreamOptions},
  structured::structured_call,
};

use crate::{
  planning::{
    PlanStep, PlanStepStatus, budget_below_reserve,
    into_plain_assistant_message, plan_markdown_text, render_plan_steps,
  },
  session::Session,
  types::{AgentContext, LoopConfig, LoopDeps},
};

/// 反思 schema：`diagnosis` ≤ 300 字符，修订步骤每条 ≤ 200 字符。
/// `revised_steps` 可选，仅在 `plan_ok = false` 时生效。
const REFLECTION_SCHEMA: &str = r#"{
  "type": "object",
  "properties": {
    "diagnosis": { "type": "string", "maxLength": 300 },
    "plan_ok": { "type": "boolean" },
    "revised_steps": {
      "type": "array",
      "items": { "type": "string", "maxLength": 200 }
    }
  },
  "required": ["diagnosis", "plan_ok"]
}"#;

/// 反思阶段的固定指令文本，作为临时 user 消息追加到请求上下文末尾
///（不进会话转录）。
const REFLECTION_INSTRUCTION: &str = "回顾上方转录中连续失败的工具调用，先诊断失败原因，再判断当前计划是否仍然成立。按以下 JSON schema 输出：{\"diagnosis\": \"<不超过300字符的原因诊断>\", \"plan_ok\": <布尔值，计划是否仍然成立>, \"revised_steps\": [\"<仅当 plan_ok 为 false 时给出的有序修订步骤，每条不超过200字符>\"]}。只输出 JSON，不要输出其他内容，不要使用 Markdown 围栏。";

/// 反思诊断的字符上限（与 schema `maxLength` 对齐，防御性截断）。
const MAX_DIAGNOSIS_CHARS: usize = 300;
/// 单条修订步骤的字符上限（与 schema `maxLength` 对齐）。
const MAX_REVISED_STEP_CHARS: usize = 200;
/// 缺失历史计划目标时的回退标题。
const FALLBACK_REVISED_GOAL: &str = "修订计划";

/// 连续失败批次达到该阈值触发反思（模块常量，不开放配置）。
pub(crate) const REFLECTION_FAILED_BATCH_THRESHOLD: usize = 3;
/// 剩余轮数低于该阈值且本回合已有失败批次时提前触发。
pub(crate) const REFLECTION_REMAINING_TURNS_THRESHOLD: usize = 10;
/// 单回合最多反思次数；超限后即使继续失败也烧到熔断。
pub(crate) const MAX_REFLECTIONS_PER_TURN: usize = 2;

/// 反思阶段的产物（只产出不落库，append 与记账责任在调用方）。
#[derive(Debug)]
pub(crate) struct ReflectionOutput {
  /// 诊断渲染后的纯文本助手消息。
  pub(crate) diagnosis: Message,
  /// A2 修订计划消息（仅 `planning && reflection && plan_ok=false` 且
  /// `revised_steps` 非空时产出），格式与 `planning` 的计划消息一致。
  pub(crate) revised_plan: Option<Message>,
  /// 反思调用的模型用量，供调用方计入 `UsageLedger`。
  pub(crate) usage: Usage,
  /// 实际执行模型（fallback / override 后取 `response_model`）。
  pub(crate) model: String,
}

/// 反思阶段结局（取消经 `Err` 表达，不入枚举）。
#[derive(Debug)]
pub(crate) enum ReflectionOutcome {
  /// 反思成功，调用方负责记账、事件推送与 append。
  Reflected(Box<ReflectionOutput>),
  /// 预算剩余低于预留阈值，跳过反思直通循环。
  Skipped,
  /// 结构化调用失败（非取消），降级直通循环。
  Failed,
}

/// 判断本轮是否需要触发反思阶段。
///
/// `consecutive_failed_batches` 只在工具批次全部成功（无失败结果）时清零；
/// `had_failed_batch_in_turn` 记录本回合是否曾出现失败批次。剩余轮数按
/// `config.max_iterations - turns` 计算（与轮首熔断同一迭代计数）。
pub(crate) fn should_reflect(
  config: &LoopConfig,
  turns: usize,
  consecutive_failed_batches: usize,
  had_failed_batch_in_turn: bool,
  reflections: usize,
) -> bool {
  if !config.reflection || reflections >= MAX_REFLECTIONS_PER_TURN {
    return false;
  }
  let remaining = config.max_iterations.saturating_sub(turns);
  consecutive_failed_batches >= REFLECTION_FAILED_BATCH_THRESHOLD
    || (remaining < REFLECTION_REMAINING_TURNS_THRESHOLD
      && had_failed_batch_in_turn)
}

/// 从给定消息视图中找到最近一条计划的目标文本（`## 目标` 段）。
/// 调用方传入当前请求上下文（含本回合已产出、尚未写回转录的计划）；
/// 计划可来自 `plan` 工具结果或旧转录中的纯文本助手消息；修订计划沿用
/// 该目标，与旧计划形成对照；找不到时返回 `None`。
pub(crate) fn latest_plan_goal(snapshot: &[Message]) -> Option<String> {
  let text = snapshot.iter().rev().find_map(plan_markdown_text)?;
  let after = text.split_once("## 目标\n\n")?.1;
  let goal = after.split_once("\n\n## 步骤\n\n")?.0;
  (!goal.trim().is_empty()).then(|| goal.to_string())
}

/// 对所有来自模型的文本字段原地做窄值级脱敏（递归，不按字段名列举）。
/// 反思的 `diagnosis`、`revised_steps` 以及将来加入的 `goal` 等字段
/// 一律覆盖，避免上下文外泄路径。
fn redact_model_text_fields(value: &mut serde_json::Value) {
  match value {
    serde_json::Value::String(text) => {
      ra_core::redact::redact_text(text);
    }
    serde_json::Value::Array(items) => {
      for item in items {
        redact_model_text_fields(item);
      }
    }
    serde_json::Value::Object(map) => {
      for item in map.values_mut() {
        redact_model_text_fields(item);
      }
    }
    _ => {}
  }
}

/// 截断到指定字符数（UTF-8 边界安全）。
fn truncate_chars(text: &str, limit: usize) -> String {
  text.chars().take(limit).collect()
}

/// 反思阶段：预算判定、构建请求、调 `structured_call`、渲染纯文本消息。
///
/// # Errors
///
/// 仅取消经 `Err` 透传：`config.signal.is_cancelled()` 为兜底判据，
/// `structured_call` 返回 `provider.cancelled` 为权威判据；其余错误
/// 转 [`ReflectionOutcome::Failed`] 降级。
pub(crate) async fn reflect_phase(
  session: &Session,
  deps: &LoopDeps,
  context: &AgentContext,
  config: &LoopConfig,
  previous_plan_goal: Option<&str>,
) -> RiboResult<ReflectionOutcome> {
  if budget_below_reserve(deps, config) {
    return Ok(ReflectionOutcome::Skipped);
  }
  if config.signal.is_cancelled() {
    return Err(ra_provider::error::in_stream(
      ra_provider::error::CANCELLED,
      "reflection cancelled before request",
    ));
  }

  let mut request = ra_provider::context::Context {
    system_prompt: context.system_prompt.clone(),
    message: context.messages.clone(),
    tools: Vec::new(),
    tool_choice: ra_core::message::ToolChoice::Auto,
  };
  request
    .message
    .push(Message::User(ra_core::message::UserMessage {
      visibility: None,
      content: ra_core::message::UserContent::Text(
        REFLECTION_INSTRUCTION.to_string(),
      ),
      timestamp: ra_core::utils::time::now_ms(),
    }));

  let options = StreamOptions {
    cancel: Some(CancelToken::from_token(config.signal.child_token())),
    response_format: Some(ResponseFormat {
      schema: serde_json::from_str(REFLECTION_SCHEMA)
        .expect("内置反思 schema 必须合法"),
      strict: true,
    }),
    ..Default::default()
  };

  // 请求发出前按包含临时反思指令的请求视图更新当前使用量估算
  session.record_request_view(&request.system_prompt, &request.message);

  match structured_call(&deps.gateway, &deps.model, &request, options).await {
    Ok(out) => {
      let Some(mut value) = out.value else {
        tracing::warn!(
          error_code = "provider.invalid_response",
          "reflection produced no schema value; degrading to direct loop"
        );
        return Ok(ReflectionOutcome::Failed);
      };
      // 所有模型产出的文本字段一律先脱敏，再读取落库。
      redact_model_text_fields(&mut value);
      let Some(diagnosis) = value.get("diagnosis").and_then(|v| v.as_str())
      else {
        tracing::warn!(
          "reflection missing diagnosis; degrading to direct loop"
        );
        return Ok(ReflectionOutcome::Failed);
      };
      let rendered = format!(
        "## 反思\n\n{}\n",
        truncate_chars(diagnosis, MAX_DIAGNOSIS_CHARS)
      );
      let diagnosis_message =
        into_plain_assistant_message(out.message.clone(), rendered);

      let plan_ok = value
        .get("plan_ok")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
      let revised_plan = if config.planning && !plan_ok {
        value
          .get("revised_steps")
          .and_then(|v| v.as_array())
          .filter(|steps| !steps.is_empty())
          .and_then(|steps| {
            let steps: Vec<PlanStep> = steps
              .iter()
              .filter_map(|step| step.as_str())
              .map(|step| {
                PlanStep::new(
                  truncate_chars(step, MAX_REVISED_STEP_CHARS),
                  PlanStepStatus::Pending,
                )
              })
              .collect();
            (steps.iter().any(|step| !step.title.trim().is_empty())).then(
              || {
                let goal = previous_plan_goal.unwrap_or(FALLBACK_REVISED_GOAL);
                into_plain_assistant_message(
                  out.message.clone(),
                  render_plan_steps(goal, &steps),
                )
              },
            )
          })
      } else {
        None
      };

      let actual_model = out
        .message
        .response_model
        .clone()
        .unwrap_or_else(|| out.message.model.clone());
      Ok(ReflectionOutcome::Reflected(Box::new(ReflectionOutput {
        diagnosis: diagnosis_message,
        revised_plan,
        usage: out.message.usage,
        model: actual_model,
      })))
    }
    Err(err) => {
      let is_cancel = config.signal.is_cancelled()
        || err.code() == ra_provider::error::CANCELLED;
      if is_cancel {
        return Err(err);
      }
      tracing::warn!(
        error_code = %err.code(),
        "reflection failed; degrading to direct tool loop"
      );
      Ok(ReflectionOutcome::Failed)
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  // 场景：模型产出的字符串字段含三类凭据形态。
  // 预期：所有字符串字段递归脱敏，布尔字段不受影响。
  #[test]
  fn redacts_all_model_text_fields_recursively() {
    let mut value = serde_json::json!({
      "diagnosis": "api_key=sk-abcdefghijklmnopqrstuvwxyz Bearer exampletoken123456",
      "plan_ok": false,
      "revised_steps": ["token=secret1234", "safe step"],
      "revised_goal": "x-token=secret9999"
    });
    redact_model_text_fields(&mut value);
    assert_eq!(value["diagnosis"], "api_key=[REDACTED] Bearer [REDACTED]");
    assert_eq!(value["plan_ok"], false);
    assert_eq!(value["revised_steps"][0], "token=[REDACTED]");
    assert_eq!(value["revised_steps"][1], "safe step");
    assert_eq!(value["revised_goal"], "x-token=[REDACTED]");
  }

  // 场景：最近一条计划的 goal 提取（助手历史计划与 plan 工具结果）。
  // 预期：取 `## 目标` 段文本；无计划时返回 None。
  #[test]
  fn latest_plan_goal_extracts_goal_section() {
    use ra_core::message::{
      AssistantMessage, Content, TextContent, ToolResultMessage,
    };

    let plan = Message::Assistant(AssistantMessage {
      content: vec![Content::Text(TextContent {
        content: "## 目标\n\n整理目录\n\n## 步骤\n\n1. ls\n".into(),
        signature: None,
      })],
      ..AssistantMessage::empty("mock-model", "mock-model", 0)
    });
    assert_eq!(
      latest_plan_goal(std::slice::from_ref(&plan)),
      Some("整理目录".to_string())
    );
    let tool_plan = Message::ToolResult(ToolResultMessage {
      tool_call_id: "c1".into(),
      tool_name: crate::planning::PLAN_TOOL_NAME.into(),
      is_error: false,
      timestamp: 0,
      content: vec![Content::Text(TextContent {
        content: "## 目标\n\n工具计划\n\n## 步骤\n\n1. ls\n".into(),
        signature: None,
      })],
      details: None,
      usage: None,
      added_tool_names: Vec::new(),
      visibility: None,
    });
    assert_eq!(
      latest_plan_goal(&[plan, tool_plan]),
      Some("工具计划".to_string())
    );
    assert_eq!(latest_plan_goal(&[]), None);
  }

  // 场景：触发阈值与单回合上限。
  // 预期：连续 3 失败批次触发；全成功清零；剩余 < 10 且有失败提前触发；
  // 第三次满足条件时不再反思；开关关闭不触发。
  #[test]
  fn should_reflect_thresholds_and_cap() {
    use crate::{session::Session, types::LoopConfig};

    let session = Session::new("s1");
    let enabled = LoopConfig::for_session(&session)
      .with_reflection(true)
      .with_max_iterations(20);
    assert!(!should_reflect(&enabled, 5, 2, true, 0));
    assert!(should_reflect(&enabled, 5, 3, true, 0));
    assert!(!should_reflect(&enabled, 5, 3, true, 2));
    assert!(should_reflect(&enabled, 12, 1, true, 0));
    assert!(!should_reflect(&enabled, 12, 1, false, 0));
    let disabled = LoopConfig::for_session(&session);
    assert!(!should_reflect(&disabled, 5, 3, true, 0));
  }

  // 场景：反思请求发出前更新当前使用量估算。
  // 预期：current_tokens 包含临时反思指令；总量与已压缩量保持装配值。
  #[tokio::test]
  async fn reflection_request_updates_current_tokens() {
    use std::sync::Arc;

    use ra_core::message::{StopReason, UserContent, UserMessage};

    use crate::{
      session::{CompactionStats, Session},
      test_support::{
        MockTools, ToolBehavior, complete_step, make_deps,
        mock_gateway_with_recorder, text_assistant,
      },
      types::{AgentContext, LoopConfig},
    };

    let session = Arc::new(Session::new("reflect-stats"));
    session.set_compaction_stats(CompactionStats {
      total_tokens: 500,
      compressed_tokens: 100,
      current_tokens: 1,
    });
    let (gateway, _provider) = mock_gateway_with_recorder(vec![complete_step(
      StopReason::Stop,
      text_assistant(r#"{"diagnosis":"ok","plan_ok":true}"#),
    )]);
    let deps = make_deps(gateway, Arc::new(MockTools::new(ToolBehavior::Ok)));
    let context = AgentContext::new(
      Vec::new(),
      vec![Message::User(UserMessage {
        visibility: None,
        content: UserContent::Text("任务".into()),
        timestamp: 0,
      })],
      false,
      false,
    );
    let config = LoopConfig::for_session(&session).with_reflection(true);
    let mut expected_messages = context.messages.clone();
    expected_messages.push(Message::User(UserMessage {
      visibility: None,
      content: UserContent::Text(REFLECTION_INSTRUCTION.to_string()),
      timestamp: 0,
    }));
    let expected =
      ra_core::message::estimate_context_tokens(&expected_messages);

    reflect_phase(&session, &deps, &context, &config, None)
      .await
      .expect("反思成功");

    let stats = session.compaction_stats().expect("统计存在");
    assert_eq!(stats.total_tokens, 500);
    assert_eq!(stats.compressed_tokens, 100);
    assert_eq!(stats.current_tokens, expected);
  }
}
