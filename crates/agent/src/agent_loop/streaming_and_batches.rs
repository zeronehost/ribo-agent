use super::*;

/// 排空 follow-up 队列。
pub(crate) fn drain_follow_up(config: &LoopConfig) -> Vec<Message> {
  config
    .follow_up
    .lock()
    .expect("follow-up queue lock poisoned")
    .try_drain()
}

/// 进入阶段并发布快照；阶段未变化时静默返回。
pub(crate) fn enter_and_emit(
  tracker: &mut TurnTracker,
  phase: TurnPhase,
  turns: usize,
  emitter: &Arc<dyn AgentEmitter>,
) {
  if let Some(snapshot) = tracker.enter(phase, turns) {
    emitter.try_emit(AgentEvent::TurnStateChanged(snapshot));
  }
}

/// 记录阶段诊断；`outcome` 为 `None` 表示错误出口。
///
/// 工具计数取运行级总计 `totals`（跨轮求和），避免长运行末轮无工具
/// 时被误读为「整次运行没有工具」；轮级计数不再进日志。
/// `run_id` 为本次回合唯一标识：
/// 与 JSONL 消息记录、Harness 补写日志共用 ID，单条日志即可
/// 关联「哪次回合、哪个阶段、多少产出」。
pub(crate) fn log_turn_finish(
  finish: &TurnFinish,
  session_key: &str,
  run_id: &str,
  outcome: Option<LoopOutcome>,
) {
  let turn = finish.turn;
  let last_phase = finish.last_phase;
  let totals = &finish.totals;
  let metrics = &finish.metrics;
  let elapsed_ms = finish.elapsed.as_millis();
  match outcome {
    Some(outcome) => tracing::info!(
      session_key = %session_key,
      run_id = %run_id,
      outcome = ?outcome,
      turn = turn,
      last_phase = ?last_phase,
      elapsed_ms = elapsed_ms,
      llm_ms = metrics.llm_response_time.as_millis(),
      tool_ms = metrics.tool_execution_time.as_millis(),
      tokens_processed = metrics.tokens_processed,
      tokens_processed_scope = "cumulative_llm_total_tokens",
      tool_calls_total = totals.tool_calls_total,
      tool_calls_completed = totals.tool_calls_completed,
      tool_calls_failed = totals.tool_calls_failed,
      events_processed = totals.events_processed,
      "agent turn state finish"
    ),
    None => tracing::warn!(
      session_key = %session_key,
      run_id = %run_id,
      turn = turn,
      last_phase = ?last_phase,
      elapsed_ms = elapsed_ms,
      llm_ms = metrics.llm_response_time.as_millis(),
      tool_ms = metrics.tool_execution_time.as_millis(),
      tokens_processed = metrics.tokens_processed,
      tokens_processed_scope = "cumulative_llm_total_tokens",
      tool_calls_total = totals.tool_calls_total,
      tool_calls_completed = totals.tool_calls_completed,
      tool_calls_failed = totals.tool_calls_failed,
      events_processed = totals.events_processed,
      "agent turn state finish with error"
    ),
  }
}

/// 从助手消息按源顺序收集全部工具调用。
pub(crate) fn collect_tool_calls(
  assistant: &AssistantMessage,
) -> Vec<ToolCall> {
  assistant
    .content
    .iter()
    .filter_map(|content| match content {
      Content::ToolCall(call) => Some(call.clone()),
      _ => None,
    })
    .collect()
}

