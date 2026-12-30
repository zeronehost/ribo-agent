use super::*;

// 真实 API 模式（配置文件驱动）

/// `[[providers]]` 数组的单个条目：定义一个提供商适配器。
#[derive(Debug, Deserialize)]
pub(crate) struct ProviderEntry {
  /// 提供方 ID（用于注册与路由引用，例如 `"chat-primary"`）。
  pub(crate) provider_id: String,
  /// 适配器类型：`"openai-chat"` / `"openai-responses"` / `"anthropic"`。
  pub(crate) adapter: String,
  /// 基础端点（适配器自动拼接 `/chat/completions` / `/responses` / `/v1/messages`）。
  pub(crate) base_url: String,
  /// 鉴权密钥。
  pub(crate) api_key: String,
  /// 该通道可用的模型清单（声明顺序即备选序）。
  pub(crate) models: Vec<ModelEntry>,
}

/// `[[providers.models]]` 单条目。
#[derive(Debug, Deserialize)]
pub(crate) struct ModelEntry {
  /// 真实模型名：同时作为网关模型 ID 与请求线格式中的 `model` 字段。
  pub(crate) id: String,
}

/// `[[routing.fallback]]` 单条规则。
#[derive(Debug, Deserialize)]
pub(crate) struct FallbackRuleCfg {
  /// 匹配条件（`model` 缺省 = provider 级通配）。
  #[serde(rename = "match")]
  pub(crate) match_rule: MatchCfg,
  /// 有序目标列表。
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

/// routing 段：默认二元组 + 降级规则列表。
#[derive(Debug, Deserialize, Default)]
pub(crate) struct Routing {
  /// 默认模型二元组（缺省时回退 mock-model）。
  #[serde(default)]
  pub(crate) default: Option<ModelRefCfg>,
  /// 降级规则（声明顺序 = 优先级）。
  #[serde(default)]
  pub(crate) fallback: Vec<FallbackRuleCfg>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ModelRefCfg {
  pub(crate) provider: String,
  pub(crate) model: String,
}

/// 根配置。
#[derive(Debug, Deserialize)]
pub(crate) struct RealConfig {
  /// 提供方列表（至少一个）。
  pub(crate) providers: Vec<ProviderEntry>,
  /// routing 段（默认二元组 + 降级规则）。
  #[serde(default)]
  pub(crate) routing: Routing,
}

/// 尝试从候选路径读取并解析 `gateway_fallback.toml`。
///
/// 候选顺序同 `gateway_openai`；文件不存在 / 解析失败 / 任一 provider
/// 字段为空 / 路由引用了未注册的 provider_id → 返回 `None`（回退离线桩）。
pub(crate) fn load_config() -> Option<RealConfig> {
  let candidates = [
    "crates/provider/examples/gateway_fallback.toml",
    "examples/gateway_fallback.toml",
    "gateway_fallback.toml",
    // 模板文件（占位配置）：命中后字段不完整，自动回退离线桩
    "crates/provider/examples/gateway_fallback_example.toml",
    "examples/gateway_fallback_example.toml",
  ];
  let loaded = candidates.iter().find_map(|path| {
    std::fs::read_to_string(Path::new(path))
      .ok()
      .map(|text| (*path, text))
  });
  let Some((path, text)) = loaded else {
    tracing::warn!("no gateway_fallback.toml found, using offline stubs");
    return None;
  };
  tracing::info!(path = %path, "config file loaded");
  let cfg: RealConfig = toml::from_str(&text)
    .inspect_err(|e| {
      tracing::warn!(
        error = %e,
        "config parse failed, falling back to offline stubs"
      );
    })
    .ok()?;
  // 字段完整性校验：任一 provider 不完整 → 整组未配置（避免带病运行）。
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
  }
  // 默认二元组必须指向某个 provider 暴露的模型。
  let Some(default) = &cfg.routing.default else {
    tracing::warn!("[routing].default missing, using offline stubs");
    return None;
  };
  if !cfg.providers.iter().any(|p| {
    p.provider_id == default.provider
      && p.models.iter().any(|m| m.id == default.model)
  }) {
    tracing::warn!(
      provider = %default.provider,
      model = %default.model,
      "default model not provided by any provider, using offline stubs"
    );
    return None;
  }
  // 路由引用的 from / 候选 provider_id 必须都存在于 providers 列表。
  let ids: std::collections::HashSet<&str> = cfg
    .providers
    .iter()
    .map(|p| p.provider_id.as_str())
    .collect();
  for rule in &cfg.routing.fallback {
    if !ids.contains(rule.match_rule.provider.as_str()) {
      tracing::warn!(
        "fallback rule match provider not registered, using offline stubs"
      );
      return None;
    }
    if rule.match_rule.model.as_ref().is_some_and(|m| {
      !cfg.providers.iter().any(|p| {
        p.provider_id == rule.match_rule.provider
          && p.models.iter().any(|x| x.id == *m)
      })
    }) {
      tracing::warn!(
        "fallback rule match model not registered, using offline stubs"
      );
      return None;
    }
    for target in &rule.targets {
      if !ids.contains(target.provider.as_str()) {
        tracing::warn!(
          "fallback target provider not registered, using offline stubs"
        );
        return None;
      }
      if target.model.as_ref().is_some_and(|m| {
        !cfg.providers.iter().any(|p| {
          p.provider_id == target.provider
            && p.models.iter().any(|x| x.id == *m)
        })
      }) {
        tracing::warn!(
          "fallback target model not registered, using offline stubs"
        );
        return None;
      }
    }
  }
  tracing::info!(
    providers = cfg.providers.len(),
    rules = cfg.routing.fallback.len(),
    "config validated"
  );
  Some(cfg)
}

/// 按适配器类型动态构造 provider trait 对象（Arc<dyn Provider>）。
pub(crate) fn build_adapter(
  entry: &ProviderEntry,
) -> Arc<dyn ra_provider::traits::Provider> {
  let provider_id = pid(&entry.provider_id);
  let base_url = entry.base_url.clone();
  let api_key = entry.api_key.clone();
  // 真实模型名注册：既是网关目录模型 ID，也是请求线 `model` 字段。
  let models: Vec<Model> = entry
    .models
    .iter()
    .map(|m| {
      Model::new(
        provider_id.clone(),
        mid(&m.id),
        m.id.clone(),
        base_url.clone(),
      )
      .with_context_window(8192)
      .with_max_tokens(1024)
    })
    .collect();

  match entry.adapter.as_str() {
    "openai-chat" => Arc::new(OpenAiCompatibleAdapter::new(
      provider_id,
      models,
      reqwest::Client::new(),
      Some(api_key),
    )) as Arc<dyn ra_provider::traits::Provider>,
    "openai-responses" => Arc::new(OpenAiResponsesAdapter::new(
      provider_id,
      models,
      reqwest::Client::new(),
      Some(api_key),
    )) as Arc<dyn ra_provider::traits::Provider>,
    "anthropic" => Arc::new(AnthropicProvider::new(
      provider_id,
      models,
      reqwest::Client::new(),
      Some(api_key),
    )) as Arc<dyn ra_provider::traits::Provider>,
    other => {
      unreachable!("未知 adapter 类型已在 load_config 阶段拦截：{other}")
    }
  }
}
