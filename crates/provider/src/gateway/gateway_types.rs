use super::*;

/// 硬预算门禁的安全余量（token）：覆盖估算误差与 provider 请求体固定
/// 开销（消息包裹、适配器转换膨胀）中估算函数不可见的部分。
pub(crate) const HARD_BUDGET_MARGIN_TOKENS: usize = 1024;

/// 按候选模型窗口做发送前硬预算校验（最终门禁）。
///
/// 完整请求估算 = 消息序列 + system prompt + 工具 schema + 输出预留 +
/// 安全余量；超限候选不得建流。primary 与 fallback 候选一律同检——
/// 不可只过滤 fallback 而让 primary 超限请求直发。错误信息只含模型
/// ID、估算量与预算，不含 prompt 正文。窗口未声明（0）的候选跳过校验。
pub(crate) fn check_hard_budget(
  candidate: &crate::model::Model,
  context: &Context,
  max_tokens: Option<u64>,
) -> RiboResult<()> {
  let window = candidate.context_window as usize;
  if window == 0 {
    return Ok(());
  }
  let output_reserve = max_tokens
    .map(|value| value as usize)
    .unwrap_or(candidate.max_tokens as usize);
  let tools_estimate: usize = context
    .tools
    .iter()
    .map(|schema| {
      serde_json::to_string(schema)
        .map(|text| text.chars().count() / 4)
        .unwrap_or(0)
    })
    .sum();
  let projected = ra_core::message::estimate_context_tokens(&context.message)
    .saturating_add(ra_core::message::estimate_prompt_tokens(
      &context.system_prompt,
    ))
    .saturating_add(tools_estimate)
    .saturating_add(output_reserve)
    .saturating_add(HARD_BUDGET_MARGIN_TOKENS);
  if projected > window {
    tracing::warn!(
      model = %candidate.id,
      projected,
      window,
      "request exceeds candidate context window; refusing to build stream"
    );
    return Err(pre_stream(
      INVALID_REQUEST,
      format!(
        "estimated request size {projected} (input + tools + output \
         reserve + margin) exceeds context window {window} of model '{}'",
        candidate.id
      ),
    ));
  }
  Ok(())
}

/// 多提供方网关：统一入口，负责路由、熔断、重试与降级。
///
/// # 职责
///
/// - 注册期校验提供方合法性，拒绝重复注册与自带重试的提供方；
/// - 按模型解析主提供方，可降级失败时沿候选链逐个尝试；
/// - 每个提供方独立熔断，熔断打开的候选直接跳过；
/// - 全局并发上限（信号量）与建流超时保护。
///
/// 建流成功后返回 [`ObservedStream`]，由它在流终结时回报熔断器
/// 并释放在途配额。
pub struct Gateway {
  /// 网关静态配置。
  pub(crate) config: GatewayConfig,
  /// 提供方注册目录（读多写少，用读写锁保护）。
  pub(crate) catalog: RwLock<CatalogIndex>,
  /// 每提供方的熔断器，首次使用时按配置惰性创建。
  pub(crate) breakers: DashMap<ProviderId, Arc<CircuitBreaker>>,
  /// 降级路由表。
  pub(crate) route: RouteMap,
  /// 全局在途请求配额；permit 由 `ObservedStream` 持有至流终结。
  pub(crate) semaphore: Arc<Semaphore>,
  /// 首次降级日志提示已输出（进程内一次，AtomicBool 防重复）。
  pub(crate) fallback_warned: AtomicBool,
}
