//! 回合前的显式规划层。
//!
//! 开关开启（`LoopConfig.planning`）时，回合进入工具循环之前先让模型
//! 按固定 schema 输出一份结构化计划；计划复用 [`AssistantMessage`] 落库
//! 为普通助手消息，后续轮次的上下文构建自然包含。规划失败或超预算时
//! 降级为直接工具循环，会话不中断。
//!
//! 结构化能力来自 `structured_call`（schema 校验 + 修复重试）；「进不进
//! 模型上下文」的语义由 [`MessageVisibility`] 承载（计划保持默认 Model
//! 语义，必须进后续上下文）。

use ra_core::{
  error::RiboResult,
  message::{Content, Message, TextContent},
};
use ra_provider::{
  options::{CancelToken, ResponseFormat, StreamOptions},
  structured::structured_call,
};

use crate::{
  session::Session,
  types::{AgentContext, LoopConfig, LoopDeps},
};

/// 预算预留阈值（token）：任一 token 维度剩余额度低于该值时跳过规划。
///
/// 模块常量、不开放配置。语义：只保证「规划本身不会把预算烧穿」，
/// 不保证后续循环能完成——预算不足时循环轮首检查仍会熔断。
pub(crate) const PLAN_BUDGET_RESERVE_TOKENS: i64 = 1000;

/// 内置计划 schema。字段固定：goal 一句目标，steps 有序步骤文本；
/// `maxLength` 是低成本防呆，防止规划期输出超长文本挤占预算。
/// 刻意不绑工具名——规划期引用工具名容易幻觉，工具选择留在工具循环。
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
  "required": ["goal", "steps"]
}"#;

/// 规划阶段的固定指令文本，作为临时 user 消息追加到请求上下文末尾
///（与结构化输出的修复重试追加方式同源，不进会话转录）。
pub(crate) const PLAN_INSTRUCTION: &str = "在开始执行任务之前，先为当前任务输出一份 JSON 计划：{\"goal\": \"<一句话目标，不超过200字符>\", \"steps\": [\"<有序步骤文本，每条不超过200字符>\"]}。steps 至少 1 条。只输出 JSON，不要输出其他内容，不要使用 Markdown 围栏。";

/// 规划阶段的三种结局（取消经 `Err` 表达，不入枚举）。
/// `Planned` 只产出不落库，append 与记账责任在调用方，避免函数内部副作用难测。
/// `Message` 尺寸较大（400+ 字节），装箱避免枚举整体膨胀。
#[derive(Debug)]
pub(crate) enum PlanOutcome {
  /// 规划成功，message 已渲染、工具调用块已清空，由调用方 append。
  Planned(Box<Message>),
  /// 预算剩余不足（任一 token 维度低于 [`PLAN_BUDGET_RESERVE_TOKENS`]），
  /// 跳过规划直通循环。
  Skipped,
  /// 规划失败（`structured_call` 报错且非取消），降级直通循环。
  Failed,
}

/// 结构化增强路径的公共预算判定：任一受限 token 维度剩余低于
/// [`PLAN_BUDGET_RESERVE_TOKENS`] 时跳过（不限额维度不参与判定）。
///
/// 规划与反思共用同一真值；读与轮首熔断相同的 usage 快照，但轮首查
/// 「已超」，此处查「剩余不足」。预算不足只记录英文 warn，不中断回合。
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

/// 把结构化输出的助手消息重写为单文本块纯文本消息。
///
/// 规划与反思消息均为纯文本：schema 不约束消息结构，`message` 可能携带
/// 工具调用块，残留会让工具循环把它当待执行调用处理。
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