/// 单轮流式助手响应：组装请求上下文并折叠 `ProviderEvent` 为最终消息。
///
/// 折叠规则（利用 ra-provider 自带聚合快照，无须自行拼接增量）：
/// `Start` 发射 `MessageStart`；内容事件转发 `MessageUpdate { partial }`；
/// `Done` / `Error` 发射 `MessageEnd` 并返回最终消息；流早夭（无终结
/// 事件即 `None`）折叠为终端错误消息。
///
/// 返回 `(最终消息, 已消费的流事件数)`；事件数供 `events_processed` 计数，
/// 建流失败路径为 0（未消费任何流事件）。
pub(crate) async fn stream_assistant_response(
  context: &AgentContext,
  deps: &LoopDeps,
  config: &LoopConfig,
  emitter: &Arc<dyn AgentEmitter>,
) -> (AssistantMessage, usize) {
  // 组装请求：转录直通 + 当前工具声明 + 子令牌取消
  let tools = deps.tools.get_tool_schemas().await;
  let request = ra_provider::context::Context {
    system_prompt: context.system_prompt.clone(),
    message: context.messages.clone(),
    tools,
    tool_choice: ra_core::message::ToolChoice::Auto,
  };

  let stream_token = config.signal.child_token();
  // 降级候选窗口过滤下限 = 当前转录估算 token × 1.1
  //（余量应对估算偏低）；0 或小转录时过滤自然不生效
  let estimated_tokens =
    ra_core::message::estimate_context_tokens(&context.messages);
  let min_context_window = (estimated_tokens as f64 * 1.1) as usize;
  let options = StreamOptions {
    cancel: Some(CancelToken::from_token(stream_token)),
    min_context_window,
    max_tokens: config.max_output_tokens,
    ..Default::default()
  };

  // 建流：失败折叠为终端消息
  // 取消不是错误路径：建流被取消（CANCELLED）折叠为
  // Aborted 终端消息，循环以 Aborted 收敛；其余失败仍为 Error。
  let mut stream =
    match deps.gateway.stream(&deps.model, &request, options).await {
      Ok(stream) => stream,
      Err(err) if err.code() == ra_provider::error::CANCELLED => {
        tracing::info!(
          model = %deps.model.as_str(),
          error = %err,
          "gateway stream cancelled before terminal event"
        );
        let reason = for_error(&err).to_string();
        let terminal =
          terminal_error_message(deps, StopReason::Aborted, &reason);
        emitter
          .emit(AgentEvent::MessageEnd {
            message: Message::from(terminal.clone()),
          })
          .await;
        return (terminal, 0);
      }
      Err(err) => {
        tracing::warn!(
          model = %deps.model.as_str(),
          error_code = %err.code(),
          error = %err,
          "gateway stream failed"
        );
        let reason = for_error(&err).to_string();
        let terminal = terminal_error_message(deps, StopReason::Error, &reason);
        emitter
          .emit(AgentEvent::MessageEnd {
            message: Message::from(terminal.clone()),
          })
          .await;
        return (terminal, 0);
      }
    };

  // 消费流：内容事件转发增量快照，终结事件返回最终消息
  let mut events_processed = 0usize;
  while let Some(event) = stream.next().await {
    events_processed += 1;
    match event {
      ProviderEvent::Done { message, .. } => {
        emitter
          .emit(AgentEvent::MessageEnd {
            message: Message::from(message.clone()),
          })
          .await;
        return (message, events_processed);
      }
      ProviderEvent::Error {
        mut message, code, ..
      } => {
        tracing::warn!(
          code = ?code,
          error = message.error_message.as_deref().unwrap_or(""),
          "provider stream error event"
        );
        let code = code.unwrap_or(ra_provider::error::STREAM_INTERRUPTED);
        message.error_message = Some(for_code("provider", code).to_string());
        emitter
          .emit(AgentEvent::MessageEnd {
            message: Message::from(message.clone()),
          })
          .await;
        return (message, events_processed);
      }
      ProviderEvent::Start { partial } => {
        emitter
          .emit(AgentEvent::MessageStart {
            message: Message::from((*partial).clone()),
          })
          .await;
      }
      ProviderEvent::ReasoningStart { partial, .. }
      | ProviderEvent::ReasoningDelta { partial, .. }
      | ProviderEvent::ReasoningEnd { partial, .. }
      | ProviderEvent::TextStart { partial, .. }
      | ProviderEvent::TextDelta { partial, .. }
      | ProviderEvent::TextEnd { partial, .. }
      | ProviderEvent::ToolCallStart { partial, .. }
      | ProviderEvent::ToolCallDelta { partial, .. }
      | ProviderEvent::ToolCallEnd { partial, .. } => {
        emitter.emit(AgentEvent::MessageUpdate { partial }).await;
      }
    }
  }

  tracing::warn!("stream ended without a terminal event");
  let reason =
    for_code("provider", ra_provider::error::STREAM_INTERRUPTED).to_string();
  let terminal = terminal_error_message(deps, StopReason::Error, &reason);
  emitter
    .emit(AgentEvent::MessageEnd {
      message: Message::from(terminal.clone()),
    })
    .await;
  (terminal, events_processed)
}

