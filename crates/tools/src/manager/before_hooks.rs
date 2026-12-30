use super::*;

impl ToolManager {
  /// before 钩子链：按注册顺序执行，返回（可能改参后的）参数。
  ///
  /// 短路语义：任何 `Deny` / `Ask` / 超时 / panic 收敛出的拒绝立即终止
  /// 链并返回 `tool.denied`（工具不执行，后续 after 链也不执行）；
  /// `Allow { Some }` 改参后重新过 schema 校验（失败按 Deny），下一
  /// 钩子看到改后参数。拒绝不计熔断（策略拒绝非工具故障）。
  pub(crate) async fn run_before_chain(
    &self,
    call: &ToolCall,
    args: serde_json::Value,
    ctx: &ToolContext,
    validator: Option<&CompiledValidator>,
  ) -> RiboResult<serde_json::Value> {
    let name = call.name.as_str();
    let mut working = call.clone();
    working.arguments = args;

    let hooks = self.hooks.read().expect("hook lock poisoned").clone();
    for hook in &hooks {
      let started = Instant::now();
      let outcome =
        Self::run_before_hook(hook, &working, ctx, self.hook_timeout).await;
      let duration = started.elapsed();
      match outcome {
        HookOutcome::Done(BeforeDecision::Allow { args: None }) => {
          self.emit_audit(
            call,
            HookPhase::Before,
            "allow",
            None,
            duration.as_millis(),
            &working.arguments,
          );
        }
        HookOutcome::Done(BeforeDecision::Allow {
          args: Some(new_args),
        }) => {
          working.arguments = new_args;
          // 改参后重新过 schema 校验（教程改完不校验是 Pi 的取舍，
          // ribo 保留校验更安全）；失败按 Deny 收敛。
          if let Some(v) = validator
            && let Err(e) =
              schema::validate_arguments(name, v, &working.arguments)
          {
            let reason = format!(
              "hook-modified arguments failed schema validation: {}",
              e.message()
            );
            self.emit_audit(
              call,
              HookPhase::Before,
              "deny",
              Some(reason.clone()),
              duration.as_millis(),
              &working.arguments,
            );
            return Err(denied(name, reason));
          }
          self.emit_audit(
            call,
            HookPhase::Before,
            "allow",
            None,
            duration.as_millis(),
            &working.arguments,
          );
        }
        HookOutcome::Done(BeforeDecision::Deny { reason }) => {
          self.emit_audit(
            call,
            HookPhase::Before,
            "deny",
            Some(reason.clone()),
            duration.as_millis(),
            &working.arguments,
          );
          return Err(denied(name, reason));
        }
        HookOutcome::Done(BeforeDecision::Ask) => {
          // 转人工审批：通道未装配时维持 fail-closed 拒绝
          return self
            .resolve_ask(call, ctx, None, None, validator, working.arguments)
            .await;
        }
        HookOutcome::TimedOut => {
          let reason =
            format!("before hook timed out after {:?}", self.hook_timeout);
          self.emit_audit(
            call,
            HookPhase::Before,
            "hook_timeout",
            Some(reason.clone()),
            duration.as_millis(),
            &working.arguments,
          );
          return Err(denied(name, reason));
        }
        HookOutcome::Panicked => {
          let reason = "before hook panicked; denied (fail-closed)".to_string();
          self.emit_audit(
            call,
            HookPhase::Before,
            "hook_panicked",
            Some(reason.clone()),
            duration.as_millis(),
            &working.arguments,
          );
          return Err(denied(name, reason));
        }
      }
    }

    // 注册钩子全部走完且无 Deny/Ask 才到达这里；语义：命中即停、
    // 授权不豁免策略（GrantHook 的 Allow 不短路链）、用户钩子只能
    // 收紧不能放宽。
    let policy = self
      .risk_policy
      .read()
      .expect("risk policy lock poisoned")
      .clone();
    if let Some(policy) = policy {
      let started = Instant::now();
      match policy.evaluate(name, &working.arguments) {
        None | Some(crate::approval::RiskAction::Allow) => {}
        Some(crate::approval::RiskAction::Deny { reason }) => {
          self.emit_audit(
            call,
            HookPhase::Before,
            "risk_policy_deny",
            Some(reason.clone()),
            started.elapsed().as_millis(),
            &working.arguments,
          );
          return Err(denied(name, reason));
        }
        Some(crate::approval::RiskAction::Ask {
          suggested_edit,
          note: policy_note,
        }) => {
          return self
            .resolve_ask(
              call,
              ctx,
              suggested_edit,
              policy_note,
              validator,
              working.arguments,
            )
            .await;
        }
      }
    }

    Ok(working.arguments)
  }