/// 回合开始前的显式规划阶段。
///
/// 职责边界：本函数负责预算判定、构建请求、调 `structured_call`、渲染
/// 文本、清空工具调用块；调用方 `run_agent_loop` 负责
/// `session.append_messages`、`record_assistant` 记账、计入
/// `LoopReport.new_messages`、事件推送与生命周期日志。
///
/// # Errors
///
/// 取消经 `Err` 透传：`config.signal.is_cancelled()` 为真（兜底判据，
/// 请求前检查）或 `structured_call` 返回 `provider.cancelled`（权威判据）
/// 任一命中即视为取消；其余错误一律转 [`PlanOutcome::Failed`] 降级。
pub(crate) async fn plan_phase(
  session: &Session,
  deps: &LoopDeps,
  context: &AgentContext,
  config: &LoopConfig,
) -> RiboResult<PlanOutcome> {
  if budget_below_reserve(deps, config) {
    return Ok(PlanOutcome::Skipped);
  }

  // 请求前取消检查：令牌已触发就不发请求（兜底判据；权威判据是
  // structured_call 返回的 provider.cancelled 错误码）。
  if config.signal.is_cancelled() {
    return Err(ra_provider::error::in_stream(
      ra_provider::error::CANCELLED,
      "planning cancelled before request",
    ));
  }

  // 构建规划请求：复用刚构建好的上下文（系统提示 + 转录 + 本轮输入），
  // 末尾追加临时 user 指令；不声明工具——计划不需要调用工具。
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
        PLAN_INSTRUCTION.to_string(),
      ),
      timestamp: ra_core::utils::time::now_ms(),
    }));

  let options = StreamOptions {
    cancel: Some(CancelToken::from_token(config.signal.child_token())),
    response_format: Some(ResponseFormat {
      schema: serde_json::from_str(PLAN_SCHEMA)
        .expect("内置计划 schema 必须合法"),
      strict: true,
    }),
    ..Default::default()
  };

  // 请求发出前按包含临时规划指令的请求视图更新当前使用量估算
  session.record_request_view(&request.system_prompt, &request.message);

  match structured_call(&deps.gateway, &deps.model, &request, options).await {
    Ok(out) => {
      let Some(value) = out.value else {
        // 声明了 schema 却拿到 None value 属于调用方契约错误；
        // 规划是增强路径，按降级处理不中断回合。
        tracing::warn!(
          error_code = "provider.invalid_response",
          "planning produced no schema value; degrading to direct loop"
        );
        return Ok(PlanOutcome::Failed);
      };
      let rendered = render_plan_markdown(&value).unwrap_or_else(|| {
        // 解析值字段缺失（schema 已校验，理论不可达）：退化为紧凑 JSON。
        tracing::warn!(
          "plan value missing goal/steps; falling back to raw JSON"
        );
        serde_json::to_string(&value).unwrap_or_default()
      });
      Ok(PlanOutcome::Planned(Box::new(
        into_plain_assistant_message(out.message, rendered),
      )))
    }
    Err(err) => {
      // 错误分类：取消透传，其余降级。错误码是权威判据，令牌检查兜底。
      let is_cancel = config.signal.is_cancelled()
        || err.code() == ra_provider::error::CANCELLED;
      if is_cancel {
        return Err(err);
      }
      tracing::warn!(
        error_code = %err.code(),
        "planning failed; degrading to direct tool loop"
      );
      Ok(PlanOutcome::Failed)
    }
  }
}

/// 把解析后的计划值还原成 Markdown 文本（`## 目标` + 编号步骤列表）。
///
/// 转录里留裸 JSON 对人和模型都不友好；还原后的文本下一轮次同样能读到。
/// `goal` 或 `steps` 缺失时返回 `None`（调用方退化为原始 JSON）。
pub(crate) fn render_plan_markdown(
  value: &serde_json::Value,
) -> Option<String> {
  let goal = value.get("goal")?.as_str()?;
  let steps = value.get("steps")?.as_array()?;
  if steps.is_empty() {
    return None;
  }
  let steps: Vec<String> = steps
    .iter()
    .map(|step| step.as_str().map(str::to_string))
    .collect::<Option<Vec<_>>>()?;
  Some(render_plan_steps(goal, &steps))
}

/// 按计划的既定格式渲染目标与编号步骤列表（A1 进度判定依赖该标记）。
pub(crate) fn render_plan_steps(goal: &str, steps: &[String]) -> String {
  let mut out = String::from("## 目标\n\n");
  out.push_str(goal);
  out.push_str("\n\n## 步骤\n\n");
  for (index, step) in steps.iter().enumerate() {
    out.push_str(&format!("{}. {step}\n", index + 1));
  }
  out
}

#[cfg(test)]
mod tests {
  use std::sync::Arc;

  use ra_core::message::{StopReason, UserContent, UserMessage};
  use ra_provider::{adapters::mock::MockStep, error::pre_stream};

  use super::*;
  use crate::{session::Session, test_support::*};

  /// 构造返回纯文本的 Complete 步骤（规划 JSON 或循环终答共用）。
  fn text_step(text: &'static str) -> MockStep {
    complete_step(StopReason::Stop, text_assistant(text))
  }

