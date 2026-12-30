use super::*;

impl Gateway {
  /// 按配置创建网关；降级路由表为空，可用 [`Gateway::with_routes`] 注入。
  pub fn new(config: GatewayConfig) -> Self {
    let semaphore = Arc::new(Semaphore::new(config.max_in_flight));
    Self {
      config,
      catalog: RwLock::new(CatalogIndex::default()),
      breakers: DashMap::new(),
      fallback_warned: AtomicBool::new(false),
      route: RouteMap::default(),
      semaphore,
    }
  }

  /// 注入降级路由表（builder 风格，消费并返回自身）。
  ///
  /// 路由表决定可降级错误发生时的候选顺序：显式模型映射优先，
  /// 其次同提供方备选链，跨提供方链仅在错误可跨提供方降级时启用。
  pub fn with_routes(mut self, route: RouteMap) -> Self {
    self.route = route;
    self
  }

  /// 取指定提供方的熔断器，首次访问时按配置惰性创建。
  pub(crate) fn breaker_for(
    &self,
    provider: &ProviderId,
  ) -> Arc<CircuitBreaker> {
    self
      .breakers
      .entry(provider.clone())
      .or_insert_with(|| {
        Arc::new(CircuitBreaker::new(
          self.config.circuit_threshold,
          self.config.circuit_cooldown,
        ))
      })
      .clone()
  }

  /// 注册一个提供方实例。
  ///
  /// 注册前先做合法性校验（见 `validate_provider`）；
  /// 自带重试的提供方与重复 ID 均被拒绝——网关自身已负责重试，
  /// 叠加重试会导致请求放大与内容重复。
  ///
  /// # Errors
  ///
  /// - 校验失败 → `INVALID_REQUEST`；
  /// - 提供方自带重试 → `RETRY_PROVIDER_REFUSED`；
  /// - ID 重复 → `DUPLICATE_PROVIDER`。
  pub fn register(&mut self, provider: Arc<dyn Provider>) -> RiboResult<()> {
    validate_provider(provider.as_ref())?;

    if provider.is_retrying_provider() {
      tracing::warn!(
        provider = %provider.id(),
        "retrying provider refused: gateway must not stack retries"
      );
      return Err(pre_stream(
        RETRY_PROVIDER_REFUSED,
        format!(
          "provider '{}' has built-in retries and cannot be registered behind the gateway",
          provider.id()
        ),
      ));
    }
    let mut catalog = self.catalog.write().expect("catalog lock poisoned");
    if catalog.contains(provider.id()) {
      tracing::warn!(provider = %provider.id(), "duplicate provider registration refused");
      return Err(pre_stream(
        DUPLICATE_PROVIDER,
        format!("provider '{}' is already registered", provider.id()),
      ));
    }
    tracing::info!(
      provider = %provider.id(),
      models = provider.models().len(),
      "provider registered"
    );
    catalog.insert(provider);
    Ok(())
  }

