use super::*;

/// 装配期 compression 配置校验。
///
/// 校验数值范围与摘要模型注册；错误码 `config.compression_invalid`。
/// 仅 Real 模式校验摘要模型注册（mock 模式无真实 provider 目录）。
///
/// # Errors
///
/// 任一范围非法或摘要模型未注册 → `config.compression_invalid` fail-fast。
pub(crate) fn validate_compression(outcome: &LoadOutcome) -> RiboResult<()> {
  const CODE: &str = "compression_invalid";
  let compression = &outcome.compression;
  let invalid = |reason: String| {
    ra_core::error::RiboError::new(CONFIG_DOMAIN, CODE, reason)
  };

  if compression.trigger_ratio.is_nan()
    || !(0.0..=1.0).contains(&compression.trigger_ratio)
  {
    return Err(invalid(format!(
      "trigger_ratio must be in [0, 1], got {}",
      compression.trigger_ratio
    )));
  }
  if compression.hysteresis_ratio.is_nan()
    || !(1.0..=10.0).contains(&compression.hysteresis_ratio)
  {
    return Err(invalid(format!(
      "hysteresis_ratio must be in [1.0, 10.0], got {}",
      compression.hysteresis_ratio
    )));
  }
  if compression.cooldown_checks > 100 {
    return Err(invalid(format!(
      "cooldown_checks must be <= 100, got {}",
      compression.cooldown_checks
    )));
  }
  if !(0.05..=0.90).contains(&compression.keep_recent_ratio) {
    return Err(invalid(format!(
      "keep_recent_ratio must be in [0.05, 0.90], got {}",
      compression.keep_recent_ratio
    )));
  }
  if !(5..=600).contains(&compression.summary_timeout_secs) {
    return Err(invalid(format!(
      "summary_timeout_secs must be in [5, 600], got {}",
      compression.summary_timeout_secs
    )));
  }
  if !(1..=32).contains(&compression.incremental_rebuild_every) {
    return Err(invalid(format!(
      "incremental_rebuild_every must be in [1, 32], got {}",
      compression.incremental_rebuild_every
    )));
  }

  // 摘要模型注册校验（仅 Real 模式；用目录查询而非仅 ModelId::parse）
  if outcome.mode == ConfigMode::Real
    && let Some(summarizer) = &compression.summarizer_model
  {
    let registered = outcome
      .provider
      .providers
      .iter()
      .any(|provider| provider.models.iter().any(|m| m.id == *summarizer));
    if !registered {
      return Err(invalid(format!(
        "summarizer_model `{summarizer}` is not registered by any provider"
      )));
    }
  }
  Ok(())
}

/// 校验 `[budget]` 三个限额非负；错误码 `config.invalid_budget`。
///
/// 限额的 0 语义是「不限」，负值与 NaN 没有对应语义——静默当作不限会让
/// 填错的用户误以为设了限额，因此装配期直接拒绝。
///
/// # Errors
///
/// 任一限额为负或费用限额为 NaN → `config.invalid_budget` fail-fast。
pub(crate) fn validate_budget(outcome: &LoadOutcome) -> RiboResult<()> {
  const CODE: &str = "invalid_budget";
  fn invalid(
    field: &str,
    value: impl std::fmt::Display,
  ) -> ra_core::error::RiboError {
    ra_core::error::RiboError::new(
      CONFIG_DOMAIN,
      CODE,
      format!("{field} must not be negative, got {value}"),
    )
  }
  let budget = &outcome.budget;
  if budget.session_max_tokens < 0 {
    return Err(invalid(
      "budget.session_max_tokens",
      budget.session_max_tokens,
    ));
  }
  if budget.session_max_cost.is_nan() || budget.session_max_cost < 0.0 {
    return Err(invalid("budget.session_max_cost", budget.session_max_cost));
  }
  if budget.model_max_tokens < 0 {
    return Err(invalid("budget.model_max_tokens", budget.model_max_tokens));
  }
  Ok(())
}