  /// 构造带独立账本的测试配置（预算可注入）。
  fn plan_config(
    session: &Session,
    budget: crate::usage::BudgetConfig,
  ) -> LoopConfig {
    LoopConfig::for_session(session).with_budget(budget)
  }

  fn plan_context() -> AgentContext {
    AgentContext {
      system_prompt: Vec::new(),
      messages: vec![Message::User(UserMessage {
        visibility: None,
        content: UserContent::Text("整理目录".to_string()),
        timestamp: 0,
      })],
      compaction_triggered: false,
      compaction_failed: false,
    }
  }

  /// 构造指定步骤脚本的 deps（模型固定 mock-model）。
  fn plan_deps(steps: Vec<MockStep>) -> LoopDeps {
    let (gateway, _provider) = mock_gateway_with_recorder(steps);
    make_deps(gateway, Arc::new(MockTools::new(ToolBehavior::Ok)))
  }

  /// 合法计划 JSON 文本。
  const PLAN_JSON: &str =
    r#"{"goal":"整理目录","steps":["列出文件","归类移动"]}"#;

  async fn run_plan(
    steps: Vec<MockStep>,
    config: &LoopConfig,
  ) -> RiboResult<PlanOutcome> {
    let deps = plan_deps(steps);
    let session = Session::new("plan-test");
    plan_phase(&session, &deps, &plan_context(), config).await
  }

  // 场景：模型返回合法计划 JSON。
  // 预期：Planned，正文为还原后的 Markdown（目标 + 编号步骤），
  // 内容块为纯文本（无工具调用残留）。
  #[tokio::test]
  async fn plan_success_renders_markdown() {
    let session = Session::new("s1");
    let config = plan_config(&session, Default::default());
    let outcome = run_plan(vec![text_step(PLAN_JSON)], &config)
      .await
      .expect("规划成功");
    let PlanOutcome::Planned(plan) = outcome else {
      panic!("应为 Planned，实际 {outcome:?}");
    };
    let Message::Assistant(plan) = &*plan else {
      panic!("应为 Assistant 消息");
    };
    assert_eq!(plan.content.len(), 1, "计划消息应为单文本块");
    let Content::Text(text) = &plan.content[0] else {
      panic!("应为文本块");
    };
    assert!(text.content.contains("## 目标"));
    assert!(text.content.contains("整理目录"));
    assert!(text.content.contains("1. 列出文件"));
    assert!(text.content.contains("2. 归类移动"));
    assert!(
      !plan
        .content
        .iter()
        .any(|c| matches!(c, Content::ToolCall(_))),
      "计划消息不应携带工具调用块"
    );
  }

  // 场景：mock 返回的消息同时携带文本（合法 JSON）与工具调用块。
  // 预期：渲染后工具调用块被清空——plan_message_has_no_tool_calls。
  #[tokio::test]
  async fn plan_message_has_no_tool_calls() {
    let session = Session::new("s1");
    let config = plan_config(&session, Default::default());
    let mut message = text_assistant(PLAN_JSON);
    message.content.push(Content::ToolCall(tool_call(
      "c1",
      "echo",
      serde_json::json!({ "text": "hi" }),
    )));
    let outcome =
      run_plan(vec![complete_step(StopReason::ToolUse, message)], &config)
        .await
        .expect("规划成功");
    let PlanOutcome::Planned(plan) = outcome else {
      panic!("应为 Planned，实际 {outcome:?}");
    };
    let Message::Assistant(plan) = &*plan else {
      panic!("应为 Planned");
    };
    assert!(
      !plan
        .content
        .iter()
        .any(|c| matches!(c, Content::ToolCall(_))),
      "工具调用块应被清空"
    );
  }

