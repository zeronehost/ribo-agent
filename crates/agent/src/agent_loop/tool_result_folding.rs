use super::*;

/// 发射 `ToolExecutionEnd`：错误折叠为含错误文本的结果载荷。
///
/// 熔断拒绝（`tool.rate_limited`）的载荷为「工具不可用」友好提示——
/// 事件是 UI 渲染给最终用户的主要来源，提示文案不得携带原始错误栈与内部细节。
pub(crate) async fn emit_tool_end(
  emitter: &Arc<dyn AgentEmitter>,
  item: &FinalizedToolCall,
) {
  let (result, is_error) = match &item.result {
    Ok(result) => (Arc::new(result.clone()), false),
    Err(err) => (
      Arc::new(ToolExecutionResult {
        content: vec![ToolOutput::Text(TextContent {
          content: user_facing_tool_error_text(err, item.arguments_was_empty),
          signature: None,
        })],
        ..ToolExecutionResult::default()
      }),
      true,
    ),
  };
  emitter
    .emit(AgentEvent::ToolExecutionEnd {
      tool_call_id: item.tool_call_id.clone(),
      tool_name: item.tool_name.clone(),
      result,
      is_error,
    })
    .await;
}

/// 工具执行上下文的注入值：从回合归因提取，供 spawn 任务持有。
///
/// `run_id` 恒有值；`session_key` 由门面入口填充；`actor` /
/// `request_id` 服务层贯通后填充（当前为 `None`，CLI 单用户语义）。
#[derive(Clone)]
pub(crate) struct CtxIdentity {
  pub(crate) session_key: Option<String>,
  pub(crate) actor: Option<String>,
  pub(crate) run_id: Option<String>,
  pub(crate) request_id: Option<String>,
  /// 审批通道（交互形态装配时注入；`None` = 非交互 fail-closed）。
  pub(crate) approval: Option<Arc<dyn ra_tools::approval::ApprovalChannel>>,
}

impl CtxIdentity {
  pub(crate) fn from_attribution(attribution: &RunAttribution) -> Self {
    Self {
      session_key: attribution.session_key.clone(),
      actor: attribution.actor.clone(),
      run_id: Some(attribution.run_id.clone()),
      request_id: attribution.request_id.clone(),
      approval: None,
    }
  }
}

/// 执行单条工具调用：派生子取消令牌构造执行上下文。
///
/// 上下文注入回合归因（会话键 / 回合标识等，供钩子与审计区分来源）
/// 与批量终止标志（after 钩子 EarlyStop 置位，调度器发射前检查）。
pub(crate) async fn execute_one_tool_inner(
  tools: Arc<dyn ToolProvider>,
  call: ToolCall,
  index: usize,
  signal: CancellationToken,
  identity: CtxIdentity,
  halt_batch: Arc<std::sync::atomic::AtomicBool>,
) -> FinalizedToolCall {
  let child = signal.child_token();
  let mut ctx = ToolContext::new(child, Arc::new(|_| {}))
    .with_identity_parts(
      identity.session_key,
      identity.actor,
      identity.run_id,
      identity.request_id,
    )
    .with_halt_batch(halt_batch);
  if let Some(approval) = identity.approval {
    ctx = ctx.with_approval(approval);
  }
  let result = tools.execute(call.clone(), ctx).await;
  FinalizedToolCall {
    index,
    tool_call_id: call.id.clone(),
    tool_name: call.name.clone(),
    arguments_was_empty: call.arguments == serde_json::json!({}),
    result,
  }
}

