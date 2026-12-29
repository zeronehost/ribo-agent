//! Agent 主循环：LLM 调用 → ToolCall 收集 → 工具批执行 → 结果回灌 →
//! 终止判定。
//!
//! 关键语义：
//!
//! - **重入双检查**：`running` CAS 快速拒绝 + `run_lock.try_lock` 兜底
//!   竞态窗口，两者任一失败均返回 `agent.session_busy`；
//! - **截断失败不变式**：`StopReason::Length` 且带工具调用时全部原位
//!   失败回灌，不执行任何工具（照常续跑）；
//! - **事件序解耦**：并行批 `ToolExecutionEnd` 按完成序发射，
//!   回灌消息按源顺序发射；
//! - **错误回灌**：工具失败以 `is_error: true` 结果回灌模型，
//!   循环继续；`tool.cancelled` 触发批量终止；
//! - **错误路径也写回转录**：入口收尾统一执行（包括
//!   `max_iterations` 失败），已产出消息不丢失。

use std::sync::{Arc, atomic::Ordering};

use ra_core::{
  error::{RiboError, RiboResult, for_code, for_error},
  message::{
    AssistantMessage, Content, Message, StopReason, TextContent, ToolCall,
    ToolResultMessage,
  },
  redact::redact_text,
  utils::time::now_ms,
};
use ra_provider::{
  options::{CancelToken, StreamOptions},
  stream::ProviderEvent,
};
use ra_tools::{
  context::ToolContext,
  types::{ToolExecutionMode, ToolExecutionResult, ToolOutput},
};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::{
  error::{
    budget_exceeded, context_build_error, max_iterations, repeated_truncation,
    session_busy, tool_exec_error,
  },
  events::AgentEvent,
  human::append_replan_instruction_to_results,
  planning::plan_markdown_text,
  reflection::{
    ReflectionOutcome, latest_plan_goal, reflect_phase, should_reflect,
  },
  session::Session,
  traits::{AgentEmitter, ToolProvider},
  turn_state::{TurnFinish, TurnPhase, TurnTracker},
  types::{
    AgentContext, LoopConfig, LoopDeps, LoopOutcome, LoopReport, RunAttribution,
  },
};

/// 单条工具调用的终结产物：结果或错误（含源顺序索引，供回灌排序）。
struct FinalizedToolCall {
  /// 在源 `ToolCall` 列表中的下标（回灌按源顺序排列）。
  index: usize,
  tool_call_id: String,
  tool_name: String,
  /// 源参数是否为空对象：空参数 + 入参错误通常意味着输出被上限截断。
  arguments_was_empty: bool,
  result: RiboResult<ToolExecutionResult>,
}

/// 一次工具批的执行产物。
struct ExecutedToolBatch {
  /// 回灌消息（按源顺序排列）。
  messages: Vec<ToolResultMessage>,
  /// 是否应终结整个循环（`tool.cancelled` 或结果声明 `terminate`）。
  terminated: bool,
}

