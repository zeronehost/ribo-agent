use super::*;

impl ToolManager {
  /// after 钩子链：按注册顺序执行，链上每个钩子看到最新结果
  /// （`Patch` 后下一钩子看到改后内容）。`EarlyStop` 置位 ctx 的
  /// 批量终止标志并终止链。超时 / panic 按 `Passthrough` 收敛
  /// （保留已执行的原结果，审计留痕）。
  ///
  /// 只覆盖 `result.content`；usage / details / 终止标记保留原值。
  pub(crate) async fn run_after_chain(
    &self,
    call: &ToolCall,
    result: &mut ToolExecutionResult,
    ctx: &ToolContext,
  ) {
    let hooks = self.hooks.read().expect("hook lock poisoned").clone();
    for hook in &hooks {
      let started = Instant::now();
      let outcome =
        Self::run_after_hook(hook, call, result, ctx, self.hook_timeout).await;
      let duration = started.elapsed();
      match outcome {
        HookOutcome::Done(AfterDecision::Passthrough) => {
          self.emit_audit(
            call,
            HookPhase::After,
            "passthrough",
            None,
            duration.as_millis(),
            &call.arguments,
          );
        }
        HookOutcome::Done(AfterDecision::Patch { content }) => {
          result.content = content;
          self.emit_audit(
            call,
            HookPhase::After,
            "patch",
            None,
            duration.as_millis(),
            &call.arguments,
          );
        }
        HookOutcome::Done(AfterDecision::EarlyStop { reason }) => {
          ctx.halt_batch();
          self.emit_audit(
            call,
            HookPhase::After,
            "early_stop",
            Some(reason),
            duration.as_millis(),
            &call.arguments,
          );
          return;
        }
        HookOutcome::TimedOut => {
          self.emit_audit(
            call,
            HookPhase::After,
            "hook_timeout",
            Some(format!(
              "after hook timed out after {:?}",
              self.hook_timeout
            )),
            duration.as_millis(),
            &call.arguments,
          );
        }
        HookOutcome::Panicked => {
          self.emit_audit(
            call,
            HookPhase::After,
            "hook_panicked",
            Some("after hook panicked; original result kept".to_string()),
            duration.as_millis(),
            &call.arguments,
          );
        }
      }
    }
  }

