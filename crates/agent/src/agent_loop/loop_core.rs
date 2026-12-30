use super::*;

/// 主循环：双层结构（外层 follow-up 续跑，内层工具调用续轮）。
///
/// 终止路径：
/// - 判定 A：`stop_reason ∈ {Error, Aborted}` → 立即收敛；
/// - 判定 B：取消信号已触发且 steering 排空 → 以 `Aborted` 收敛
///   （先排水再查取消，保证阻塞期排队消息进入转录）；
/// - `max_iterations` 超限 → `Err`（消息由入口收尾写回转录）；
/// - 内层自然停止后 follow-up 非空 → 续跑新一轮；
/// - 否则 `Completed`。
///
/// `messages` / `context` 就地追加（入口收尾统一写回会话转录）。
///
/// 返回 `(收敛结果, 回合诊断)`；诊断在 `Ok` / `Err` 出口统一产出，
/// 日志已就地记录，`Err` 时调用方无需再消费。
pub(crate) async fn run_loop(
  session: &Session,
  context: &mut AgentContext,
  new_messages: &mut Vec<Message>,
  deps: &LoopDeps,
  config: &LoopConfig,
  emitter: &Arc<dyn AgentEmitter>,
) -> RiboResult<(LoopOutcome, TurnFinish, usize)> {
  let session_key = &session.key;
  // 初始化：首次进入前先排水一次 steering（用户可能在等待期输入）
  let mut pending: Vec<Message> = drain_steering(config);

  let mut has_more_tool_calls = true;
  let mut turns: usize = 0;
  let mut tracker = TurnTracker::new(turns);
  // 反思触发状态：连续失败批次数、本回合是否已有失败批次、已反思次数
  let mut consecutive_failed_batches: usize = 0;
  let mut had_failed_batch_in_turn = false;
  let mut reflections: usize = 0;
  // 连续截断轮次：输出上限截断反复发生时收敛终止，避免空参数无限重试
  let mut consecutive_truncated_turns: usize = 0;

  // 逐轮落盘统计：自上次落盘以来的
  // 轮次与未落盘差量字节（含 JSON 序列化开销的近似）。轮首触发后清零。
  let mut checkpoint_turns = 0usize;
  let mut checkpoint_bytes = 0usize;

  // 外层 follow-up 循环
  // 内层条件：仍有工具调用待续（模型继续请求工具）或尚有排队注入
  'outer: loop {
    while has_more_tool_calls || !pending.is_empty() {
      // 逐轮落盘：触发点位于上一轮 CheckingCancellation
      // 判定续跑之后、本轮 BuildingRequest 之前——写盘的几毫秒 IO 与
      // 「准备下一轮」的阶段语义一致。每次写入传「截至当前的全部回合
      // 产出」，实现方按运行链状态跳过已落盘前缀、只补增量并续接
      // parent 链，因此多次触发不会造成重复。落盘是尽力而为的兜底
      // （回合收尾仍补齐剩余增量），写失败仅告警并放弃本次增量，
      // 不中断回合。
      (turns, checkpoint_turns, checkpoint_bytes, tracker) = turn_guards(
        session_key,
        turns,
        checkpoint_turns,
        checkpoint_bytes,
        tracker,
        deps,
        config,
        new_messages,
        emitter,
      )
      .await?;

      (pending, checkpoint_bytes, reflections, tracker) = prepare_turn(
        session,
        session_key,
        pending,
        context,
        new_messages,
        deps,
        config,
        emitter,
        turns,
        consecutive_failed_batches,
        had_failed_batch_in_turn,
        reflections,
        tracker,
        checkpoint_bytes,
      )
      .await?;

      enter_and_emit(
        &mut tracker,
        TurnPhase::StreamingResponse,
        turns,
        emitter,
      );
      // 请求发出前按本轮最终请求视图更新当前使用量估算：此时排队注入消息、
      // 反思诊断与修订计划都已并入 context.messages；总量/已压缩量保持
      // build 时的压缩装配规则不变。
      session.record_request_view(&context.system_prompt, &context.messages);
      let (assistant, stream_events) =
        stream_assistant_response(context, deps, config, emitter).await;
      // 细粒度计数与 token 用量：只写 tracker，不发射事件
      tracker.note_progress(|progress| {
        progress.events_processed += stream_events;
      });
      tracker.note_usage(&assistant.usage);
      // 助手消息产生时即并入账本（不等回合收尾），归因到实际
      // 执行模型——fallback / override 后 `response_model` 才有值。
      let actual_model = assistant
        .response_model
        .as_deref()
        .unwrap_or(&assistant.model);
      config
        .usage
        .record_assistant(&assistant.usage, actual_model);
      tracing::debug!(
        session_key = %session_key,
        run_id = %config.attribution.run_id,
        model = %actual_model,
        input = assistant.usage.input,
        output = assistant.usage.output,
        cost = assistant.usage.cost.total,
        "assistant usage recorded"
      );
      let assistant_message = Message::from(assistant.clone());
      checkpoint_bytes += estimate_message_bytes(&assistant_message);
      context.messages.push(assistant_message.clone());
      new_messages.push(assistant_message.clone());
      enter_and_emit(
        &mut tracker,
        TurnPhase::ProcessingAssistantMessage,
        turns,
        emitter,
      );

      // 终止判定 A：错误 / 取消立即收敛（不再执行工具）
      match assistant.stop_reason {
        StopReason::Error => {
          emitter
            .emit(AgentEvent::TurnEnd {
              message: Box::new(assistant_message),
              tool_results: Vec::new(),
            })
            .await;
          enter_and_emit(
            &mut tracker,
            TurnPhase::FinalizingTurn,
            turns,
            emitter,
          );
          emitter
            .emit(AgentEvent::AgentEnd {
              messages: new_messages.clone(),
              outcome: LoopOutcome::Failed,
            })
            .await;
          let finish = tracker.finish();
          log_turn_finish(
            &finish,
            session_key,
            &config.attribution.run_id,
            Some(LoopOutcome::Failed),
          );
          return Ok((LoopOutcome::Failed, finish, reflections));
        }
        StopReason::Aborted => {
          emitter
            .emit(AgentEvent::TurnEnd {
              message: Box::new(assistant_message),
              tool_results: Vec::new(),
            })
            .await;
          enter_and_emit(
            &mut tracker,
            TurnPhase::FinalizingTurn,
            turns,
            emitter,
          );
          emitter
            .emit(AgentEvent::AgentEnd {
              messages: new_messages.clone(),
              outcome: LoopOutcome::Aborted,
            })
            .await;
          let finish = tracker.finish();
          log_turn_finish(
            &finish,
            session_key,
            &config.attribution.run_id,
            Some(LoopOutcome::Aborted),
          );
          return Ok((LoopOutcome::Aborted, finish, reflections));
        }
        _ => {}
      }

      // 工具批：Length 截断原位失败，否则按执行模式分派
      let calls = collect_tool_calls(&assistant);
      enter_and_emit(
        &mut tracker,
        TurnPhase::GatheringToolCalls,
        turns,
        emitter,
      );
      let truncated =
        assistant.stop_reason == StopReason::Length && !calls.is_empty();
      if truncated {
        consecutive_truncated_turns += 1;
      } else {
        consecutive_truncated_turns = 0;
      }
      // 连续截断收敛：三轮均因输出上限导致工具参数不完整时终止本回合，
      // 已产出消息保留在转录供用户缩小任务后继续。
      const MAX_CONSECUTIVE_TRUNCATED_TURNS: usize = 3;
      if consecutive_truncated_turns >= MAX_CONSECUTIVE_TRUNCATED_TURNS {
        tracing::warn!(
          session_key = %session_key,
          run_id = %config.attribution.run_id,
          turn = turns,
          count = consecutive_truncated_turns,
          "repeated truncated tool calls, stopping run"
        );
        enter_and_emit(&mut tracker, TurnPhase::FinalizingTurn, turns, emitter);
        emitter
          .emit(AgentEvent::AgentEnd {
            messages: new_messages.clone(),
            outcome: LoopOutcome::Failed,
          })
          .await;
        log_turn_finish(
          &tracker.finish(),
          session_key,
          &config.attribution.run_id,
          None,
        );
        return Err(repeated_truncation(consecutive_truncated_turns));
      }
      enter_and_emit(&mut tracker, TurnPhase::ExecutingTools, turns, emitter);
      let mut batch =
        execute_tool_batch(deps, &calls, truncated, config, emitter).await;
      // 人类参与回答后，若当前上下文已有计划且规划开关开启，则在同一
      // ToolResult 末尾追加重新规划指令——模型下一轮据此调用 plan 提交
      // 修订后的完整步骤与状态；随转录持久化，回合内重建上下文不丢失。
      let has_plan = config.planning
        && (context
          .messages
          .iter()
          .any(|message| plan_markdown_text(message).is_some())
          || batch.messages.iter().any(|result| {
            !result.is_error
              && result.tool_name == crate::planning::PLAN_TOOL_NAME
              && result.content.iter().any(|block| match block {
                Content::Text(text) => {
                  text.content.contains(crate::planning::PLAN_MARKER_GOAL)
                    && text.content.contains(crate::planning::PLAN_MARKER_STEPS)
                }
                _ => false,
              })
          }));
      append_replan_instruction_to_results(&mut batch.messages, has_plan);

      // 工具维度只记调用数与成败（不记 token——无法可靠归因）。
      for result in &batch.messages {
        config.usage.record_tool(&result.tool_name, result.is_error);
      }
      let tool_calls_total = calls.len();
      let tool_calls_failed = batch
        .messages
        .iter()
        .filter(|result| result.is_error)
        .count();
      let tool_calls_completed =
        tool_calls_total.saturating_sub(tool_calls_failed);
      tracker.note_progress(|progress| {
        progress.tool_calls_total += tool_calls_total;
        progress.tool_calls_completed += tool_calls_completed;
        progress.tool_calls_failed += tool_calls_failed;
      });
      enter_and_emit(
        &mut tracker,
        TurnPhase::ProcessingToolResults,
        turns,
        emitter,
      );

      for result_message in &batch.messages {
        let message = Message::from(result_message.clone());
        emitter
          .emit(AgentEvent::MessageStart {
            message: message.clone(),
          })
          .await;
        emitter.emit(AgentEvent::MessageEnd { message }).await;
      }

      let result_messages: Vec<Message> =
        batch.messages.iter().cloned().map(Message::from).collect();
      checkpoint_bytes += result_messages
        .iter()
        .map(estimate_message_bytes)
        .sum::<usize>();
      context.messages.extend(result_messages.iter().cloned());
      new_messages.extend(result_messages);
      // 反思触发状态：同一工具批次里任一结果 is_error 即算失败批次；
      // 批次全部成功、无失败结果才清零（空批次保持原状态）。
      if !batch.messages.is_empty() {
        if batch.messages.iter().any(|result| result.is_error) {
          consecutive_failed_batches += 1;
          had_failed_batch_in_turn = true;
        } else {
          consecutive_failed_batches = 0;
        }
      }
      // 工具失败经验：开关开启时先按成功结果逐工具清除历史条目，再按
      // 失败结果记入；同批次同一工具一成功一失败时只清历史、保留本批失败。
      if config.tool_notes && !batch.messages.is_empty() {
        record_tool_notes(session, &batch.messages);
      }
      emitter
        .emit(AgentEvent::TurnEnd {
          message: Box::new(assistant_message),
          tool_results: batch.messages,
        })
        .await;

      has_more_tool_calls = !calls.is_empty() && !batch.terminated;
      if batch.terminated {
        pending.clear();
      }

      // 终止判定 B：先排水 steering 再查取消
      // 保证阻塞工具执行期间排队的消息进入本次转录，而非滞留队列；
      // 下一次流调用观察到取消信号后产出 Aborted 终端消息
      enter_and_emit(
        &mut tracker,
        TurnPhase::CheckingCancellation,
        turns,
        emitter,
      );
      let steering_pending = drain_steering(config);
      if config.signal.is_cancelled() && steering_pending.is_empty() {
        enter_and_emit(&mut tracker, TurnPhase::FinalizingTurn, turns, emitter);
        emitter
          .emit(AgentEvent::AgentEnd {
            messages: new_messages.clone(),
            outcome: LoopOutcome::Aborted,
          })
          .await;
        let finish = tracker.finish();
        log_turn_finish(
          &finish,
          session_key,
          &config.attribution.run_id,
          Some(LoopOutcome::Aborted),
        );
        return Ok((LoopOutcome::Aborted, finish, reflections));
      }
      pending = steering_pending;
      checkpoint_turns += 1;
    }

    // 内层自然停止：follow-up 非空则续跑新一轮，否则正常完成
    let follow_ups = drain_follow_up(config);
    if follow_ups.is_empty() {
      break 'outer;
    }

    pending = follow_ups;
    has_more_tool_calls = true;
  }

  enter_and_emit(&mut tracker, TurnPhase::FinalizingTurn, turns, emitter);
  emitter
    .emit(AgentEvent::AgentEnd {
      messages: new_messages.clone(),
      outcome: LoopOutcome::Completed,
    })
    .await;
  let finish = tracker.finish();
  log_turn_finish(
    &finish,
    session_key,
    &config.attribution.run_id,
    Some(LoopOutcome::Completed),
  );
  Ok((LoopOutcome::Completed, finish, reflections))
}