/// 由一批输入消息驱动一次完整运行：流式请求 → 工具批执行 → follow-up，
/// 直至终止条件满足或被取消。
///
/// `input` 为空时按续跑语义校验转录（非空且最后一条不是助手消息），
/// 等价 [`run_agent_loop_continue`]。
///
/// # Errors
///
/// - 会话忙（重入拒绝，CAS / `try_lock` 双检查）：`agent.session_busy`；
/// - 空 input 且转录不可续跑：`agent.context_build_error`；
/// - 上下文构建失败：透传 `agent.context_build_error`；
/// - 超过 `max_iterations`：`agent.max_iterations`；
/// - 连续多轮输出截断导致工具参数无效：`agent.repeated_truncation`。
///
/// 失败路径同样会把已产出消息写回转录（消息不丢失），并复位会话
/// 运行状态。
pub async fn run_agent_loop(
  deps: &LoopDeps,
  session: &Session,
  input: Vec<Message>,
  config: &LoopConfig,
  emitter: Arc<dyn AgentEmitter>,
) -> RiboResult<LoopReport> {
  // 重入双检查
  // 快速路径：running CAS 置位失败即已有活动运行
  if session
    .running
    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
    .is_err()
  {
    tracing::warn!(session_key = %session.key, "reentry rejected by CAS gate");
    return Err(session_busy(&session.key));
  }

  // 兜底路径：try_lock 探测失败说明 CAS 与锁之间存在未覆盖的竞态窗口，
  // 此时必须先复位 running 再返回，避免会话永久卡死
  let run_guard = match session.run_lock.try_lock() {
    Ok(guard) => guard,
    Err(_) => {
      session.running.store(false, Ordering::Release);
      tracing::warn!(session_key = %session.key, "reentry rejected by run_lock probe");
      return Err(session_busy(&session.key));
    }
  };

  // 续跑前置校验（仅空 input 时）
  // 续跑要求转录非空且最后一条不是助手消息，否则 provider 将拒绝请求
  if input.is_empty() {
    let snapshot = session.snapshot();
    let continuable = match snapshot.last() {
      None => false,
      Some(Message::Assistant(_)) => false,
      Some(_) => true,
    };

    if !continuable {
      // 校验失败也走清理：复位运行状态再返回
      drop(run_guard);
      session.running.store(false, Ordering::Release);
      // 本次调用已持有运行权：换发取消根（上一次运行的 stop 可能已 abort 旧根）
      session.refresh_cancel();
      return Err(context_build_error(
        &session.key,
        "empty input requires a continuable transcript (non-empty, last not assistant)",
      ));
    }
  }

  // 构建请求上下文
  // 构建失败必须手动复位运行状态：此处在统一收尾之前，
  // `?` 直通会泄漏 running 标志导致会话永久卡死
  let mut context =
    match deps.context_provider.build(session, input.clone()).await {
      Ok(context) => context,
      Err(err) => {
        drop(run_guard);
        session.running.store(false, Ordering::Release);
        // 本次调用已持有运行权：换发取消根（上一次运行的 stop 可能已 abort 旧根）
        session.refresh_cancel();
        return Err(err);
      }
    };

  // 发射起始事件并进入主循环

  // 压缩在 build 时（早于此处）发生。摘要成功发射
  // `Compaction { failed: false }`；失败回退发射 `{ failed: true }`
  //（失败也留痕）。冷却抑制 / 复用摘要不发射。
  if context.compaction_triggered {
    tracing::info!(
      session_key = %session.key,
      "compaction succeeded; emitting completion event"
    );
    emitter.emit(AgentEvent::Compaction { failed: false }).await;
  } else if context.compaction_failed {
    tracing::warn!(
      session_key = %session.key,
      "compaction failed; emitting failure event"
    );
    emitter.emit(AgentEvent::Compaction { failed: true }).await;
  }

  tracing::info!(
    session_key = %session.key,
    run_id = %config.attribution.run_id,
    turns_limit = config.max_iterations,
    "agent run start"
  );
  emitter.emit(AgentEvent::AgentStart).await;
  emitter.emit(AgentEvent::TurnStart).await;
  let mut msgs: Vec<Message> = Vec::with_capacity(input.len() + 8);
  for message in &input {
    emitter
      .emit(AgentEvent::MessageStart {
        message: message.clone(),
      })
      .await;
    emitter
      .emit(AgentEvent::MessageEnd {
        message: message.clone(),
      })
      .await;
    msgs.push(message.clone());
  }

  // 规划由模型按需调用 plan 工具，不再于回合前强制发起额外请求。
  let outcome =
    run_loop(session, &mut context, &mut msgs, deps, config, &emitter).await;

  // 收尾（成功与失败路径统一执行）
  // 已产出消息写回转录（错误路径也不丢失），再复位运行状态
  session.append_messages(&msgs);
  drop(run_guard);
  session.running.store(false, Ordering::Release);
  // 换发取消根：本回合的 stop 已永久 abort 旧根（AbortHandle 无复位
  // 语义），不复位会导致会话此后所有回合在 pre-stream 期间被旧信号
  // 立即取消（/stop 后无法继续对话）
  session.refresh_cancel();
  session.touch();

  match outcome {
    Ok((outcome, turn_finish, reflections)) => {
      tracing::info!(
        session_key = %session.key,
        outcome = ?outcome,
        reflections,
        "agent run finish"
      );
      Ok(LoopReport {
        outcome,
        new_messages: msgs,
        turn: Some(turn_finish),
        reflections,
      })
    }
    Err(err) => {
      // 失败路径填充产出归集器：调用方据此按
      // run_id 精确补写落盘，替代「调用前后快照长度切片」。mem::take
      // 移动全部产出，无复制；成功路径归集器保持为空，调用方直接
      // 消费返回值。锁中毒仅告警——调用方读锁时同样中毒并跳过补写，
      // 产出仍已写回内存转录，不丢消息。
      match config.attribution.produced.lock() {
        Ok(mut produced) => *produced = std::mem::take(&mut msgs),
        Err(_) => tracing::warn!(
          session_key = %session.key,
          run_id = %config.attribution.run_id,
          "produced sink poisoned; error-path append will be skipped"
        ),
      }
      // 带 error 文本：max_iterations 等错误在 message 中携带「N > M」
      // 轮次，失败日志单条即可读到耗尽点，无需逐行回数 turn start。
      // run_id / error_code / error 在此，turn / last_phase /
      // 工具计数 / elapsed 由 log_turn_finish 的同回合告警补齐。
      tracing::warn!(
        session_key = %session.key,
        run_id = %config.attribution.run_id,
        error_code = %err.code(),
        error = %err,
        "agent run failed"
      );
      Err(err)
    }
  }
}
/// 无新 prompt 续跑：沿用会话当前转录继续推进循环。
///
/// 前置校验与错误语义同 [`run_agent_loop`]（等价于 `input` 为空的调用）。
pub async fn run_agent_loop_continue(
  deps: &LoopDeps,
  session: &Session,
  config: &LoopConfig,
  emitter: Arc<dyn AgentEmitter>,
) -> RiboResult<LoopReport> {
  run_agent_loop(deps, session, Vec::new(), config, emitter).await
}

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
async fn run_loop(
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
      if let Some(sink) = &config.checkpoint {
        let threshold_reached = checkpoint_turns >= sink.policy.max_turns
          || (sink.policy.max_bytes > 0
            && checkpoint_bytes >= sink.policy.max_bytes);
        if threshold_reached && !new_messages.is_empty() {
          match sink
            .persister
            .persist_partial(
              session_key,
              &config.attribution.run_id,
              new_messages,
            )
            .await
          {
            Ok(()) => {
              tracing::info!(
                session_key = %session_key,
                run_id = %config.attribution.run_id,
                messages = new_messages.len(),
                turns = checkpoint_turns,
                bytes = checkpoint_bytes,
                "run checkpoint partial written"
              );
            }
            Err(err) => {
              tracing::warn!(
                session_key = %session_key,
                run_id = %config.attribution.run_id,
                error_code = %err.code(),
                error = %err,
                "run checkpoint partial write failed; fallback dropped"
              );
            }
          }
          // 成败都清零：成功进入下一统计窗；失败放弃本次增量
          //（避免磁盘异常时每轮重试刷日志，回合收尾仍补齐增量）
          checkpoint_turns = 0;
          checkpoint_bytes = 0;
        }
      }

      turns += 1;
      enter_and_emit(&mut tracker, TurnPhase::BuildingRequest, turns, emitter);
      // 每轮开始留痕：日志可直接看到「第 N / max 轮」，失败时无需反推轮次。
      tracing::info!(
        session_key = %session_key,
        turn = turns,
        turns_limit = config.max_iterations,
        "agent loop turn start"
      );
      // 轮计数超限：已产出消息保留在转录（由入口收尾统一写回）
      if turns > config.max_iterations {
        enter_and_emit(&mut tracker, TurnPhase::FinalizingTurn, turns, emitter);
        // 补发终态事件：这是 run_loop 唯一不经 AgentEnd 收敛的错误路径，
        // 缺失会让 TUI 的 turn 永久停留在 InFlight（app.rs 靠 AgentEnd 复位 Idle）。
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
        return Err(max_iterations(turns, config.max_iterations));
      }

      // 预算熔断：轮首查会话账本累计，语义与 max_iterations 一致——
      // 已产出消息保留在转录（入口收尾写回），可续跑。这里用本轮请求
      // 目标模型（deps.model）作单模型维度检查键；后续模型路由切换
      // 落地后由路由解析的实际模型替换该取值，检查语义不变。
      if !config.budget.is_unlimited() {
        let snapshot = config.usage.snapshot();
        if let Some(breach) =
          config.budget.check(&snapshot, deps.model.as_str())
        {
          tracing::warn!(
            session_key = %session_key,
            detail = %breach.detail,
            "budget fused at turn start"
          );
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
          log_turn_finish(
            &tracker.finish(),
            session_key,
            &config.attribution.run_id,
            None,
          );
          return Err(budget_exceeded(session_key, breach.detail));
        }
      }

      if turns > 1 {
        emitter.emit(AgentEvent::TurnStart).await;
      }

      // 注入排队消息：逐条发射进入转录事件
      for message in pending.drain(..) {
        emitter
          .emit(AgentEvent::MessageStart {
            message: message.clone(),
          })
          .await;
        emitter
          .emit(AgentEvent::MessageEnd {
            message: message.clone(),
          })
          .await;
        checkpoint_bytes += estimate_message_bytes(&message);
        context.messages.push(message.clone());
        new_messages.push(message.clone());
      }

      // 反思阶段：连续失败批次或接近迭代上限时，在下一轮 LLM 调用前
      // 插入一次结构化反思；诊断与修订计划与普通助手消息同路径落库。
      if should_reflect(
        config,
        turns,
        consecutive_failed_batches,
        had_failed_batch_in_turn,
        reflections,
      ) {
        // 读取当前请求上下文（含本回合已产出但尚未写回转录的计划消息）
        let goal = latest_plan_goal(&context.messages);
        match reflect_phase(session, deps, context, config, goal.as_deref())
          .await
        {
          Ok(ReflectionOutcome::Reflected(out)) => {
            let out = *out;
            config.usage.record_assistant(&out.usage, &out.model);
            for message in [Some(out.diagnosis), out.revised_plan]
              .into_iter()
              .flatten()
            {
              emitter
                .emit(AgentEvent::MessageStart {
                  message: message.clone(),
                })
                .await;
              emitter
                .emit(AgentEvent::MessageEnd {
                  message: message.clone(),
                })
                .await;
              checkpoint_bytes += estimate_message_bytes(&message);
              context.messages.push(message.clone());
              new_messages.push(message);
            }
            reflections += 1;
            tracing::info!(
              session_key = %session_key,
              run_id = %config.attribution.run_id,
              reflections,
              "reflection phase completed"
            );
          }
          Ok(ReflectionOutcome::Skipped | ReflectionOutcome::Failed) => {}
          Err(err) => {
            // 取消经 Err 透传：与规划取消同出口，发生在 AgentStart
            // 之后、循环终态之前，补发 Aborted 让 TUI / webhook 收敛。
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
            return Err(err);
          }
        }
      }

      // 回合内压缩判定（3.7）：首次 build 只发生在 run 入口，工具循环
      // 期间的上下文增长（工具结果、steering 注入、反思产物）完全不走
      // 压缩判定。每次请求装配前以「session 快照 + 完整回合缓冲」重建
      // 上下文——session 收尾前不含本回合消息（缓冲在 run 收尾统一写
      // 回），合并后视图完整且无重复；压缩可能改写消息序列并重建
      // system prompt。首轮跳过：入口 build 刚完成、缓冲尚无新增。
      if turns > 1 {
        match deps
          .context_provider
          .build(session, new_messages.clone())
          .await
        {
          Ok(rebuilt) => {
            // 压缩事件随重建点发射：摘要成功 / 失败各留痕一次，
            // 冷却与滞回复用不发射（与入口 build 同口径）。
            if rebuilt.compaction_triggered {
              tracing::info!(
                session_key = %session_key,
                turn = turns,
                "compaction succeeded mid-turn; emitting completion event"
              );
              emitter.emit(AgentEvent::Compaction { failed: false }).await;
            } else if rebuilt.compaction_failed {
              tracing::warn!(
                session_key = %session_key,
                turn = turns,
                "compaction failed mid-turn; emitting failure event"
              );
              emitter.emit(AgentEvent::Compaction { failed: true }).await;
            }
            *context = rebuilt;
          }
          Err(err) => {
            // 重建失败不中止会话：保留上一轮视图继续（压缩判定失败的
            // 损失小于丢弃进行中的回合），详情留痕。
            tracing::warn!(
              session_key = %session_key,
              turn = turns,
              error = %err,
              "mid-turn context rebuild failed; keeping previous view"
            );
          }
        }
      }

      enter_and_emit(
        &mut tracker,
        TurnPhase::StreamingResponse,
        turns,
        emitter,
      );
      // 请求发出前按本轮最终请求视图更新当前使用量估算：此时排队注入消息、
      // 反思诊断与修订计划都已并入 context.messages；总量/已压缩量保持
      // build 时的压缩装配口径不变。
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
fn record_tool_notes(session: &Session, results: &[ToolResultMessage]) {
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
fn drain_steering(config: &LoopConfig) -> Vec<Message> {
  config
    .steering
    .lock()
    .expect("steering queue lock poisoned")
    .try_drain()
}

/// 估算单条消息的落盘字节量（JSON 序列化长度，与 JSONL 记录口径一致）。
///
/// 序列化失败按 0 计（不影响触发判定；单条序列化成本与消息本身成正比，
/// 全回合总成本等于一次完整落盘的序列化开销，可忽略）。
fn estimate_message_bytes(message: &Message) -> usize {
  serde_json::to_string(message)
    .map(|serialized| serialized.len())
    .unwrap_or(0)
}

/// 排空 follow-up 队列。
fn drain_follow_up(config: &LoopConfig) -> Vec<Message> {
  config
    .follow_up
    .lock()
    .expect("follow-up queue lock poisoned")
    .try_drain()
}

/// 进入阶段并发布快照；阶段未变化时静默返回。
fn enter_and_emit(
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
/// 与 JSONL 消息记录、Harness 补写日志共用同一 ID，单条日志即可
/// 关联「哪次回合、哪个阶段、多少产出」。
fn log_turn_finish(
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
fn collect_tool_calls(assistant: &AssistantMessage) -> Vec<ToolCall> {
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
async fn stream_assistant_response(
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
fn terminal_error_message(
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
async fn execute_tool_batch(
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

/// 发射 `ToolExecutionEnd`：错误折叠为含错误文本的结果载荷。
///
/// 熔断拒绝（`tool.rate_limited`）的载荷为「工具不可用」友好提示——
/// 事件是 UI 渲染给最终用户的主要来源，提示文案不得携带原始错误栈与内部细节。
async fn emit_tool_end(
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
struct CtxIdentity {
  session_key: Option<String>,
  actor: Option<String>,
  run_id: Option<String>,
  request_id: Option<String>,
  /// 审批通道（交互形态装配时注入；`None` = 非交互 fail-closed）。
  approval: Option<Arc<dyn ra_tools::approval::ApprovalChannel>>,
}

impl CtxIdentity {
  fn from_attribution(attribution: &RunAttribution) -> Self {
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
async fn execute_one_tool_inner(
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
async fn fail_tool_calls_from_truncation(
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
fn fold_tool_result(item: &FinalizedToolCall) -> ToolResultMessage {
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
fn fold_tool_error(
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
fn user_facing_tool_error_text(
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

#[cfg(test)]
mod tests {
  use std::sync::{Arc, Mutex};

  use ra_core::message::{StopReason, Usage, UserContent};
  use ra_provider::{
    adapters::mock::{MockProvider, MockStep},
    context::Context as ProviderContext,
    ids::ModelId,
  };
  use ra_tools::types::ToolExecutionMode;

  use super::*;
  use crate::{
    adapter::ToolManagerAdapter,
    emit::CollectorEmitter,
    error::{
      BUDGET_EXCEEDED, CONTEXT_BUILD_ERROR, MAX_ITERATIONS,
      REPEATED_TRUNCATION, SESSION_BUSY,
    },
    test_support::*,
    traits::{
      ContextProvider, PassthroughContextProvider, RunPersister,
      user_text_message,
    },
    turn_state::TurnProgress,
    types::{CheckpointPolicy, CheckpointSink},
    usage::{BudgetConfig, ToolUsage},
  };
  use ra_tools::manager::ToolManager;

  /// checkpoint 桩：记录 persist_partial 调用（run_id + 传入条数），
  /// 可注入失败以覆盖写盘异常分支。
  #[derive(Default)]
  struct RecordingPersister {
    calls: std::sync::Mutex<Vec<PartialCall>>,
    fail: bool,
  }

  struct PartialCall {
    run_id: String,
    message_count: usize,
  }

  impl Clone for PartialCall {
    fn clone(&self) -> Self {
      Self {
        run_id: self.run_id.clone(),
        message_count: self.message_count,
      }
    }
  }

  impl RecordingPersister {
    fn failing() -> Self {
      Self {
        calls: std::sync::Mutex::new(Vec::new()),
        fail: true,
      }
    }

    fn snapshot(&self) -> Vec<PartialCall> {
      self.calls.lock().expect("桩锁有效").clone()
    }
  }

  #[async_trait::async_trait]
  impl RunPersister for RecordingPersister {
    async fn persist_partial(
      &self,
      _session_key: &str,
      run_id: &str,
      messages: &[Message],
    ) -> RiboResult<()> {
      if self.fail {
        return Err(context_build_error("s1", "injected checkpoint failure"));
      }
      self.calls.lock().expect("桩锁有效").push(PartialCall {
        run_id: run_id.to_string(),
        message_count: messages.len(),
      });
      Ok(())
    }
  }

  /// 一次循环测试的运行环境。
  struct TestRun {
    /// 会话（工具桩持有同一条 Arc 以支持 Steer / CancelRoot 行为）。
    session: Arc<Session>,
    /// 循环配置。
    config: LoopConfig,
    /// 事件收集器。
    collector: Arc<CollectorEmitter>,
    /// 循环依赖。
    deps: LoopDeps,
    /// 工具桩句柄（调用记录断言用）。
    tools: Arc<MockTools>,
    /// mock 提供方句柄（LLM 调用次数断言用）。
    provider: Arc<MockProvider>,
  }

  /// 建立运行环境；`tools_builder` 可定制工具桩，`tune` 可调整循环配置。
  ///
  /// 工具桩构造时统一拿到会话句柄（Steer / CancelRoot 行为的注入点）。
  fn test_run_tuned(
    steps: Vec<MockStep>,
    tools_builder: impl FnOnce(Arc<Session>) -> MockTools,
    tune: impl FnOnce(LoopConfig) -> LoopConfig,
  ) -> TestRun {
    let session = Arc::new(Session::new("s1"));
    let config = tune(LoopConfig::for_session(&session));
    let collector = Arc::new(CollectorEmitter::new());
    let (gateway, provider) = mock_gateway_with_recorder(steps);
    let tools = Arc::new(tools_builder(session.clone()));
    let deps = make_deps(gateway, tools.clone());
    TestRun {
      session,
      config,
      collector,
      deps,
      tools,
      provider,
    }
  }

  /// 建立默认配置的运行环境（全部调用走指定默认行为）。
  fn test_run(steps: Vec<MockStep>, default_behavior: ToolBehavior) -> TestRun {
    test_run_tuned(
      steps,
      |session| MockTools::new(default_behavior).with_session(session),
      |config| config,
    )
  }

  /// 建立禁用网关重试的运行环境：建流失败直接上抛，不被后续脚本步骤掩盖。
  fn test_run_no_retry(
    steps: Vec<MockStep>,
    default_behavior: ToolBehavior,
  ) -> TestRun {
    let session = Arc::new(Session::new("s1"));
    let config = LoopConfig::for_session(&session);
    let collector = Arc::new(CollectorEmitter::new());
    let (gateway, provider) = mock_gateway_no_retry(steps);
    let tools =
      Arc::new(MockTools::new(default_behavior).with_session(session.clone()));
    let deps = make_deps(gateway, tools.clone());
    TestRun {
      session,
      config,
      collector,
      deps,
      tools,
      provider,
    }
  }

  /// 驱动一次循环（收集器已在环境中挂载）。
  async fn drive(run: &TestRun, input: Vec<Message>) -> RiboResult<LoopReport> {
    let emitter: Arc<dyn AgentEmitter> = run.collector.clone();
    run_agent_loop(&run.deps, &run.session, input, &run.config, emitter).await
  }

  /// 单条用户文本输入。
  fn input() -> Vec<Message> {
    vec![user_text_message("hi")]
  }

  /// 构造单工具调用的助手消息步骤（echo 工具）。
  fn tool_use_step(call_id: &str) -> MockStep {
    complete_step(
      StopReason::ToolUse,
      assistant_with_tool_calls(vec![tool_call(
        call_id,
        "echo",
        serde_json::json!({ "text": "hi" }),
      )]),
    )
  }

  /// 取 User 消息的文本载荷（断言辅助）。
  fn user_text(message: &Message) -> String {
    match message {
      Message::User(user) => match &user.content {
        UserContent::Text(text) => text.clone(),
        other => panic!("应为纯文本内容，实际 {other:?}"),
      },
      other => panic!("应为 User 消息，实际 {other:?}"),
    }
  }

  /// 取新增消息中下标为 index 的工具结果。
  fn tool_result_at(messages: &[Message], index: usize) -> &ToolResultMessage {
    let Message::ToolResult(result) = &messages[index] else {
      panic!("第 {index} 条应为工具结果消息");
    };
    result
  }

  // 场景：重入拒绝——running CAS 快速路径。
  // 预期：running 已置位时返回 agent.session_busy，不进入循环（无事件发射）。
  #[tokio::test]
  async fn reentry_rejected_by_cas_gate() {
    let session = Arc::new(Session::new("s1"));
    let collector = Arc::new(CollectorEmitter::new());
    let (gateway, provider) = mock_gateway_with_recorder(vec![complete_step(
      StopReason::Stop,
      text_assistant("x"),
    )]);
    let deps = make_deps(gateway, Arc::new(MockTools::new(ToolBehavior::Ok)));
    let config = LoopConfig::for_session(&session);
    session
      .running
      .store(true, std::sync::atomic::Ordering::Release);

    let emitter: Arc<dyn AgentEmitter> = collector.clone();
    let err = run_agent_loop(&deps, &session, input(), &config, emitter)
      .await
      .expect_err("重入应被拒绝");

    assert_eq!(err.code(), SESSION_BUSY);
    assert!(collector.snapshot().is_empty(), "拒绝路径不应发射任何事件");
    assert_eq!(provider.record().len(), 0, "拒绝路径不应发起 LLM 调用");
  }

  // 场景：重入拒绝——run_lock 探测兜底分支（CAS 与锁之间的竞态窗口）。
  // 预期：CAS 通过但锁被占用时返回 session_busy，且 running 复位为 false。
  #[tokio::test]
  async fn reentry_rejected_by_run_lock_probe() {
    let session = Arc::new(Session::new("s1"));
    let collector = Arc::new(CollectorEmitter::new());
    let (gateway, _provider) = mock_gateway_with_recorder(vec![complete_step(
      StopReason::Stop,
      text_assistant("x"),
    )]);
    let deps = make_deps(gateway, Arc::new(MockTools::new(ToolBehavior::Ok)));
    let config = LoopConfig::for_session(&session);

    // 强制构造「CAS 可通过但锁被占用」的窗口：持有锁并复位运行标志
    let guard = session.run_lock.try_lock().expect("初始应可锁定");
    session
      .running
      .store(false, std::sync::atomic::Ordering::Release);

    let emitter: Arc<dyn AgentEmitter> = collector.clone();
    let err = run_agent_loop(&deps, &session, input(), &config, emitter)
      .await
      .expect_err("锁被占用应拒绝重入");

    assert_eq!(err.code(), SESSION_BUSY);
    assert!(!session.is_running(), "探测失败必须复位运行标志");
    assert!(collector.snapshot().is_empty());
    drop(guard);
  }

  // 场景：上下文构建失败的复位不变式。
  // 预期：build 返回 Err 时错误透传，running 复位为 false（不会话卡死）。
  #[tokio::test]
  async fn context_build_failure_resets_running() {
    struct FailingContextProvider;

    #[async_trait::async_trait]
    impl ContextProvider for FailingContextProvider {
      async fn build(
        &self,
        _session: &Session,
        _input: Vec<Message>,
      ) -> RiboResult<AgentContext> {
        Err(context_build_error("s1", "injected failure"))
      }
    }

    let session = Arc::new(Session::new("s1"));
    let collector = Arc::new(CollectorEmitter::new());
    let deps = LoopDeps {
      gateway: mock_gateway(Vec::new()),
      model: ModelId::parse("mock-model").expect("mock 模型 ID 合法"),
      tools: Arc::new(MockTools::new(ToolBehavior::Ok)),
      context_provider: Arc::new(FailingContextProvider),
    };
    let config = LoopConfig::for_session(&session);

    let emitter: Arc<dyn AgentEmitter> = collector.clone();
    let err = run_agent_loop(&deps, &session, input(), &config, emitter)
      .await
      .expect_err("构建失败应上抛");

    assert_eq!(err.code(), CONTEXT_BUILD_ERROR);
    assert!(!session.is_running(), "失败路径必须复位运行标志");
    assert!(
      collector.snapshot().is_empty(),
      "构建失败发生在起始事件之前"
    );
  }

  // 场景：空 input 且转录为空（续跑前置不满足）。
  // 预期：返回 agent.context_build_error，运行标志复位，无事件发射。
  #[tokio::test]
  async fn empty_input_with_empty_transcript_is_rejected() {
    let run = test_run(
      vec![complete_step(StopReason::Stop, text_assistant("x"))],
      ToolBehavior::Ok,
    );

    let err = drive(&run, Vec::new()).await.expect_err("空转录不可续跑");

    assert_eq!(err.code(), CONTEXT_BUILD_ERROR);
    assert!(!run.session.is_running());
    assert!(run.collector.snapshot().is_empty());
    assert_eq!(run.provider.record().len(), 0);
  }

  // 场景：空 input 且转录尾条为助手消息（provider 将拒绝续跑请求）。
  // 预期：同样返回 agent.context_build_error。
  #[tokio::test]
  async fn empty_input_ending_with_assistant_is_rejected() {
    let run = test_run(
      vec![complete_step(StopReason::Stop, text_assistant("x"))],
      ToolBehavior::Ok,
    );
    run
      .session
      .append_messages(&[Message::from(text_assistant("done"))]);

    let err = drive(&run, Vec::new())
      .await
      .expect_err("尾条为助手不可续跑");

    assert_eq!(err.code(), CONTEXT_BUILD_ERROR);
    assert!(!run.session.is_running());
    assert_eq!(run.provider.record().len(), 0);
  }

  // 场景：单轮正常完成的事件序与转录写回。
  // 预期：事件为 agent_start → turn_start → 消息序 → turn_end → agent_end；
  // 转录与 new_messages 完全一致；恰好一个终态事件；运行标志复位。
  #[tokio::test]
  async fn single_turn_completes_with_event_sequence() {
    let run = test_run(
      vec![complete_step(StopReason::Stop, text_assistant("reply"))],
      ToolBehavior::Ok,
    );

    let report = drive(&run, input()).await.expect("正常完成");

    assert_eq!(report.outcome, LoopOutcome::Completed);
    assert_eq!(report.new_messages.len(), 2);
    assert_eq!(run.session.snapshot(), report.new_messages);
    assert!(!run.session.is_running());
    assert!(
      run
        .config
        .attribution
        .produced
        .lock()
        .expect("归集器锁有效")
        .is_empty(),
      "成功路径不填充产出归集器（调用方直接消费返回值）"
    );

    // 事件序：Complete 步骤只有 Start+Done，无 MessageUpdate。
    // 状态事件与生命周期事件同流共存，此处只断言生命周期序。
    assert_eq!(
      run.collector.lifecycle_tags(),
      vec![
        "agent_start",
        "turn_start",
        "message_start",
        "message_end",
        "message_start",
        "message_end",
        "turn_end",
        "agent_end",
      ]
    );
    let events = run.collector.snapshot();
    assert!(events.last().expect("至少一个事件").is_terminal());
    assert_eq!(
      events.iter().filter(|event| event.is_terminal()).count(),
      1,
      "恰好一个终态事件"
    );
  }

  // 场景：max_iterations 超限。
  // 预期：第二轮前返回 agent.max_iterations；已产出消息（助手 + 工具结果）
  // 写回转录；运行标志复位；只发生一次 LLM 调用；补发 agent_end 终态事件
  //（否则 TUI turn 永久停留 InFlight）。
  #[tokio::test]
  async fn max_iterations_returns_error_and_writes_back() {
    let run = test_run_tuned(
      vec![tool_use_step("c1")],
      |session| MockTools::new(ToolBehavior::Ok).with_session(session),
      |config| config.with_max_iterations(1),
    );

    let err = drive(&run, input()).await.expect_err("应超限");

    assert_eq!(err.code(), MAX_ITERATIONS);
    assert_eq!(
      run.provider.record().len(),
      1,
      "超限发生在第二次 LLM 调用之前"
    );
    assert!(!run.session.is_running());

    // 错误路径也写回转录：输入 + 助手 + 工具结果
    let snapshot = run.session.snapshot();
    assert_eq!(snapshot.len(), 3);
    assert!(matches!(&snapshot[1], Message::Assistant(_)));
    let result = tool_result_at(&snapshot, 2);
    assert_eq!(result.tool_call_id, "c1");
    assert!(!result.is_error);

    // 失败路径填充产出归集器：调用方据此补写
    assert_eq!(
      run
        .config
        .attribution
        .produced
        .lock()
        .expect("归集器锁有效")
        .len(),
      3,
      "失败路径应把全部产出移入归集器"
    );

    // 错误路径仍补发 agent_end：恰好一个终态事件，且为末事件
    let tags = run.collector.tags();
    assert_eq!(tags.last().copied(), Some("agent_end"));
    assert_eq!(
      run
        .collector
        .snapshot()
        .iter()
        .filter(|event| event.is_terminal())
        .count(),
      1,
      "仅一个终态事件"
    );

    // 终态事件携带失败语义：轮次超限的 outcome 为 failed，
    // webhook / headless JSON 消费者据此不把失败当成成功。
    let outcome =
      run
        .collector
        .snapshot()
        .iter()
        .rev()
        .find_map(|event| match event {
          AgentEvent::AgentEnd { outcome, .. } => Some(*outcome),
          _ => None,
        });
    assert_eq!(outcome, Some(LoopOutcome::Failed));
  }

  // 场景：截断失败不变式——Length 且带工具调用时全部原位失败。
  // 预期：工具不执行（calls 为空）；回灌 is_error=true；循环续跑至 Completed。
  #[tokio::test]
  async fn truncated_tool_calls_fail_in_place_without_execution() {
    let run = test_run(
      vec![
        complete_step(
          StopReason::Length,
          truncated_assistant_with_tool_calls(vec![tool_call(
            "c1",
            "echo",
            serde_json::json!({ "text": "hi" }),
          )]),
        ),
        complete_step(StopReason::Stop, text_assistant("recovered")),
      ],
      ToolBehavior::Ok,
    );

    let report = drive(&run, input()).await.expect("应正常收敛");

    assert_eq!(report.outcome, LoopOutcome::Completed);
    assert_eq!(run.provider.record().len(), 2);
    assert!(run.tools.calls().is_empty(), "截断路径不得执行任何工具");

    let result = tool_result_at(&report.new_messages, 2);
    assert!(result.is_error);
    assert!(
      matches!(&result.content[0], Content::Text(t) if t.content.contains("truncated")),
      "截断原因应进入回灌文本"
    );
  }

  // 场景：工具轮完整事件序与转录推进。
  // 预期：工具 start/end 紧随助手消息，回灌消息事件在 turn_end 之前，
  // 第二轮 turn_start 后收敛；转录与 new_messages 一致。
  #[tokio::test]
  async fn tool_round_event_sequence_and_transcript() {
    let run = test_run(
      vec![
        tool_use_step("c1"),
        complete_step(StopReason::Stop, text_assistant("done")),
      ],
      ToolBehavior::Ok,
    );

    let report = drive(&run, input()).await.expect("正常收敛");

    assert_eq!(report.outcome, LoopOutcome::Completed);
    assert_eq!(run.provider.record().len(), 2);
    assert_eq!(report.new_messages.len(), 4);
    assert_eq!(run.session.snapshot(), report.new_messages);

    let result = tool_result_at(&report.new_messages, 2);
    assert_eq!(result.tool_call_id, "c1");
    assert!(!result.is_error);

    // 状态事件与生命周期事件同流共存，此处只断言生命周期序。
    assert_eq!(
      run.collector.lifecycle_tags(),
      vec![
        "agent_start",
        "turn_start",
        "message_start",
        "message_end",
        "message_start",
        "message_end",
        "tool_execution_start",
        "tool_execution_end",
        "message_start",
        "message_end",
        "turn_end",
        "turn_start",
        "message_start",
        "message_end",
        "turn_end",
        "agent_end",
      ]
    );
  }

  // 场景：工具业务失败回灌（错误回灌路径）。
  // 预期：is_error=true 回灌、循环继续（第二次 LLM 调用）、最终 Completed。
  #[tokio::test]
  async fn tool_error_backfills_and_continues() {
    let run = test_run(
      vec![
        tool_use_step("c1"),
        complete_step(StopReason::Stop, text_assistant("self-corrected")),
      ],
      ToolBehavior::Err("injected failure"),
    );

    let report = drive(&run, input()).await.expect("错误应回灌而非上抛");

    assert_eq!(report.outcome, LoopOutcome::Completed);
    assert_eq!(run.provider.record().len(), 2, "失败后循环应继续");

    let result = tool_result_at(&report.new_messages, 2);
    assert!(result.is_error);
    assert!(
      matches!(&result.content[0], Content::Text(t) if t.content.contains("injected failure")),
      "错误文本应进入回灌内容"
    );
  }

  // 场景：tool.cancelled 批量终止。
  // 预期：terminated 置位 → 内层退出 → follow-up 为空 → outcome 为
  // Completed（取消标志不再被检查）；只调用一次 LLM；回灌 is_error=true。
  #[tokio::test]
  async fn tool_cancelled_terminates_batch_and_completes() {
    let run = test_run(vec![tool_use_step("c1")], ToolBehavior::Cancel);

    let report = drive(&run, input()).await.expect("取消走回灌路径");

    assert_eq!(
      report.outcome,
      LoopOutcome::Completed,
      "取消标志在批量终止后不再被检查"
    );
    assert_eq!(run.provider.record().len(), 1);

    let result = tool_result_at(&report.new_messages, 2);
    assert!(result.is_error);
  }

  // 场景：terminate 结果终结循环（"exit 工具"语义）。
  // 预期：同批量终止路径——Completed、单次 LLM 调用、回灌非错误。
  #[tokio::test]
  async fn terminate_result_ends_loop_as_completed() {
    let run = test_run(vec![tool_use_step("c1")], ToolBehavior::Terminate);

    let report = drive(&run, input()).await.expect("terminate 应正常收敛");

    assert_eq!(report.outcome, LoopOutcome::Completed);
    assert_eq!(run.provider.record().len(), 1);

    let result = tool_result_at(&report.new_messages, 2);
    assert!(!result.is_error);
  }

  // 场景：并行批内工具 panic 被看护层折叠。
  // 预期：折叠为 is_error=true 回灌，循环继续至 Completed（不 panic 整个循环）。
  #[tokio::test]
  async fn parallel_tool_panic_folds_into_error_backfill() {
    let run = test_run(
      vec![
        tool_use_step("c1"),
        complete_step(StopReason::Stop, text_assistant("recovered")),
      ],
      ToolBehavior::Panic,
    );

    let report = drive(&run, input()).await.expect("panic 应被折叠");

    assert_eq!(report.outcome, LoopOutcome::Completed);
    assert_eq!(run.provider.record().len(), 2);

    let result = tool_result_at(&report.new_messages, 2);
    assert!(result.is_error);
    assert!(
      matches!(&result.content[0], Content::Text(t) if t.content.contains("panicked")),
      "panic 折叠文本应进入回灌内容"
    );
  }

  // 场景：全并行批的事件完成序与回灌源序解耦。
  // 预期：End 事件按完成序（5ms 的 c2 先于 50ms 的 c1），
  // 回灌消息仍按源顺序（c1 在前），随后一轮收敛 Completed。
  #[tokio::test]
  async fn parallel_batch_decouples_completion_and_source_order() {
    let run = test_run_tuned(
      vec![
        complete_step(
          StopReason::ToolUse,
          assistant_with_tool_calls(vec![
            tool_call("c1", "echo", serde_json::json!({})),
            tool_call("c2", "echo", serde_json::json!({})),
          ]),
        ),
        complete_step(StopReason::Stop, text_assistant("done")),
      ],
      // 按调用 ID 指定差异化睡眠：c1 慢、c2 快
      |session| {
        MockTools::new(ToolBehavior::Ok)
          .with_session(session)
          .with_call_behavior("c1", ToolBehavior::Sleep(50))
          .with_call_behavior("c2", ToolBehavior::Sleep(5))
      },
      |config| config,
    );

    let report = drive(&run, input()).await.expect("正常收敛");

    assert_eq!(report.outcome, LoopOutcome::Completed);

    // 完成序：c2（5ms）先于 c1（50ms）结束
    let ends: Vec<String> = run
      .collector
      .snapshot()
      .iter()
      .filter_map(|event| match event {
        AgentEvent::ToolExecutionEnd { tool_call_id, .. } => {
          Some(tool_call_id.clone())
        }
        _ => None,
      })
      .collect();
    assert_eq!(ends, vec!["c2", "c1"], "End 事件按完成序发射");

    // 回灌按源顺序
    let first = tool_result_at(&report.new_messages, 2);
    let second = tool_result_at(&report.new_messages, 3);
    assert_eq!(first.tool_call_id, "c1");
    assert_eq!(second.tool_call_id, "c2");
  }

  // 场景：批内含 Sequential 工具时整批顺序执行。
  // 预期：事件严格按 start→end→start→end 交替（慢工具执行期间不启动后续）。
  #[tokio::test]
  async fn sequential_mode_runs_batch_in_order() {
    let run = test_run_tuned(
      vec![
        complete_step(
          StopReason::ToolUse,
          assistant_with_tool_calls(vec![
            tool_call("c1", "echo", serde_json::json!({})),
            tool_call("c2", "ordered", serde_json::json!({})),
          ]),
        ),
        complete_step(StopReason::Stop, text_assistant("done")),
      ],
      // "ordered" 声明为 Sequential → 整批降级为顺序执行
      |session| {
        MockTools::new(ToolBehavior::Ok)
          .with_session(session)
          .with_mode("ordered", ToolExecutionMode::Sequential)
          .with_call_behavior("c1", ToolBehavior::Sleep(50))
          .with_call_behavior("c2", ToolBehavior::Sleep(5))
      },
      |config| config,
    );

    let report = drive(&run, input()).await.expect("正常收敛");

    assert_eq!(report.outcome, LoopOutcome::Completed);

    let tool_events: Vec<(&str, String)> = run
      .collector
      .snapshot()
      .iter()
      .filter_map(|event| match event {
        AgentEvent::ToolExecutionStart { tool_call_id, .. } => {
          Some(("start", tool_call_id.clone()))
        }
        AgentEvent::ToolExecutionEnd { tool_call_id, .. } => {
          Some(("end", tool_call_id.clone()))
        }
        _ => None,
      })
      .collect();
    assert_eq!(
      tool_events,
      vec![
        ("start", "c1".to_string()),
        ("end", "c1".to_string()),
        ("start", "c2".to_string()),
        ("end", "c2".to_string()),
      ],
      "顺序批内 start/end 严格交替"
    );
  }

  // 场景：顺序批内 after 钩子 EarlyStop（ctx 批量终止标志置位等价模拟）。
  // 预期：首个调用正常完成并回灌；剩余调用不发射（无 start 事件），
  // 以 is_error 占位回灌（tool.denied）；循环继续收敛 Completed。
  #[tokio::test]
  async fn after_hook_early_stop_halts_batch() {
    let run = test_run_tuned(
      vec![
        complete_step(
          StopReason::ToolUse,
          assistant_with_tool_calls(vec![
            tool_call("c1", "seq", serde_json::json!({})),
            tool_call("c2", "seq", serde_json::json!({})),
            tool_call("c3", "seq", serde_json::json!({})),
          ]),
        ),
        complete_step(StopReason::Stop, text_assistant("done")),
      ],
      |session| {
        MockTools::new(ToolBehavior::Ok)
          .with_session(session)
          .with_mode("seq", ToolExecutionMode::Sequential)
          .with_call_behavior("c1", ToolBehavior::HaltBatch)
      },
      |config| config,
    );

    let report = drive(&run, input()).await.expect("正常收敛");

    assert_eq!(report.outcome, LoopOutcome::Completed);
    assert_eq!(run.provider.record().len(), 2, "循环应继续收敛");

    // 只有 c1 真正执行；c2 / c3 未发射
    let executed: Vec<String> =
      run.tools.calls().iter().map(|c| c.id.clone()).collect();
    assert_eq!(executed, vec!["c1"], "EarlyStop 后剩余调用不得执行");

    // 事件：c1 有 start+end，c2 / c3 只有 end（is_error 占位）
    let events = run.collector.snapshot();
    let starts: Vec<&str> = events
      .iter()
      .filter_map(|e| match e {
        AgentEvent::ToolExecutionStart { tool_call_id, .. } => {
          Some(tool_call_id.as_str())
        }
        _ => None,
      })
      .collect();
    assert_eq!(starts, vec!["c1"]);

    // 回灌三条结果配对：c1 成功，c2 / c3 为 is_error
    let results: Vec<(String, bool)> = report
      .new_messages
      .iter()
      .filter_map(|m| match m {
        Message::ToolResult(r) => Some((r.tool_call_id.clone(), r.is_error)),
        _ => None,
      })
      .collect();
    assert_eq!(
      results,
      vec![
        ("c1".to_string(), false),
        ("c2".to_string(), true),
        ("c3".to_string(), true),
      ],
      "回灌按源顺序且剩余调用为 is_error 占位"
    );
  }

  // 场景：工具执行期间注入 steering（轮间排水语义）。
  // 预期：下一轮 LLM 前注入——第二次请求上下文包含注入消息；注入消息的
  // 进入转录事件位于第一轮 turn_end 之后；最终 Completed 且转录含注入。
  #[tokio::test]
  async fn steering_queued_during_tools_is_injected_next_turn() {
    // 捕获第二次 LLM 请求的完整消息列表（首个 Complete 步骤不含捕获闭包）
    let captured: Arc<Mutex<Vec<Vec<Message>>>> =
      Arc::new(Mutex::new(Vec::new()));
    let recorder = captured.clone();
    let run = test_run(
      vec![
        tool_use_step("c1"),
        complete_with(move |ctx: &ProviderContext| {
          recorder
            .lock()
            .expect("捕获锁有效")
            .push(ctx.message.clone());
          (StopReason::Stop, text_assistant("after-inject"))
        }),
      ],
      ToolBehavior::Steer,
    );

    let report = drive(&run, input()).await.expect("正常收敛");

    assert_eq!(report.outcome, LoopOutcome::Completed);
    assert_eq!(run.provider.record().len(), 2);

    // 第二次请求上下文：输入 + 助手1 + 工具结果 + 注入 = 4 条，末条为注入
    let snapshots = captured.lock().expect("捕获锁有效").clone();
    assert_eq!(snapshots.len(), 1, "捕获闭包仅挂在第二次调用上");
    assert_eq!(snapshots[0].len(), 4);
    assert_eq!(user_text(&snapshots[0][3]), "inject");

    // 注入消息进入新增转录
    assert!(
      report
        .new_messages
        .iter()
        .any(|m| matches!(m, Message::User(u) if matches!(&u.content, UserContent::Text(t) if t == "inject"))),
      "注入消息应进入新增消息"
    );

    // 注入的 message_start 位于第一轮 turn_end 之后
    let events = run.collector.snapshot();
    let inject_index = events
      .iter()
      .position(|event| {
        matches!(
          event,
          AgentEvent::MessageStart { message: Message::User(u) }
            if matches!(&u.content, UserContent::Text(t) if t == "inject")
        )
      })
      .expect("注入消息应有进入转录事件");
    let turn_end_index = events
      .iter()
      .position(|event| matches!(event, AgentEvent::TurnEnd { .. }))
      .expect("应有 turn_end");
    assert!(inject_index > turn_end_index, "注入事件应在 turn_end 之后");
  }

  // 场景：工具执行期间触发会话取消根（无排队 steering）。
  // 预期：本轮结束后「取消且无待注入」→ Aborted；仅一次 LLM 调用。
  #[tokio::test]
  async fn cancel_root_during_tools_aborts_run() {
    let run = test_run(vec![tool_use_step("c1")], ToolBehavior::CancelRoot);

    let report = drive(&run, input()).await.expect("取消路径正常返回");

    assert_eq!(report.outcome, LoopOutcome::Aborted);
    assert_eq!(run.provider.record().len(), 1);
    assert!(run.config.signal.is_cancelled());
  }

  // 场景：先排水再取消——第一轮工具排队 steering，第二轮工具触发会话取消根。
  // 预期：排队的 steering 在取消检查前排水注入（到达第二次 LLM 请求、
  // 进入转录）；本轮批结束后「取消且无待注入」→ Aborted。
  #[tokio::test]
  async fn cancel_root_with_queued_steering_drains_before_abort() {
    let captured: Arc<Mutex<Vec<Vec<Message>>>> =
      Arc::new(Mutex::new(Vec::new()));
    let recorder = captured.clone();
    let run = test_run_tuned(
      vec![
        tool_use_step("c1"),
        complete_with(move |ctx: &ProviderContext| {
          recorder
            .lock()
            .expect("捕获锁有效")
            .push(ctx.message.clone());
          (
            StopReason::ToolUse,
            assistant_with_tool_calls(vec![tool_call(
              "c2",
              "echo",
              serde_json::json!({}),
            )]),
          )
        }),
      ],
      // c1 注入 steering（默认行为），c2 触发取消根
      |session| {
        MockTools::new(ToolBehavior::Steer)
          .with_session(session)
          .with_call_behavior("c2", ToolBehavior::CancelRoot)
      },
      |config| config,
    );

    let report = drive(&run, input()).await.expect("取消路径正常返回");

    assert_eq!(report.outcome, LoopOutcome::Aborted);
    assert_eq!(run.provider.record().len(), 2);
    assert!(run.config.signal.is_cancelled());

    // 第二次请求上下文含注入消息（输入 + 助手1 + 工具结果 + 注入）
    let snapshots = captured.lock().expect("捕获锁有效").clone();
    assert_eq!(snapshots.len(), 1, "捕获闭包仅挂在第二次调用上");
    assert_eq!(snapshots[0].len(), 4);
    assert_eq!(user_text(&snapshots[0][3]), "inject");

    // 注入消息进入新增消息（不滞留队列、不丢失）
    assert!(
      report
        .new_messages
        .iter()
        .any(|m| matches!(m, Message::User(u) if matches!(&u.content, UserContent::Text(t) if t == "inject"))),
      "注入消息应进入新增消息"
    );
  }

  // 场景：取消时仍有排队 steering——下一轮流建流被网关取消检查拒绝。
  // 预期：CANCELLED 建流失败折叠为 Aborted 终端消息（取消不是错误路径，
  // 循环以 Aborted 收敛；steering 在建流前已排水注入转录；
  // 网关层拒绝不触达提供方（record 仅 1 次）。
  #[tokio::test]
  async fn cancel_with_pending_steering_converges_aborted_not_failed() {
    let run = test_run_tuned(
      vec![complete_step(
        StopReason::ToolUse,
        assistant_with_tool_calls(vec![
          tool_call("c1", "echo", serde_json::json!({ "text": "hi" })),
          tool_call("c2", "echo", serde_json::json!({ "text": "hi" })),
        ]),
      )],
      |session| {
        MockTools::new(ToolBehavior::Ok)
          .with_session(session)
          .with_call_behavior("c1", ToolBehavior::Steer)
          .with_call_behavior("c2", ToolBehavior::CancelRoot)
      },
      |config| config,
    );

    let report = drive(&run, input()).await.expect("取消路径正常返回");

    // 批内 c1 注入 steering、c2 触发取消根 → 判定 B 因 steering 非空放行
    // → 下一轮流建流被网关取消检查拒绝 → 折叠为 Aborted（而非 Failed）
    assert_eq!(report.outcome, LoopOutcome::Aborted);
    assert_eq!(
      run.provider.record().len(),
      1,
      "第二次建流应在网关层被拒绝，不触达提供方"
    );
    assert!(run.config.signal.is_cancelled());

    // 终端消息为 Aborted 终止原因（而非 Error）
    let last = report.new_messages.last().expect("存在终端消息");
    let Message::Assistant(assistant) = last else {
      panic!("终端消息应为助手消息，实际 {last:?}")
    };
    assert_eq!(assistant.stop_reason, StopReason::Aborted);

    // steering 注入消息进入新增消息（在建流前已排水，不滞留队列）
    assert!(
      report
        .new_messages
        .iter()
        .any(|m| matches!(m, Message::User(u) if matches!(&u.content, UserContent::Text(t) if t == "inject"))),
      "steering 注入应先于取消建流进入转录"
    );
  }

  // 场景：流式内容事件转发与流内 Error 终结（StreamFail 脚本）。
  // 预期：内容事件发射 MessageUpdate；Error 事件折叠为终端消息
  // （stop_reason=Error 且携带错误文本）→ LoopOutcome::Failed，
  // 单次 LLM 调用、不执行工具。
  #[tokio::test]
  async fn stream_content_updates_and_error_event_converge_failed() {
    let events = vec![ProviderEvent::TextStart {
      index: 0,
      partial: Arc::new(text_assistant("partial")),
    }];
    let run = test_run(
      vec![MockStep::StreamFail {
        events,
        reason: StopReason::Error,
        code: Some(ra_provider::error::SERVER_ERROR),
      }],
      ToolBehavior::Ok,
    );

    let report = drive(&run, input()).await.expect("失败路径正常返回");

    assert_eq!(report.outcome, LoopOutcome::Failed);
    assert_eq!(run.provider.record().len(), 1);
    assert!(
      run.collector.tags().contains(&"message_update"),
      "内容事件应转发 MessageUpdate"
    );

    // 终端助手消息携带错误文本
    let last = report.new_messages.last().expect("存在终端消息");
    let Message::Assistant(assistant) = last else {
      panic!("终端消息应为助手消息，实际 {last:?}")
    };
    assert_eq!(assistant.stop_reason, StopReason::Error);
    let reason = assistant
      .error_message
      .as_deref()
      .expect("错误摘要应进入终端消息");
    assert!(reason.contains("模型服务暂时不可用"));
    assert!(!reason.contains("mock stream failed as scripted"));
  }

  // 场景：网关建流失败（非取消）折叠为 Error 终端消息。
  // 预期：建流 Err（SERVER_ERROR）→ Error 终端 → LoopOutcome::Failed，
  // 单次调用记录，不执行工具。禁用重试，避免脚本耗尽错误掩盖建流失败。
  #[tokio::test]
  async fn gateway_stream_failure_folds_to_error_terminal() {
    let run = test_run_no_retry(
      vec![MockStep::Fail(ra_provider::error::pre_stream(
        ra_provider::error::SERVER_ERROR,
        "upstream down",
      ))],
      ToolBehavior::Ok,
    );

    let report = drive(&run, input()).await.expect("失败路径正常返回");

    assert_eq!(report.outcome, LoopOutcome::Failed);
    assert_eq!(run.provider.record().len(), 1, "建流失败应只调用一次");

    let last = report.new_messages.last().expect("存在终端消息");
    let Message::Assistant(assistant) = last else {
      panic!("终端消息应为助手消息，实际 {last:?}")
    };
    assert_eq!(assistant.stop_reason, StopReason::Error);
    let reason = assistant
      .error_message
      .as_deref()
      .expect("错误摘要应进入终端消息");
    assert!(reason.contains("模型服务暂时不可用"), "实际文案：{reason}");
    assert!(!reason.contains("upstream down"));
    assert!(!reason.contains("no more mock responses queued"));
  }

  // 场景：九类内容事件全部转发为 MessageUpdate（快照直用，不自行拼接）。
  // 预期：Reasoning*/Text*/ToolCall* 各事件发射 message_update；
  // 脚本自动以 Done(Stop) 收敛 → Completed（partial 不含 ToolCall 块，
  // 不触发工具批）。
  #[tokio::test]
  async fn all_content_event_variants_forward_message_update() {
    let partial = || Arc::new(text_assistant("snapshot"));
    let events = vec![
      ProviderEvent::ReasoningStart {
        index: 0,
        partial: partial(),
      },
      ProviderEvent::ReasoningDelta {
        index: 0,
        delta: "think".to_string(),
        partial: partial(),
      },
      ProviderEvent::ReasoningEnd {
        index: 0,
        content: "think".to_string(),
        partial: partial(),
      },
      ProviderEvent::TextStart {
        index: 0,
        partial: partial(),
      },
      ProviderEvent::TextDelta {
        index: 0,
        delta: "text".to_string(),
        partial: partial(),
      },
      ProviderEvent::TextEnd {
        index: 0,
        content: "text".to_string(),
        partial: partial(),
      },
      ProviderEvent::ToolCallStart {
        index: 0,
        partial: partial(),
      },
      ProviderEvent::ToolCallDelta {
        index: 0,
        delta: "{}".to_string(),
        partial: partial(),
      },
      // ToolCallEnd 携带完整调用，但 partial 快照不含 ToolCall 内容块，
      // 最终消息 stop_reason=Stop → 不触发工具批
      ProviderEvent::ToolCallEnd {
        index: 0,
        tool_call: tool_call("c9", "echo", serde_json::json!({})),
        partial: partial(),
      },
    ];
    let run = test_run(vec![MockStep::Events(events)], ToolBehavior::Ok);

    let report = drive(&run, input()).await.expect("内容回放正常返回");

    assert_eq!(report.outcome, LoopOutcome::Completed);
    // 9 个内容事件 → 9 次 MessageUpdate
    let updates = run
      .collector
      .snapshot()
      .iter()
      .filter(|e| e.type_tag() == "message_update")
      .count();
    assert_eq!(updates, 9, "九类内容事件应各转发一次 MessageUpdate");
    assert_eq!(run.tools.calls().len(), 0, "不应触发工具执行");
  }

  // 场景：终止判定 A——Error 终端消息立即收敛。
  // 预期：LoopOutcome::Failed，单次 LLM 调用，不执行工具。
  #[tokio::test]
  async fn stop_reason_error_converges_failed() {
    let run = test_run(
      vec![complete_step(
        StopReason::Error,
        terminal_assistant(StopReason::Error, "boom"),
      )],
      ToolBehavior::Ok,
    );

    let report = drive(&run, input()).await.expect("Failed 路径正常返回");

    assert_eq!(report.outcome, LoopOutcome::Failed);
    assert_eq!(run.provider.record().len(), 1);
    assert!(run.tools.calls().is_empty());
  }

  // 场景：终止判定 A——Aborted 终端消息立即收敛。
  // 预期：LoopOutcome::Aborted，单次 LLM 调用。
  #[tokio::test]
  async fn stop_reason_aborted_converges_aborted() {
    let run = test_run(
      vec![complete_step(
        StopReason::Aborted,
        terminal_assistant(StopReason::Aborted, "cancelled"),
      )],
      ToolBehavior::Ok,
    );

    let report = drive(&run, input()).await.expect("Aborted 路径正常返回");

    assert_eq!(report.outcome, LoopOutcome::Aborted);
    assert_eq!(run.provider.record().len(), 1);
  }

  // 场景：Deferred 停止原因不触发立即收敛，也无工具可续。
  // 预期：内层自然停止后 follow-up 为空 → Completed。
  #[tokio::test]
  async fn stop_reason_deferred_completes_without_continuation() {
    let run = test_run(
      vec![complete_step(
        StopReason::Deferred,
        terminal_assistant(StopReason::Deferred, "deferred"),
      )],
      ToolBehavior::Ok,
    );

    let report = drive(&run, input()).await.expect("Deferred 应收敛");

    assert_eq!(report.outcome, LoopOutcome::Completed);
    assert_eq!(run.provider.record().len(), 1);
  }

  // 场景：Length 但无工具调用——不触发截断失败不变式。
  // 预期：按正常完成收敛（Completed），无工具执行。
  #[tokio::test]
  async fn length_without_tool_calls_completes() {
    let mut message = text_assistant("cut off");
    message.stop_reason = StopReason::Length;
    let run = test_run(
      vec![complete_step(StopReason::Length, message)],
      ToolBehavior::Ok,
    );

    let report = drive(&run, input()).await.expect("应正常收敛");

    assert_eq!(report.outcome, LoopOutcome::Completed);
    assert!(run.tools.calls().is_empty(), "无工具调用不应执行工具");
  }

  // 场景：follow-up 排水续跑（外层循环语义）。
  // 预期：内层自然停止后 follow-up 非空 → 续跑新一轮（第二次 LLM 调用），
  // 注入消息进入转录，最终 Completed。
  #[tokio::test]
  async fn follow_up_drains_into_continuation_turn() {
    let run = test_run(
      vec![
        complete_step(StopReason::Stop, text_assistant("first")),
        complete_step(StopReason::Stop, text_assistant("second")),
      ],
      ToolBehavior::Ok,
    );
    run.session.enqueue_follow_up(user_text_message("follow"));

    let report = drive(&run, input()).await.expect("正常收敛");

    assert_eq!(report.outcome, LoopOutcome::Completed);
    assert_eq!(run.provider.record().len(), 2);
    assert_eq!(report.new_messages.len(), 4);
    assert!(
      report
        .new_messages
        .iter()
        .any(|m| matches!(m, Message::User(u) if matches!(&u.content, UserContent::Text(t) if t == "follow"))),
      "follow-up 消息应进入新增消息"
    );
    assert_eq!(run.session.snapshot(), report.new_messages);
  }

  // 场景：run_agent_loop_continue 等价空 input 续跑。
  // 预期：转录尾条为用户消息时可续跑（Completed），新增消息不含历史。
  #[tokio::test]
  async fn continue_loop_runs_from_existing_transcript() {
    let run = test_run(
      vec![complete_step(StopReason::Stop, text_assistant("resumed"))],
      ToolBehavior::Ok,
    );
    run.session.append_messages(&[user_text_message("history")]);

    let emitter: Arc<dyn AgentEmitter> = run.collector.clone();
    let report =
      run_agent_loop_continue(&run.deps, &run.session, &run.config, emitter)
        .await
        .expect("可续跑");

    assert_eq!(report.outcome, LoopOutcome::Completed);
    assert_eq!(report.new_messages.len(), 1, "新增消息不含历史");
    assert_eq!(run.session.snapshot().len(), 2);
  }

  // 真实 ToolManager 校验失败的回灌链路

  // 场景：mock 网关返回非法 echo 调用（缺 required "text" 且
  // additionalProperties=false），工具边界为真实 ToolManagerAdapter
  // + create_echo_tool（非 MockTools 桩）。
  // 预期：ToolManager schema 校验失败 → tool.invalid_arguments →
  // fold_tool_error 折叠为 ToolResultMessage(is_error=true，错误文本在
  // content Text 块) 回灌转录；循环不被中断，消费第二轮脚本正常收敛。
  #[tokio::test]
  async fn int_val_01_schema_validation_failure_returns_tool_result_error() {
    let session = Arc::new(Session::new("s1"));
    let collector = Arc::new(CollectorEmitter::new());
    // 脚本：第一轮要求 echo 非法参数 → 第二轮正常收敛
    let (gateway, provider) = mock_gateway_with_recorder(vec![
      complete_step(
        StopReason::ToolUse,
        assistant_with_tool_calls(vec![tool_call(
          "c1",
          "echo",
          serde_json::json!({ "foo": 1 }),
        )]),
      ),
      complete_step(StopReason::Stop, text_assistant("recovered")),
    ]);

    // 真实工具边界：ToolManager + echo 工具
    let manager = ToolManager::new();
    manager
      .register(ra_builtin_plugins::core::create_echo_tool())
      .expect("echo 工具注册成功");
    let deps = LoopDeps {
      gateway,
      model: ModelId::parse("mock-model").expect("mock 模型 ID 合法"),
      tools: Arc::new(ToolManagerAdapter::new(Arc::new(manager))),
      context_provider: Arc::new(PassthroughContextProvider::new(Vec::new())),
    };
    let config = LoopConfig::for_session(&session);
    let emitter: Arc<dyn AgentEmitter> = collector.clone();

    let report = run_agent_loop(&deps, &session, input(), &config, emitter)
      .await
      .expect("校验失败应折叠为工具结果而非中断循环");

    // 断言：转录含 is_error 工具结果，错误文本在 content Text 块
    let tool_result = report
      .new_messages
      .iter()
      .find_map(|m| match m {
        Message::ToolResult(r) if r.is_error => Some(r),
        _ => None,
      })
      .expect("转录应含 is_error 工具结果");
    assert_eq!(tool_result.tool_name, "echo");
    assert_eq!(tool_result.tool_call_id, "c1");
    let error_text = tool_result
      .content
      .iter()
      .find_map(|c| match c {
        Content::Text(t) => Some(t.content.clone()),
        _ => None,
      })
      .expect("错误文本应为 content 的 Text 块");
    assert!(
      error_text.contains("invalid_arguments") || error_text.contains("text"),
      "错误文本应描述参数校验失败，实际：{error_text}"
    );

    // 断言：循环未中断——消费第二轮脚本正常收敛
    assert_eq!(report.outcome, LoopOutcome::Completed);
    assert_eq!(provider.record().len(), 2, "应发起两次 LLM 调用");
    assert!(!session.is_running(), "收尾应复位运行标志");
  }

  /// 恒失败工具（真实 ToolManager 熔断测试用）：始终返回
  /// `tool.exec_failed`，错误文本为可识别的「原始错误栈」标记。
  struct AlwaysFailTool {
    schema: ra_core::message::ToolSchema,
  }

  impl AlwaysFailTool {
    fn new() -> Self {
      Self {
        schema: ra_core::message::ToolSchema {
          name: "boom".to_string(),
          description: "always fails".to_string(),
          input_schema: ra_core::message::Schema(serde_json::json!({
            "type": "object", "properties": {}
          })),
          constrained_sampling: None,
        },
      }
    }
  }

  #[async_trait::async_trait]
  impl ra_tools::traits::AgentTool for AlwaysFailTool {
    fn schema(&self) -> &ra_core::message::ToolSchema {
      &self.schema
    }

    fn label(&self) -> &str {
      "Always Fail"
    }

    async fn execute(
      &self,
      _tool_call_id: &str,
      _args: serde_json::Value,
      _ctx: &ToolContext,
    ) -> RiboResult<ToolExecutionResult> {
      Err(RiboError::new(
        "tool",
        ra_tools::error::EXEC_FAILED,
        "boom-original-stack",
      ))
    }
  }

  // 场景：连续失败触发工具面熔断后——
  // ① 熔断闭合：第 6 次调用被 ToolManager 拒绝（tool.rate_limited）；
  // ② 用户侧消息为「工具不可用」语义提示，不含原始错误栈
  //    （"boom-original-stack" / "circuit open"）；
  // ③ 重试次数有上界：循环在熔断轮终止，不再发起第 7 次 LLM 调用。
  #[tokio::test]
  async fn circuit_open_feeds_back_unavailable_notice_and_stops() {
    // 真实 ToolManager（默认 failure_threshold = 5）+ 恒失败工具
    let manager = ToolManager::new();
    manager
      .register(std::sync::Arc::new(AlwaysFailTool::new()))
      .expect("boom 工具注册成功");
    let tools = Arc::new(ToolManagerAdapter::new(std::sync::Arc::new(manager)));

    // 7 步 LLM 脚本：模型每一轮都请求同一个失败工具
    let step = || {
      complete_step(
        StopReason::ToolUse,
        assistant_with_tool_calls(vec![tool_call(
          "c1",
          "boom",
          serde_json::json!({}),
        )]),
      )
    };
    let session = Arc::new(Session::new("s1"));
    let collector = Arc::new(CollectorEmitter::new());
    let (gateway, provider) = mock_gateway_with_recorder(vec![
      step(),
      step(),
      step(),
      step(),
      step(),
      step(),
      step(),
    ]);
    let deps = LoopDeps {
      gateway,
      model: ModelId::parse("mock-model").expect("mock 模型 ID 合法"),
      tools,
      context_provider: Arc::new(PassthroughContextProvider::new(Vec::new())),
    };
    let config = LoopConfig::for_session(&session);
    let emitter: Arc<dyn AgentEmitter> = collector.clone();

    let report = run_agent_loop(&deps, &session, input(), &config, emitter)
      .await
      .expect("熔断终止应正常返回，而非错误");

    // ③ 重试次数有上界：恰好 6 次 LLM 调用，
    //    循环在熔断轮终结、未消费第 7 步
    assert_eq!(
      provider.record().len(),
      6,
      "熔断轮应终结循环，不再发起下一次 LLM 调用"
    );
    assert!(matches!(
      report.outcome,
      crate::types::LoopOutcome::Completed
    ));

    // ② 回灌消息：最后一条工具结果为「工具不可用」语义提示
    let last_tool_result = report
      .new_messages
      .iter()
      .rev()
      .find_map(|m| match m {
        Message::ToolResult(r) => Some(r),
        _ => None,
      })
      .expect("至少一条工具结果消息");
    let fed_back = match &last_tool_result.content[0] {
      Content::Text(t) => t.content.clone(),
      other => panic!("应为文本内容，实际 {other:?}"),
    };
    assert!(fed_back.contains("不可用"), "got: {fed_back}");
    assert!(
      !fed_back.contains("boom-original-stack"),
      "不得回灌原始错误栈: {fed_back}"
    );
    assert!(
      !fed_back.contains("circuit open"),
      "不得回灌内部熔断细节: {fed_back}"
    );

    // ② ToolExecutionEnd 事件（UI 渲染来源）同样脱敏
    let events = collector.snapshot();
    let end_texts: Vec<String> = events
      .iter()
      .filter_map(|e| match e {
        AgentEvent::ToolExecutionEnd {
          result, is_error, ..
        } if *is_error => {
          let mut text = String::new();
          for out in &result.content {
            if let ToolOutput::Text(t) = out {
              text.push_str(&t.content);
            }
          }
          Some(text)
        }
        _ => None,
      })
      .collect();
    // 仅熔断轮（最后一个错误事件）脱敏：前 5 轮真实失败按 透传
    // 原始错误（供模型自我修正），属预期行为
    let last = end_texts.last().expect("应有错误结束事件");
    assert!(last.contains("不可用"), "got: {last}");
    assert!(
      !last.contains("boom-original-stack") && !last.contains("circuit open"),
      "熔断轮事件不得携带原始错误栈: {last}"
    );
    // 前 5 轮真实失败：错误原样透传，且确实发生了 5 次
    assert_eq!(
      end_texts.len(),
      6,
      "5 次真实失败 + 1 次熔断拒绝，共 6 个错误结束事件"
    );
  }

  fn state_events(run: &TestRun) -> Vec<AgentEvent> {
    run
      .collector
      .snapshot()
      .into_iter()
      .filter(|event| matches!(event, AgentEvent::TurnStateChanged(_)))
      .collect()
  }

  fn phase_of(event: &AgentEvent) -> TurnPhase {
    match event {
      AgentEvent::TurnStateChanged(snapshot) => snapshot.phase,
      other => panic!("应为状态事件，实际 {other:?}"),
    }
  }

  // 场景：纯文本回答的完整回合。
  // 预期：按合法顺序发射全部 8 个阶段，AgentEnd 为最后事件。
  #[tokio::test]
  async fn turn_state_events_follow_legal_path() {
    let run = test_run(
      vec![complete_step(StopReason::Stop, text_assistant("done"))],
      ToolBehavior::Ok,
    );
    let report = drive(&run, input()).await.expect("text turn succeeds");
    assert_eq!(report.outcome, LoopOutcome::Completed);

    let phases: Vec<TurnPhase> =
      state_events(&run).iter().map(phase_of).collect();
    assert_eq!(
      phases,
      vec![
        TurnPhase::BuildingRequest,
        TurnPhase::StreamingResponse,
        TurnPhase::ProcessingAssistantMessage,
        TurnPhase::GatheringToolCalls,
        TurnPhase::ExecutingTools,
        TurnPhase::ProcessingToolResults,
        TurnPhase::CheckingCancellation,
        TurnPhase::FinalizingTurn,
      ]
    );
    assert!(matches!(
      run.collector.snapshot().last(),
      Some(AgentEvent::AgentEnd { .. })
    ));
  }

  // 场景：工具调用后进入下一轮。
  // 预期：工具进度写入快照，下一轮 BuildingRequest 归零。
  #[tokio::test]
  async fn turn_snapshot_progress_is_per_turn() {
    let run = test_run(
      vec![
        tool_use_step("c1"),
        complete_step(StopReason::Stop, text_assistant("done")),
      ],
      ToolBehavior::Ok,
    );
    drive(&run, input()).await.expect("tool turn succeeds");

    let events = state_events(&run);
    let first_tool_phase = events
      .iter()
      .find_map(|event| match event {
        AgentEvent::TurnStateChanged(snapshot)
          if snapshot.turn == 1
            && snapshot.phase == TurnPhase::ProcessingToolResults =>
        {
          Some(snapshot)
        }
        _ => None,
      })
      .expect("first turn tool result snapshot");
    assert_eq!(first_tool_phase.progress.tool_calls_total, 1);
    assert_eq!(first_tool_phase.progress.tool_calls_completed, 1);
    assert_eq!(first_tool_phase.progress.tool_calls_failed, 0);

    let second_start = events
      .iter()
      .find_map(|event| match event {
        AgentEvent::TurnStateChanged(snapshot)
          if snapshot.turn == 2
            && snapshot.phase == TurnPhase::BuildingRequest =>
        {
          Some(snapshot)
        }
        _ => None,
      })
      .expect("second turn start snapshot");
    assert_eq!(second_start.progress, TurnProgress::default());
  }

  // 场景：LLM 返回 Error 终止。
  // 预期：最后快照为 FinalizingTurn，last_phase 指向 ProcessingAssistantMessage。
  #[tokio::test]
  async fn turn_snapshot_records_failure_phase() {
    let run = test_run(
      vec![complete_step(
        StopReason::Error,
        terminal_assistant(StopReason::Error, "boom"),
      )],
      ToolBehavior::Ok,
    );
    let report = drive(&run, input()).await.expect("error outcome is Ok");
    assert_eq!(report.outcome, LoopOutcome::Failed);

    let events = run.collector.snapshot();
    let finalizing_index = events
      .iter()
      .position(|event| {
        matches!(event, AgentEvent::TurnStateChanged(snapshot)
          if snapshot.phase == TurnPhase::FinalizingTurn)
      })
      .expect("finalizing snapshot");
    let turn_end_index = events
      .iter()
      .position(|event| matches!(event, AgentEvent::TurnEnd { .. }))
      .expect("turn end event");
    assert!(
      turn_end_index < finalizing_index,
      "TurnEnd should precede FinalizingTurn"
    );

    let AgentEvent::TurnStateChanged(snapshot) = &events[finalizing_index]
    else {
      panic!("finalizing event should be state snapshot");
    };
    assert_eq!(
      snapshot.last_phase,
      Some(TurnPhase::ProcessingAssistantMessage)
    );
  }

  // 场景：工具轮的回合诊断随 LoopReport 返回（工具轮，2 次 LLM 调用）。
  // 预期：turn 为 Some；totals 为运行级总计（工具 1 次、流事件 2×2），
  // history 首条 from=None，metrics 含正的 LLM 耗时且 total 与 elapsed 一致。
  #[tokio::test]
  async fn turn_finish_reports_totals_metrics_and_history() {
    let run = test_run(
      vec![
        tool_use_step("c1"),
        complete_step(StopReason::Stop, text_assistant("done")),
      ],
      ToolBehavior::Ok,
    );
    let report = drive(&run, input()).await.expect("tool run succeeds");
    assert_eq!(report.outcome, LoopOutcome::Completed);

    let finish = report.turn.expect("Ok 路径应携带回合诊断");
    // 运行级总计：跨轮求和（末轮无工具时不为 0，保证每轮工具数可追溯）
    assert_eq!(finish.totals.tool_calls_total, 1);
    assert_eq!(finish.totals.tool_calls_completed, 1);
    assert_eq!(finish.totals.tool_calls_failed, 0);
    // 每次流调用 Start+Done 两个事件，2 次 LLM 调用共 4 个
    assert_eq!(finish.totals.events_processed, 4);

    assert!(!finish.history.is_empty(), "转换历史应非空");
    assert_eq!(finish.history[0].from, None);
    assert_eq!(
      finish.history[0].to,
      TurnPhase::BuildingRequest,
      "首条记录应为首轮进入构建阶段"
    );
    assert!(
      finish.history.iter().any(|transition| {
        transition.from == Some(TurnPhase::ExecutingTools)
      }),
      "工具停留时长应有对应转换记录"
    );
    assert!(
      finish.metrics.total_run_time >= finish.metrics.llm_response_time
        && finish.metrics.total_run_time >= finish.metrics.tool_execution_time,
      "运行级总耗时应不小于任一阶段累计耗时"
    );
    assert!(
      finish.metrics.llm_response_time.as_nanos() > 0,
      "LLM 耗时应为正（mock 流至少被完整消费一次）"
    );
  }

  // 场景：Err 出口（max_iterations）日志诊断不丢运行级总计。
  // 预期：finish 仍可产出——由 run_loop 内部完成（日志），此处验证
  // 转换历史含 FinalizingTurn 且 totals 已含第一轮工具计数。
  #[tokio::test]
  async fn turn_finish_history_covers_finalizing_on_error_path() {
    let run = test_run_tuned(
      vec![tool_use_step("c1")],
      |session| MockTools::new(ToolBehavior::Ok).with_session(session),
      |config| config.with_max_iterations(1),
    );
    let err = drive(&run, input()).await.expect_err("max iterations");
    assert_eq!(err.code(), MAX_ITERATIONS);

    // Err 路径 finish 只进日志，不进 LoopReport；此处以事件流交叉验证
    let finalizing = state_events(&run)
      .iter()
      .any(|event| phase_of(event) == TurnPhase::FinalizingTurn);
    assert!(finalizing, "错误出口也应进入收尾阶段");
  }

  // 场景：max_iterations 超限走 Err 出口。
  // 预期：错误分支也发射 FinalizingTurn 与 AgentEnd，last_phase 为 BuildingRequest。
  #[tokio::test]
  async fn max_iterations_emits_finalizing_state() {
    let run = test_run_tuned(
      vec![
        tool_use_step("c1"),
        complete_step(StopReason::Stop, text_assistant("done")),
      ],
      |session| MockTools::new(ToolBehavior::Ok).with_session(session),
      |config| config.with_max_iterations(1),
    );
    let err = drive(&run, input()).await.expect_err("max iterations");
    assert_eq!(err.code(), MAX_ITERATIONS);

    let events = run.collector.snapshot();
    let last_snapshot = events
      .iter()
      .rev()
      .find_map(|event| match event {
        AgentEvent::TurnStateChanged(snapshot) => Some(snapshot),
        _ => None,
      })
      .expect("state snapshot");
    assert_eq!(last_snapshot.phase, TurnPhase::FinalizingTurn);
    assert_eq!(last_snapshot.last_phase, Some(TurnPhase::BuildingRequest));
    assert!(matches!(events.last(), Some(AgentEvent::AgentEnd { .. })));
  }

  // 场景：逐轮落盘——字节阈值触发。
  // 预期：第一轮产出超过 1 字节 → 第二轮轮首触发一次 persist_partial，
  // 传入「截至当时的全部回合产出」（实现方按运行链进度跳过已落盘前缀）
  // 且 run_id 归属本回合；触发后计数清零，本回合不再重复触发；回合最终
  // 正常收敛。
  #[tokio::test]
  async fn checkpoint_partial_triggered_by_byte_threshold() {
    let persister = Arc::new(RecordingPersister::default());
    let sink = CheckpointSink {
      policy: CheckpointPolicy {
        max_bytes: 1,
        max_turns: usize::MAX,
      },
      persister: persister.clone(),
    };
    let run = test_run_tuned(
      vec![
        tool_use_step("c1"),
        complete_step(StopReason::Stop, text_assistant("done")),
      ],
      |session| MockTools::new(ToolBehavior::Ok).with_session(session),
      move |config| config.with_checkpoint(sink),
    );

    let report = drive(&run, input()).await.expect("正常收敛");

    assert_eq!(report.outcome, LoopOutcome::Completed);
    let calls = persister.snapshot();
    assert_eq!(
      calls.len(),
      1,
      "第二轮轮首触发一次（首轮无产出不触发，末轮后循环收敛不再检查）"
    );
    assert_eq!(calls[0].run_id, run.config.attribution.run_id);
    assert_eq!(
      calls[0].message_count, 3,
      "应传入截至当时的全部产出：输入 + 助手 + 工具结果"
    );
  }

  // 场景：逐轮落盘——轮次阈值触发。
  // 预期：max_turns=1 时第二轮轮首触发一次；回合完成。
  #[tokio::test]
  async fn checkpoint_partial_triggered_by_turn_threshold() {
    let persister = Arc::new(RecordingPersister::default());
    let sink = CheckpointSink {
      policy: CheckpointPolicy {
        max_bytes: usize::MAX,
        max_turns: 1,
      },
      persister: persister.clone(),
    };
    let run = test_run_tuned(
      vec![
        tool_use_step("c1"),
        complete_step(StopReason::Stop, text_assistant("done")),
      ],
      |session| MockTools::new(ToolBehavior::Ok).with_session(session),
      move |config| config.with_checkpoint(sink),
    );

    let report = drive(&run, input()).await.expect("正常收敛");

    assert_eq!(report.outcome, LoopOutcome::Completed);
    assert_eq!(persister.snapshot().len(), 1);
  }

  // 场景：逐轮落盘写盘失败仅告警，不中断回合（尽力而为兜底）。
  // 预期：persister 返回 Err 时回合仍 Completed，产出完整；触发后
  // 计数清零，不因失败每轮重试。
  #[tokio::test]
  async fn checkpoint_write_failure_does_not_break_run() {
    let persister = Arc::new(RecordingPersister::failing());
    let sink = CheckpointSink {
      policy: CheckpointPolicy {
        max_bytes: 1,
        max_turns: usize::MAX,
      },
      persister: persister.clone(),
    };
    let run = test_run_tuned(
      vec![
        tool_use_step("c1"),
        complete_step(StopReason::Stop, text_assistant("done")),
      ],
      |session| MockTools::new(ToolBehavior::Ok).with_session(session),
      move |config| config.with_checkpoint(sink),
    );

    let report = drive(&run, input()).await.expect("失败兜底不中断回合");

    assert_eq!(report.outcome, LoopOutcome::Completed);
    assert_eq!(report.new_messages.len(), 4, "产出完整不丢失");
    assert!(persister.snapshot().is_empty(), "失败不产生成功调用记录");
  }

  /// 构造带指定用量与归属模型的助手消息步骤（mock 会改写 `model`，
  /// 但保留 `response_model`，用它承载「实际执行模型」归因）。
  fn usage_step(tokens: i64, cost: f64, actual_model: &str) -> MockStep {
    let actual_model = actual_model.to_string();
    complete_with(move |_ctx| {
      let mut assistant = text_assistant("reply");
      assistant.usage = Usage {
        input: tokens,
        total_tokens: tokens,
        cost: ra_core::message::UsageCost {
          total: cost,
          ..ra_core::message::UsageCost::default()
        },
        ..Usage::zero()
      };
      assistant.response_model = Some(actual_model.clone());
      (StopReason::Stop, assistant)
    })
  }

  // 场景：账本三维聚合——一次回合内助手用量按实际模型归因，
  // 工具调用计入 by_tool（三个维度都能出数）。
  // 预期：total token 与 by_model 项相等，by_tool 记录 echo 调用 1 次成功。
  #[tokio::test]
  async fn ledger_records_three_dimensions_in_loop() {
    let mut tool_assistant = assistant_with_tool_calls(vec![tool_call(
      "c1",
      "echo",
      serde_json::json!({ "text": "hi" }),
    )]);
    tool_assistant.usage = Usage {
      input: 30,
      total_tokens: 30,
      ..Usage::zero()
    };
    tool_assistant.response_model = Some("routed-model".to_string());
    let run = test_run_tuned(
      vec![
        complete_step(StopReason::ToolUse, tool_assistant),
        complete_step(StopReason::Stop, text_assistant("done")),
      ],
      |session| MockTools::new(ToolBehavior::Ok).with_session(session),
      |config| config,
    );

    drive(&run, input()).await.expect("回合应完成");
    let snapshot = run.session.usage().snapshot();

    // 两次助手消息：首条 30 token（归因 routed-model）、末条 0。
    assert_eq!(snapshot.total.total_tokens, 30);
    assert_eq!(snapshot.by_model["routed-model"].total_tokens, 30);
    assert_eq!(snapshot.by_model["mock-model"].total_tokens, 0);
    assert_eq!(
      snapshot.by_tool["echo"],
      ToolUsage {
        calls: 1,
        succeeded: 1,
        failed: 0,
      }
    );
  }

  // 场景：compat 关 usage 的 provider 上报全 0——账本如实累计为 0。
  // 预期：total 非负、非 NaN，不产生熔断。
  #[tokio::test]
  async fn zero_reported_usage_accumulates_to_zero() {
    let run = test_run_tuned(
      vec![usage_step(0, 0.0, "mock-model")],
      |session| MockTools::new(ToolBehavior::Ok).with_session(session),
      |config| {
        config.with_budget(BudgetConfig {
          session_max_tokens: 1,
          session_max_cost: 0.01,
          ..BudgetConfig::default()
        })
      },
    );

    drive(&run, input()).await.expect("0 用量不熔断");
    let snapshot = run.session.usage().snapshot();
    assert_eq!(snapshot.total.total_tokens, 0);
    assert!(snapshot.total.cost.total.is_finite());
    assert!(snapshot.total.cost.total >= 0.0);
  }

  // 场景：预算熔断——首轮已记入 token，第二轮轮首检查触限。
  // 预期：返回 agent.budget_exceeded，消息含维度与数值；已产出消息
  // 保留在转录（入口收尾写回），可续跑；终态事件已发。
  #[tokio::test]
  async fn budget_session_tokens_fuses_at_turn_start() {
    let mut first = assistant_with_tool_calls(vec![tool_call(
      "c1",
      "echo",
      serde_json::json!({ "text": "hi" }),
    )]);
    first.usage = Usage {
      input: 600,
      total_tokens: 600,
      ..Usage::zero()
    };
    let run = test_run_tuned(
      vec![complete_step(StopReason::ToolUse, first)],
      |session| MockTools::new(ToolBehavior::Ok).with_session(session),
      |config| {
        config.with_budget(BudgetConfig {
          session_max_tokens: 500,
          ..BudgetConfig::default()
        })
      },
    );

    let err = drive(&run, input()).await.expect_err("第二轮轮首应熔断");
    assert_eq!(err.code(), BUDGET_EXCEEDED);
    assert!(
      err.message().contains("session tokens 600/500"),
      "错误消息应写明维度与数值: {}",
      err.message()
    );
    // 已产出消息（user + 助手 + 工具结果）保留在转录，可续跑。
    assert_eq!(run.session.message_count(), 3);
    assert_eq!(
      run
        .collector
        .tags()
        .iter()
        .filter(|tag| **tag == "agent_end")
        .count(),
      1,
      "熔断走终态路径，恰好一个 AgentEnd"
    );
  }

  // 场景：费用维度熔断——小数费用按整数化比较，触限时给出数值。
  // 预期：返回 agent.budget_exceeded，detail 含 cost 与限额。
  #[tokio::test]
  async fn budget_cost_fuses() {
    let mut first = assistant_with_tool_calls(vec![tool_call(
      "c1",
      "echo",
      serde_json::json!({ "text": "hi" }),
    )]);
    first.usage.cost.total = 2.0;
    let run = test_run_tuned(
      vec![complete_step(StopReason::ToolUse, first)],
      |session| MockTools::new(ToolBehavior::Ok).with_session(session),
      |config| {
        config.with_budget(BudgetConfig {
          session_max_cost: 1.0,
          ..BudgetConfig::default()
        })
      },
    );

    let err = drive(&run, input()).await.expect_err("费用超限应熔断");
    assert_eq!(err.code(), BUDGET_EXCEEDED);
    assert!(
      err.message().contains("session cost 2.000000/1.000000"),
      "错误消息应含费用数值: {}",
      err.message()
    );
  }

  // 场景：费用未上报（累计 0）+ 小额 cost 限额不熔断。
  // 预期：回合正常完成（cost 0 视为未超）。
  #[tokio::test]
  async fn budget_cost_zero_reported_never_fuses() {
    let run = test_run_tuned(
      vec![usage_step(10, 0.0, "mock-model")],
      |session| MockTools::new(ToolBehavior::Ok).with_session(session),
      |config| {
        config.with_budget(BudgetConfig {
          session_max_cost: 0.01,
          ..BudgetConfig::default()
        })
      },
    );

    let report = drive(&run, input()).await.expect("0 费用不熔断");
    assert_eq!(report.outcome, LoopOutcome::Completed);
  }

  // 场景：零限额 = 不限额——缺省配置下多回合正常推进（防
  //「0 = 立即熔断」的误实现）。
  #[tokio::test]
  async fn budget_zero_means_unlimited() {
    let run = test_run_tuned(
      vec![
        tool_use_step("c1"),
        tool_use_step("c2"),
        complete_step(StopReason::Stop, text_assistant("done")),
      ],
      |session| MockTools::new(ToolBehavior::Ok).with_session(session),
      |config| config,
    );

    let report = drive(&run, input()).await.expect("不限额应正常完成");
    assert_eq!(report.outcome, LoopOutcome::Completed);
  }

  // ===== 规划开关与反思集成测试 =====

  /// 取助手消息的文本内容（非助手消息返回空串，便于遍历断言）。
  fn assistant_text(message: &Message) -> String {
    let Message::Assistant(assistant) = message else {
      return String::new();
    };
    assistant
      .content
      .iter()
      .filter_map(|content| match content {
        Content::Text(text) => Some(text.content.clone()),
        _ => None,
      })
      .collect::<Vec<_>>()
      .join("\n")
  }

  // 场景：planning 开关开启但模型未调用 plan 工具。
  // 预期：不额外发起前置规划请求，单次 LLM 调用即完成回合。
  #[tokio::test]
  async fn planning_flag_does_not_force_extra_llm_call() {
    let run = test_run_tuned(
      vec![complete_step(StopReason::Stop, text_assistant("ok"))],
      |session| MockTools::new(ToolBehavior::Ok).with_session(session),
      |config| config.with_planning(true),
    );
    let report = drive(&run, input()).await.expect("正常完成");
    assert_eq!(report.outcome, LoopOutcome::Completed);
    assert_eq!(
      run.provider.record().len(),
      1,
      "开启 planning 只提供 plan 工具，不强制额外 LLM 调用"
    );
    assert_eq!(report.new_messages.len(), 2, "仅输入回显 + 循环终答");
  }

  // 场景：循环内触发取消令牌。
  // 预期：回合以 Aborted 收敛，不发出实际 LLM 请求，
  // 会话运行状态已复位；AgentStart 之后补发 AgentEnd（Aborted），
  // TUI 靠它复位 InFlight，webhook 靠它配对计时。
  #[tokio::test]
  async fn cancel_stops_whole_turn() {
    let run = test_run_tuned(
      vec![complete_step(StopReason::Stop, text_assistant("ok"))],
      |session| MockTools::new(ToolBehavior::Ok).with_session(session),
      |config| config.with_planning(true),
    );
    run.config.signal.cancel();

    let report = drive(&run, input()).await.expect("取消按 Aborted 收敛");
    assert_eq!(report.outcome, LoopOutcome::Aborted);
    assert_eq!(
      run.provider.record().len(),
      0,
      "取消后不应发出任何 LLM 请求"
    );
    assert!(
      !run
        .session
        .running
        .load(std::sync::atomic::Ordering::Acquire),
      "运行状态应已复位"
    );
    // 事件序列以 AgentEnd 收敛：取消不得让回合停在 InFlight
    let events = run.collector.snapshot();
    assert!(
      events.iter().any(|e| matches!(e, AgentEvent::AgentStart)),
      "取消前应已发射 AgentStart"
    );
    let Some(AgentEvent::AgentEnd { messages, outcome }) = events.last() else {
      panic!("事件序列应以 AgentEnd 收敛，实际末尾: {:?}", events.last());
    };
    assert_eq!(*outcome, LoopOutcome::Aborted);
    assert!(
      messages.iter().all(|m| assistant_text(m).is_empty()),
      "取消后不应有助手文本产出"
    );
  }

  /// 构造结构化步骤的文本助手响应（反思 / 规划共用）。
  fn structured_step(json: &str) -> MockStep {
    complete_step(StopReason::Stop, text_assistant(json))
  }

  /// 构造多工具调用步骤。
  fn multi_tool_step(calls: Vec<ToolCall>) -> MockStep {
    complete_step(StopReason::ToolUse, assistant_with_tool_calls(calls))
  }

  /// 取出新增消息中所有反思诊断正文。
  fn diagnoses(messages: &[Message]) -> Vec<String> {
    messages
      .iter()
      .filter(|message| assistant_text(message).starts_with("## 反思\n\n"))
      .map(assistant_text)
      .collect()
  }

  // 场景：连续 3 个失败工具批次触发一次反思（每批仅一个工具失败）。
  // 预期：第 4 轮前出现 1 次反思调用，诊断入库且凭据脱敏，
  // LoopReport.reflections = 1，UsageLedger 记入反思消耗。
  #[tokio::test]
  async fn reflection_triggered_after_three_failed_batches() {
    let run = test_run_tuned(
      vec![
        tool_use_step("c1"),
        tool_use_step("c2"),
        tool_use_step("c3"),
        structured_step(
          r#"{"diagnosis":"api_key=sk-abcdefghijklmnopqrstuvwxyz retry failed","plan_ok":true}"#,
        ),
        complete_step(StopReason::Stop, text_assistant("done")),
      ],
      |session| {
        MockTools::new(ToolBehavior::Err("api_key=secret1234"))
          .with_session(session)
      },
      |config| config.with_reflection(true),
    );
    let report = drive(&run, input()).await.expect("回合完成");

    assert_eq!(report.reflections, 1);
    assert_eq!(run.provider.record().len(), 5, "4 轮流式 + 1 次反思");
    let found = diagnoses(&report.new_messages);
    assert_eq!(found.len(), 1);
    assert!(found[0].contains("api_key=[REDACTED]"));
    assert!(!found[0].contains("sk-abcdefghijklmnopqrstuvwxyz"));
    assert!(found[0].contains("## 反思"));
    assert_eq!(
      session_reflections_in_transcript(&run.session),
      1,
      "反思消息应落库"
    );
  }

  /// 统计转录中的反思消息条数。
  fn session_reflections_in_transcript(session: &Session) -> usize {
    session
      .snapshot()
      .iter()
      .filter(|message| assistant_text(message).starts_with("## 反思\n\n"))
      .count()
  }

  // 场景：连续失败中插入一批全成功结果 → 连续计数清零。
  // 预期：第 3 个失败批次（累计第 4 个失败批）才触发反思，而非第 3 个。
  #[tokio::test]
  async fn all_success_batch_resets_failed_streak() {
    let run = test_run_tuned(
      vec![
        tool_use_step("c1"),
        tool_use_step("c2"),
        tool_use_step("c3"), // 成功批清零
        tool_use_step("c4"),
        tool_use_step("c5"),
        tool_use_step("c6"),
        structured_step(r#"{"diagnosis":"still failing","plan_ok":true}"#),
        complete_step(StopReason::Stop, text_assistant("done")),
      ],
      |session| {
        MockTools::new(ToolBehavior::Ok)
          .with_session(session)
          .with_call_behavior("c1", ToolBehavior::Err("e1"))
          .with_call_behavior("c2", ToolBehavior::Err("e2"))
          .with_call_behavior("c4", ToolBehavior::Err("e4"))
          .with_call_behavior("c5", ToolBehavior::Err("e5"))
          .with_call_behavior("c6", ToolBehavior::Err("e6"))
      },
      |config| config.with_reflection(true),
    );

    let report = drive(&run, input()).await.expect("回合完成");
    assert_eq!(report.reflections, 1);
    assert_eq!(run.provider.record().len(), 8, "7 轮流式 + 1 次反思");
  }

  // 场景：剩余轮数 < 10 且本回合已有失败批次时提前触发。
  // 预期：仅需 1 个失败批次，第 2 轮前即插入反思。
  #[tokio::test]
  async fn reflection_triggers_early_near_iteration_limit() {
    let run = test_run_tuned(
      vec![
        tool_use_step("c1"),
        structured_step(r#"{"diagnosis":"near limit","plan_ok":true}"#),
        complete_step(StopReason::Stop, text_assistant("done")),
      ],
      |session| MockTools::new(ToolBehavior::Err("e1")).with_session(session),
      |config| config.with_reflection(true).with_max_iterations(11),
    );
    let report = drive(&run, input()).await.expect("回合完成");
    assert_eq!(report.reflections, 1);
    assert_eq!(run.provider.record().len(), 3);
  }

  // 场景：单回合反思次数上限 2 次。
  // 预期：第 3 次满足触发条件时不再反思，直接烧到终答。
  #[tokio::test]
  async fn reflection_capped_at_two_per_turn() {
    let mut steps = Vec::new();
    for i in 1..=9 {
      steps.push(tool_use_step(&format!("c{i}")));
      if i == 3 || i == 6 {
        steps.push(structured_step(
          r#"{"diagnosis":"retry failed","plan_ok":true}"#,
        ));
      }
    }
    steps.push(complete_step(StopReason::Stop, text_assistant("done")));
    let run = test_run_tuned(
      steps,
      |session| MockTools::new(ToolBehavior::Err("e1")).with_session(session),
      |config| config.with_reflection(true),
    );
    let report = drive(&run, input()).await.expect("回合完成");
    assert_eq!(report.reflections, 2);
    assert_eq!(diagnoses(&report.new_messages).len(), 2);
  }

  // 场景：预算低于预留阈值时跳过反思。
  // 预期：不发出反思调用，report.reflections = 0，循环直通完成。
  #[tokio::test]
  async fn reflection_budget_below_reserve_skips() {
    let run = test_run_tuned(
      vec![
        tool_use_step("c1"),
        tool_use_step("c2"),
        tool_use_step("c3"),
        complete_step(StopReason::Stop, text_assistant("done")),
      ],
      |session| MockTools::new(ToolBehavior::Err("e1")).with_session(session),
      |config| {
        config.with_reflection(true).with_budget(BudgetConfig {
          session_max_tokens: 1500,
          session_max_cost: 0.0,
          model_max_tokens: 0,
        })
      },
    );
    // 已用 600 < 上限 1500（轮首不熔断），剩余 900 < 预留 1000
    run.config.usage.record_assistant(
      &Usage {
        total_tokens: 600,
        ..Default::default()
      },
      "mock-model",
    );
    let report = drive(&run, input()).await.expect("回合完成");
    assert_eq!(report.reflections, 0);
    assert_eq!(run.provider.record().len(), 4);
    assert!(diagnoses(&report.new_messages).is_empty());
  }

  // 场景：反思 structured_call 失败（非取消）→ 降级直通循环。
  #[tokio::test]
  async fn reflection_call_failure_degrades_direct_loop() {
    let bad = structured_step(r#"{"diagnosis":"missing required"}"#);
    let run = test_run_tuned(
      vec![
        tool_use_step("c1"),
        tool_use_step("c2"),
        tool_use_step("c3"),
        bad.clone(),
        bad.clone(),
        bad,
        complete_step(StopReason::Stop, text_assistant("done")),
      ],
      |session| MockTools::new(ToolBehavior::Err("e1")).with_session(session),
      |config| config.with_reflection(true),
    );
    let report = drive(&run, input()).await.expect("回合完成");
    assert_eq!(report.reflections, 0);
    assert!(diagnoses(&report.new_messages).is_empty());
    assert_eq!(report.outcome, LoopOutcome::Completed, "降级不应中断回合");
  }

  // 场景：反思阶段取消 → Err 透传并补发 AgentEnd(Aborted)。
  #[tokio::test]
  async fn reflection_cancel_passthrough_emits_agent_end() {
    let run = test_run_tuned(
      vec![
        tool_use_step("c1"),
        tool_use_step("c2"),
        tool_use_step("c3"),
        MockStep::Fail(ra_provider::error::pre_stream(
          ra_provider::error::CANCELLED,
          "cancelled",
        )),
      ],
      |session| MockTools::new(ToolBehavior::Err("e1")).with_session(session),
      |config| config.with_reflection(true),
    );
    let err = drive(&run, input()).await.expect_err("取消应上抛");
    assert_eq!(err.code(), ra_provider::error::CANCELLED);
    let events = run.collector.snapshot();
    let Some(AgentEvent::AgentEnd { outcome, .. }) = events.last() else {
      panic!("反思取消应以 AgentEnd 收敛");
    };
    assert_eq!(*outcome, LoopOutcome::Aborted);
  }

  // 场景：A2 失败重规划（历史转录有计划 + planning 与 reflection 全开）。
  // 预期：反思产出新计划消息追加到转录、旧计划保留；诊断与修订步骤
  // 中的凭据值全部替换；修订计划沿用旧目标并套用既定 Markdown 格式。
  #[tokio::test]
  async fn a2_revised_plan_appended_and_redacted() {
    let run = test_run_tuned(
      vec![
        tool_use_step("c1"),
        tool_use_step("c2"),
        tool_use_step("c3"),
        structured_step(
          r#"{"diagnosis":"token=secret1234 failed","plan_ok":false,"revised_steps":["api_key=sk-abcdefghijklmnopqrstuvwxyz 换路径","token=secret5678 重试"]}"#,
        ),
        complete_step(StopReason::Stop, text_assistant("done")),
      ],
      |session| MockTools::new(ToolBehavior::Err("e1")).with_session(session),
      |config| config.with_planning(true).with_reflection(true),
    );
    // 预置历史计划（由模型此前按需调用 plan 工具或旧转录保留）
    run
      .session
      .append_messages(&[Message::Assistant(text_assistant(
        "## 目标\n\n整理目录\n\n## 步骤\n\n1. 列出文件\n2. 归类移动\n",
      ))]);
    let report = drive(&run, input()).await.expect("回合完成");
    assert_eq!(report.reflections, 1);

    let transcript = run.session.snapshot();
    let plans: Vec<String> = transcript
      .iter()
      .map(assistant_text)
      .filter(|text| text.starts_with("## 目标\n\n"))
      .collect();
    assert_eq!(plans.len(), 2, "旧计划与新计划都应保留");
    assert_eq!(
      plans[0],
      "## 目标\n\n整理目录\n\n## 步骤\n\n1. 列出文件\n2. 归类移动\n"
    );
    assert!(plans[1].contains("## 目标\n\n整理目录\n\n## 步骤\n\n"));
    assert!(plans[1].contains("1. [pending] api_key=[REDACTED] 换路径\n"));
    assert!(plans[1].contains("2. [pending] token=[REDACTED] 重试\n"));
    assert!(!plans[1].contains("sk-abcdefghijklmnopqrstuvwxyz"));
    assert!(!plans[1].contains("secret5678"));
    let found = diagnoses(&report.new_messages);
    assert_eq!(found.len(), 1);
    assert!(found[0].contains("token=[REDACTED]"));
  }

  // 场景：历史转录有计划，planning 开而 reflection 关。
  // 预期：不发生反思与重规划，旧计划保持一条。
  #[tokio::test]
  async fn planning_without_reflection_has_no_replan() {
    let run = test_run_tuned(
      vec![
        tool_use_step("c1"),
        tool_use_step("c2"),
        tool_use_step("c3"),
        complete_step(StopReason::Stop, text_assistant("done")),
      ],
      |session| MockTools::new(ToolBehavior::Err("e1")).with_session(session),
      |config| config.with_planning(true),
    );
    run
      .session
      .append_messages(&[Message::Assistant(text_assistant(
        "## 目标\n\n整理目录\n\n## 步骤\n\n1. 列出文件\n",
      ))]);
    let report = drive(&run, input()).await.expect("回合完成");
    assert_eq!(report.reflections, 0);
    let plans = run
      .session
      .snapshot()
      .iter()
      .map(assistant_text)
      .filter(|text| text.starts_with("## 目标\n\n"))
      .count();
    assert_eq!(plans, 1);
    assert!(diagnoses(&report.new_messages).is_empty());
  }

  // 场景：人类参与回答后，已有计划且 planning 开 → 结果末尾追加重规划指令；
  // planning 关时不追加。
  #[tokio::test]
  async fn human_answer_appends_replan_instruction_only_when_planned() {
    use crate::human::{ASK_USER_TOOL_NAME, REPLAN_INSTRUCTION};

    let ask_tool = |call_id: &str| {
      complete_step(
        StopReason::ToolUse,
        assistant_with_tool_calls(vec![tool_call(
          call_id,
          ASK_USER_TOOL_NAME,
          serde_json::json!({"question": "选哪个方案？", "options": ["A", "B"]}),
        )]),
      )
    };
    let run = test_run_tuned(
      vec![
        ask_tool("c1"),
        complete_step(StopReason::Stop, text_assistant("done")),
      ],
      |session| {
        MockTools::new(ToolBehavior::Ok)
          .with_session(session)
          .with_mode(ASK_USER_TOOL_NAME, ToolExecutionMode::Sequential)
          .with_call_behavior("c1", ToolBehavior::Answer("方案 B"))
      },
      |config| config.with_planning(true),
    );
    run
      .session
      .append_messages(&[Message::Assistant(text_assistant(
        "## 目标\n\n整理目录\n\n## 步骤\n\n1. [pending] 列出文件\n",
      ))]);
    let report = drive(&run, input()).await.expect("回合完成");
    let answer = report
      .new_messages
      .iter()
      .find_map(|message| match message {
        Message::ToolResult(result)
          if result.tool_name == ASK_USER_TOOL_NAME =>
        {
          Some(result.clone())
        }
        _ => None,
      })
      .expect("ask_user 工具结果");
    let joined: String = answer
      .content
      .iter()
      .filter_map(|block| match block {
        Content::Text(text) => Some(text.content.as_str()),
        _ => None,
      })
      .collect();
    assert!(joined.contains("方案 B"));
    assert!(joined.contains(REPLAN_INSTRUCTION));

    // planning 关闭时不追加
    let no_planning = test_run_tuned(
      vec![
        ask_tool("c2"),
        complete_step(StopReason::Stop, text_assistant("done")),
      ],
      |session| {
        MockTools::new(ToolBehavior::Ok)
          .with_session(session)
          .with_mode(ASK_USER_TOOL_NAME, ToolExecutionMode::Sequential)
          .with_call_behavior("c2", ToolBehavior::Answer("方案 A"))
      },
      |config| config.with_planning(false),
    );
    no_planning
      .session
      .append_messages(&[Message::Assistant(text_assistant(
        "## 目标\n\n整理目录\n\n## 步骤\n\n1. [pending] 列出文件\n",
      ))]);
    let report = drive(&no_planning, input()).await.expect("回合完成");
    let answer = report
      .new_messages
      .iter()
      .find_map(|message| match message {
        Message::ToolResult(result)
          if result.tool_name == ASK_USER_TOOL_NAME =>
        {
          Some(result.clone())
        }
        _ => None,
      })
      .expect("ask_user 工具结果");
    assert_eq!(answer.content.len(), 1);
  }

  // 场景：C 工具失败经验记录、脱敏、成功按工具名清除与同批次顺序。
  // 预期：成功先清该工具历史、再记本批失败；其他工具保留；
  // 经验段不进转录，摘要凭据经 R1/R2/R3 替换。
  #[tokio::test]
  async fn tool_notes_success_clear_and_same_batch_order() {
    let run = test_run_tuned(
      vec![
        multi_tool_step(vec![
          tool_call("c1", "echo", serde_json::json!({})),
          tool_call("c2", "write", serde_json::json!({})),
        ]),
        multi_tool_step(vec![
          tool_call("c3", "echo", serde_json::json!({})),
          tool_call("c4", "write", serde_json::json!({})),
          tool_call("c5", "write", serde_json::json!({})),
        ]),
        complete_step(StopReason::Stop, text_assistant("done")),
      ],
      |session| {
        MockTools::new(ToolBehavior::Ok)
          .with_session(session)
          // 批次 1：echo + write 失败；批次 2：echo 与 write 各有一次成功
          // 清除历史，随后同批次 write 再失败 → 只保留本批失败条目。
          .with_call_behavior("c1", ToolBehavior::Err("api_key=secret1234"))
          .with_call_behavior("c2", ToolBehavior::Err("path missing"))
          .with_call_behavior(
            "c5",
            ToolBehavior::Err("path missing api_key=secret1234"),
          )
      },
      |config| config.with_tool_notes(true),
    );

    let report = drive(&run, input()).await.expect("回合完成");
    assert_eq!(report.reflections, 0);
    let summary = run.session.tool_notes_summary();
    assert!(summary.contains("本会话工具失败经验"));
    assert!(
      summary
        .contains("`write`：path missing api_key=[REDACTED]（已失败 1 次）"),
      "同批次成功清历史、失败记入，且凭据脱敏：{summary}"
    );
    assert!(!summary.contains("secret1234"), "凭据应脱敏");
    assert!(!summary.contains("`echo`"), "echo 历史失败条目应已清除");
    assert!(
      !run
        .session
        .snapshot()
        .iter()
        .any(|m| matches!(m, Message::User(u)
          if matches!(&u.content, UserContent::Text(t) if t.contains("本会话工具失败经验")))),
      "经验段不进转录"
    );
  }

  // 场景：反思消耗计入 UsageLedger，且反思请求与后续流式请求的
  // system prompt 逐字节相等（prompt caching 底线）。
  #[tokio::test]
  async fn reflection_records_usage_and_preserves_system_prompt() {
    let prompts: Arc<Mutex<Vec<Vec<Content>>>> =
      Arc::new(Mutex::new(Vec::new()));
    let prompts_ref = prompts.clone();
    let make_step = |text: &'static str| -> MockStep {
      let prompts = prompts_ref.clone();
      complete_with(move |ctx: &ProviderContext| {
        prompts
          .lock()
          .expect("prompts lock")
          .push(ctx.system_prompt.clone());
        let mut message = text_assistant(text);
        message.usage = Usage {
          total_tokens: 10,
          ..Usage::zero()
        };
        (StopReason::Stop, message)
      })
    };

    let run = test_run_tuned(
      vec![
        tool_use_step("c1"),
        tool_use_step("c2"),
        tool_use_step("c3"),
        make_step(r#"{"diagnosis":"ok","plan_ok":true}"#),
        make_step("done"),
      ],
      |session| MockTools::new(ToolBehavior::Err("e1")).with_session(session),
      |config| config.with_reflection(true),
    );
    let report = drive(&run, input()).await.expect("回合完成");
    assert_eq!(report.reflections, 1);
    assert_eq!(
      run.config.usage.snapshot().total.context_tokens(),
      20,
      "反思与终答各 10 token 均应计入账本"
    );
    let seen = prompts.lock().expect("prompts lock");
    assert_eq!(seen.len(), 2, "反思与终答各发起一次请求");
    assert_eq!(seen[0], seen[1], "system prompt 必须逐字节相等");
  }

  // 场景：多轮工具循环中每次请求前按最终请求视图更新当前使用量估算。
  // 预期：最后一次请求前的 current_tokens 等于该请求消息的估算值，
  // 装配时写入的 total/compressed 保持不变。
  #[tokio::test]
  async fn request_view_stats_follow_latest_request() {
    let run = test_run(
      vec![
        tool_use_step("c1"),
        tool_use_step("c2"),
        complete_step(StopReason::Stop, text_assistant("done")),
      ],
      ToolBehavior::Ok,
    );
    let build_stats = crate::session::CompactionStats {
      total_tokens: 7777,
      compressed_tokens: 2222,
      current_tokens: 11,
    };
    run.session.set_compaction_stats(build_stats);

    let report = drive(&run, input()).await.expect("回合完成");
    let stats = run.session.compaction_stats().expect("统计存在");
    assert_eq!(stats.total_tokens, build_stats.total_tokens);
    assert_eq!(stats.compressed_tokens, build_stats.compressed_tokens);
    assert!(
      stats.current_tokens > build_stats.current_tokens,
      "工具循环内请求视图变大后应更新"
    );
    // 最后一轮请求发出前：本轮输入 + 此前所有产出（不含本轮最终回复）
    let before_last_request =
      &report.new_messages[..report.new_messages.len() - 1];
    assert_eq!(
      stats.current_tokens,
      ra_core::message::estimate_context_tokens(before_last_request),
      "current_tokens 应等于最后请求的估算占用"
    );
  }

  // 场景：连续三轮输出被上限截断且带工具调用。
  // 预期：第三轮前返回 agent.repeated_truncation，工具不执行，
  // 并补发 agent_end 终态事件；已产出消息保留在转录。
  #[tokio::test]
  async fn repeated_truncation_stops_loop() {
    let call = tool_call("c1", "echo", serde_json::json!({}));
    let run = test_run(
      vec![
        complete_step(
          StopReason::Length,
          truncated_assistant_with_tool_calls(vec![call.clone()]),
        ),
        complete_step(
          StopReason::Length,
          truncated_assistant_with_tool_calls(vec![call.clone()]),
        ),
        complete_step(
          StopReason::Length,
          truncated_assistant_with_tool_calls(vec![call]),
        ),
      ],
      ToolBehavior::Ok,
    );

    let err = drive(&run, input()).await.expect_err("应收敛终止");

    assert_eq!(err.code(), REPEATED_TRUNCATION);
    assert_eq!(run.provider.record().len(), 3);
    assert!(run.tools.calls().is_empty(), "截断工具调用不应执行");
    let events = run.collector.snapshot();
    assert!(events.last().expect("至少一个事件").is_terminal());
  }

  // 场景：空参数 + 入参校验错误（provider 未识别截断时的兜底引导）。
  // 预期：错误文本追加分块写入提示；非空参数与熔断错误保持原语义。
  #[test]
  fn empty_arguments_invalid_error_hints_chunking() {
    let err = ra_tools::error::invalid_arguments(
      "write",
      "\"path\" is a required property",
    );
    let text = user_facing_tool_error_text(&err, true);
    assert!(text.contains("split large content into smaller chunks"));

    let text = user_facing_tool_error_text(&err, false);
    assert!(!text.contains("split large content into smaller chunks"));

    let limited = ra_tools::error::rate_limited("write");
    assert!(
      user_facing_tool_error_text(&limited, true)
        .contains("连续失败已触发保护熔断")
    );
  }
}
