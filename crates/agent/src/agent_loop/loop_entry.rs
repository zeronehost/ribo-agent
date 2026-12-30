use super::*;

/// 单条工具调用的终结产物：结果或错误（含源顺序索引，供回灌排序）。
pub(crate) struct FinalizedToolCall {
  /// 在源 `ToolCall` 列表中的下标（回灌按源顺序排列）。
  pub(crate) index: usize,
  pub(crate) tool_call_id: String,
  pub(crate) tool_name: String,
  /// 源参数是否为空对象：空参数 + 入参错误通常意味着输出被上限截断。
  pub(crate) arguments_was_empty: bool,
  pub(crate) result: RiboResult<ToolExecutionResult>,
}

/// 一次工具批的执行产物。
pub(crate) struct ExecutedToolBatch {
  /// 回灌消息（按源顺序排列）。
  pub(crate) messages: Vec<ToolResultMessage>,
  /// 是否应终结整个循环（`tool.cancelled` 或结果声明 `terminate`）。
  pub(crate) terminated: bool,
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