  /// 处理一次「转人工审批」（before 钩子 `Ask` 或链尾策略 `Ask`）。
  ///
  /// 通道未装配（非交互模式）时维持 fail-closed 拒绝，行为与未接入
  /// 审批的历史版本一致；已装配时挂起等待决策：
  ///
  /// - `Approve` → 放行（即席授权落盘由通道实现方完成）；
  /// - `Deny` → 拒绝（人工备注并入理由回灌）；
  /// - `Edit` → 新参数重过 schema 校验，失败保持挂起等待再次决策，
  ///   累计失败达 [`ToolManagerConfig::max_edit_retries`] 后拒绝；
  /// - 通道故障（`None` 回执）→ fail-closed 拒绝，不重试不放行；
  /// - 等待超时 → fail-closed 拒绝（reason 标注超时）；
  /// - 等待期间取消 → `tool.cancelled`（回合以取消语义收敛）。
  pub(crate) async fn resolve_ask(
    &self,
    call: &ToolCall,
    ctx: &ToolContext,
    suggested_edit: Option<serde_json::Value>,
    policy_note: Option<String>,
    validator: Option<&CompiledValidator>,
    args: serde_json::Value,
  ) -> RiboResult<serde_json::Value> {
    let name = call.name.as_str();
    let Some(channel) = ctx.approval() else {
      // 非交互模式：无审批通道，fail-closed 拒绝
      let reason =
        "approval requested (ask) but no interactive channel; denied (fail-closed)"
          .to_string();
      self.emit_audit(
        call,
        HookPhase::Before,
        "approval_deny",
        Some(reason.clone()),
        0,
        &args,
      );
      return Err(denied(name, reason));
    };

    // 请求标识一次生成、改参重试复用（审计靠 request_id 串联）
    let request_id = crate::approval::next_request_id();
    let mut current = args;
    for attempt in 0..=self.max_edit_retries {
      let request = crate::approval::ApprovalRequest {
        request_id: request_id.clone(),
        session_key: ctx.session_key().unwrap_or_default().to_string(),
        run_id: ctx.run_id().map(str::to_string),
        tool: call.name.clone(),
        call_id: call.id.clone(),
        args_display: crate::approval::args_display(&current),
        suggested_edit: suggested_edit.clone(),
        reason: policy_note.clone().unwrap_or_default(),
        question: None,
      };
      self.emit_audit(
        call,
        HookPhase::Before,
        "approval_request",
        None,
        0,
        &current,
      );

      // 决策 / 超时 / 取消三路竞争：取消优先收敛，超时 fail-closed
      let started = Instant::now();
      let outcome = tokio::select! {
        biased;
        _ = ctx.signal().cancelled() => {
          self.emit_audit(
            call,
            HookPhase::Before,
            "approval_cancelled",
            None,
            started.elapsed().as_millis(),
            &current,
          );
          return Err(cancelled(name));
        }
        _ = tokio::time::sleep(self.approval_timeout) => {
          let reason = format!(
            "approval timeout after {:?}; denied (fail-closed)",
            self.approval_timeout
          );
          self.emit_audit(
            call,
            HookPhase::Before,
            "approval_timeout",
            Some(reason.clone()),
            started.elapsed().as_millis(),
            &current,
          );
          return Err(denied(name, reason));
        }
        outcome = channel.request(request) => outcome,
      };

      match outcome {
        Some(crate::approval::ApprovalOutcome::Approve { .. }) => {
          self.emit_audit(
            call,
            HookPhase::Before,
            "approval_approve",
            None,
            started.elapsed().as_millis(),
            &current,
          );
          return Ok(current);
        }
        Some(crate::approval::ApprovalOutcome::Deny { note }) => {
          let reason = match note {
            Some(note) => format!("denied by operator: {note}"),
            None => "denied by operator".to_string(),
          };
          self.emit_audit(
            call,
            HookPhase::Before,
            "approval_deny",
            Some(reason.clone()),
            started.elapsed().as_millis(),
            &current,
          );
          return Err(denied(name, reason));
        }
        Some(crate::approval::ApprovalOutcome::Edit { args, note }) => {
          // 改参重过 schema 校验：失败保持挂起等待再次决策（不写审计）
          if let Some(v) = validator
            && let Err(e) = schema::validate_arguments(name, v, &args)
          {
            tracing::warn!(
              tool = %name,
              request_id = %request_id,
              attempt = attempt,
              error = %e.message(),
              "approval edit failed schema validation");
            continue;
          }
          tracing::info!(
            tool = %name,
            request_id = %request_id,
            "tool call approved with edited arguments");
          current = args;
          self.emit_audit(
            call,
            HookPhase::Before,
            "approval_edit",
            note,
            started.elapsed().as_millis(),
            &current,
          );
          return Ok(current);
        }
        // 风险审批路径不应收到人类提问回执；按 fail-closed 拒绝处理。
        Some(crate::approval::ApprovalOutcome::Answer(_)) => {
          let reason =
            "unexpected answer outcome for tool approval; denied (fail-closed)"
              .to_string();
          self.emit_audit(
            call,
            HookPhase::Before,
            "approval_deny",
            Some(reason.clone()),
            started.elapsed().as_millis(),
            &current,
          );
          return Err(denied(name, reason));
        }
        // 通道故障：fail-closed 拒绝，不重试不放行
        None => {
          let reason =
            "approval channel unavailable; denied (fail-closed)".to_string();
          self.emit_audit(
            call,
            HookPhase::Before,
            "approval_deny",
            Some(reason.clone()),
            started.elapsed().as_millis(),
            &current,
          );
          return Err(denied(name, reason));
        }
      }
    }

    // 改参失败超限：fail-closed 拒绝，防死循环
    let reason = "too many invalid edits; denied (fail-closed)".to_string();
    tracing::warn!(
      tool = %name,
      request_id = %request_id,
      max_edit_retries = self.max_edit_retries,
      "approval edit retries exhausted");
    self.emit_audit(
      call,
      HookPhase::Before,
      "approval_deny",
      Some(reason.clone()),
      0,
      &current,
    );
    Err(denied(name, reason))
  }
}