/// 构造终端助手消息（provider 记为 "gateway"，错误文本入 `error_message`）。
///
/// `stop_reason` 由调用方决定：一般失败为 `Error`；建流被取消时为
/// `Aborted`（取消不是错误路径）。
pub(crate) fn terminal_error_message(
  deps: &LoopDeps,
  stop_reason: StopReason,
  reason: &str,
) -> AssistantMessage {
  AssistantMessage::terminal(
    "gateway",
    deps.model.as_str(),
    stop_reason,
    reason.to_string(),
    now_ms(),
  )
}

/// 执行一批工具调用并折叠为回灌消息。
///
/// 分派规则：`truncated` 时全部原位失败不执行；批内任一工具为
/// `Sequential` 模式则整批顺序执行，否则 `JoinSet` 并发（外层 spawn
/// 看护内层，内层 panic 被折叠为失败结果）。终结条件：任一结果为
/// `tool.cancelled` 或声明 `terminate` → 置批量终止标志，
/// 循环收敛（其余并行调用随子令牌级联中断）。
pub(crate) async fn execute_tool_batch(
  deps: &LoopDeps,
  calls: &[ToolCall],
  truncated: bool,
  config: &LoopConfig,
  emitter: &Arc<dyn AgentEmitter>,
) -> ExecutedToolBatch {
  // 截断失败不变式：Length + 工具调用 → 原位失败，不执行
  if truncated {
    tracing::warn!(count = calls.len(), "truncated tool calls fail in place");
    let messages = fail_tool_calls_from_truncation(calls, emitter).await;
    return ExecutedToolBatch {
      messages,
      terminated: false,
    };
  }
  if calls.is_empty() {
    return ExecutedToolBatch {
      messages: Vec::new(),
      terminated: false,
    };
  }

  // 分派：批内任一顺序工具即整批顺序（保守并行边界）
  let sequential = calls.iter().any(|call| {
    deps.tools.execution_mode(&call.name) == ToolExecutionMode::Sequential
  });

  // 批量终止标志（共享）：after 钩子 EarlyStop 置位，顺序批发射
  // 下一调用前检查；并行批全量已发射，标志无后续调度可停（与
  // 「已发射的照常完成」一致）。
  let halt_batch = Arc::new(std::sync::atomic::AtomicBool::new(false));
  let mut identity = CtxIdentity::from_attribution(&config.attribution);
  // 审批通道从回合配置贯通到工具执行上下文（交互形态装配注入）
  identity.approval = config.approval.clone();

  let mut finalized: Vec<FinalizedToolCall> = Vec::with_capacity(calls.len());
  if sequential {
    for (index, call) in calls.iter().enumerate() {
      // EarlyStop 生效：剩余调用不再发射，回灌 is_error 占位
      // （工具结果与调用必须配对，协议完整性）。
      if halt_batch.load(std::sync::atomic::Ordering::Relaxed) {
        // 提前终止：剩余调用不再发射，回灌 is_error 占位
        // （工具结果与调用必须配对，协议完整性）。
        let halt_reason = format!(
          "execution halted by an after-hook early stop; {} call(s) skipped",
          calls.len() - index
        );
        for (offset, remaining) in calls[index..].iter().enumerate() {
          let item = FinalizedToolCall {
            index: index + offset,
            tool_call_id: remaining.id.clone(),
            tool_name: remaining.name.clone(),
            arguments_was_empty: remaining.arguments == serde_json::json!({}),
            result: Err(ra_tools::error::denied(
              remaining.name.as_str(),
              &halt_reason,
            )),
          };
          emit_tool_end(emitter, &item).await;
          finalized.push(item);
        }
        break;
      }
      emitter
        .emit(AgentEvent::ToolExecutionStart {
          tool_call_id: call.id.clone(),
          tool_name: call.name.clone(),
          args: call.arguments.clone(),
        })
        .await;
      let item = execute_one_tool_inner(
        Arc::clone(&deps.tools),
        call.clone(),
        index,
        config.signal.clone(),
        identity.clone(),
        Arc::clone(&halt_batch),
      )
      .await;
      emit_tool_end(emitter, &item).await;
      finalized.push(item);
    }
  } else {
    for call in calls {
      emitter
        .emit(AgentEvent::ToolExecutionStart {
          tool_call_id: call.id.clone(),
          tool_name: call.name.clone(),
          args: call.arguments.clone(),
        })
        .await;
    }
    let mut join_set: JoinSet<FinalizedToolCall> = JoinSet::new();
    for (index, call) in calls.iter().enumerate() {
      let tools = Arc::clone(&deps.tools);
      let call = call.clone();
      let signal = config.signal.clone();
      let identity = identity.clone();
      let halt = Arc::clone(&halt_batch);
      let tool_call_id = call.id.clone();
      let tool_name = call.name.clone();
      let arguments_was_empty = call.arguments == serde_json::json!({});
      join_set.spawn(async move {
        let inner = tokio::spawn(execute_one_tool_inner(
          tools, call, index, signal, identity, halt,
        ));
        let result = match inner.await {
          Ok(result) => result.result,
          Err(join_error) => {
            // 内层 panic：折叠为失败结果，id 由看护层保持
            tracing::warn!(tool = %tool_name, "tool task panicked");
            Err(tool_exec_error(format!("tool task panicked: {join_error}")))
          }
        };
        FinalizedToolCall {
          index,
          tool_call_id,
          tool_name,
          arguments_was_empty,
          result,
        }
      });
    }
    while let Some(joined) = join_set.join_next().await {
      // 看护层保证不 panic；防御性忽略 Err（运行时关闭等极端场景，
      // 缺失结果由下一轮 LLM 以 not-found 类错误自我修正）
      if let Ok(item) = joined {
        emit_tool_end(emitter, &item).await;
        finalized.push(item);
      }
    }
  }
  // 记账与折叠：按源顺序生成回灌消息，提取终结标志
  finalized.sort_by_key(|item| item.index);
  let mut terminated = false;
  let mut messages = Vec::with_capacity(finalized.len());
  for item in finalized {
    match &item.result {
      // 取消折叠：tool.cancelled → is_error: true 回灌 + 批量终止
      //（其余并行调用随子令牌级联中断）
      Err(err) if err.code() == ra_tools::error::CANCELLED => {
        terminated = true;
      }
      // 熔断折叠：tool.rate_limited =
      // 工具面已被 ToolManager 熔断拒绝（连续失败达阈值）——原始错误
      // 反复回灌只会诱导 LLM 无限重试。改为：回灌「工具不可用」语义
      // 的友好提示（不含原始错误栈，见 fold_tool_error），并终结整个
      // 循环——重试次数上界 = 熔断打开的那一轮。
      Err(err) if err.code() == ra_tools::error::RATE_LIMITED => {
        terminated = true;
      }
      // terminate 消费：任一结果声明终局 →
      // 终结整个循环（"exit 工具"语义）
      Ok(result) if result.terminate => {
        terminated = true;
      }
      _ => {}
    }
    messages.push(fold_tool_result(&item));
  }
  ExecutedToolBatch {
    messages,
    terminated,
  }
}