/// 记录一批工具结果中的失败经验（仅在 `LoopConfig.tool_notes` 开启时调用）。
///
/// 固定处理顺序：先按本批次成功结果逐工具清除该工具的历史失败条目，
/// 再按失败结果记入。这样同批次同一工具既有成功又有失败时，历史条目
/// 已清、本批次失败条目保留，不会被紧接着的成功一并抹掉。
pub(crate) fn record_tool_notes(
  session: &Session,
  results: &[ToolResultMessage],
) {
  for result in results.iter().filter(|result| !result.is_error) {
    session.clear_tool_notes(&result.tool_name);
  }
  for result in results.iter().filter(|result| result.is_error) {
    let mut summary = result
      .content
      .iter()
      .filter_map(|block| match block {
        Content::Text(text) => Some(text.content.as_str()),
        _ => None,
      })
      .collect::<Vec<_>>()
      .join(" ");
    redact_text(&mut summary);
    session.record_tool_failure(&result.tool_name, &summary);
  }
}

/// 排空 steering 队列（锁中毒语义与会话注入接口一致）。
pub(crate) fn drain_steering(config: &LoopConfig) -> Vec<Message> {
  config
    .steering
    .lock()
    .expect("steering queue lock poisoned")
    .try_drain()
}

/// 估算单条消息的落盘字节量（JSON 序列化长度，与 JSONL 记录规则一致）。
///
/// 序列化失败按 0 计（不影响触发判定；单条序列化成本与消息本身成正比，
/// 全回合总成本等于一次完整落盘的序列化开销，可忽略）。
pub(crate) fn estimate_message_bytes(message: &Message) -> usize {
  serde_json::to_string(message)
    .map(|serialized| serialized.len())
    .unwrap_or(0)
}
