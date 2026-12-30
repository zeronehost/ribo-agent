use super::*;

impl Compactor {
  /// 按智能触发策略决定是否压缩；任何失败都回退滑窗，不向上抛错。
  ///
  /// # Arguments
  ///
  /// - `session_key`：会话标识，用于 per-session 状态隔离与 JSONL 记录定位。
  /// - `messages`：完整历史（已合并本轮输入）。
  /// - `config`：压缩参数（`enabled == false` 时原样返回）。
  /// - `cancel`：会话子取消令牌，取消时立即放弃摘要请求并回退滑窗。
  pub async fn compact(
    &self,
    session_key: &str,
    messages: &[Message],
    config: &CompactionConfig,
    cancel: Option<CancelToken>,
  ) -> CompactionOutcome {
    // 未启用 → 原样返回
    if !config.enabled {
      return CompactionOutcome::noop(messages, CompactionReason::Disabled);
    }

    // 惰性恢复状态（重启后从 JSONL 摘要记录恢复）
    self
      .restore_state_if_needed(session_key, messages, config)
      .await;

    // 估算 token 与预算判定（扣 overhead，≤0 退化）
    let estimated = estimate_tokens(messages);
    let raw_budget =
      (self.model.context_window as f64 * config.trigger_ratio) as usize;
    // context_window 为 0（绕过校验构造）→ 永不触发，防御性分支
    if raw_budget == 0 {
      tracing::warn!(
        session_key = %session_key,
        "compaction budget is zero; compaction disabled"
      );
      return CompactionOutcome::noop(
        messages,
        CompactionReason::BelowThreshold,
      );
    }
    let last_overhead = self.get_state_snapshot(session_key).last_overhead;
    // 预算 = 原始预算 − 上一轮 overhead。overhead ≥ 原始预算时
    // **退化为原始预算**：不因 prompt 过大而把预算
    // 压成 0——预算为 0 会让「历史是否超预算」的判定永远为真，导致每轮
    // 都触发压缩。
    let budget = match raw_budget.saturating_sub(last_overhead) {
      0 => {
        tracing::warn!(
          session_key = %session_key,
          raw_budget,
          last_overhead,
          "overhead exceeds raw budget; using raw budget as fallback"
        );
        raw_budget
      }
      budget => budget,
    };

    if estimated <= budget {
      tracing::debug!(
        session_key = %session_key,
        estimated,
        budget,
        messages = messages.len(),
        "compaction below threshold; skipping"
      );
      return CompactionOutcome::noop(
        messages,
        CompactionReason::BelowThreshold,
      );
    }

    // 切分前预算：与触发预算同源扣减 overhead，recent 占比 keep_recent_ratio。
    // 合成 User 消息的估算（轮内切分 / 空 recent 时补入）也在此预留。
    let recent_base = match raw_budget.saturating_sub(last_overhead) {
      0 => raw_budget,
      base => base,
    };
    let synthetic_cost = estimate_tokens(&[Self::synthetic_user_message()]);
    let scaled = (recent_base as f64 * config.keep_recent_ratio) as usize;
    let recent_budget = scaled.saturating_sub(synthetic_cost).max(1);

    // 轮切分（安全边界：User 边界 ∪ ToolResult→Assistant 边界 ∪ 完整序列末尾）
    let Some((prefix, recent)) = split_prefix(messages, recent_budget) else {
      self.log_uncompressed(
        session_key,
        "no split",
        config,
        &self.effective_summarizer(config),
        &[],
        estimated,
        budget,
        0,
        0,
      );
      return CompactionOutcome::noop(messages, CompactionReason::NoSplit);
    };
    let user_turns = messages
      .iter()
      .filter(|message| matches!(message, Message::User(_)))
      .count();
    Self::log_uncompressed_if_forced(
      session_key,
      prefix,
      recent,
      recent_budget,
      user_turns,
    );

    // 判定路径（滞回 / 冷却 / 复用 last_summary）
    // 压缩三态统计"已压缩量"：本轮被移出视图的 prefix 估算
    let prefix_tokens = estimate_tokens(prefix);
    // 取出当前状态快照后按判定结果更新；冷却与滞回判定次数不调用 LLM。
    let state = self
      .states
      .get(session_key)
      .map(|entry| entry.clone())
      .unwrap_or_default();

    // 复用抑制前提：有旧摘要，且本次被切出的 prefix 全部位于旧检查点
    // 覆盖范围内。新增内容落入 prefix 但位于检查点之后时，冷却 / 滞回
    // 不得静默丢弃——跳过抑制、走增量摘要路径覆盖新增段。
    let cut = prefix.len();
    let checkpoint_covered =
      match locate_checkpoint(messages, state.checkpoint_fingerprint) {
        // checkpoint 就是 prefix 最后一条或在 recent 内 → prefix 全覆盖
        Some(index) if index + 1 >= cut => true,
        // checkpoint 在 prefix 内更早位置 → 之后存在未覆盖新增段
        Some(_) => false,
        // 指纹丢失 → 覆盖未知，不抑制（build_summary_input 会回退全量）
        None => false,
      };
    if state.last_summary.is_none() || !checkpoint_covered {
      // 无旧摘要或存在未覆盖新增段：直接进入摘要尝试链
    } else {
      // 冷却期（顺序）：先递减 -1，再跳过摘要调用，注入 last_summary
      if state.cooldown_checks_left > 0 {
        return self.reuse_summary(
          session_key,
          prefix,
          recent,
          &state,
          CompactionReason::CooldownSuppressed,
        );
      }

      // 滞回判定：last_trigger_tokens == 0（首次）或增长达 hysteresis 倍才重算
      let hysteresis_ok = state.last_trigger_tokens == 0
        || (estimated as f64)
          >= (state.last_trigger_tokens as f64 * config.hysteresis_ratio);
      if !hysteresis_ok {
        tracing::debug!(
          session_key = %session_key,
          estimated,
          last_trigger = state.last_trigger_tokens,
          ratio = config.hysteresis_ratio,
          "compaction within hysteresis band; reusing last summary"
        );
        return self.reuse_summary(
          session_key,
          prefix,
          recent,
          &state,
          CompactionReason::HysteresisSuppressed,
        );
      }
    }

    // 候选按配置解析（同 id 去重）；总截止时间整条链共享。
    let rebuild = self.should_rebuild(&state, config);
    let candidates = self.summary_candidates(config);
    let deadline =
      Instant::now() + Duration::from_secs(config.summary_timeout_secs);
    let mut summary: Option<(String, serde_json::Value, &ModelId)> = None;
    let mut attempted: Vec<String> = Vec::new();
    for candidate in &candidates {
      // 取消是终止信号，不视为摘要模型故障：不降级、不计数，直接放行未压缩视图
      if cancel.as_ref().is_some_and(|token| token.is_cancelled()) {
        tracing::info!(
          session_key = %session_key,
          "summary cancelled; returning uncompacted view"
        );
        return CompactionOutcome::noop(messages, CompactionReason::Cancelled);
      }
      let remaining = deadline.saturating_duration_since(Instant::now());
      if remaining.is_zero() {
        tracing::warn!(
          session_key = %session_key,
          attempted_models = ?attempted,
          "summary chain deadline exhausted; skipping remaining candidates"
        );
        break;
      }
      attempted.push(candidate.as_str().to_string());

      let Some(summary_input) =
        self.build_summary_input(messages, prefix, &state, rebuild, config)
      else {
        // 活动 User 组自身超摘要输入上限：放弃摘要，走任务目标安全回退
        tracing::warn!(
          session_key = %session_key,
          "summary input below minimum; active user group exceeds limit"
        );
        break;
      };
      let instruction = if rebuild {
        FULL_SUMMARY_INSTRUCTION
      } else {
        INCREMENTAL_SUMMARY_INSTRUCTION
      };
      let tracked_hint = self.update_tracked_files(session_key, prefix);
      let instruction = append_tracked_files_hint(instruction, &tracked_hint);

      tracing::info!(
        session_key = %session_key,
        estimated,
        budget,
        truncated = prefix.len(),
        rebuild,
        incremental = !rebuild && state.last_summary.is_some(),
        model = %candidate,
        "compaction summary requested"
      );

      let outcome = tokio::time::timeout(
        remaining,
        self.run_summarize(
          &summary_input,
          &instruction,
          candidate,
          cancel.clone(),
        ),
      )
      .await;
      match outcome {
        Ok(Ok((text, value))) => {
          summary = Some((text, value, candidate));
          break;
        }
        Ok(Err(err)) => {
          tracing::warn!(
            session_key = %session_key,
            model = %candidate,
            reason = %err,
            "summary candidate failed"
          );
        }
        Err(_elapsed) => {
          // 记为本次候选拿到的超时预算，而不是超时后的剩余时间
          tracing::warn!(
            session_key = %session_key,
            model = %candidate,
            candidate_timeout_secs = remaining.as_secs(),
            "summary candidate timed out"
          );
        }
      }
    }

    let truncated = prefix.len();
    let prefix_recent = recent.to_vec();

    if let Some((text, value, model)) = summary {
      let mut summary_text = text.trim().to_string();
      let chars = summary_text.chars().count();
      if chars > config.max_summary_chars {
        summary_text = summary_text
          .chars()
          .take(config.max_summary_chars)
          .collect();
      }

      // 更新状态：新指纹 / 摘要 / 截断 / 滞回基准 / 冷却 / 重建计数
      let checkpoint = prefix.last().map(fingerprint_message).unwrap_or(0);
      // 覆盖前判定是否为增量成功（全量重建后必须归零计数）
      let was_incremental = !rebuild && state.last_summary.is_some();
      let mut state_entry =
        self.states.entry(session_key.to_string()).or_default();
      state_entry.last_trigger_tokens = estimated;
      state_entry.cooldown_checks_left = config.cooldown_checks;
      state_entry.last_summary = Some(summary_text.clone());
      state_entry.last_summary_json = Some(value.clone());
      state_entry.checkpoint_fingerprint = checkpoint;
      state_entry.last_truncated = truncated;
      state_entry.summary_age_checks = 0;
      state_entry.consecutive_summary_failures = 0;
      if rebuild {
        state_entry.incremental_count = 0;
      } else if was_incremental {
        state_entry.incremental_count =
          state_entry.incremental_count.saturating_add(1);
      }
      drop(state_entry);

      // 写摘要旁路记录（失败只告警，不影响产出）；保留集按真实 recent
      // 计算（合成消息尚未插入），随后才插入合成 User 消息——指纹、
      // 增量定位与旁路记录均不感知合成消息。
      self
        .write_compaction_record(
          session_key,
          &summary_text,
          checkpoint,
          model.as_str(),
          Some(&value),
          recent,
        )
        .await;

      let mut final_messages = prefix_recent;
      if matches!(final_messages.first(), Some(Message::Assistant(_)))
        || final_messages.is_empty()
      {
        final_messages.insert(0, Self::synthetic_user_message());
      }

      tracing::info!(
        session_key = %session_key,
        truncated,
        summary_chars = summary_text.chars().count(),
        rebuild,
        model = %model,
        "summary generated successfully"
      );
      return CompactionOutcome {
        messages: final_messages,
        summary: Some(summary_text),
        truncated,
        reason: CompactionReason::Summarized,
        rebuild,
        fallback_hint: false,
        outdated_hint: None,
        compressed_tokens: prefix_tokens,
      };
    }

    // 取消路径已在循环内提前返回；此处均为真实摘要故障。
    let failures = {
      let mut entry = self.states.entry(session_key.to_string()).or_default();
      entry.consecutive_summary_failures =
        entry.consecutive_summary_failures.saturating_add(1);
      entry.consecutive_summary_failures
    };

    // defer 预判：保守估算完整请求（消息 + system overhead + 输出预留 + 余量）
    // 是否仍不超主模型窗口。预判不含工具 schema 与 provider 固定开销，
    // 不能替代 Gateway 的最终门禁。
    let defer_ok = self.defer_budget_ok(messages, last_overhead);
    if failures < 2 && defer_ok {
      self.log_uncompressed(
        session_key,
        "defer",
        config,
        &self.effective_summarizer(config),
        &attempted,
        estimated,
        budget,
        user_turns,
        failures,
      );
      // 不更新滞回基准与冷却：避免摘要失败被「冷冻」
      return CompactionOutcome::noop(
        messages,
        CompactionReason::SummaryDeferred,
      );
    }

    // 滑窗回退：保留集从最后一个 User 边界起（任务目标保证），预算内扩展
    let retain_budget = self.defer_visible_budget(last_overhead);
    let final_messages = sliding_window_retain(messages, retain_budget);
    let dropped = messages.len().saturating_sub(final_messages.len());
    tracing::warn!(
      session_key = %session_key,
      attempted_models = ?attempted,
      consecutive_failures = failures,
      truncated = dropped,
      "summary failed after retries; falling back to sliding window"
    );
    self.apply_no_summary_state(session_key, estimated, dropped, config);
    CompactionOutcome {
      messages: final_messages,
      summary: None,
      truncated: dropped,
      reason: CompactionReason::SummaryFailed,
      rebuild: false,
      fallback_hint: true,
      outdated_hint: None,
      compressed_tokens: prefix_tokens,
    }
  }

  /// 构造合成 User 消息（轮内切分 / 空 recent 时补入发送视图）。
  pub(crate) fn synthetic_user_message() -> Message {
    Message::User(UserMessage {
      visibility: None,
      content: UserContent::Text(SYNTHETIC_USER_TEXT.to_string()),
      timestamp: 0,
    })
  }

  /// defer 预判：保守估算完整请求是否仍不超主模型窗口。
  ///
  /// 可见规则 = 消息估算 + system overhead + 输出预留 + 安全余量；
  /// 不含工具 schema 与 provider 固定开销（Compactor 不可见），
  /// 不能替代 Gateway 的最终门禁。信息不足时按超预算处理（不允许 defer）。
  pub(crate) fn defer_budget_ok(
    &self,
    messages: &[Message],
    last_overhead: usize,
  ) -> bool {
    let window = self.model.context_window as usize;
    if window == 0 || self.model.max_tokens == 0 {
      return false;
    }
    let projected = estimate_tokens(messages)
      .saturating_add(last_overhead)
      .saturating_add(self.model.max_tokens as usize)
      .saturating_add(DEFER_SAFETY_MARGIN_TOKENS);
    projected <= window
  }
}
