//! 工具管理器：注册表 + Schema 校验缓存 + 整体熔断 + 决策钩子的编排层。

use std::{
  collections::{HashMap, HashSet},
  sync::{Arc, Mutex, PoisonError, RwLock},
  time::{Duration, Instant},
};

use futures::FutureExt;
use ra_core::{
  circuit::{Admission, CircuitBreaker},
  error::RiboResult,
  message::{ToolCall, ToolSchema},
};
use tokio::sync::mpsc;

use crate::{
  context::ToolContext,
  error::{
    CANCELLED, DENIED, already_registered, cancelled, denied,
    invalid_arguments, not_found, rate_limited,
  },
  hook::{
    AfterDecision, BeforeDecision, HookAuditEvent, HookPhase, ToolHook,
    arg_keys_digest,
  },
  output_limit::{ToolOutputLimit, limit_for, truncate_outputs, truncate_text},
  registry::ToolRegistry,
  schema::{self, CompiledValidator},
  traits::AgentTool,
  types::ToolExecutionResult,
};

/// 单个钩子的执行结果：正常决策，或超时 / panic 失败。
///
/// 失败由 manager 按 fail-closed 收敛，钩子实现者无需自处理。
enum HookOutcome<T> {
  /// 钩子正常返回的决策。
  Done(T),
  /// 执行超出预算。
  TimedOut,
  /// 执行期间 panic（已被 catch_unwind 捕获）。
  Panicked,
}

/// 工具管理器配置。
#[derive(Clone)]
pub struct ToolManagerConfig {
  /// 熔断阈值：整个工具面连续失败达到该值即打开熔断。
  pub failure_threshold: u64,
  /// 熔断打开后的冷却时长，期满进入半开放行单个探测。
  pub cooldown: Duration,
  /// 不计入熔断记账的错误码白名单。
  ///
  /// 命中任一 code 的执行失败**不调用** `record_failure()`，避免该类
  /// 错误触发整个工具面熔断；匹配规则为错误码字符串**完全相等**，
  /// 不支持前缀通配（防止未来新增错误码意外继承「不计数」语义）。
  ///
  /// 典型用途：`ra-plugins` 在装配期追加 `plugin.plugin_timeout` /
  /// `plugin.plugin_forbidden`——插件超时属系统级、越权属配置/权限类
  /// 错误，连续出现不应拖累内置工具的可用性。
  pub non_counting_codes: Vec<&'static str>,
  /// 工具输出进入模型上下文前的默认截断上限（防失控兜底）。
  pub default_output_limit: ToolOutputLimit,
  /// 按工具名精确覆盖的上限；未命中的工具用 `default_output_limit`。
  pub per_tool_limits: HashMap<String, ToolOutputLimit>,
  /// 每钩子每相位的执行预算；超时按 fail-closed 收敛
  /// （before → Deny，after → Passthrough）。默认 5s。
  pub hook_timeout: Duration,
  /// 审批等待超时（人工审批节奏，独立于钩子预算）。默认 120s。
  pub approval_timeout: Duration,
  /// 同一审批请求改参校验失败上限，超限 fail-closed 拒绝。默认 3。
  pub max_edit_retries: usize,
}

impl Default for ToolManagerConfig {
  /// 默认：连续失败 5 次熔断，冷却 30 秒。
  ///
  /// 白名单默认包含现有不计数错误码（取消 / 入参非法 / 钩子策略拒绝），
  /// 保证「新增白名单字段」不回退既有行为。
  fn default() -> Self {
    Self {
      failure_threshold: 5,
      cooldown: Duration::from_secs(30),
      non_counting_codes: vec![
        "tool.cancelled",
        "tool.invalid_arguments",
        DENIED,
      ],
      default_output_limit: ToolOutputLimit::default(),
      per_tool_limits: HashMap::new(),
      hook_timeout: crate::hook::DEFAULT_HOOK_TIMEOUT,
      approval_timeout: crate::approval::DEFAULT_APPROVAL_TIMEOUT,
      max_edit_retries: crate::approval::DEFAULT_MAX_EDIT_RETRIES,
    }
  }
}

/// 工具管理器：工具调用的统一入口。
///
/// 在 [`ToolRegistry`] 之上叠加两件事：
///
/// - **Schema 校验缓存**：注册期把每个工具的入参声明编译为
///   [`CompiledValidator`] 并缓存，执行期按工具名取用，避免重复编译；
/// - **熔断记账**：整个工具面共享一个 [`CircuitBreaker`]，工具连续
///   失败达到阈值后拒绝后续调用（`tool.rate_limited`），保护下游系统。
///
/// 取消语义：执行与取消信号竞争（`tokio::select!`），取消不计入
/// 熔断失败——取消既非成功也非业务失败。
///
/// 决策钩子：before 链（schema 校验后、执行前）可放行 / 拒绝 / 改参，
/// after 链（执行成功后、截断层前）可改写内容 / 提前终止。钩子按注册
/// 顺序串行，超时 / panic 按 fail-closed 收敛（before → Deny，
/// after → Passthrough），主循环绝不因钩子失败而崩溃或放行。
pub struct ToolManager {
  /// 工具注册表。
  registry: ToolRegistry,
  /// 工具面整体熔断器。
  circuit: Arc<CircuitBreaker>,
  /// 工具名 → 编译期校验器缓存（读多写少，注册/注销时写）。
  validators: RwLock<HashMap<String, CompiledValidator>>,
  /// 不计入熔断记账的错误码白名单（来自 [`ToolManagerConfig`]）。
  non_counting_codes: Vec<&'static str>,
  /// 输出截断默认上限与按工具覆盖（来自 [`ToolManagerConfig`]）。
  default_output_limit: ToolOutputLimit,
  per_tool_limits: HashMap<String, ToolOutputLimit>,
  /// 决策钩子（按注册顺序执行；读多写少）。
  hooks: RwLock<Vec<Arc<dyn ToolHook>>>,
  /// 链尾风险策略（不占 `register_hook` 槽位：注册钩子全部走完且
  /// 无 `Deny` / `Ask` 后单独评估；装配层经 [`ToolManager::set_risk_policy`]
  /// 注入，缺省无策略）。
  risk_policy: RwLock<Option<Arc<dyn crate::approval::RiskPolicy>>>,
  /// 审批等待超时。
  approval_timeout: Duration,
  /// 同一审批请求改参校验失败上限。
  max_edit_retries: usize,
  /// 每钩子每相位执行预算。
  hook_timeout: Duration,
  /// 钩子审计事件通道（宿主经 [`ToolManager::take_audit_events`]
  /// 消费；无订阅端时事件丢弃）。
  audit_tx: mpsc::Sender<HookAuditEvent>,
  /// 审计通道接收端（一次性取走）。
  audit_rx: Mutex<Option<mpsc::Receiver<HookAuditEvent>>>,
}

