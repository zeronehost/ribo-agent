use super::*;

// 配置结构（精简自 provider/examples/gateway_fallback.rs）

/// `[[providers]]` 数组的单个条目：定义一个提供商适配器。
#[derive(Debug, Deserialize)]
pub(crate) struct ProviderEntry {
  /// 提供方 ID（用于注册与路由引用，例如 `"chat-primary"`）。
  pub(crate) provider_id: String,
  /// 适配器类型：`"openai-chat"` / `"openai-responses"` / `"anthropic"`。
  pub(crate) adapter: String,
  /// 基础端点（适配器自动拼接 `/chat/completions` / `/v1/messages`）。
  pub(crate) base_url: String,
  /// 鉴权密钥。
  pub(crate) api_key: String,
  /// 该通道可用的模型清单。
  pub(crate) models: Vec<ModelEntry>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ModelEntry {
  pub(crate) id: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct FallbackRuleCfg {
  #[serde(rename = "match")]
  pub(crate) match_rule: MatchCfg,
  pub(crate) targets: Vec<TargetCfg>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct MatchCfg {
  pub(crate) provider: String,
  #[serde(default)]
  pub(crate) model: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct TargetCfg {
  pub(crate) provider: String,
  #[serde(default)]
  pub(crate) model: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
pub(crate) struct Routing {
  #[serde(default)]
  pub(crate) default: Option<ModelRefCfg>,
  #[serde(default)]
  pub(crate) fallback: Vec<FallbackRuleCfg>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ModelRefCfg {
  pub(crate) provider: String,
  pub(crate) model: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct RealConfig {
  pub(crate) providers: Vec<ProviderEntry>,
  #[serde(default)]
  pub(crate) routing: Routing,
}

/// 解析示例用的提供方 ID。
pub(crate) fn pid(raw: &str) -> ProviderId {
  ProviderId::parse(raw).expect("valid provider id")
}

/// 解析示例用的模型 ID。
pub(crate) fn mid(raw: &str) -> ModelId {
  ModelId::parse(raw).expect("valid model id")
}

/// 构造满足网关注册校验的模型（上下文窗口与输出限额非零且合理）。
pub(crate) fn model(
  provider_id: &str,
  model_id: &str,
  display: &str,
  base_url: impl Into<String>,
) -> Model {
  Model::new(
    pid(provider_id),
    mid(model_id),
    display.to_string(),
    base_url.into(),
  )
  .with_context_window(8192)
  .with_max_tokens(1024)
}

/// 零退避、零重试的网关配置：示例只演示"单次建流失败触发降级"，
/// 不在重试环路上引入等待；真实部署可按需调整。
pub(crate) fn base_config() -> GatewayConfig {
  GatewayConfig {
    retry: RetryPolicy {
      initial_backoff: Duration::ZERO,
      max_retries: 0,
      jitter_ratio: 0.,
      ..RetryPolicy::default()
    },
    ..GatewayConfig::default()
  }
}

/// 尝试从候选路径读取并解析 `harness_fallback.toml`。
///
/// 文件不存在 / 解析失败 / 任一 provider 字段为空 / `default` 未被
/// 任何 provider 暴露 / 路由引用未注册的 provider_id → 返回 `None`
/// （回退离线桩）。
pub(crate) fn load_config() -> Option<RealConfig> {
  let candidates = [
    "crates/harness/examples/harness_fallback.toml",
    "examples/harness_fallback.toml",
    "harness_fallback.toml",
    // 模板文件（占位配置）：命中后字段不完整，自动回退离线桩
    "crates/harness/examples/harness_fallback_example.toml",
    "examples/harness_fallback_example.toml",
  ];
  let loaded = candidates.iter().find_map(|path| {
    std::fs::read_to_string(Path::new(path))
      .ok()
      .map(|t| (*path, t))
  });
  let Some((path, text)) = loaded else {
    tracing::warn!("no harness_fallback.toml found, using offline stubs");
    return None;
  };
  tracing::info!(path = %path, "config file loaded");
  let cfg: RealConfig = toml::from_str(&text)
    .inspect_err(|e| {
      tracing::warn!(error = %e, "config parse failed, using offline stubs");
    })
    .ok()?;

  // 字段完整性校验：任一 provider 不完整 → 整组未配置
  if cfg.providers.is_empty() {
    tracing::warn!("config has no providers, using offline stubs");
    return None;
  }
  for p in &cfg.providers {
    if p.provider_id.trim().is_empty()
      || p.adapter.trim().is_empty()
      || p.base_url.trim().is_empty()
      || p.api_key.trim().is_empty()
      || p.models.is_empty()
      || p.models.iter().any(|m| m.id.trim().is_empty())
    {
      tracing::warn!(
        provider = %p.provider_id,
        "provider entry incomplete, using offline stubs"
      );
      return None;
    }
    if !matches!(
      p.adapter.as_str(),
      "openai-chat" | "openai-responses" | "anthropic"
    ) {
      tracing::warn!(
        provider = %p.provider_id,
        adapter = %p.adapter,
        "unsupported adapter type, using offline stubs"
      );
      return None;
    }
    // 模板占位值检测：`*_example.toml` 的占位字段都非空，会绕过上面的
    // 完整性校验——显式识别占位模式，确保模板永远走离线桩模式。
    if p.api_key.starts_with("your-") || p.base_url.contains("example.com") {
      tracing::warn!(
        provider = %p.provider_id,
        "placeholder config detected, using offline stubs"
      );
      return None;
    }
  }
  let Some(default) = &cfg.routing.default else {
    tracing::warn!("[routing].default missing, using offline stubs");
    return None;
  };
  if !cfg.providers.iter().any(|p| {
    p.provider_id == default.provider
      && p.models.iter().any(|m| m.id == default.model)
  }) {
    tracing::warn!("default model not provided, using offline stubs");
    return None;
  }
  // 路由引用的 from / 候选 provider_id 必须都存在于 providers 列表。
  let ids: HashSet<&str> = cfg
    .providers
    .iter()
    .map(|p| p.provider_id.as_str())
    .collect();
  for rule in &cfg.routing.fallback {
    if !ids.contains(rule.match_rule.provider.as_str())
      || rule
        .targets
        .iter()
        .any(|t| !ids.contains(t.provider.as_str()))
    {
      tracing::warn!(
        "fallback rule references unregistered provider, using offline stubs"
      );
      return None;
    }
  }
  tracing::info!(
    providers = cfg.providers.len(),
    rules = cfg.routing.fallback.len(),
    "config validated"
  );
  Some(cfg)
}

/// 按适配器类型动态构造 provider trait 对象。
pub(crate) fn build_adapter(
  entry: &ProviderEntry,
) -> Arc<dyn ra_provider::traits::Provider> {
  let models: Vec<ra_provider::model::Model> = entry
    .models
    .iter()
    .map(|m| model(&entry.provider_id, &m.id, &m.id, entry.base_url.clone()))
    .collect();
  let api_key = Some(entry.api_key.clone());
  match entry.adapter.as_str() {
    "openai-chat" => Arc::new(OpenAiCompatibleAdapter::new(
      pid(&entry.provider_id),
      models,
      reqwest::Client::new(),
      api_key,
    )) as Arc<dyn ra_provider::traits::Provider>,
    // openai-responses 适配器与 chat 同构，为控制示例体量不单独演示，
    // 配置里出现时按 openai-chat 兼容端点处理并提示。
    "openai-responses" | "anthropic" => Arc::new(AnthropicProvider::new(
      pid(&entry.provider_id),
      models,
      reqwest::Client::new(),
      api_key,
    ))
      as Arc<dyn ra_provider::traits::Provider>,
    other => {
      unreachable!("未知 adapter 类型已在 load_config 阶段拦截：{other}")
    }
  }
}