/// `[webhooks]` 装配期校验与端点转换（校验 + `$ENV` 展开 + 地址复验）。
///
/// 规则：
///
/// - `url` / `auth_token` 支持 `$ENV_NAME` 展开；URL 环境变量未设置或
///   展开为空 → `config.invalid_webhook` fail-fast（端点没有 URL 无
///   语义，不同于 provider api_key 的跳过降级）；token 环境变量未设置
///   → `None`（无鉴权投递）；
/// - URL 只接受 `http` / `https`；scheme 缺失、主机名空、解析失败一律
///   启动报错；
/// - `allow_private_hosts = false` 时解析 host 并复验 IP，命中私网 /
///   回环 / 链路本地 → fail-fast（与投递前复验共用
///   [`ra_agent::webhook::is_restricted_addr`] 同一规则）；
/// - `events` 只支持 `agent_end`：不含该标签的端点整体跳过（记 debug，
///   不报错）；列表中其他标签忽略；
/// - 端点列表为空 → 返回空 `Vec`（不构造 egress，零开销）。
///
/// # Errors
///
/// 任一端点 URL / 地址非法 → `config.invalid_webhook` fail-fast。
pub(crate) fn validate_webhooks(
  outcome: &LoadOutcome,
) -> RiboResult<Vec<ra_agent::webhook::WebhookEndpointConfig>> {
  const CODE: &str = "invalid_webhook";
  fn invalid(detail: String) -> ra_core::error::RiboError {
    ra_core::error::RiboError::new(CONFIG_DOMAIN, CODE, detail)
  }
  fn expand_env(raw: &str, field: &str) -> RiboResult<String> {
    let Some(name) = raw.strip_prefix('$') else {
      return Ok(raw.to_string());
    };
    match std::env::var(name) {
      Ok(value) if !value.trim().is_empty() => Ok(value),
      _ => Err(invalid(format!("{field} env `{name}` is not set or empty"))),
    }
  }

  let mut resolved = Vec::new();
  for (index, raw) in outcome.webhooks.endpoints.iter().enumerate() {
    // events 过滤：只支持 agent_end，其他标签忽略
    if !raw.events.iter().any(|tag| tag == "agent_end") {
      tracing::debug!(
        endpoint_index = index,
        "webhook endpoint skipped: no supported event tags (only agent_end)"
      );
      continue;
    }
    let url =
      expand_env(&raw.url, &format!("webhooks.endpoints[{index}].url"))?;
    // reqwest 重导出 url::Url，不新增 crate 依赖
    let parsed = reqwest::Url::parse(&url).map_err(|err| {
      invalid(format!("webhooks.endpoints[{index}].url: {err}"))
    })?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
      return Err(invalid(format!(
        "webhooks.endpoints[{index}].url: scheme must be http or https, got `{}`",
        parsed.scheme()
      )));
    }
    let Some(host) = parsed.host_str().filter(|h| !h.is_empty()) else {
      return Err(invalid(format!(
        "webhooks.endpoints[{index}].url: host is empty"
      )));
    };
    let allow_private = outcome.webhooks.allow_private_hosts;
    if !allow_private {
      let port = parsed.port_or_known_default().unwrap_or(0);
      let addrs = (host, port)
        .to_socket_addrs()
        .map_err(|err| {
          invalid(format!(
            "webhooks.endpoints[{index}].url: resolve `{host}` failed: {err}"
          ))
        })?
        .collect::<Vec<_>>();
      if addrs.is_empty() {
        return Err(invalid(format!(
          "webhooks.endpoints[{index}].url: resolve `{host}` returned no addresses"
        )));
      }
      for addr in addrs {
        if ra_agent::webhook::is_restricted_addr(addr.ip()) {
          return Err(invalid(format!(
            "webhooks.endpoints[{index}].url: `{host}` resolves to restricted address {} (set allow_private_hosts = true for intranet CI)",
            addr.ip()
          )));
        }
      }
    }
    let auth_header = match &raw.auth_token {
      Some(token) => {
        let token = expand_env(
          token,
          &format!("webhooks.endpoints[{index}].auth_token"),
        )?;
        Some(format!("Bearer {token}"))
      }
      None => None,
    };
    resolved.push(ra_agent::webhook::WebhookEndpointConfig {
      url: url.clone(),
      host: host.to_string(),
      auth_header,
      timeout: Duration::from_secs(raw.timeout_secs),
      max_retries: raw.max_retries,
      backoff: Duration::from_millis(raw.retry_backoff_ms),
      allow_private_hosts: allow_private,
    });
  }
  Ok(resolved)
}