  /// 执行一次工具调用：准入 → 取工具 → 预处理 → 校验 → before 钩子
  /// 链 → 执行 → after 钩子链 → 截断 → 记账。
  ///
  /// 处理流程：
  ///
  /// 1. 熔断准入：打开即拒绝（`tool.rate_limited`）；半开放行的
  ///    探测请求在终结时回报结果；
  /// 2. 参数预处理：`prepare_arguments` 的 `Err` 不计熔断失败
  ///    （入参问题由模型修正，非工具故障）；
  /// 3. Schema 校验：缓存命中才校验；缓存未命中仅告警跳过
  ///    （防御注册链路与缓存不同步的缺陷，不阻断执行）；
  /// 4. before 钩子链：放行 / 拒绝 / 改参（改参重过校验）；拒绝
  ///    返回 `tool.denied`（不计熔断，归还探测资格）；
  /// 5. 执行与取消竞争：取消优先于完成，二者均不计熔断失败；
  /// 6. after 钩子链：改写内容 / 提前终止（超时 / panic 保留原结果）；
  /// 7. 截断与记账：成功闭合熔断计数；业务失败计入并原样透传错误
  ///    （上层转为 `is_error` 结果回灌模型）。
  ///
  /// # Errors
  ///
  /// - 熔断打开 → `tool.rate_limited`；
  /// - 工具未注册 → `tool.not_found`；
  /// - 预处理 / 校验失败 → `tool.invalid_arguments`；
  /// - before 钩子拒绝（含 fail-closed 收敛）→ `tool.denied`；
  /// - 被取消 → `tool.cancelled` 或工具自身的取消错误码；
  /// - 执行失败 → 工具错误原样透传。
  ///
  /// # Panics
  ///
  /// 校验器缓存读锁中毒时 panic（同 [`ToolManager::register`]）。
  pub async fn execute(
    &self,
    call: &ToolCall,
    ctx: &ToolContext,
  ) -> RiboResult<ToolExecutionResult> {
    let name = call.name.as_str();

    // 熔断准入
    // probe 标记本请求是否为半开探测：终结时需回报，取消时需归还资格。
    let probe = match self.circuit.admit() {
      Admission::Allow => false,
      Admission::AllowProbe => true,
      Admission::Reject => {
        tracing::warn!(tool = %name, "tool execution rejected: circuit open");
        return Err(rate_limited(name));
      }
    };

    // 取工具（未注册不记账，属用法错误）
    let Some(tool) = self.registry.get(name) else {
      return Err(not_found(name));
    };

    // 参数预处理（入参问题不计熔断失败）
    // 预处理失败属入参错误：记 warn 供排查，但不计入熔断失败
    let args =
      tool
        .prepare_arguments(call.arguments.clone())
        .inspect_err(|e| {
          tracing::warn!(
            tool = %name, code = %e.code(), error = %e.message(),
            "tool prepare_arguments failed"
          );
        })?;

    // 上游工具调用模板残留检测：GLM 等模型可能把 XML 标签混入
    // function.arguments 字符串，导致合法 JSON 但参数值被污染。
    // 仅当同一批参数同时出现 <tool_call> 与 <arg_key>/<arg_value> 时判定，
    // 避免误伤正常文档或代码中单独出现的标签文本。
    if has_upstream_tool_markup(&args) {
      tracing::warn!(tool = %name, "upstream tool call markup detected in arguments");
      return Err(invalid_arguments(
        name,
        "upstream tool call markup detected in arguments; \
         regenerate the call using plain JSON arguments",
      ));
    }

    // Schema 校验（读锁内取缓存副本，缩小临界区）
    let validator = {
      let guard = self.validators.read().expect("validator lock poisoned");
      guard.get(name).cloned()
    };
    if let Some(v) = &validator {
      // 校验失败同样属入参错误：warn 记录后原样返回，不计熔断
      schema::validate_arguments(name, v, &args).inspect_err(|e| {
        tracing::warn!(
          tool = %name, code = %e.code(), error = %e.message(),
          "tool arguments failed schema validation"
        );
      })?;
    } else {
      tracing::warn!(tool = %name, "validator cache miss, skip schema validation");
    }

    // before 钩子链（schema 校验后、执行前；改参重过校验）
    // 策略拒绝不是工具故障：不计熔断，归还探测资格。
    let args = match self
      .run_before_chain(call, args, ctx, validator.as_ref())
      .await
    {
      Ok(args) => args,
      Err(err) => {
        if probe {
          self.circuit.abort_probe();
        }
        tracing::info!(
          tool = %name, call_id = %call.id, code = %err.code(),
          "tool execution denied by hook chain"
        );
        return Err(err);
      }
    };

    // 执行与取消竞争
    // biased 保证取消信号优先被轮询；工具实例克隆进 select 分支，
    // 与管理器生命周期解耦。args 副本供 after 链还原工作副本。
    let tool = tool.clone();
    let ctx_signal = ctx.signal().clone();
    let args_for_after = args.clone();
    let outcome = tokio::select! {
      biased;
      _ = ctx_signal.cancelled() => None,
      result = tool.execute(&call.id, args, ctx) => Some(result),
    };

    // 终结记账
    match outcome {
      Some(Ok(mut result)) => {
        self.circuit.record_success();
        // after 钩子链（截断层之前；Patch 后仍过截断兜底，
        // 钩子无法借 Patch 绕过截断）。执行失败路径不进入本相位。
        let mut after_call = call.clone();
        after_call.arguments = args_for_after;
        self.run_after_chain(&after_call, &mut result, ctx).await;
        tracing::info!(tool = %name, call_id = %call.id, "tool executed");
        self.truncate_success(&mut result, name);
        Ok(result)
      }
      Some(Err(e)) if e.code() == CANCELLED => {
        // 取消不是业务失败：只归还探测资格，不污染熔断统计。
        if probe {
          self.circuit.abort_probe();
        }
        tracing::warn!(tool = %name, call_id = %call.id, "tool execution cancelled");
        Err(e)
      }
      Some(Err(e)) => {
        // 白名单分支
        // 命中 non_counting_codes 的失败不计入熔断记账：半开探测需归还
        // 探测资格（与取消路径一致），避免探测资格永久占用。
        if self.non_counting_codes.contains(&e.code()) {
          if probe {
            self.circuit.abort_probe();
          }
          tracing::warn!(
            tool = %name, call_id = %call.id, code = %e.code(), error = %e.message(),
            "tool execution failed (non-counting code)"
          );
          // 日志已记录全文；回灌模型的错误文本截断，保留错误码与上下文。
          return Err(self.truncate_error(&e, name));
        }
        self.circuit.record_failure();
        tracing::error!(tool = %name, call_id = %call.id, code = %e.code(), error = %e.message(), "tool execution failed");
        // 日志已记录全文；回灌模型的错误文本截断，保留错误码与上下文。
        Err(self.truncate_error(&e, name))
      }
      None => {
        // select 中取消先到：归还探测资格并合成取消错误。
        if probe {
          self.circuit.abort_probe();
        }
        tracing::warn!(tool = %name, call_id = %call.id, "tool execution cancelled");
        Err(cancelled(name))
      }
    }
  }
}
