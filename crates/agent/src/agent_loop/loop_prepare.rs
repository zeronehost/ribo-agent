use super::*;

/// 请求装配前准备：排队消息注入、反思阶段与回合内上下文重建。
#[allow(clippy::too_many_arguments)]
pub(crate) async fn prepare_turn(
  session: &Session,
  session_key: &str,
  mut pending: Vec<Message>,
  context: &mut AgentContext,
  new_messages: &mut Vec<Message>,
  deps: &LoopDeps,
  config: &LoopConfig,
  emitter: &Arc<dyn AgentEmitter>,
  turns: usize,
  consecutive_failed_batches: usize,
  had_failed_batch_in_turn: bool,
  mut reflections: usize,
  mut tracker: TurnTracker,
  mut checkpoint_bytes: usize,
) -> RiboResult<(Vec<Message>, usize, usize, TurnTracker)> {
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
    match reflect_phase(session, deps, context, config, goal.as_deref()).await {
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
        // 冷却与滞回复用不发射（与入口 build 同规则）。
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

  Ok((pending, checkpoint_bytes, reflections, tracker))
}