/// 装配期 routing 引用校验：
///
/// - `[routing].default` 的 `(provider, model)` 必须存在于某条目的 models；
/// - fallback 规则的 `match.provider` / `targets[].provider` 必须已注册；
/// - 规则中出现的 `model` 必须存在于对应 provider 的 models；
/// - 通配规则遮蔽后序精确规则 → shadowing warning（不拒绝）。
///
/// 任一引用悬空 → `config.routing_invalid`（fail-fast）。
/// 用户配置模型 ID 合法性校验（启动期 fail-fast）。
///
/// `ModelId::parse` 拒绝空串 / 非法字符；校验前移到配置阶段，配置手误
/// 得到带字段路径的结构化错误（`config.invalid_model_id`）而非装配期
/// panic。校验覆盖所有进入 [`mid`] 的用户字段；mock 内置常量不受影响。
pub(crate) fn validate_model_ids(outcome: &LoadOutcome) -> RiboResult<()> {
  const CODE: &str = "invalid_model_id";
  // (字段路径, 原始值) 逐项解析，首个非法项即报错
  let mut fields: Vec<(String, &str)> = Vec::new();
  for (i, p) in outcome.provider.providers.iter().enumerate() {
    for m in &p.models {
      fields.push((format!("[[providers]]#{i}.models.id"), m.id.as_str()));
    }
  }
  fields.push((
    "[routing].default.model".to_string(),
    outcome.provider.routing.default.model.as_str(),
  ));
  for (i, rule) in outcome.provider.routing.fallback.iter().enumerate() {
    if let Some(model) = &rule.match_rule.model {
      fields
        .push((format!("routing.fallback#{i}.match.model"), model.as_str()));
    }
    for target in &rule.targets {
      if let FallbackTargetSchema::Model { provider: _, model } = target {
        fields.push((
          format!("routing.fallback#{i}.targets.model"),
          model.as_str(),
        ));
      }
    }
  }
  if let Some(model) = &outcome.compression.summarizer_model {
    fields.push(("[compression].summarizer_model".to_string(), model.as_str()));
  }
  for (path, raw) in fields {
    if let Err(err) = ModelId::parse(raw) {
      return Err(ra_core::error::RiboError::new(
        "config",
        CODE,
        format!("invalid model id at {path}: '{raw}' ({err})"),
      ));
    }
  }
  Ok(())
}

pub(crate) fn validate_routing_refs(outcome: &LoadOutcome) -> RiboResult<()> {
  const CODE: &str = "config.routing_invalid";
  let registered: std::collections::HashMap<&str, Vec<&str>> = outcome
    .provider
    .providers
    .iter()
    .map(|p| {
      (
        p.provider_id.as_str(),
        p.models.iter().map(|m| m.id.as_str()).collect(),
      )
    })
    .collect();
  // default 二元组存在性
  let default_ok = registered
    .get(outcome.provider.routing.default.provider.as_str())
    .is_some_and(|models| {
      models.contains(&outcome.provider.routing.default.model.as_str())
    });
  if !default_ok {
    return Err(ra_core::error::RiboError::new(
      "config",
      CODE,
      format!(
        "[routing].default references unknown provider/model: {}/{}",
        outcome.provider.routing.default.provider,
        outcome.provider.routing.default.model
      ),
    ));
  }
  // fallback 规则引用 + shadowing
  for (index, rule) in outcome.provider.routing.fallback.iter().enumerate() {
    if !registered.contains_key(rule.match_rule.provider.as_str()) {
      return Err(ra_core::error::RiboError::new(
        "config",
        CODE,
        format!(
          "fallback rule #{} matches unknown provider '{}'",
          index + 1,
          rule.match_rule.provider
        ),
      ));
    }
    if let Some(model) = &rule.match_rule.model
      && !registered
        .get(rule.match_rule.provider.as_str())
        .is_some_and(|models| models.contains(&model.as_str()))
    {
      return Err(ra_core::error::RiboError::new(
        "config",
        CODE,
        format!(
          "fallback rule #{} matches unknown model '{}/{}'",
          index + 1,
          rule.match_rule.provider,
          model
        ),
      ));
    }
    if rule.targets.is_empty() {
      return Err(ra_core::error::RiboError::new(
        "config",
        CODE,
        format!("fallback rule #{} has empty targets", index + 1),
      ));
    }
    for target in &rule.targets {
      let (provider, model) = match target {
        FallbackTargetSchema::Model { provider, model } => {
          (provider.as_str(), Some(model.as_str()))
        }
        FallbackTargetSchema::Provider { provider } => {
          (provider.as_str(), None)
        }
      };
      let Some(models) = registered.get(provider) else {
        return Err(ra_core::error::RiboError::new(
          "config",
          CODE,
          format!(
            "fallback rule #{} targets unknown provider '{provider}'",
            index + 1
          ),
        ));
      };
      if let Some(model) = model
        && !models.contains(&model)
      {
        return Err(ra_core::error::RiboError::new(
          "config",
          CODE,
          format!(
            "fallback rule #{} targets unknown model '{provider}/{model}'",
            index + 1
          ),
        ));
      }
    }
  }
  // shadowing 检测（warning 不拒绝，伪码）
  let rules = &outcome.provider.routing.fallback;
  for (i, prev) in rules.iter().enumerate() {
    for (j, next) in rules.iter().enumerate().skip(i + 1) {
      let provider_covered =
        prev.match_rule.provider == next.match_rule.provider;
      let model_covered = match (&prev.match_rule.model, &next.match_rule.model)
      {
        (None, _) => true,
        (Some(p), Some(n)) => p == n,
        (Some(_), None) => false,
      };
      if provider_covered && model_covered {
        tracing::warn!(
          shadowing_rule = j + 1,
          shadowed_by = i + 1,
          "fallback rule #{} is shadowed by rule #{}",
          j + 1,
          i + 1
        );
      }
    }
  }
  Ok(())
}
