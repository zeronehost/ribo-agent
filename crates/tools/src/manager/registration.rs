use super::*;

impl ToolManager {
  /// 以默认配置创建管理器（连续失败 5 次熔断，冷却 30 秒）。
  pub fn new() -> Self {
    Self::with_config(ToolManagerConfig::default())
  }

  /// 以指定配置创建管理器。
  ///
  /// # 参数
  ///
  /// - `config`：熔断阈值与冷却时长，见 [`ToolManagerConfig`]。
  pub fn with_config(config: ToolManagerConfig) -> Self {
    let (audit_tx, audit_rx) =
      mpsc::channel(crate::hook::AUDIT_CHANNEL_CAPACITY);
    Self {
      registry: ToolRegistry::default(),
      circuit: Arc::new(CircuitBreaker::new(
        config.failure_threshold,
        config.cooldown,
      )),
      validators: RwLock::new(HashMap::new()),
      non_counting_codes: config.non_counting_codes,
      default_output_limit: config.default_output_limit,
      per_tool_limits: config.per_tool_limits,
      hooks: RwLock::new(Vec::new()),
      risk_policy: RwLock::new(None),
      approval_timeout: config.approval_timeout,
      max_edit_retries: config.max_edit_retries,
      hook_timeout: config.hook_timeout,
      audit_tx,
      audit_rx: Mutex::new(Some(audit_rx)),
    }
  }

  /// 注册决策钩子（追加到链尾；注册顺序即执行顺序）。
  ///
  /// 钩子在每次工具执行时按注册顺序串行调用；重复注册同一实例
  /// 会执行多次，不做去重。
  pub fn register_hook(&self, hook: Arc<dyn ToolHook>) {
    self.hooks.write().expect("hook lock poisoned").push(hook);
  }

  /// 注入链尾风险策略（装配期调用一次；再次调用覆盖）。
  ///
  /// 策略不占 [`ToolManager::register_hook`] 槽位——注册钩子全部
  /// 走完且无 `Deny` / `Ask` 后单独评估，插件运行时动态注册不影响
  /// 兜底位次。评估语义：命中即停、授权不豁免策略、用户钩子只能
  /// 收紧不能放宽。
  pub fn set_risk_policy(&self, policy: Arc<dyn crate::approval::RiskPolicy>) {
    *self.risk_policy.write().expect("risk policy lock poisoned") =
      Some(policy);
  }

  /// 取走钩子审计事件接收端（一次性；再次调用返回 `None`）。
  ///
  /// 供宿主审计日志在装配期调用一次并独占消费；不取走时事件
  /// 在发送端丢弃（有界队列 + `try_send`，绝不阻塞执行链）。
  pub fn take_audit_events(&self) -> Option<mpsc::Receiver<HookAuditEvent>> {
    self.audit_rx.lock().expect("audit lock poisoned").take()
  }

  /// 注册工具：先编译其入参 Schema，再入注册表并缓存校验器。
  ///
  /// Schema 非法时整体失败——带病注册的工具会在首次执行时才暴露
  /// 校验问题，注册期拦截能把错误前移到部署阶段。
  ///
  /// # Errors
  ///
  /// - 入参 Schema 非法 → `tool.invalid_arguments`；
  /// - 同名工具已注册 → `tool.already_registered`（此时校验器不缓存）。
  ///
  /// # Panics
  ///
  /// 校验器缓存写锁中毒时 panic（持锁期间发生 panic 才会中毒，
  /// 此时管理器内部状态已无法保证一致）。
  pub fn register(&self, tool: Arc<dyn AgentTool>) -> RiboResult<()> {
    let name = tool.schema().name.clone();

    // Schema 编译（失败则拒绝注册）
    let validator = schema::compile_validator(&tool.schema().input_schema)
      .map_err(|e| {
        tracing::warn!(
          tool = %name,
          error = %e,
          "tool registration failed: invalid input schema");
        e
      })?;

    // 入注册表 + 缓存校验器
    self.registry.registry(tool)?;
    self
      .validators
      .write()
      .expect("validator lock poisoned")
      .insert(name, validator);

    Ok(())
  }