/// 截断失败：逐条生成 `is_error` 回灌消息并发射结束事件
/// （不执行任何工具，不变式）。
pub(crate) async fn fail_tool_calls_from_truncation(
  calls: &[ToolCall],
  emitter: &Arc<dyn AgentEmitter>,
) -> Vec<ToolResultMessage> {
  const REASON: &str = "assistant response truncated before tool arguments completed; \
    reduce the size of a single tool call and split large content into smaller chunks";
  let mut messages = Vec::with_capacity(calls.len());
  for call in calls {
    emitter
      .emit(AgentEvent::ToolExecutionEnd {
        tool_call_id: call.id.clone(),
        tool_name: call.name.clone(),
        result: Arc::new(ToolExecutionResult {
          content: vec![ToolOutput::Text(TextContent {
            content: REASON.to_string(),
            signature: None,
          })],
          ..ToolExecutionResult::default()
        }),
        is_error: true,
      })
      .await;
    messages.push(ToolResultMessage {
      visibility: None,
      tool_call_id: call.id.clone(),
      tool_name: call.name.clone(),
      is_error: true,
      timestamp: now_ms(),
      content: vec![Content::Text(TextContent {
        content: REASON.to_string(),
        signature: None,
      })],
      details: None,
      usage: None,
      added_tool_names: Vec::new(),
    });
  }
  messages
}

/// 把终结产物折叠为回灌消息（成功转内容块，错误转错误文本）。
pub(crate) fn fold_tool_result(item: &FinalizedToolCall) -> ToolResultMessage {
  match &item.result {
    Ok(result) => ToolResultMessage {
      visibility: None,
      tool_call_id: item.tool_call_id.clone(),
      tool_name: item.tool_name.clone(),
      is_error: false,
      timestamp: now_ms(),
      content: result
        .content
        .iter()
        .map(|o| Content::from(o.clone()))
        .collect(),
      details: result.details.clone(),
      usage: result.usage.clone(),
      added_tool_names: Vec::new(),
    },
    Err(err) => fold_tool_error(
      &item.tool_call_id,
      &item.tool_name,
      err,
      item.arguments_was_empty,
    ),
  }
}

/// 错误折叠：错误文本进 `content`，`is_error` 置位。
///
/// 熔断拒绝（`tool.rate_limited`）替换为「工具不可用」友好提示：
/// 原始错误（"circuit open..."）反复回灌会诱导 LLM 无限重试，
/// 因此提示文案不携带原始错误栈与内部细节。
pub(crate) fn fold_tool_error(
  tool_call_id: &str,
  tool_name: &str,
  err: &RiboError,
  arguments_was_empty: bool,
) -> ToolResultMessage {
  ToolResultMessage {
    visibility: None,
    tool_call_id: tool_call_id.to_string(),
    tool_name: tool_name.to_string(),
    is_error: true,
    timestamp: now_ms(),
    content: vec![Content::Text(TextContent {
      content: user_facing_tool_error_text(err, arguments_was_empty),
      signature: None,
    })],
    details: None,
    usage: None,
    added_tool_names: Vec::new(),
  }
}

/// 用户侧可见的工具错误文案（事件与回灌消息共用）。
///
/// `tool.rate_limited`（熔断拒绝）映射为「工具不可用」语义提示并
/// 终结循环（由 `execute_tool_batch` 的折叠分支完成终结）；空参数 +
/// `tool.invalid_arguments` 附加「输出被上限截断，请分块写入」引导，
/// 避免模型反复生成超长参数；其余错误透传原始 message（模型需要错误
/// 细节来自我修正）。原始错误全文仍经 `tracing` 记录，不丢失可观测性。
pub(crate) fn user_facing_tool_error_text(
  err: &RiboError,
  arguments_was_empty: bool,
) -> String {
  if err.code() == ra_tools::error::RATE_LIMITED {
    "该工具当前不可用：连续失败已触发保护熔断，请稍后再试，或改用其它方式完成请求。"
      .to_string()
  } else if err.code() == ra_tools::error::INVALID_ARGUMENTS
    && arguments_was_empty
  {
    format!(
      "{}; assistant output may have been truncated before tool arguments completed, \
       reduce the size of a single tool call and split large content into smaller chunks",
      err.message()
    )
  } else {
    err.message().to_string()
  }
}