  /// 按模型发起流式请求，失败时按策略重试并沿降级链切换候选。
  ///
  /// 处理流程：
  ///
  /// 1. 信号量准入（超限即 `OVERLOADED`），并按配置合并默认超时；
  /// 2. 在目录中解析主提供方与模型；
  /// 3. 逐候选尝试：熔断打开的候选直接跳过；候选内按
  ///    `effective_retry` 对建流失败（含建流超时）做重试；
  /// 4. 可降级错误惰性解析 fallback 候选后继续；致命错误短路返回；
  /// 5. 建流成功后包成 [`ObservedStream`] 返回，permit 由流持有至终结。
  ///
  /// # Errors
  ///
  /// - 候选链耗尽 → 返回最后一次错误（附 fallback 链摘要）；
  /// - 全部候选被熔断拒绝 → `CIRCUIT_OPEN`；
  /// - 等待期被取消 → `CANCELLED`；
  /// - 信号量超限 → `OVERLOADED`；模型未注册 → `MODEL_NOT_FOUND`。
  pub async fn stream(
    &self,
    model: &ModelId,
    context: &Context,
    options: StreamOptions,
  ) -> RiboResult<ObservedStream> {
    // 并发准入
    // 超限直接拒绝；permit 持有至流终结，由 ObservedStream 释放。
    let permit = self.semaphore.clone().try_acquire_owned().map_err(|e| {
      tracing::warn!(model = %model, "gateway overloaded: max in-flight reached");
      tracing::debug!(model = %model, "gateway overloaded: max in-flight reached ({e})");
      pre_stream(OVERLOADED, "gateway max in-flight reached")
    })?;

    // 主候选解析
    // 读锁内一次性取出 (提供方 ID, 模型, 提供方实例)。
    let (primary_id, primary_model) = {
      let catalog = self.catalog.read().expect("catalog lock poisoned");
      let (pid, m) = catalog.find_model(model).ok_or_else(|| {
        tracing::warn!(model = %model, "model not found in gateway catalog");
        pre_stream(
          MODEL_NOT_FOUND,
          format!("model '{model}' is not registered"),
        )
      })?;
      (pid, m)
    };
    // 合并默认超时与生效重试策略
    let effective_options = {
      let mut o = options.clone();
      if o.timeout.is_none() {
        o.timeout = Some(self.config.default_timeout);
      }
      o
    };
    // 上方合并块保证 timeout 恒为 Some（None 时已填入 default_timeout），
    // 直接取出即可，无需再次回退到配置默认值。
    let build_timeout = effective_options.timeout.unwrap();
    let effective_retry = self.config.retry.effective(&effective_options);
    let cancel = effective_options.cancel.as_ref();

    let mut chain: Vec<Candidate> = vec![Candidate {
      provider: primary_id.clone(),
      model: primary_model.clone(),
    }];
    let mut fallbacks_resolved = false;
    let mut last_err: Option<RiboError> = None;
    // 尝试记录——(候选 key, 重试次数, 末次失败码)；同候选合并
    let mut attempt_log: Vec<(String, u32, String)> = Vec::new();
    // 摘要条目（circuit-open / attempts / switched 按发生序穿插）
    let mut chain_summary: Vec<String> = Vec::new();
    // 窗口过滤下限（调用方传估算 ×1.1；0 = 不过滤）
    let min_context_window = effective_options.min_context_window;
    // 零候选解析原因（经 CandidatesResult 结构化返回，摘要用）
    let mut degrade_reason: Option<DegradeReason> = None;
    // 软警告——遍历超 60s 时 warn 一次（不中断，防"以为死锁"）
    let fallback_started = std::time::Instant::now();
    let mut long_fallback_warned = false;
    let mut idx = 0usize;

    // 候选链循环
    // 外层遍历候选（主候选 + 惰性解析的 fallback），内层对每个
    // 候选按策略做建流重试；`last_err` 保留最后一次可降级错误。
    while let Some(candidate_ref) = chain.get(idx) {
      let candidate = candidate_ref.clone();
      idx += 1;
      // 总耗时软警告（达到阈值 warn 一次并继续，不中断）
      if !long_fallback_warned
        && fallback_started.elapsed() >= std::time::Duration::from_secs(60)
      {
        long_fallback_warned = true;
        tracing::warn!(
          "provider fallback taking long, consider narrowing the chain"
        );
      }
      // 候选的提供方必定已在目录中（候选由目录解析得出），不存在时视为内部错误。
      let cand_provider = {
        let catalog = self.catalog.read().expect("catalog lock poisoned");
        catalog.provider(&candidate.provider)
      }
      .expect("fallback candidate provider must be registered");
      // 熔断准入
      // 打开的候选直接跳过；半开放行的探测请求终结时需回报结果。
      let breaker = self.breaker_for(&candidate.provider);
      let admission = breaker.admit();
      if admission == Admission::Reject {
        tracing::warn!(provider = %candidate.provider, "circuit open, skipping candidate");
        chain_summary.push(format!("{} circuit-open", candidate.provider));
        continue;
      }
      // 硬预算门禁（最终裁决）：完整 Provider Context 与输出预留必须
      // 容纳于候选窗口；primary 与 fallback 一律同检，超限不建流。
      check_hard_budget(
        &candidate.model,
        context,
        effective_options.max_tokens,
      )?;
      let is_probe = admission == Admission::AllowProbe;
      let mut accounted = false;
      let mut attempt: u32 = 0;

      // 候选内建流重试循环
      // 每轮先检查取消，再以 build_timeout 包裹建流调用。
      loop {
        if let Some(c) = cancel
          && c.is_cancelled()
        {
          // 探测请求在回报前被取消：归还探测资格，避免熔断永久停留半开。
          if is_probe {
            breaker.abort_probe();
          }
          tracing::info!(
            "gateway request aborted by cancellation before attempt"
          );
          return Err(pre_stream(
            CANCELLED,
            "cancelled before gateway attempt",
          ));
        }
        let outcome = tokio::time::timeout(
          build_timeout,
          cand_provider.stream(ProviderOptions {
            model: &candidate.model,
            context,
            options: &effective_options,
          }),
        )
        .await;
        match outcome {
          // 建流成功：打包观察流
          // permit 与熔断器移交 ObservedStream，终结时回报并释放。
          Ok(Ok(stream)) => {
            return Ok(ObservedStream::new(
              stream,
              permit,
              breaker,
              admission,
              self.config.stream_idle_timeout,
            ));
          }
          // 建流失败：回报熔断并按策略处置
          Ok(Err(e)) => {
            if e.is_circuit_trigger() {
              breaker.record_failure();
              accounted = true;
            }
            record_attempt(&mut attempt_log, &candidate, &e);

            match effective_retry.decide(&e, attempt) {
              RetryDecision::Retry { delay, .. } => {
                tracing::warn!(
                  provider = %candidate.provider,
                  model = %candidate.model.id,
                  attempt,
                  code = e.code(),
                  "pre-stream failure, retrying after {:?}",
                  delay
                );
                // 等待期被取消立即传播（permit 自动释放），并归还探测资格
                if let Err(cancel_err) = sleep_backoff(delay, cancel).await {
                  if is_probe {
                    breaker.abort_probe();
                  }
                  return Err(cancel_err);
                }
                attempt += 1;
              }
              RetryDecision::Exhausted | RetryDecision::NotRetryable => {
                // 探测失败回报
                if is_probe && !accounted {
                  breaker.record_failure();
                }
                // 可降级 → 惰性解析 fallback 后尝试下一候选
                if e.is_degradable() {
                  if !fallbacks_resolved {
                    let result = self.route.candidates(
                      &primary_model,
                      &e,
                      &*self.catalog.read().expect("catalog lock poisoned"),
                      min_context_window,
                    );
                    degrade_reason = result.reason;
                    if let Some(next) = result.candidates.first() {
                      // switched 条目（切换到的候选；其失败由它自己的
                      // attempts 条目承载）
                      chain_summary.push(format!(
                        "switched: {}/{}",
                        next.provider, next.model.id
                      ));
                      // 首次降级日志提示（进程内一次）。只走 tracing 落日志
                      // 文件，绝不写 stderr/stdout——TUI 备用屏下终端直写
                      // 会污染全屏界面（涂在光标所在行）。
                      if !self.fallback_warned.swap(true, Ordering::Relaxed) {
                        tracing::warn!(
                          "model fallback: {}/{} unavailable ({}), switching candidates",
                          primary_id,
                          primary_model.id,
                          e.code()
                        );
                      }
                    }
                    chain.extend(result.candidates);
                    fallbacks_resolved = true;
                  }
                  push_attempts_entry(
                    &mut chain_summary,
                    &candidate,
                    &attempt_log,
                  );
                  last_err = Some(e);
                  break; // 下一候选
                }
                // 致命错误短路：换 provider 也解决不了（错误处理策略）
                return Err(e);
              }
            }
          }
          // 建流超时：与失败同径处置
          // 超时合成 TIMEOUT 错误后，走同一套熔断回报与重试/降级判定。
          Err(_elapsed) => {
            let e = pre_stream(
              TIMEOUT,
              format!(
                "gateway stream build timeout ({:?}) for provider '{}'",
                build_timeout, candidate.provider
              ),
            );
            // 合成的 TIMEOUT 恒为熔断触发项，直接记一次失败。
            breaker.record_failure();
            record_attempt(&mut attempt_log, &candidate, &e);

            match effective_retry.decide(&e, attempt) {
              RetryDecision::Retry { delay, .. } => {
                tracing::warn!(
                  provider = %candidate.provider,
                  model = %candidate.model.id,
                  attempt,
                  "stream build timed out, retrying after {:?}",
                  delay
                );
                if let Err(cancel_err) = sleep_backoff(delay, cancel).await {
                  if is_probe {
                    breaker.abort_probe();
                  }
                  return Err(cancel_err);
                }
                attempt += 1;
              }
              RetryDecision::Exhausted | RetryDecision::NotRetryable => {
                // 超时合成的 TIMEOUT 恒为可降级错误，且已在循环前计入熔断，
                // 此处直接解析候选并切换到下一候选。
                if !fallbacks_resolved {
                  let result = self.route.candidates(
                    &primary_model,
                    &e,
                    &*self.catalog.read().expect("catalog lock poisoned"),
                    min_context_window,
                  );
                  degrade_reason = result.reason;
                  if let Some(next) = result.candidates.first() {
                    chain_summary.push(format!(
                      "switched: {}/{}",
                      next.provider, next.model.id
                    ));
                    if !self.fallback_warned.swap(true, Ordering::Relaxed) {
                      tracing::warn!(
                        "model fallback: {}/{} unavailable ({}), switching candidates",
                        primary_id,
                        primary_model.id,
                        e.code()
                      );
                    }
                  }
                  chain.extend(result.candidates);
                  fallbacks_resolved = true;
                }
                push_attempts_entry(
                  &mut chain_summary,
                  &candidate,
                  &attempt_log,
                );
                last_err = Some(e);
                break;
              }
            }
          }
        }
      }
    }

    let err = last_err.unwrap_or_else(|| {
      pre_stream(CIRCUIT_OPEN, "all candidates rejected by circuit breakers")
    });
    Err(with_chain_summary(err, &chain_summary, degrade_reason))
  }
}

/// 把一次候选尝试记入尝试日志（同候选合并 ×N，末次失败码）。
pub(crate) fn record_attempt(
  log: &mut Vec<(String, u32, String)>,
  candidate: &Candidate,
  err: &RiboError,
) {
  let key = format!("{}/{}", candidate.provider, candidate.model.id);
  if let Some(entry) = log.iter_mut().find(|(k, _, _)| *k == key) {
    entry.1 += 1;
    entry.2 = err.code().to_string();
  } else {
    log.push((key, 1, err.code().to_string()));
  }
}

/// 把某候选的 attempts 条目写入摘要（`attempts: key ×N (code)`）。
pub(crate) fn push_attempts_entry(
  summary: &mut Vec<String>,
  candidate: &Candidate,
  log: &[(String, u32, String)],
) {
  let key = format!("{}/{}", candidate.provider, candidate.model.id);
  if let Some((k, count, code)) = log.iter().find(|(k, _, _)| *k == key) {
    summary.push(format!("attempts: {k} ×{count} ({code})"));
  }
}
