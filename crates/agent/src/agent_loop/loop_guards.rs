use super::*;

/// 轮首守卫：逐轮落盘检查、轮次上限与预算熔断。
/// 超限时补发终态事件并写运行诊断，随后返回 Err 由入口收尾。
#[allow(clippy::too_many_arguments)]
pub(crate) async fn turn_guards(
  session_key: &str,
  mut turns: usize,
  mut checkpoint_turns: usize,
  mut checkpoint_bytes: usize,
  mut tracker: TurnTracker,
  deps: &LoopDeps,
  config: &LoopConfig,
  new_messages: &[Message],
  emitter: &Arc<dyn AgentEmitter>,
) -> RiboResult<(usize, usize, usize, TurnTracker)> {
  if let Some(sink) = &config.checkpoint {
    let threshold_reached = checkpoint_turns >= sink.policy.max_turns
      || (sink.policy.max_bytes > 0
        && checkpoint_bytes >= sink.policy.max_bytes);
    if threshold_reached && !new_messages.is_empty() {
      match sink
        .persister
        .persist_partial(session_key, &config.attribution.run_id, new_messages)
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
        messages: new_messages.to_vec(),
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
    if let Some(breach) = config.budget.check(&snapshot, deps.model.as_str()) {
      tracing::warn!(
        session_key = %session_key,
        detail = %breach.detail,
        "budget fused at turn start"
      );
      enter_and_emit(&mut tracker, TurnPhase::FinalizingTurn, turns, emitter);
      emitter
        .emit(AgentEvent::AgentEnd {
          messages: new_messages.to_vec(),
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

  Ok((turns, checkpoint_turns, checkpoint_bytes, tracker))
}
