use super::*;

/// 单个钩子的执行结果：正常决策，或超时 / panic 失败。
///
/// 失败由 manager 按 fail-closed 收敛，钩子实现者无需自处理。
pub(crate) enum HookOutcome<T> {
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
  pub(crate) registry: ToolRegistry,
  /// 工具面整体熔断器。
  pub(crate) circuit: Arc<CircuitBreaker>,
  /// 工具名 → 编译期校验器缓存（读多写少，注册/注销时写）。
  pub(crate) validators: RwLock<HashMap<String, CompiledValidator>>,
  /// 不计入熔断记账的错误码白名单（来自 [`ToolManagerConfig`]）。
  pub(crate) non_counting_codes: Vec<&'static str>,
  /// 输出截断默认上限与按工具覆盖（来自 [`ToolManagerConfig`]）。
  pub(crate) default_output_limit: ToolOutputLimit,
  pub(crate) per_tool_limits: HashMap<String, ToolOutputLimit>,
  /// 决策钩子（按注册顺序执行；读多写少）。
  pub(crate) hooks: RwLock<Vec<Arc<dyn ToolHook>>>,
  /// 链尾风险策略（不占 `register_hook` 槽位：注册钩子全部走完且
  /// 无 `Deny` / `Ask` 后单独评估；装配层经 [`ToolManager::set_risk_policy`]
  /// 注入，缺省无策略）。
  pub(crate) risk_policy: RwLock<Option<Arc<dyn crate::approval::RiskPolicy>>>,
  /// 审批等待超时。
  pub(crate) approval_timeout: Duration,
  /// 同一审批请求改参校验失败上限。
  pub(crate) max_edit_retries: usize,
  /// 每钩子每相位执行预算。
  pub(crate) hook_timeout: Duration,
  /// 钩子审计事件通道（宿主经 [`ToolManager::take_audit_events`]
  /// 消费；无订阅端时事件丢弃）。
  pub(crate) audit_tx: mpsc::Sender<HookAuditEvent>,
  /// 审计通道接收端（一次性取走）。
  pub(crate) audit_rx: Mutex<Option<mpsc::Receiver<HookAuditEvent>>>,
}

impl Default for ToolManager {
  /// 等价于 [`ToolManager::new`]（默认配置）。
  fn default() -> Self {
    Self::new()
  }
}