  /// 原子批量注册：全量预检（Schema 编译 + 重名检查）后一次性写入。
  ///
  /// 与逐个调用 [`ToolManager::register`] 的区别在于**原子性**：批次内
  /// 任意工具预检失败（Schema 非法、批内重名、与已注册工具冲突）时，
  /// **不写入任何工具**（零写入），适合插件等「全成或全不成」的注册
  /// 场景。
  ///
  /// # Errors
  ///
  /// - 批次内任一工具入参 Schema 非法 → `tool.invalid_arguments`；
  /// - 批内重名或与已注册工具冲突 → `tool.already_registered`。
  ///
  /// # Panics
  ///
  /// 预检通过后的写入阶段理论上不会失败（预检已排除所有可预期冲突）；
  /// 若因并发竞争导致单个工具写入失败，返回该错误且已完成写入的工具
  /// 保持注册状态。
  pub fn register_batch(
    &self,
    tools: Vec<Arc<dyn AgentTool>>,
  ) -> RiboResult<()> {
    // 全量预检（零写入）
    // 批内重名用 HashSet 检测；与已有工具的冲突经注册表查询确认；
    // Schema 编译在预检期完成，通过后随写入阶段直接入缓存。
    let mut seen: HashSet<String> = HashSet::with_capacity(tools.len());
    let mut prepared: Vec<(String, Arc<dyn AgentTool>, CompiledValidator)> =
      Vec::with_capacity(tools.len());
    for tool in &tools {
      let name = tool.schema().name.clone();
      if !seen.insert(name.clone()) || self.registry.get(&name).is_some() {
        tracing::warn!(tool = %name, "batch registration refused: duplicate tool");
        return Err(already_registered(name));
      }
      let validator = schema::compile_validator(&tool.schema().input_schema)?;
      prepared.push((name, tool.clone(), validator));
    }

    // 写入（注册表 + 校验器缓存）
    // 写锁中毒时改用 into_inner 取回守卫继续写入：HashMap 本身未被破坏，
    // 中毒仅代表其他线程在持锁期间 panic，放弃整批写入反而扩大故障面。
    let mut cache = self
      .validators
      .write()
      .unwrap_or_else(PoisonError::into_inner);
    for (name, tool, validator) in prepared {
      self.registry.registry(tool)?;
      cache.insert(name, validator);
    }
    Ok(())
  }

  /// 按工具名前缀批量注销，并同步清理其校验器缓存，返回移除数量。
  ///
  /// 典型用途：按插件 ID 前缀（`{plugin_id}__`）一次性移除该插件的
  /// 全部工具。
  ///
  /// # Panics
  ///
  /// 校验器缓存写锁中毒时 panic（持锁期间发生 panic 才会中毒，
  /// 此时管理器内部状态已无法保证一致）。
  pub fn unregister_by_prefix(&self, prefix: &str) -> usize {
    let removed = self.registry.unregister_by_prefix(prefix);
    // 仅在确实移除了工具时才动缓存，避免无谓的写锁竞争
    if removed > 0 {
      self
        .validators
        .write()
        .expect("validator lock poisoned")
        .retain(|name, _| !name.starts_with(prefix));
    }
    tracing::info!(prefix = %prefix, removed = removed, "tools unregistered by prefix");
    removed
  }

  /// 注销工具并清除其校验器缓存。
  ///
  /// # Errors
  ///
  /// 工具不存在 → `tool.not_found`（此时缓存无需清理）。
  ///
  /// # Panics
  ///
  /// 校验器缓存写锁中毒时 panic（同 [`ToolManager::register`]）。
  pub fn unregister(&self, name: &str) -> RiboResult<()> {
    self.registry.unregister(name)?;
    self
      .validators
      .write()
      .expect("validator lock poisoned")
      .remove(name);
    Ok(())
  }

  /// 按名称取工具实例。
  pub fn get(&self, name: &str) -> Option<Arc<dyn AgentTool>> {
    self.registry.get(name)
  }

  /// 取全部工具实例（顺序不定）。
  pub fn list(&self) -> Vec<Arc<dyn AgentTool>> {
    self.registry.list()
  }