  // 场景：模型输出始终缺 steps（修复重试额度耗尽）。
  // 预期：Failed 降级（规划失败不等于回合失败）。
  #[tokio::test]
  async fn schema_binds_goal_and_steps() {
    let session = Session::new("s1");
    let config = plan_config(&session, Default::default());
    let bad = text_step(r#"{"goal":"整理目录"}"#);
    // 默认修复重试 2 次 → 3 次调用全部失败。
    let outcome = run_plan(vec![bad.clone(), bad.clone(), bad], &config)
      .await
      .expect("Failed 不上抛");
    assert!(matches!(outcome, PlanOutcome::Failed));
  }

  // 场景：session 维度剩余低于预留阈值。
  // 预期：Skipped，规划请求未发出。
  #[tokio::test]
  async fn budget_below_reserve_skips_planning() {
    let session = Session::new("s1");
    let config = plan_config(
      &session,
      crate::usage::BudgetConfig {
        session_max_tokens: 500,
        session_max_cost: 0.0,
        model_max_tokens: 0,
      },
    );
    // 已用 500 = 上限 → 剩余 0 < 1000。
    config.usage.record_assistant(
      &ra_core::message::Usage {
        total_tokens: 500,
        ..Default::default()
      },
      "mock-model",
    );
    let outcome = run_plan(vec![text_step(PLAN_JSON)], &config)
      .await
      .expect("Skipped 不上抛");
    assert!(matches!(outcome, PlanOutcome::Skipped));
  }

  // 场景：只配置 model_max_tokens 且接近上限（session 维度充足）。
  // 预期：Skipped——模型维度跳过判定生效。
  #[tokio::test]
  async fn model_budget_below_reserve_skips_planning() {
    let session = Session::new("s1");
    let config = plan_config(
      &session,
      crate::usage::BudgetConfig {
        session_max_tokens: 0,
        session_max_cost: 0.0,
        model_max_tokens: 500,
      },
    );
    config.usage.record_assistant(
      &ra_core::message::Usage {
        total_tokens: 500,
        ..Default::default()
      },
      "mock-model",
    );
    let outcome = run_plan(vec![text_step(PLAN_JSON)], &config)
      .await
      .expect("Skipped 不上抛");
    assert!(matches!(outcome, PlanOutcome::Skipped));
  }

  // 场景：预算未配置（全 0 = 不限）。
  // 预期：规划正常发出——不限额即不跳过。
  #[tokio::test]
  async fn unlimited_budget_does_not_skip_planning() {
    let session = Session::new("s1");
    let config = plan_config(&session, Default::default());
    let outcome = run_plan(vec![text_step(PLAN_JSON)], &config)
      .await
      .expect("规划成功");
    assert!(matches!(outcome, PlanOutcome::Planned(_)));
  }

  // 场景：mock 直接返回 provider.cancelled（令牌未触发）。
  // 预期：Err 透传——错误码判据独立生效。
  #[tokio::test]
  async fn cancel_via_error_code_passthrough() {
    let session = Session::new("s1");
    let config = plan_config(&session, Default::default());
    let err = run_plan(
      vec![MockStep::Fail(pre_stream(
        ra_provider::error::CANCELLED,
        "cancelled",
      ))],
      &config,
    )
    .await
    .expect_err("取消应上抛");
    assert_eq!(err.code(), ra_provider::error::CANCELLED);
  }

  // 场景：令牌已触发（请求前检查）。
  // 预期：Err 透传，请求未发出。
  #[tokio::test]
  async fn cancel_via_signal_before_request() {
    let session = Session::new("s1");
    let config = plan_config(&session, Default::default());
    config.signal.cancel();
    let outcome = run_plan(vec![text_step(PLAN_JSON)], &config).await;
    let err = outcome.expect_err("取消应上抛");
    assert_eq!(err.code(), ra_provider::error::CANCELLED);
  }

  // 场景：规划请求发出前更新当前使用量估算。
  // 预期：current_tokens 包含临时规划指令；总量与已压缩量保持装配值。
  #[tokio::test]
  async fn plan_request_updates_current_tokens() {
    use crate::session::CompactionStats;

    let session = Session::new("plan-stats");
    session.set_compaction_stats(CompactionStats {
      total_tokens: 500,
      compressed_tokens: 100,
      current_tokens: 1,
    });
    let deps = plan_deps(vec![text_step(PLAN_JSON)]);
    let context = plan_context();
    let config = plan_config(&session, Default::default());
    let mut expected_messages = context.messages.clone();
    expected_messages.push(Message::User(UserMessage {
      visibility: None,
      content: UserContent::Text(PLAN_INSTRUCTION.to_string()),
      timestamp: 0,
    }));
    let expected =
      ra_core::message::estimate_context_tokens(&expected_messages);

    plan_phase(&session, &deps, &context, &config)
      .await
      .expect("规划成功");

    let stats = session.compaction_stats().expect("统计存在");
    assert_eq!(stats.total_tokens, 500);
    assert_eq!(stats.compressed_tokens, 100);
    assert_eq!(stats.current_tokens, expected);
  }
}