impl Default for ToolManager {
  /// 等价于 [`ToolManager::new`]（默认配置）。
  fn default() -> Self {
    Self::new()
  }
}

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
  fn truncate_success(&self, result: &mut ToolExecutionResult, tool: &str) {
    let limit = self.output_limit_for(tool).clone();
    truncate_outputs(&mut result.content, &limit, tool);
  }

  /// 截断错误的 message 回灌文本；保留 domain / code / severity / context，
  /// `source` 不拷贝——工具错误不携带 source，且 tracing 已在截断前记录全文。
  fn truncate_error(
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
  fn emit_audit(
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
  async fn run_before_hook(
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
  async fn run_after_hook(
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

  /// before 钩子链：按注册顺序执行，返回（可能改参后的）参数。
  ///
  /// 短路语义：任何 `Deny` / `Ask` / 超时 / panic 收敛出的拒绝立即终止
  /// 链并返回 `tool.denied`（工具不执行，后续 after 链也不执行）；
  /// `Allow { Some }` 改参后重新过 schema 校验（失败按 Deny），下一
  /// 钩子看到改后参数。拒绝不计熔断（策略拒绝非工具故障）。
  async fn run_before_chain(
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

    // ===== 链尾风险策略评估（不占 register_hook 槽位） =====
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
  async fn resolve_ask(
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
      // ===== 发起审批并等待（挂起点） =====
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

      // ===== 决策分流 =====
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

  /// after 钩子链：按注册顺序执行，链上每个钩子看到最新结果
  /// （`Patch` 后下一钩子看到改后内容）。`EarlyStop` 置位 ctx 的
  /// 批量终止标志并终止链。超时 / panic 按 `Passthrough` 收敛
  /// （保留已执行的原结果，审计留痕）。
  ///
  /// 只覆盖 `result.content`；usage / details / 终止标记保留原值。
  async fn run_after_chain(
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

/// 检测工具参数中是否混入上游 XML 工具调用模板标记。
///
/// 递归扫描所有字符串值，只有 `<tool_call>` 与 `<arg_key>` / `<arg_value>`
/// 同时出现才判为污染，避免误伤正常文档或代码里的单个标签文本。
fn has_upstream_tool_markup(value: &serde_json::Value) -> bool {
  let mut has_call = false;
  let mut has_arg = false;
  collect_markup(value, &mut has_call, &mut has_arg);
  has_call && has_arg
}

/// 递归收集模板标记出现情况（短电路：两者齐备即停止遍历）。
fn collect_markup(
  value: &serde_json::Value,
  has_call: &mut bool,
  has_arg: &mut bool,
) {
  if *has_call && *has_arg {
    return;
  }
  match value {
    serde_json::Value::String(text) => {
      *has_call |= text.contains("<tool_call>");
      *has_arg |= text.contains("<arg_key>") || text.contains("<arg_value>");
    }
    serde_json::Value::Array(items) => {
      for item in items {
        collect_markup(item, has_call, has_arg);
      }
    }
    serde_json::Value::Object(map) => {
      for item in map.values() {
        collect_markup(item, has_call, has_arg);
      }
    }
    _ => {}
  }
}

#[cfg(test)]
mod tests {
  use std::{sync::Arc, time::Duration};

  use ra_core::message::{Schema, TextContent, ToolCall, ToolSchema, Usage};
  use serde_json::json;
  use tokio_util::sync::CancellationToken;

  use super::*;
  use crate::{
    error::{
      ALREADY_REGISTERED, CANCELLED, DENIED, EXEC_FAILED, INVALID_ARGUMENTS,
      NOT_FOUND, RATE_LIMITED, exec_failed, invalid_arguments,
    },
    types::ToolOutput,
  };

  // 测试辅助

  /// 测试工具的执行行为。
  #[derive(Clone, Copy)]
  enum Behavior {
    /// execute 返回成功文本 "ok"。
    Succeed,
    /// execute 返回业务失败（`tool.exec_failed`）。
    Fail,
    /// execute 返回指定错误码的自定义域失败（用于白名单语义测试）。
    FailWithCode(&'static str),
    /// execute 返回指定字节数的超长成功文本（截断层测试）。
    LongText(usize),
    /// execute 返回指定字节数的超长错误文本（截断层测试）。
    FailLongMessage(usize),
  }

  /// 可控测试工具：入参声明必填字符串字段 `x`，execute 按注入的
  /// 行为返回，可开启 prepare_arguments 失败注入。
  struct TestTool {
    /// 构造期固化的工具声明。
    schema: ToolSchema,
    /// execute 行为。
    behavior: Behavior,
    /// 是否注入 prepare_arguments 失败。
    prepare_fails: bool,
  }

  impl TestTool {
    /// 构造可控测试工具并装箱为 trait 对象。
    fn boxed(
      name: &str,
      behavior: Behavior,
      prepare_fails: bool,
    ) -> Arc<dyn AgentTool> {
      Arc::new(Self {
        schema: ToolSchema {
          name: name.to_string(),
          description: "controllable test tool".to_string(),
          input_schema: Schema(json!({
            "type": "object",
            "properties": { "x": { "type": "string" } },
            "required": ["x"],
            "additionalProperties": false
          })),
          constrained_sampling: None,
        },
        behavior,
        prepare_fails,
      })
    }

    /// 可控行为工具（参数预处理正常透传）。
    fn controlled(name: &str, behavior: Behavior) -> Arc<dyn AgentTool> {
      Self::boxed(name, behavior, false)
    }

    /// 注入 prepare_arguments 失败的工具。
    fn prepare_failing(name: &str) -> Arc<dyn AgentTool> {
      Self::boxed(name, Behavior::Succeed, true)
    }
  }

  #[async_trait::async_trait]
  impl AgentTool for TestTool {
    fn schema(&self) -> &ToolSchema {
      &self.schema
    }

    fn label(&self) -> &str {
      "Test"
    }

    fn prepare_arguments(
      &self,
      args: serde_json::Value,
    ) -> RiboResult<serde_json::Value> {
      // 注入预处理失败：模拟入参形态问题（语义上不应计入熔断记账）
      if self.prepare_fails {
        return Err(invalid_arguments(
          self.schema.name.as_str(),
          "injected prepare failure",
        ));
      }
      Ok(args)
    }

    async fn execute(
      &self,
      _tool_call_id: &str,
      _args: serde_json::Value,
      _ctx: &ToolContext,
    ) -> RiboResult<ToolExecutionResult> {
      match self.behavior {
        Behavior::Succeed => Ok(ToolExecutionResult {
          content: vec![ToolOutput::Text(TextContent {
            content: "ok".to_string(),
            signature: None,
          })],
          ..Default::default()
        }),
        Behavior::Fail => Err(exec_failed(
          self.schema.name.as_str(),
          "injected business failure",
        )),
        // 自定义域错误码：domain = "plugin"，模拟插件域错误（如
        // plugin.plugin_timeout），验证 non_counting_codes 白名单语义
        Behavior::FailWithCode(code) => Err(
          ra_core::error::RiboError::new(
            "plugin",
            code,
            format!("injected failure with code {code}"),
          )
          .with_context("tool_name", self.schema.name.as_str()),
        ),
        Behavior::LongText(bytes) => Ok(ToolExecutionResult {
          content: vec![ToolOutput::Text(TextContent {
            content: "x".repeat(bytes),
            signature: None,
          })],
          ..Default::default()
        }),
        Behavior::FailLongMessage(bytes) => {
          Err(exec_failed(self.schema.name.as_str(), "E".repeat(bytes)))
        }
      }
    }
  }

  /// 构造一次工具调用（默认入参为合法字符串字段 `x`）。
  fn call(name: &str, args: serde_json::Value) -> ToolCall {
    ToolCall {
      id: "call-1".to_string(),
      name: name.to_string(),
      arguments: args,
      signature: None,
      namespace: None,
    }
  }

  /// 小阈值熔断配置：threshold 可调，冷却 20ms（用真实短睡眠推进）。
  fn config(threshold: u64) -> ToolManagerConfig {
    ToolManagerConfig {
      failure_threshold: threshold,
      cooldown: Duration::from_millis(20),
      // 测试默认关注「失败是否记账」，保留默认白名单（取消 / 入参错）
      ..ToolManagerConfig::default()
    }
  }

  /// 取结果首个文本块内容。
  fn first_text(result: &ToolExecutionResult) -> &str {
    match &result.content[0] {
      ToolOutput::Text(t) => &t.content,
      ToolOutput::Image(_) => panic!("expected text output"),
    }
  }

  /// 构造已取消的执行上下文。
  fn cancelled_ctx() -> ToolContext {
    let token = CancellationToken::new();
    token.cancel();
    ToolContext::new(token, Arc::new(|_| {}))
  }

  // 用例

  /// 场景：execute 成功路径——返回工具产出内容，多次成功后仍可调用。
  ///
  /// 预期：返回内容为工具文本 "ok"；熔断保持闭合（可观察行为：
  /// 连续成功调用均不被 `tool.rate_limited` 拒绝）。
  #[tokio::test]
  async fn execute_success_returns_content_and_keeps_circuit_closed() {
    let manager = ToolManager::new();
    manager
      .register(TestTool::controlled("calm", Behavior::Succeed))
      .expect("register calm tool");

    let result = manager
      .execute(&call("calm", json!({ "x": "v" })), &ToolContext::detached())
      .await
      .expect("first execution should succeed");
    assert_eq!(first_text(&result), "ok");

    // 连续多次成功：若熔断被误记账，这里会以 rate_limited 失败
    for _ in 0..5 {
      manager
        .execute(&call("calm", json!({ "x": "v" })), &ToolContext::detached())
        .await
        .expect("circuit should stay closed on success");
    }
  }

  /// 场景：调用未注册的工具。
  ///
  /// 预期：返回 `tool.not_found`。
  #[tokio::test]
  async fn unregistered_tool_returns_not_found() {
    let manager = ToolManager::new();

    let err = manager
      .execute(&call("ghost", json!({})), &ToolContext::detached())
      .await
      .unwrap_err();
    assert_eq!(err.code(), NOT_FOUND);
  }

  /// 场景：入参错误不计熔断记账——prepare_arguments 失败与 Schema
  /// 校验失败（传错类型参数）连续多次且超过熔断阈值。
  ///
  /// 预期：每次都返回 `tool.invalid_arguments`；熔断器保持闭合，
  /// 之后的合法调用正常成功。
  #[tokio::test]
  async fn invalid_arguments_do_not_trip_breaker() {
    // 阈值 2：连续 3 次入参错误若被记账必然打开熔断
    let manager = ToolManager::with_config(config(2));
    manager
      .register(TestTool::prepare_failing("prep_fail"))
      .expect("register prep_fail tool");
    manager
      .register(TestTool::controlled("typed", Behavior::Succeed))
      .expect("register typed tool");

    // 预处理失败连续 3 次（超过阈值 2）
    for _ in 0..3 {
      let err = manager
        .execute(
          &call("prep_fail", json!({ "x": "v" })),
          &ToolContext::detached(),
        )
        .await
        .unwrap_err();
      assert_eq!(err.code(), INVALID_ARGUMENTS);
    }

    // Schema 校验失败（类型错误）连续 3 次
    for _ in 0..3 {
      let err = manager
        .execute(
          &call("typed", json!({ "x": 123 })),
          &ToolContext::detached(),
        )
        .await
        .unwrap_err();
      assert_eq!(err.code(), INVALID_ARGUMENTS);
    }

    // 熔断仍闭合——合法调用成功
    let result = manager
      .execute(
        &call("typed", json!({ "x": "v" })),
        &ToolContext::detached(),
      )
      .await
      .expect("circuit should stay closed: argument errors are not counted");
    assert_eq!(first_text(&result), "ok");
  }

  /// 场景：执行失败连续达到阈值 → 熔断打开，后续请求被拒。
  ///
  /// 预期：前 2 次失败原样透传 `tool.exec_failed`；之后包括成功
  /// 工具在内的所有请求都返回 `tool.rate_limited`（整个工具面共享熔断）。
  #[tokio::test]
  async fn consecutive_failures_open_circuit_and_reject() {
    let manager = ToolManager::with_config(config(2));
    manager
      .register(TestTool::controlled("boom", Behavior::Fail))
      .expect("register boom tool");
    manager
      .register(TestTool::controlled("calm", Behavior::Succeed))
      .expect("register calm tool");
    let ctx = ToolContext::detached();

    // 两次业务失败达到阈值
    for _ in 0..2 {
      let err = manager
        .execute(&call("boom", json!({ "x": "v" })), &ctx)
        .await
        .unwrap_err();
      assert_eq!(err.code(), EXEC_FAILED);
    }

    // 冷却期内一律拒绝（含原本会成功的工具）
    for name in ["boom", "calm"] {
      let err = manager
        .execute(&call(name, json!({ "x": "v" })), &ctx)
        .await
        .unwrap_err();
      assert_eq!(err.code(), RATE_LIMITED);
    }
  }

  /// 场景：半开恢复——冷却期满后放行探测，探测成功闭合熔断。
  ///
  /// 预期：冷却期后首个请求被放行并成功，熔断恢复闭合，后续请求正常。
  #[tokio::test]
  async fn half_open_probe_success_recovers_circuit() {
    let manager = ToolManager::with_config(config(2));
    manager
      .register(TestTool::controlled("boom", Behavior::Fail))
      .expect("register boom tool");
    manager
      .register(TestTool::controlled("calm", Behavior::Succeed))
      .expect("register calm tool");
    let ctx = ToolContext::detached();

    // 打满失败 → 熔断打开
    for _ in 0..2 {
      manager
        .execute(&call("boom", json!({ "x": "v" })), &ctx)
        .await
        .unwrap_err();
    }

    // 等待冷却期满进入半开
    tokio::time::sleep(Duration::from_millis(60)).await;

    // 半开探测成功 → 闭合
    let result = manager
      .execute(&call("calm", json!({ "x": "v" })), &ctx)
      .await
      .expect("probe should be admitted after cooldown and succeed");
    assert_eq!(first_text(&result), "ok");

    // 恢复闭合后继续正常放行
    manager
      .execute(&call("calm", json!({ "x": "v" })), &ctx)
      .await
      .expect("circuit should be closed after successful probe");
  }

  /// 场景：半开探测失败 → 重新打开熔断。
  ///
  /// 预期：探测失败原样透传 `tool.exec_failed`，随后的请求在新的
  /// 冷却期内被 `tool.rate_limited` 拒绝。
  #[tokio::test]
  async fn half_open_probe_failure_reopens_circuit() {
    let manager = ToolManager::with_config(config(2));
    manager
      .register(TestTool::controlled("boom", Behavior::Fail))
      .expect("register boom tool");
    manager
      .register(TestTool::controlled("calm", Behavior::Succeed))
      .expect("register calm tool");
    let ctx = ToolContext::detached();

    // 打满失败 → 打开 → 冷却期满进入半开
    for _ in 0..2 {
      manager
        .execute(&call("boom", json!({ "x": "v" })), &ctx)
        .await
        .unwrap_err();
    }
    tokio::time::sleep(Duration::from_millis(60)).await;

    // 探测失败 → 立即重新打开
    let err = manager
      .execute(&call("boom", json!({ "x": "v" })), &ctx)
      .await
      .unwrap_err();
    assert_eq!(err.code(), EXEC_FAILED);

    // 新冷却期内拒绝一切请求
    let err = manager
      .execute(&call("calm", json!({ "x": "v" })), &ctx)
      .await
      .unwrap_err();
    assert_eq!(err.code(), RATE_LIMITED);
  }

  /// 场景：ctx 已取消 → 返回 `tool.cancelled` 且不计熔断失败。
  ///
  /// 预期：阈值为 1 时，一次取消后合法调用仍能成功（取消若被记账
  /// 为失败，熔断会打开并拒绝后续请求）。
  #[tokio::test]
  async fn cancelled_request_is_not_counted_as_failure() {
    let manager = ToolManager::with_config(config(1));
    manager
      .register(TestTool::controlled("calm", Behavior::Succeed))
      .expect("register calm tool");

    let err = manager
      .execute(&call("calm", json!({ "x": "v" })), &cancelled_ctx())
      .await
      .unwrap_err();
    assert_eq!(err.code(), CANCELLED);

    // 取消未记账：阈值 1 下若计入失败，这里会被 rate_limited 拒绝
    let result = manager
      .execute(&call("calm", json!({ "x": "v" })), &ToolContext::detached())
      .await
      .expect("cancellation must not count as circuit failure");
    assert_eq!(first_text(&result), "ok");
  }

  /// 场景：半开状态下的探测请求被取消 → 探测资格被归还。
  ///
  /// 预期：取消返回 `tool.cancelled`；随后新请求仍可获得探测资格
  /// 并成功闭合熔断（若资格未归还，新请求会被 `tool.rate_limited` 拒绝）。
  #[tokio::test]
  async fn cancelled_probe_returns_probe_eligibility() {
    let manager = ToolManager::with_config(config(1));
    manager
      .register(TestTool::controlled("boom", Behavior::Fail))
      .expect("register boom tool");
    manager
      .register(TestTool::controlled("calm", Behavior::Succeed))
      .expect("register calm tool");

    // 单次失败即打开熔断（阈值 1）
    let err = manager
      .execute(&call("boom", json!({ "x": "v" })), &ToolContext::detached())
      .await
      .unwrap_err();
    assert_eq!(err.code(), EXEC_FAILED);

    // 冷却期满进入半开，用已取消的 ctx 发探测请求
    tokio::time::sleep(Duration::from_millis(60)).await;
    let err = manager
      .execute(&call("boom", json!({ "x": "v" })), &cancelled_ctx())
      .await
      .unwrap_err();
    assert_eq!(err.code(), CANCELLED);

    // 探测资格已归还——新请求可探测并成功闭合
    let result = manager
      .execute(&call("calm", json!({ "x": "v" })), &ToolContext::detached())
      .await
      .expect("probe eligibility should be returned after cancellation");
    assert_eq!(first_text(&result), "ok");
  }

  /// 场景：重复注册同名工具。
  ///
  /// 预期：第二次注册返回 `tool.already_registered`。
  #[tokio::test]
  async fn duplicate_register_is_rejected() {
    let manager = ToolManager::new();
    manager
      .register(TestTool::controlled("dup", Behavior::Succeed))
      .expect("first registration");

    let err = manager
      .register(TestTool::controlled("dup", Behavior::Succeed))
      .unwrap_err();
    assert_eq!(err.code(), ALREADY_REGISTERED);
  }

  /// 场景：注销后执行。
  ///
  /// 预期：unregister 成功后 execute 返回 `tool.not_found`。
  #[tokio::test]
  async fn execute_after_unregister_returns_not_found() {
    let manager = ToolManager::new();
    manager
      .register(TestTool::controlled("gone", Behavior::Succeed))
      .expect("register gone tool");
    manager.unregister("gone").expect("unregister gone tool");

    let err = manager
      .execute(&call("gone", json!({ "x": "v" })), &ToolContext::detached())
      .await
      .unwrap_err();
    assert_eq!(err.code(), NOT_FOUND);
  }

  // 测试用例

  /// 场景：`register_batch` 原子性——批次内第 3 个工具与已注册工具
  /// 冲突时整批拒绝，**0 个工具写入**。
  #[test]
  fn register_batch_is_atomic_on_conflict() {
    let manager = ToolManager::new();
    manager
      .register(TestTool::controlled("existing", Behavior::Succeed))
      .expect("register existing tool");

    let batch = vec![
      TestTool::controlled("fresh_1", Behavior::Succeed),
      TestTool::controlled("fresh_2", Behavior::Succeed),
      TestTool::controlled("existing", Behavior::Succeed), // 第 3 个冲突
    ];
    let err = manager.register_batch(batch).unwrap_err();
    assert_eq!(err.code(), ALREADY_REGISTERED);

    // 零写入：fresh_1 / fresh_2 均未注册
    assert!(manager.get("fresh_1").is_none());
    assert!(manager.get("fresh_2").is_none());
    assert_eq!(manager.list().len(), 1);
  }

  /// 场景：`register_batch` 批内重名整批拒绝。
  #[test]
  fn register_batch_rejects_internal_duplicates() {
    let manager = ToolManager::new();
    let batch = vec![
      TestTool::controlled("dup", Behavior::Succeed),
      TestTool::controlled("dup", Behavior::Succeed),
    ];
    let err = manager.register_batch(batch).unwrap_err();
    assert_eq!(err.code(), ALREADY_REGISTERED);
    assert!(manager.get("dup").is_none());
  }

  /// 场景：`register_batch` 成功路径——全部写入且可执行。
  #[tokio::test]
  async fn register_batch_success_registers_all() {
    let manager = ToolManager::new();
    let batch = vec![
      TestTool::controlled("t1", Behavior::Succeed),
      TestTool::controlled("t2", Behavior::Succeed),
      TestTool::controlled("t3", Behavior::Succeed),
    ];
    manager.register_batch(batch).expect("batch registration");

    for name in ["t1", "t2", "t3"] {
      let result = manager
        .execute(&call(name, json!({ "x": "v" })), &ToolContext::detached())
        .await
        .expect("batch-registered tool should execute");
      assert_eq!(first_text(&result), "ok");
    }
  }

  /// 场景：白名单——白名单内错误码（插件超时）连续超过阈值
  /// **不打开熔断**，内置工具不受影响。
  #[tokio::test]
  async fn whitelisted_plugin_timeout_does_not_trip_breaker() {
    let mut cfg = config(5);
    cfg.non_counting_codes.push("plugin.plugin_timeout");
    let manager = ToolManager::with_config(cfg);
    manager
      .register(TestTool::controlled(
        "slow",
        Behavior::FailWithCode("plugin.plugin_timeout"),
      ))
      .expect("register slow tool");
    manager
      .register(TestTool::controlled("calm", Behavior::Succeed))
      .expect("register calm tool");

    // 连续 6 次超时（超过阈值 5）：若被记账，熔断必然打开
    for _ in 0..6 {
      let err = manager
        .execute(&call("slow", json!({ "x": "v" })), &ToolContext::detached())
        .await
        .unwrap_err();
      assert_eq!(err.code(), "plugin.plugin_timeout");
    }

    // 熔断仍闭合：内置工具正常调用
    let result = manager
      .execute(&call("calm", json!({ "x": "v" })), &ToolContext::detached())
      .await
      .expect("circuit must stay closed: whitelisted codes are not counted");
    assert_eq!(first_text(&result), "ok");
  }

  /// 场景：白名单内错误码（插件越权）连续出现同样不打开熔断。
  #[tokio::test]
  async fn whitelisted_plugin_forbidden_does_not_trip_breaker() {
    let mut cfg = config(5);
    cfg.non_counting_codes.push("plugin.plugin_forbidden");
    let manager = ToolManager::with_config(cfg);
    manager
      .register(TestTool::controlled(
        "noacl",
        Behavior::FailWithCode("plugin.plugin_forbidden"),
      ))
      .expect("register noacl tool");
    manager
      .register(TestTool::controlled("calm", Behavior::Succeed))
      .expect("register calm tool");

    for _ in 0..6 {
      manager
        .execute(
          &call("noacl", json!({ "x": "v" })),
          &ToolContext::detached(),
        )
        .await
        .unwrap_err();
    }

    let result = manager
      .execute(&call("calm", json!({ "x": "v" })), &ToolContext::detached())
      .await
      .expect("circuit must stay closed for forbidden codes");
    assert_eq!(first_text(&result), "ok");
  }

  /// 场景：白名单外的插件域错误码仍正常计入熔断（白名单不扩权）。
  #[tokio::test]
  async fn non_whitelisted_code_still_trips_breaker() {
    let mut cfg = config(2);
    cfg.non_counting_codes.push("plugin.plugin_timeout"); // 只加超时
    let manager = ToolManager::with_config(cfg);
    manager
      .register(TestTool::controlled(
        "broken",
        Behavior::FailWithCode("plugin.plugin_internal"),
      ))
      .expect("register broken tool");
    manager
      .register(TestTool::controlled("calm", Behavior::Succeed))
      .expect("register calm tool");

    for _ in 0..2 {
      manager
        .execute(
          &call("broken", json!({ "x": "v" })),
          &ToolContext::detached(),
        )
        .await
        .unwrap_err();
    }

    // 未入白名单的 plugin.plugin_internal 被记账：熔断打开
    let err = manager
      .execute(&call("calm", json!({ "x": "v" })), &ToolContext::detached())
      .await
      .unwrap_err();
    assert_eq!(err.code(), RATE_LIMITED);
  }

  /// 场景：`unregister_by_prefix` 只移除命中前缀的工具并返回数量。
  #[test]
  fn unregister_by_prefix_removes_only_matching_tools() {
    let manager = ToolManager::new();
    for name in ["a__echo", "a__calc", "b__echo"] {
      manager
        .register(TestTool::controlled(name, Behavior::Succeed))
        .expect("register tool");
    }

    let removed = manager.unregister_by_prefix("a__");
    assert_eq!(removed, 2);
    assert!(manager.get("a__echo").is_none());
    assert!(manager.get("a__calc").is_none());
    assert!(manager.get("b__echo").is_some(), "non-matching tools stay");

    // 前缀不命中：返回 0
    assert_eq!(manager.unregister_by_prefix("zzz__"), 0);
  }

  /// 场景：`ToolManagerConfig::default()` 的白名单包含既有两个不计数
  /// 错误码（保证新增字段不回退现有行为）。
  #[test]
  fn default_config_whitelist_contains_existing_non_counting_codes() {
    let cfg = ToolManagerConfig::default();
    assert!(cfg.non_counting_codes.contains(&"tool.cancelled"));
    assert!(cfg.non_counting_codes.contains(&"tool.invalid_arguments"));
  }

  /// 场景：超长成功输出在 execute 出口被截断，`details` 不参与截断。
  #[tokio::test]
  async fn manager_truncates_execution_result() {
    let cfg = ToolManagerConfig {
      default_output_limit: crate::output_limit::ToolOutputLimit {
        max_lines: 1000,
        max_bytes: 64,
        strategy: crate::output_limit::TruncateStrategy::Head,
      },
      ..ToolManagerConfig::default()
    };
    let manager = ToolManager::with_config(cfg);
    manager
      .register(TestTool::boxed("verbose", Behavior::LongText(4096), false))
      .expect("register");
    let result = manager
      .execute(
        &call("verbose", json!({ "x": "y" })),
        &ToolContext::new(
          tokio_util::sync::CancellationToken::new(),
          Arc::new(|_| {}),
        ),
      )
      .await
      .expect("execute");
    let text = first_text(&result);
    assert!(text.len() < 4096, "output must be truncated");
    assert!(text.contains("[... truncated:"));
    assert!(result.details.is_none());
  }

  /// 场景：超长错误文本回灌前被截断，错误码与 context 保留。
  #[tokio::test]
  async fn error_result_is_truncated_too() {
    let cfg = ToolManagerConfig {
      default_output_limit: crate::output_limit::ToolOutputLimit {
        max_lines: 1000,
        max_bytes: 64,
        strategy: crate::output_limit::TruncateStrategy::Head,
      },
      ..ToolManagerConfig::default()
    };
    let manager = ToolManager::with_config(cfg);
    manager
      .register(TestTool::boxed(
        "badtool",
        Behavior::FailLongMessage(4096),
        false,
      ))
      .expect("register");
    let err = manager
      .execute(
        &call("badtool", json!({ "x": "y" })),
        &ToolContext::new(
          tokio_util::sync::CancellationToken::new(),
          Arc::new(|_| {}),
        ),
      )
      .await
      .expect_err("must fail");
    assert_eq!(err.code(), "tool.exec_failed");
    assert!(
      err.message().len() < 4096,
      "error message must be truncated"
    );
    assert!(err.context().is_some(), "context must be preserved");
  }

  // ---- 钩子链测试 ----

  /// 计数工具：记录每次执行的参数，返回成功文本与用量。
  struct CountingTool {
    schema: ToolSchema,
    executed: Arc<Mutex<Vec<serde_json::Value>>>,
  }

  impl CountingTool {
    /// 构造计数工具；`require_x` 为 true 时声明必填字符串字段 `x`。
    fn boxed(
      name: &str,
      require_x: bool,
    ) -> (Arc<dyn AgentTool>, Arc<Mutex<Vec<serde_json::Value>>>) {
      let executed = Arc::new(Mutex::new(Vec::new()));
      let input_schema = if require_x {
        json!({
          "type": "object",
          "properties": { "x": { "type": "string" } },
          "required": ["x"],
          "additionalProperties": false
        })
      } else {
        json!({ "type": "object", "properties": {} })
      };
      let tool = Arc::new(Self {
        schema: ToolSchema {
          name: name.to_string(),
          description: "counting test tool".to_string(),
          input_schema: Schema(input_schema),
          constrained_sampling: None,
        },
        executed: Arc::clone(&executed),
      });
      (tool, executed)
    }
  }

  #[async_trait::async_trait]
  impl AgentTool for CountingTool {
    fn schema(&self) -> &ToolSchema {
      &self.schema
    }

    fn label(&self) -> &str {
      "Counting"
    }

    async fn execute(
      &self,
      _tool_call_id: &str,
      args: serde_json::Value,
      _ctx: &ToolContext,
    ) -> RiboResult<ToolExecutionResult> {
      self.executed.lock().expect("counter lock").push(args);
      Ok(ToolExecutionResult {
        content: vec![ToolOutput::Text(TextContent {
          content: "ok".to_string(),
          signature: None,
        })],
        usage: Some(Usage::default()),
        ..ToolExecutionResult::default()
      })
    }
  }

  /// 脚本化测试钩子的动作。
  enum HookAction {
    /// before：拒绝。
    Deny(String),
    /// before：转人工（按拒绝收敛）。
    Ask,
    /// before：改参。
    ModifyArgs(serde_json::Value),
    /// before/after：执行期间 panic。
    Panic,
    /// before/after：执行期间延迟（超时测试用）。
    Delay(Duration),
    /// after：改写内容为给定文本块。
    Patch(Vec<String>),
    /// after：提前终止。
    EarlyStop(String),
  }

  /// 脚本化测试钩子：按注入动作决策并记录执行序。
  struct ScriptHook {
    tag: String,
    before: Option<HookAction>,
    after: Option<HookAction>,
    log: Arc<Mutex<Vec<String>>>,
  }

  impl ScriptHook {
    fn boxed(
      tag: &str,
      before: Option<HookAction>,
      after: Option<HookAction>,
    ) -> (Arc<dyn ToolHook>, Arc<Mutex<Vec<String>>>) {
      let log = Arc::new(Mutex::new(Vec::new()));
      let hook = Arc::new(Self {
        tag: tag.to_string(),
        before,
        after,
        log: Arc::clone(&log),
      });
      (hook, log)
    }

    fn record(&self, entry: &str) {
      self
        .log
        .lock()
        .expect("hook log lock")
        .push(format!("{}:{entry}", self.tag));
    }
  }

  #[async_trait::async_trait]
  impl ToolHook for ScriptHook {
    async fn before_tool_call(
      &self,
      _call: &ToolCall,
      _ctx: &ToolContext,
    ) -> BeforeDecision {
      self.record("before");
      match &self.before {
        None => BeforeDecision::Allow { args: None },
        Some(HookAction::Deny(reason)) => BeforeDecision::Deny {
          reason: reason.clone(),
        },
        Some(HookAction::Ask) => BeforeDecision::Ask,
        Some(HookAction::ModifyArgs(args)) => BeforeDecision::Allow {
          args: Some(args.clone()),
        },
        Some(HookAction::Panic) => panic!("injected before panic"),
        Some(HookAction::Delay(d)) => {
          tokio::time::sleep(*d).await;
          BeforeDecision::Allow { args: None }
        }
        Some(HookAction::Patch(_)) | Some(HookAction::EarlyStop(_)) => {
          unreachable!("after-only action in before phase")
        }
      }
    }

    async fn after_tool_call(
      &self,
      _call: &ToolCall,
      result: &ToolExecutionResult,
      _ctx: &ToolContext,
    ) -> AfterDecision {
      // 记录本钩子看到的内容首块（链式语义断言用）
      let seen = result.content.first().map(|o| match o {
        ToolOutput::Text(t) => t.content.clone(),
        ToolOutput::Image(_) => "<image>".to_string(),
      });
      self.record(&format!("after(seen={:?})", seen));
      match &self.after {
        None => AfterDecision::Passthrough,
        Some(HookAction::Patch(texts)) => AfterDecision::Patch {
          content: texts
            .iter()
            .map(|t| {
              ToolOutput::Text(TextContent {
                content: t.clone(),
                signature: None,
              })
            })
            .collect(),
        },
        Some(HookAction::EarlyStop(reason)) => AfterDecision::EarlyStop {
          reason: reason.clone(),
        },
        Some(HookAction::Panic) => panic!("injected after panic"),
        Some(HookAction::Delay(d)) => {
          tokio::time::sleep(*d).await;
          AfterDecision::Passthrough
        }
        Some(HookAction::Deny(_))
        | Some(HookAction::Ask)
        | Some(HookAction::ModifyArgs(_)) => {
          unreachable!("before-only action in after phase")
        }
      }
    }
  }

  /// 构造带计数工具与短超时的管理器。
  fn counting_manager(
    require_x: bool,
  ) -> (ToolManager, Arc<Mutex<Vec<serde_json::Value>>>) {
    let manager = ToolManager::new();
    let (tool, executed) = CountingTool::boxed("counting", require_x);
    manager.register(tool).expect("register");
    (manager, executed)
  }

  /// 取走审计接收端并组装断言辅助。
  fn take_audit(
    manager: &ToolManager,
  ) -> tokio::sync::mpsc::Receiver<crate::hook::HookAuditEvent> {
    manager.take_audit_events().expect("audit receiver")
  }

  // 场景：before Deny 阻止执行，reason 回灌。
  // 预期：Err(tool.denied) 且 message 含 reason；工具未执行。
  #[tokio::test]
  async fn before_deny_blocks_execution() {
    let (manager, executed) = counting_manager(false);
    let (hook, _log) = ScriptHook::boxed(
      "h1",
      Some(HookAction::Deny("path out of sandbox".to_string())),
      None,
    );
    manager.register_hook(hook);

    let err = manager
      .execute(&call("counting", json!({})), &ToolContext::detached())
      .await
      .expect_err("deny must produce error");

    assert_eq!(err.code(), DENIED);
    assert!(err.message().contains("path out of sandbox"));
    assert!(
      executed.lock().expect("counter").is_empty(),
      "工具不得被执行"
    );
  }

  // 场景：第一个钩子 Deny 短路链。
  // 预期：第二个 before 与全部 after 未执行。
  #[tokio::test]
  async fn before_deny_short_circuits_chain() {
    let (manager, _executed) = counting_manager(false);
    let (h1, _l1) = ScriptHook::boxed(
      "h1",
      Some(HookAction::Deny("first says no".to_string())),
      None,
    );
    let (h2, l2) = ScriptHook::boxed("h2", None, None);
    manager.register_hook(h1);
    manager.register_hook(h2);

    let err = manager
      .execute(&call("counting", json!({})), &ToolContext::detached())
      .await
      .expect_err("deny must produce error");
    assert_eq!(err.code(), DENIED);

    let log = l2.lock().expect("hook log");
    assert!(log.is_empty(), "后续钩子不得执行，实际: {log:?}");
  }

  // 场景：after 链式看 Patch 后结果。
  // 预期：第一个钩子 Patch 后，第二个钩子看到改后内容。
  #[tokio::test]
  async fn after_chain_sees_patched_result() {
    let (manager, _executed) = counting_manager(false);
    let (h1, _l1) = ScriptHook::boxed(
      "h1",
      None,
      Some(HookAction::Patch(vec!["patched".to_string()])),
    );
    let (h2, l2) = ScriptHook::boxed("h2", None, None);
    manager.register_hook(h1);
    manager.register_hook(h2);

    let result = manager
      .execute(&call("counting", json!({})), &ToolContext::detached())
      .await
      .expect("execute must succeed");

    // 最终回灌内容为 Patch 值
    let first = match &result.content[0] {
      ToolOutput::Text(t) => t.content.clone(),
      ToolOutput::Image(_) => unreachable!(),
    };
    assert_eq!(first, "patched");

    // 第二个钩子看到的是 Patch 后内容（链式语义）
    let log = l2.lock().expect("hook log");
    assert!(
      log.iter().any(|e| e.contains("patched")),
      "第二钩子应看到改后内容，实际: {log:?}"
    );
  }

  // 场景：after EarlyStop 终止后续 after 钩子，结果保留原值。
  // 预期：第二个 after 未执行；回灌内容仍为原执行结果。
  #[tokio::test]
  async fn after_early_stop_halts_later_after_hooks() {
    let (manager, _executed) = counting_manager(false);
    let (h1, _l1) = ScriptHook::boxed(
      "h1",
      None,
      Some(HookAction::EarlyStop("danger detected".to_string())),
    );
    let (h2, l2) = ScriptHook::boxed("h2", None, None);
    manager.register_hook(h1);
    manager.register_hook(h2);

    let result = manager
      .execute(&call("counting", json!({})), &ToolContext::detached())
      .await
      .expect("execute must succeed");

    let first = match &result.content[0] {
      ToolOutput::Text(t) => t.content.clone(),
      ToolOutput::Image(_) => unreachable!(),
    };
    assert_eq!(first, "ok", "EarlyStop 不改当前调用结果");

    let log = l2.lock().expect("hook log");
    assert!(
      !log.iter().any(|e| e.contains("after")),
      "EarlyStop 后的 after 钩子不得执行，实际: {log:?}"
    );
  }

  // 场景：改参后重新过 schema 校验。
  // 预期：合法改参执行且工具收到改后参数；非法改参被拒。
  #[tokio::test]
  async fn before_modify_args_passes_schema() {
    // 合法改参：x 由 "a" 改为 "rewritten"
    let (manager, executed) = counting_manager(true);
    let (hook, _log) = ScriptHook::boxed(
      "h1",
      Some(HookAction::ModifyArgs(json!({ "x": "rewritten" }))),
      None,
    );
    manager.register_hook(hook);
    let result = manager
      .execute(
        &call("counting", json!({ "x": "a" })),
        &ToolContext::detached(),
      )
      .await
      .expect("modified args must pass schema");
    assert_eq!(result.content.len(), 1);
    {
      // 作用域内断言并释放锁（clippy await_holding_lock）
      let seen = executed.lock().expect("counter");
      assert_eq!(seen.as_slice(), [json!({ "x": "rewritten" })]);
    }

    // 非法改参：缺必填字段 → Deny 收敛
    let (manager, executed) = counting_manager(true);
    let (hook, _log) =
      ScriptHook::boxed("h1", Some(HookAction::ModifyArgs(json!({}))), None);
    manager.register_hook(hook);
    let err = manager
      .execute(
        &call("counting", json!({ "x": "a" })),
        &ToolContext::detached(),
      )
      .await
      .expect_err("invalid modified args must be denied");
    assert_eq!(err.code(), DENIED);
    assert!(err.message().contains("schema validation"));
    assert!(executed.lock().expect("counter").is_empty());
  }

  // 场景：after Patch 改写回灌内容，usage 保留原值。
  // 预期：content 为改后值，usage 不为 None（保留工具上报值）。
  #[tokio::test]
  async fn after_patch_rewrites_result() {
    let (manager, _executed) = counting_manager(false);
    let (hook, _log) = ScriptHook::boxed(
      "h1",
      None,
      Some(HookAction::Patch(vec!["redacted".to_string()])),
    );
    manager.register_hook(hook);

    let result = manager
      .execute(&call("counting", json!({})), &ToolContext::detached())
      .await
      .expect("execute must succeed");

    let first = match &result.content[0] {
      ToolOutput::Text(t) => t.content.clone(),
      ToolOutput::Image(_) => unreachable!(),
    };
    assert_eq!(first, "redacted");
    assert!(result.usage.is_some(), "usage 必须保留原值");
  }

  // 场景：钩子按注册顺序执行。
  // 预期：before 顺序 h1 → h2，after 顺序 h1 → h2。
  #[tokio::test]
  async fn hooks_run_in_registration_order() {
    let (manager, _executed) = counting_manager(false);
    let (h1, l1) = ScriptHook::boxed("h1", None, None);
    let (h2, l2) = ScriptHook::boxed("h2", None, None);
    manager.register_hook(h1);
    manager.register_hook(h2);

    manager
      .execute(&call("counting", json!({})), &ToolContext::detached())
      .await
      .expect("execute must succeed");

    let first = l1.lock().expect("hook log");
    assert_eq!(
      first.as_slice(),
      ["h1:before", "h1:after(seen=Some(\"ok\"))"]
    );
    let second = l2.lock().expect("hook log");
    assert_eq!(
      second.as_slice(),
      ["h2:before", "h2:after(seen=Some(\"ok\"))"]
    );
  }

  // 场景：before 钩子 panic → fail-closed 拒绝，工具不执行。
  #[tokio::test]
  async fn hook_panic_fails_closed() {
    let (manager, executed) = counting_manager(false);
    let (hook, _log) = ScriptHook::boxed("h1", Some(HookAction::Panic), None);
    manager.register_hook(hook);

    let err = manager
      .execute(&call("counting", json!({})), &ToolContext::detached())
      .await
      .expect_err("panic must be denied");
    assert_eq!(err.code(), DENIED);
    assert!(err.message().contains("panicked"));
    assert!(executed.lock().expect("counter").is_empty());
  }

  // 场景：before 钩子超时 → fail-closed 拒绝。
  #[tokio::test]
  async fn hook_timeout_fails_closed() {
    let cfg = ToolManagerConfig {
      hook_timeout: Duration::from_millis(50),
      ..ToolManagerConfig::default()
    };
    let manager = ToolManager::with_config(cfg);
    let (tool, executed) = CountingTool::boxed("counting", false);
    manager.register(tool).expect("register");
    let (hook, _log) = ScriptHook::boxed(
      "h1",
      Some(HookAction::Delay(Duration::from_millis(300))),
      None,
    );
    manager.register_hook(hook);

    let err = manager
      .execute(&call("counting", json!({})), &ToolContext::detached())
      .await
      .expect_err("timeout must be denied");
    assert_eq!(err.code(), DENIED);
    assert!(err.message().contains("timed out"));
    assert!(executed.lock().expect("counter").is_empty());
  }

  // 场景：after 钩子 panic → 保留原结果（after fail-closed 语义核心）。
  // 预期：回灌为原执行结果，且产生 hook_panicked 审计事件。
  #[tokio::test]
  async fn after_hook_panic_keeps_original_result() {
    let (manager, _executed) = counting_manager(false);
    let mut audit = take_audit(&manager);
    let (hook, _log) = ScriptHook::boxed("h1", None, Some(HookAction::Panic));
    manager.register_hook(hook);

    let result = manager
      .execute(&call("counting", json!({})), &ToolContext::detached())
      .await
      .expect("after panic must keep original result");

    let first = match &result.content[0] {
      ToolOutput::Text(t) => t.content.clone(),
      ToolOutput::Image(_) => unreachable!(),
    };
    assert_eq!(first, "ok", "after panic 不得改写已执行结果");

    // before 相位先发一条 allow 事件；目标事件是其后的 hook_panicked
    let allow = audit.recv().await.expect("before allow event");
    assert_eq!(allow.decision, "allow");
    let event = audit.recv().await.expect("audit event");
    assert_eq!(event.decision, "hook_panicked");
    assert_eq!(event.phase, crate::hook::HookPhase::After);
  }

  // 场景：after 钩子超时 → 保留原结果 + hook_timeout 审计事件。
  #[tokio::test]
  async fn after_hook_timeout_keeps_original_result() {
    let cfg = ToolManagerConfig {
      hook_timeout: Duration::from_millis(50),
      ..ToolManagerConfig::default()
    };
    let manager = ToolManager::with_config(cfg);
    let (tool, _executed) = CountingTool::boxed("counting", false);
    manager.register(tool).expect("register");
    let mut audit = take_audit(&manager);
    let (hook, _log) = ScriptHook::boxed(
      "h1",
      None,
      Some(HookAction::Delay(Duration::from_millis(300))),
    );
    manager.register_hook(hook);

    let result = manager
      .execute(&call("counting", json!({})), &ToolContext::detached())
      .await
      .expect("after timeout must keep original result");
    let first = match &result.content[0] {
      ToolOutput::Text(t) => t.content.clone(),
      ToolOutput::Image(_) => unreachable!(),
    };
    assert_eq!(first, "ok");

    // before 相位的 allow 事件先出队，目标是其后的事件
    let allow = audit.recv().await.expect("before allow event");
    assert_eq!(allow.decision, "allow");
    let event = audit.recv().await.expect("audit event");
    assert_eq!(event.decision, "hook_timeout");
  }

  // 场景：Ask 在无审批通道时按 fail-closed 拒绝并留审计事件。
  #[tokio::test]
  async fn ask_fails_closed_in_p2() {
    let (manager, executed) = counting_manager(false);
    let mut audit = take_audit(&manager);
    let (hook, _log) = ScriptHook::boxed("h1", Some(HookAction::Ask), None);
    manager.register_hook(hook);

    let err = manager
      .execute(&call("counting", json!({})), &ToolContext::detached())
      .await
      .expect_err("ask must be denied without interactive channel");
    assert_eq!(err.code(), DENIED);
    assert!(err.message().contains("fail-closed"));
    assert!(executed.lock().expect("counter").is_empty());

    let event = audit.recv().await.expect("audit event");
    // 非交互模式：请求未发出，只留单条 approval_deny（fail-closed）
    assert_eq!(event.decision, "approval_deny");
    assert_eq!(event.phase, crate::hook::HookPhase::Before);
    assert!(
      event
        .reason
        .unwrap_or_default()
        .contains("no interactive channel")
    );
  }

  // 场景：审计事件内容完整（工具名、call_id、参数键名摘要、耗时）。
  // 预期：Allow 决策事件字段齐全且不含参数值。
  // 注意：审计事件按「每个钩子的决策」逐条发送，零钩子链不发事件
  // （recv 将永久阻塞），故本测试注册一个透传钩子。
  #[tokio::test]
  async fn audit_event_carries_digest_not_values() {
    let (manager, _executed) = counting_manager(false);
    let mut audit = take_audit(&manager);
    let (hook, _log) = ScriptHook::boxed("h1", None, None);
    manager.register_hook(hook);
    manager
      .execute(
        &call("counting", json!({ "secret": "hunter2" })),
        &ToolContext::detached(),
      )
      .await
      .expect("execute must succeed");

    let event = audit.recv().await.expect("audit event");
    assert_eq!(event.tool, "counting");
    assert_eq!(event.call_id, "call-1");
    assert_eq!(event.decision, "allow");
    assert_eq!(event.arg_keys, vec!["secret"]);
    assert!(
      !format!("{event:?}").contains("hunter2"),
      "审计事件不得携带参数值"
    );
  }

  // ===== 审批通道（HITL）测试 =====

  /// mock 通道的单步决策。
  enum MockDecision {
    /// 返回指定回执（`None` = 通道故障）。
    Give(Option<crate::approval::ApprovalOutcome>),
    /// 永久挂起（测审批超时路径）。
    Hang,
  }

  /// 可编排决策序列的 mock 审批通道：按调用次序弹出决策；记录
  /// 收到的请求供断言（request_id、展示视图、预填建议）。
  struct MockChannel {
    decisions: std::sync::Mutex<std::collections::VecDeque<MockDecision>>,
    requests: std::sync::Mutex<Vec<crate::approval::ApprovalRequest>>,
  }

  impl MockChannel {
    fn new(decisions: Vec<MockDecision>) -> Arc<Self> {
      Arc::new(Self {
        decisions: std::sync::Mutex::new(decisions.into()),
        requests: std::sync::Mutex::new(Vec::new()),
      })
    }

    fn taken_requests(&self) -> Vec<crate::approval::ApprovalRequest> {
      self.requests.lock().expect("requests lock").clone()
    }
  }

  #[async_trait::async_trait]
  impl crate::approval::ApprovalChannel for MockChannel {
    async fn request(
      &self,
      req: crate::approval::ApprovalRequest,
    ) -> Option<crate::approval::ApprovalOutcome> {
      self.requests.lock().expect("requests lock").push(req);
      let decision = self.decisions.lock().expect("decisions lock").pop_front();
      match decision {
        Some(MockDecision::Give(outcome)) => outcome,
        Some(MockDecision::Hang) => {
          std::future::pending::<()>().await;
          unreachable!("pending never resolves")
        }
        None => None,
      }
    }
  }

  /// before 阶段固定返回 `Ask` 的测试钩子。
  struct AskHook;

  #[async_trait::async_trait]
  impl ToolHook for AskHook {
    async fn before_tool_call(
      &self,
      _call: &ToolCall,
      _ctx: &ToolContext,
    ) -> BeforeDecision {
      BeforeDecision::Ask
    }

    async fn after_tool_call(
      &self,
      _call: &ToolCall,
      _result: &ToolExecutionResult,
      _ctx: &ToolContext,
    ) -> AfterDecision {
      AfterDecision::Passthrough
    }
  }

  /// before 阶段固定放行的测试钩子（模拟「授权放行不短路链」）。
  struct AllowHook;

  #[async_trait::async_trait]
  impl ToolHook for AllowHook {
    async fn before_tool_call(
      &self,
      _call: &ToolCall,
      _ctx: &ToolContext,
    ) -> BeforeDecision {
      BeforeDecision::Allow { args: None }
    }

    async fn after_tool_call(
      &self,
      _call: &ToolCall,
      _result: &ToolExecutionResult,
      _ctx: &ToolContext,
    ) -> AfterDecision {
      AfterDecision::Passthrough
    }
  }

  /// 闭包驱动的链尾风险策略 mock。
  type ClosureFn = dyn Fn(&str, &serde_json::Value) -> Option<crate::approval::RiskAction>
    + Send
    + Sync;
  struct ClosurePolicy(Box<ClosureFn>);

  impl crate::approval::RiskPolicy for ClosurePolicy {
    fn evaluate(
      &self,
      tool: &str,
      args: &serde_json::Value,
    ) -> Option<crate::approval::RiskAction> {
      (self.0)(tool, args)
    }
  }

  /// 构造审批测试用管理器：可调审批超时与改参上限。
  fn approval_config(
    approval_timeout: Duration,
    max_edit_retries: usize,
  ) -> ToolManagerConfig {
    ToolManagerConfig {
      approval_timeout,
      max_edit_retries,
      ..ToolManagerConfig::default()
    }
  }

  // 场景：非交互模式（无审批通道）遇 Ask。
  // 预期：fail-closed 拒绝（tool.denied），工具不执行，审计留痕
  // approval_deny——与未接入审批的历史行为一致。
  #[tokio::test]
  async fn ask_without_channel_fails_closed() {
    let manager = ToolManager::new();
    manager
      .register(TestTool::controlled("counting", Behavior::Succeed))
      .expect("register");
    manager.register_hook(Arc::new(AskHook));
    let mut audit = take_audit(&manager);

    let err = manager
      .execute(
        &call("counting", json!({ "x": "v" })),
        &ToolContext::detached(),
      )
      .await
      .expect_err("must be denied without channel");
    assert_eq!(err.code(), DENIED);

    // 审计留痕：非交互模式只发单条 approval_deny（无请求发出）
    let only = audit.recv().await.expect("deny event");
    assert_eq!(only.decision, "approval_deny");
    assert!(
      only
        .reason
        .unwrap_or_default()
        .contains("no interactive channel")
    );
  }

  // 场景：通道回执 Approve。
  // 预期：工具照常执行并返回 "ok"；审计串为 request → approve。
  #[tokio::test]
  async fn approval_approve_allows_execution() {
    let manager =
      ToolManager::with_config(approval_config(Duration::from_secs(5), 3));
    manager
      .register(TestTool::controlled("counting", Behavior::Succeed))
      .expect("register");
    manager.register_hook(Arc::new(AskHook));
    let mut audit = take_audit(&manager);
    let channel = MockChannel::new(vec![MockDecision::Give(Some(
      crate::approval::ApprovalOutcome::Approve { grant: None },
    ))]);
    let ctx = ToolContext::detached().with_approval(channel.clone());

    let result = manager
      .execute(&call("counting", json!({ "x": "v" })), &ctx)
      .await
      .expect("approved call must execute");
    assert_eq!(first_text(&result), "ok");

    let first = audit.recv().await.expect("request event");
    assert_eq!(first.decision, "approval_request");
    let second = audit.recv().await.expect("approve event");
    assert_eq!(second.decision, "approval_approve");

    // 请求携带会话标识与展示视图
    let reqs = channel.taken_requests();
    assert_eq!(reqs.len(), 1);
    assert!(reqs[0].args_display.contains("v"));
    assert!(reqs[0].request_id.starts_with("req-"));
  }

  // 场景：通道回执 Deny（带人工备注）。
  // 预期：tool.denied 且理由并入备注；审计留痕 approval_deny。
  #[tokio::test]
  async fn approval_deny_returns_denied_with_note() {
    let manager = ToolManager::new();
    manager
      .register(TestTool::controlled("counting", Behavior::Succeed))
      .expect("register");
    manager.register_hook(Arc::new(AskHook));
    let _audit = take_audit(&manager);
    let channel = MockChannel::new(vec![MockDecision::Give(Some(
      crate::approval::ApprovalOutcome::Deny {
        note: Some("太危险".to_string()),
      },
    ))]);
    let ctx = ToolContext::detached().with_approval(channel);

    let err = manager
      .execute(&call("counting", json!({ "x": "v" })), &ctx)
      .await
      .expect_err("denied");
    assert_eq!(err.code(), DENIED);
    let reason = err.context().and_then(|c| c.get("reason"));
    assert!(
      reason.is_some_and(|v| v.contains("太危险")),
      "拒绝理由应并入人工备注，实际 {reason:?}"
    );
  }

  // 场景：通道故障（回执 None）。
  // 预期：fail-closed 拒绝（approval unavailable），不重试不放行。
  #[tokio::test]
  async fn approval_channel_failure_fails_closed() {
    let manager = ToolManager::new();
    manager
      .register(TestTool::controlled("counting", Behavior::Succeed))
      .expect("register");
    manager.register_hook(Arc::new(AskHook));
    let _audit = take_audit(&manager);
    // 决策序列为空 = 通道故障
    let channel = MockChannel::new(vec![]);
    let ctx = ToolContext::detached().with_approval(channel);

    let err = manager
      .execute(&call("counting", json!({ "x": "v" })), &ctx)
      .await
      .expect_err("channel failure must fail closed");
    assert_eq!(err.code(), DENIED);
  }

  // 场景：审批等待超时（通道永久挂起）。
  // 预期：fail-closed 拒绝且理由标注超时；审计留痕 approval_timeout。
  #[tokio::test]
  async fn approval_timeout_fails_closed() {
    let manager =
      ToolManager::with_config(approval_config(Duration::from_millis(30), 3));
    manager
      .register(TestTool::controlled("counting", Behavior::Succeed))
      .expect("register");
    manager.register_hook(Arc::new(AskHook));
    let mut audit = take_audit(&manager);
    let channel = MockChannel::new(vec![MockDecision::Hang]);
    let ctx = ToolContext::detached().with_approval(channel);

    let err = manager
      .execute(&call("counting", json!({ "x": "v" })), &ctx)
      .await
      .expect_err("timeout must fail closed");
    assert_eq!(err.code(), DENIED);

    let first = audit.recv().await.expect("request event");
    assert_eq!(first.decision, "approval_request");
    let second = audit.recv().await.expect("timeout event");
    assert_eq!(second.decision, "approval_timeout");
    assert!(second.reason.unwrap_or_default().contains("timeout"));
  }

  // 场景：等待期间回合被取消。
  // 预期：返回 tool.cancelled（取消语义优先于超时），审计留痕
  // approval_cancelled。
  #[tokio::test]
  async fn approval_cancelled_returns_cancelled() {
    let manager =
      ToolManager::with_config(approval_config(Duration::from_secs(60), 3));
    manager
      .register(TestTool::controlled("counting", Behavior::Succeed))
      .expect("register");
    manager.register_hook(Arc::new(AskHook));
    let mut audit = take_audit(&manager);

    // 挂起后由独立任务取消：通道 Hang，取消令牌 10ms 后触发
    let token = CancellationToken::new();
    let cancel_task = {
      let token = token.clone();
      tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(10)).await;
        token.cancel();
      })
    };
    let channel = MockChannel::new(vec![MockDecision::Hang]);
    let ctx = ToolContext::new(token, Arc::new(|_| {})).with_approval(channel);

    let err = manager
      .execute(&call("counting", json!({ "x": "v" })), &ctx)
      .await
      .expect_err("cancelled while pending");
    assert_eq!(err.code(), CANCELLED);
    cancel_task.await.expect("cancel task");

    let first = audit.recv().await.expect("request event");
    assert_eq!(first.decision, "approval_request");
    let second = audit.recv().await.expect("cancelled event");
    assert_eq!(second.decision, "approval_cancelled");
  }

  // 场景：Edit 改参通过 schema 校验。
  // 预期：以改后参数执行成功；审计留痕 approval_edit。
  #[tokio::test]
  async fn approval_edit_applies_valid_arguments() {
    let manager = ToolManager::new();
    // 记录执行时收到的参数
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorder = seen.clone();
    struct RecorderTool(Arc<std::sync::Mutex<Vec<serde_json::Value>>>);
    #[async_trait::async_trait]
    impl AgentTool for RecorderTool {
      fn schema(&self) -> &ToolSchema {
        static SCHEMA: std::sync::OnceLock<ToolSchema> =
          std::sync::OnceLock::new();
        SCHEMA.get_or_init(|| ToolSchema {
          name: "counting".to_string(),
          description: "records arguments".to_string(),
          input_schema: Schema(json!({
            "type": "object",
            "properties": { "x": { "type": "string" } },
            "required": ["x"],
            "additionalProperties": false
          })),
          constrained_sampling: None,
        })
      }
      fn label(&self) -> &str {
        "Recorder"
      }
      async fn execute(
        &self,
        _id: &str,
        args: serde_json::Value,
        _ctx: &ToolContext,
      ) -> RiboResult<ToolExecutionResult> {
        self.0.lock().expect("seen lock").push(args);
        Ok(ToolExecutionResult {
          content: vec![ToolOutput::Text(TextContent {
            content: "ok".to_string(),
            signature: None,
          })],
          ..Default::default()
        })
      }
    }
    manager
      .register(Arc::new(RecorderTool(recorder)))
      .expect("register");
    manager.register_hook(Arc::new(AskHook));
    let _audit = take_audit(&manager);
    let channel = MockChannel::new(vec![MockDecision::Give(Some(
      crate::approval::ApprovalOutcome::Edit {
        args: json!({ "x": "edited" }),
        note: Some("改到安全路径".to_string()),
      },
    ))]);
    let ctx = ToolContext::detached().with_approval(channel);

    manager
      .execute(&call("counting", json!({ "x": "orig" })), &ctx)
      .await
      .expect("edited call must execute");

    // 执行收到的是改后参数
    let recorded = seen.lock().expect("seen lock").clone();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0]["x"], "edited");
  }

  // 场景：Edit 改参非法 → 保持挂起等待再次决策，随后改对 → 放行。
  // 预期：两次决策，第一次非法不产生执行，第二次合法执行成功；
  // request_id 跨重试复用（审计串联）。
  #[tokio::test]
  async fn approval_edit_invalid_keeps_pending_then_succeeds() {
    let manager =
      ToolManager::with_config(approval_config(Duration::from_secs(5), 3));
    manager
      .register(TestTool::controlled("counting", Behavior::Succeed))
      .expect("register");
    manager.register_hook(Arc::new(AskHook));
    let _audit = take_audit(&manager);
    let channel = MockChannel::new(vec![
      // 第一次：非法参数（additionalProperties 禁止的额外键）
      MockDecision::Give(Some(crate::approval::ApprovalOutcome::Edit {
        args: json!({ "x": "v", "extra": 1 }),
        note: None,
      })),
      // 第二次：合法改参
      MockDecision::Give(Some(crate::approval::ApprovalOutcome::Edit {
        args: json!({ "x": "fixed" }),
        note: None,
      })),
    ]);
    let ctx = ToolContext::detached().with_approval(channel.clone());

    manager
      .execute(&call("counting", json!({ "x": "v" })), &ctx)
      .await
      .expect("second edit must succeed");

    // 两次请求共用同一 request_id；非法那次被拒后重新发起
    let reqs = channel.taken_requests();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[0].request_id, reqs[1].request_id);
  }

  // 场景：Edit 连续非法达到上限。
  // 预期：fail-closed 拒绝（too many invalid edits），不再挂起。
  #[tokio::test]
  async fn approval_edit_retries_exhausted_fails_closed() {
    let manager =
      ToolManager::with_config(approval_config(Duration::from_secs(5), 1));
    manager
      .register(TestTool::controlled("counting", Behavior::Succeed))
      .expect("register");
    manager.register_hook(Arc::new(AskHook));
    let _audit = take_audit(&manager);
    let invalid = || {
      MockDecision::Give(Some(crate::approval::ApprovalOutcome::Edit {
        args: json!({ "x": "v", "extra": 1 }),
        note: None,
      }))
    };
    let channel = MockChannel::new(vec![invalid(), invalid()]);
    let ctx = ToolContext::detached().with_approval(channel);

    let err = manager
      .execute(&call("counting", json!({ "x": "v" })), &ctx)
      .await
      .expect_err("retries exhausted must fail closed");
    assert_eq!(err.code(), DENIED);
  }

  // 场景：链尾策略 deny——授权放行（Allow 钩子模拟 GrantHook 不短路）
  // 仍被策略拒绝。
  // 预期：tool.denied，理由来自策略 note——授权不豁免策略。
  #[tokio::test]
  async fn granted_call_still_subject_to_risk_policy() {
    let manager = ToolManager::new();
    manager
      .register(TestTool::controlled("counting", Behavior::Succeed))
      .expect("register");
    // 模拟 GrantHook：Allow 不短路链
    manager.register_hook(Arc::new(AllowHook));
    manager.set_risk_policy(Arc::new(ClosurePolicy(Box::new(
      |tool, _args| {
        (tool == "counting").then(|| crate::approval::RiskAction::Deny {
          reason: "counting is dangerous".to_string(),
        })
      },
    ))));
    let _audit = take_audit(&manager);

    let err = manager
      .execute(
        &call("counting", json!({ "x": "v" })),
        &ToolContext::detached(),
      )
      .await
      .expect_err("policy deny blocks granted call");
    assert_eq!(err.code(), DENIED);
    assert!(
      format!("{err:?}").contains("counting is dangerous"),
      "拒绝理由应来自策略"
    );
  }

  // 场景：用户钩子放行（Allow）后链尾策略 Ask。
  // 预期：用户钩子的 Allow 不阻止策略 Ask——用户钩子只能收紧不能
  // 放宽；Ask 进入审批通道并携带策略预填建议。
  #[tokio::test]
  async fn user_hook_allow_cannot_relax_policy_ask() {
    let manager = ToolManager::new();
    manager
      .register(TestTool::controlled("counting", Behavior::Succeed))
      .expect("register");
    manager.register_hook(Arc::new(AllowHook));
    manager.set_risk_policy(Arc::new(ClosurePolicy(Box::new(
      |tool, _args| {
        (tool == "counting").then(|| crate::approval::RiskAction::Ask {
          suggested_edit: Some(json!({ "x": "safer" })),
          note: Some("建议改参".to_string()),
        })
      },
    ))));
    let _audit = take_audit(&manager);
    let channel = MockChannel::new(vec![MockDecision::Give(Some(
      crate::approval::ApprovalOutcome::Approve { grant: None },
    ))]);
    let ctx = ToolContext::detached().with_approval(channel.clone());

    manager
      .execute(&call("counting", json!({ "x": "v" })), &ctx)
      .await
      .expect("approved by channel");

    // 请求携带策略说明与预填建议
    let reqs = channel.taken_requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].reason, "建议改参");
    assert_eq!(
      reqs[0].suggested_edit.as_ref().expect("suggestion")["x"],
      "safer"
    );
  }

  // 场景：无策略命中时行为不变。
  // 预期：未注入策略的工具照常执行（链尾评估零干预）。
  #[tokio::test]
  async fn risk_policy_passthrough_keeps_execution() {
    let manager = ToolManager::new();
    manager
      .register(TestTool::controlled("counting", Behavior::Succeed))
      .expect("register");
    manager.set_risk_policy(Arc::new(ClosurePolicy(Box::new(
      |tool, _args| {
        (tool == "other").then_some(crate::approval::RiskAction::Allow)
      },
    ))));

    let result = manager
      .execute(
        &call("counting", json!({ "x": "v" })),
        &ToolContext::detached(),
      )
      .await
      .expect("unmatched policy keeps execution");
    assert_eq!(first_text(&result), "ok");
  }

  /// 场景：上游工具调用模板标记混入参数字符串。
  ///
  /// 预期：只有 `<tool_call>` 与 `<arg_key>` / `<arg_value>` 同时出现才判污染；
  /// 正常文档或代码里单独出现的标签文本不误伤。
  #[test]
  fn upstream_tool_markup_detection() {
    assert!(has_upstream_tool_markup(&json!({
      "x": "/home/jinbin/workspace crate\n<tool_call>limit</arg_key>\n<arg_value>200"
    })));
    assert!(has_upstream_tool_markup(&json!({
      "x": "<tool_call>", "y": "<arg_value>200"
    })));
    assert!(!has_upstream_tool_markup(&json!({
      "x": "example: <tool_call>name</tool_call>"
    })));
    assert!(!has_upstream_tool_markup(&json!({ "x": "plain text" })));
  }

  /// 场景：execute 在 schema 校验前拦截被上游标记污染的参数。
  ///
  /// 预期：返回 `tool.invalid_arguments` 且提示上游标记，工具不执行。
  #[tokio::test]
  async fn execute_rejects_upstream_markup_before_tool_run() {
    let manager = ToolManager::new();
    manager
      .register(TestTool::controlled("read", Behavior::Succeed))
      .expect("register");

    let err = manager
      .execute(
        &call(
          "read",
          json!({ "x": "/home/jinbin/workspace crate\n<tool_call>limit</arg_key>\n<arg_value>200" }),
        ),
        &ToolContext::detached(),
      )
      .await
      .expect_err("polluted arguments should be rejected");
    assert_eq!(err.code(), INVALID_ARGUMENTS);
    assert!(err.message().contains("upstream tool call markup"));
  }
}