  /// 取全部工具声明（按名称排序，供组装模型请求的 tools 段）。
  pub fn get_tool_schemas(&self) -> Vec<ToolSchema> {
    self.registry.schemas()
  }

  /// 读取指定工具生效的输出上限：精确匹配优先，未命中用默认。
  pub fn output_limit_for(&self, tool: &str) -> &ToolOutputLimit {
    limit_for(tool, &self.default_output_limit, &self.per_tool_limits)
  }

  /// 对成功结果回灌模型的文本块执行统一截断；`details` 不进上下文，不动。
  pub(crate) fn truncate_success(
    &self,
    result: &mut ToolExecutionResult,
    tool: &str,
  ) {
    let limit = self.output_limit_for(tool).clone();
    truncate_outputs(&mut result.content, &limit, tool);
  }

  /// 截断错误的 message 回灌文本；保留 domain / code / severity / context，
  /// `source` 不拷贝——工具错误不携带 source，且 tracing 已在截断前记录全文。
  pub(crate) fn truncate_error(
    &self,
    err: &ra_core::error::RiboError,
    tool: &str,
  ) -> ra_core::error::RiboError {
    let limit = self.output_limit_for(tool).clone();
    let truncated = truncate_text(err.message(), &limit, tool);
    if !truncated.changed {
      return err.clone();
    }
    let mut rebuilt =
      ra_core::error::RiboError::new(err.domain(), err.code(), truncated.text)
        .with_severity(err.severity().clone());
    if let Some(context) = err.context() {
      for (k, v) in context {
        rebuilt = rebuilt.with_context(k, v);
      }
    }
    rebuilt
  }

  /// 发送一条审计事件（非阻塞；无订阅端或满载即丢弃）。
  pub(crate) fn emit_audit(
    &self,
    call: &ToolCall,
    phase: HookPhase,
    decision: &str,
    reason: Option<String>,
    duration_ms: u128,
    args: &serde_json::Value,
  ) {
    let event = HookAuditEvent {
      tool: call.name.clone(),
      call_id: call.id.clone(),
      phase,
      decision: decision.to_string(),
      reason,
      duration_ms: duration_ms.min(u64::MAX as u128) as u64,
      arg_keys: arg_keys_digest(args),
    };
    if let Err(err) = self.audit_tx.try_send(event) {
      tracing::debug!(error = %err, "hook audit event dropped");
    }
  }

  /// 执行单个 before 钩子：超时与 panic 隔离（poll 层 catch_unwind）。
  ///
  /// - 钩子正常返回 → `Done(decision)`；
  /// - 超时 → `TimedOut`；panic → `Panicked`。两者由调用方按 `Deny`
  ///   收敛（fail-closed），不能让主循环崩溃或在钩子失败时放行。
  pub(crate) async fn run_before_hook(
    hook: &Arc<dyn ToolHook>,
    call: &ToolCall,
    ctx: &ToolContext,
    timeout: Duration,
  ) -> HookOutcome<BeforeDecision> {
    let fut = std::panic::AssertUnwindSafe(hook.before_tool_call(call, ctx))
      .catch_unwind();
    match tokio::time::timeout(timeout, fut).await {
      Ok(Ok(decision)) => HookOutcome::Done(decision),
      Ok(Err(_)) => HookOutcome::Panicked,
      Err(_) => HookOutcome::TimedOut,
    }
  }

  /// 执行单个 after 钩子：超时与 panic 隔离同 before，失败按
  /// `Passthrough` 收敛（工具已执行、副作用已发生，保留原结果）。
  pub(crate) async fn run_after_hook(
    hook: &Arc<dyn ToolHook>,
    call: &ToolCall,
    result: &ToolExecutionResult,
    ctx: &ToolContext,
    timeout: Duration,
  ) -> HookOutcome<AfterDecision> {
    let fut =
      std::panic::AssertUnwindSafe(hook.after_tool_call(call, result, ctx))
        .catch_unwind();
    match tokio::time::timeout(timeout, fut).await {
      Ok(Ok(decision)) => HookOutcome::Done(decision),
      Ok(Err(_)) => HookOutcome::Panicked,
      Err(_) => HookOutcome::TimedOut,
    }
  }
}
