use super::*;

/// per-provider 兼容开关校验与映射。
///
/// `CompatSchema` → `CompatConfig` 在装配期按 adapter 做合法性校验，
/// 非法组合启动即报 `config.invalid_compat`——避免「配置合法、
/// 运行期 400」的排错成本。校验独立成函数，不藏在 adapter 构造里。
///
/// per-adapter 规则：
/// - `openai-chat`：全部变体合法（显式值覆盖字段名，`none` 不下发）；
/// - `openai-responses`：全部变体合法（统一映射为 `max_output_tokens`）；
/// - `anthropic`：`max_tokens` 是 API 必填字段——仅 `auto`（含缺省）
///   与显式 `max_tokens` 合法，`none` / 其他变体报配置错误。
pub(crate) fn compat_config_for(
  entry: &ProviderEntry,
) -> RiboResult<CompatConfig> {
  const CODE: &str = "config.invalid_compat";
  let schema = entry.compat.clone().unwrap_or_default();
  let field =
    MaxTokensField::parse(&schema.max_tokens_field).ok_or_else(|| {
      ra_core::error::RiboError::new(
        "config",
        CODE,
        format!(
          "provider `{}` ({}): unknown compat.max_tokens_field `{}` \
         (expected auto | max_tokens | max_completion_tokens | \
         max_output_tokens | none)",
          entry.provider_id, entry.adapter, schema.max_tokens_field
        ),
      )
    })?;

  if entry.adapter == "anthropic"
    && !matches!(field, MaxTokensField::Auto | MaxTokensField::MaxTokens)
  {
    return Err(ra_core::error::RiboError::new(
      "config",
      CODE,
      format!(
        "provider `{}` (anthropic): compat.max_tokens_field = `{}` is \
         invalid — max_tokens is a required Anthropic API field and must \
         stay (auto or max_tokens)",
        entry.provider_id,
        field.as_str()
      ),
    ));
  }

  Ok(CompatConfig {
    supports_usage_in_streaming: schema.supports_usage_in_streaming,
    max_tokens_field: field,
    supports_strict_mode: schema.supports_strict_mode,
    prompt_cache: schema.prompt_cache,
  })
}

/// 真实模式网关：逐条构造适配器注册 + 降级路由 + retry 参数。
///
/// 返回未包 `Arc` 的 Gateway：自定义 provider 注册回调
/// （[`assemble_with_extensions`]）需要在 `Arc` 封装前拿到
/// `&mut Gateway`。
pub(crate) fn build_real_gateway(
  outcome: &LoadOutcome,
) -> RiboResult<(Gateway, Model)> {
  let cfg = GatewayConfig {
    retry: RetryPolicy {
      initial_backoff: Duration::from_millis(outcome.retry.initial_backoff_ms),
      max_retries: outcome.retry.max_retries,
      jitter_ratio: outcome.retry.jitter_ratio,
      ..RetryPolicy::default()
    },
    ..GatewayConfig::default()
  };
  let mut gateway = Gateway::new(cfg);
  for entry in &outcome.provider.providers {
    // 多模型注册：models 全量进通道目录
    let adapter_models: Vec<Model> = entry
      .models
      .iter()
      .map(|m| {
        model_of(
          &entry.provider_id,
          &m.id,
          entry.base_url.clone(),
          m.context_window,
        )
      })
      .collect();
    let api_key = Some(entry.api_key.clone());
    // 兼容开关：装配期校验 + 注入；缺省段 = 现行为
    let compat = compat_config_for(entry)?;
    // 三个分支构造签名一致（id/models/http/api_key），差异在协议端点与
    // 请求/响应编解码——按 adapter 声明走各自的适配器
    let adapter = match entry.adapter.as_str() {
      "openai-chat" => Arc::new(
        OpenAiCompatibleAdapter::new(
          pid(&entry.provider_id),
          adapter_models.clone(),
          reqwest::Client::new(),
          api_key,
        )
        .with_compat(compat),
      ) as Arc<dyn ra_provider::traits::Provider>,
      "openai-responses" => Arc::new(
        OpenAiResponsesAdapter::new(
          pid(&entry.provider_id),
          adapter_models.clone(),
          reqwest::Client::new(),
          api_key,
        )
        .with_compat(compat),
      ) as Arc<dyn ra_provider::traits::Provider>,
      "anthropic" => Arc::new(
        AnthropicProvider::new(
          pid(&entry.provider_id),
          adapter_models,
          reqwest::Client::new(),
          api_key,
        )
        .with_compat(compat),
      ) as Arc<dyn ra_provider::traits::Provider>,
      other => unreachable!("adapter 白名单已在 load 阶段拦截：{other}"),
    };
    gateway.register(adapter)?;
  }
  let mut routes = RouteMap::default();
  // 隐式同 provider 链（models 声明序，其余模型）
  for entry in &outcome.provider.providers {
    for (index, m) in entry.models.iter().enumerate() {
      let chain: Vec<ModelId> = entry
        .models
        .iter()
        .enumerate()
        .filter(|(j, _)| *j != index)
        .map(|(_, x)| mid(&x.id))
        .collect();
      routes.insert_same_provider(mid(&m.id), chain);
    }
  }
  // 统一 fallback 规则列表
  let rules: Vec<FallbackRule> = outcome
    .provider
    .routing
    .fallback
    .iter()
    .map(|r| FallbackRule {
      match_: FallbackMatch {
        provider: pid(&r.match_rule.provider),
        model: r.match_rule.model.as_ref().map(|m| mid(m)),
      },
      targets: r
        .targets
        .iter()
        .map(|t| match t {
          FallbackTargetSchema::Model { provider, model } => {
            FallbackTarget::Model {
              provider: pid(provider),
              model: mid(model),
            }
          }
          FallbackTargetSchema::Provider { provider } => {
            FallbackTarget::Provider(pid(provider))
          }
        })
        .collect(),
    })
    .collect();
  routes.insert_fallback_rules(rules);
  let gateway = gateway.with_routes(routes);
  // 默认二元组定位主模型（load 阶段已校验存在性）
  let primary = outcome
    .provider
    .providers
    .iter()
    .find(|p| {
      p.provider_id == outcome.provider.routing.default.provider
        && p
          .models
          .iter()
          .any(|m| m.id == outcome.provider.routing.default.model)
    })
    .expect("default (provider, model) 已在 load 阶段校验");
  let primary_model = primary
    .models
    .iter()
    .find(|m| m.id == outcome.provider.routing.default.model)
    .expect("default model 已在 load 阶段校验");
  let model = model_of(
    &primary.provider_id,
    &primary_model.id,
    primary.base_url.clone(),
    primary_model.context_window,
  );
  Ok((gateway, model))
}

/// mock 模式网关：按脚本步骤构造（生产入口空脚本——回合以
/// INVALID_REQUEST 终结属预期，mock 模式定位为「克隆即跑」的装配演示
/// 与 E2E 基座；E2E 经 [`assemble_with_steps`] 精确供给脚本）。
///
/// 返回未包 `Arc` 的 Gateway：自定义 provider 注册在装配层统一处理。
pub(crate) fn build_mock_gateway(
  steps: Vec<MockStep>,
) -> RiboResult<(Gateway, Model)> {
  let provider_id = pid("mock");
  let model = model_of("mock", MOCK_MODEL, "http://localhost", 8192);
  let mock = ra_provider::adapters::mock::MockProvider::new(
    provider_id.clone(),
    vec![model.clone()],
    steps,
  );
  let mut gateway = Gateway::new(GatewayConfig::default());
  gateway.register(Arc::new(mock))?;
  Ok((gateway, model))
}

/// 把 schema 层 ACL 声明转换为运行时 [`PluginAcl`]（装配层唯一转换点）。
///
/// `http = true` 且白名单非空时构造 [`UrlPolicy`]；空白名单保持
/// `None`——`check_url` 对空策略拒绝一切 host，显式不构造可让
/// 「忘了配 hosts」在配置审查时一眼可见（最小权限语义不变）。
pub(crate) fn build_plugin_acl(acl: &PluginAclSchema) -> PluginAcl {
  PluginAcl {
    log: acl.log,
    storage: acl.storage,
    http: acl.http,
    url_policy: (acl.http && !acl.http_hosts.is_empty())
      .then(|| Arc::new(UrlPolicy::new(acl.http_hosts.clone()))),
    memory_limit_bytes: acl.memory_limit_bytes,
    storage_quota_bytes: acl.storage_quota_bytes,
    timeout_ceiling_ms: acl.timeout_ceiling_ms,
  }
}

/// 内部装配单元：已解析为完整路径的插件声明（roots 扫描项与
/// entries 清单项的统一形态）。
pub(crate) struct PluginSpec {
  /// wasm 文件完整路径（harness.root 已拼接）。
  pub(crate) full: PathBuf,
  pub(crate) config: Option<serde_json::Value>,
  pub(crate) acl: PluginAclSchema,
  /// 权威清单 + 侧载签名（来源校验；roots 扫描项为 None）。
  pub(crate) authority: Option<SignedAuthority>,
  /// 来源校验策略（同一进程内由 [plugins.verify] 统一构造）。
  pub(crate) verify_policy: VerificationPolicy,
  /// 来源域标记（装配期 plugin_id 冲突检测错误信息用）。
  pub(crate) source: String,
}

/// 路径是否逃逸沙箱基准（词法判定）：绝对路径或含 `..` 逃逸组件。
///
/// 与 `plugins.entries` / fs 工具族同一沙箱纪律——配置层给出的
/// 相对路径不得脱离 harness.root。注意本判定只看**词法**形态：符号链接
/// 与目录联接的逃逸由规范化后的归属校验兜底（见 [`collect_plugin_specs`]）。
/// 判定逻辑复用 [`is_lexically_safe`] 统一原语，避免与 fs 沙箱 / 技能路径漂移。
pub(crate) fn escapes_root(path: &Path) -> bool {
  !is_lexically_safe(path)
}

/// 校验 fs 只读挂载点。
///
/// 逐条校验全局 `settings.toml [fs.mounts]` 的声明：
/// 1. 名字匹配 `^[a-z][a-z0-9_]{0,31}$`（复用 `is_valid_domain_id`）且不在保留字清单；
/// 2. 路径必须绝对、存在、是目录；
/// 3. 路径不得落在当前工作目录 `harness.root` 内（尤其 `.ribo/` 子树）——
///    否则 `internal://trusted_keys.json` 会架空 `.ribo` 黑名单（单次启动校验）。
///
/// 返回 `(名字, 规范根)` 列表，供 [`build_named_roots`] 注入 fs（全部只读）。
///
/// # Errors
///
/// 非法名字 / 保留字 / 路径非绝对 / 不存在 / 在工作目录内 → `config.mount_invalid`。
pub(crate) const RESERVED_MOUNT_NAMES: &[&str] =
  &["ribo", "resources", "fs", "http", "https"];

pub(crate) fn validate_fs_mounts(
  outcome: &LoadOutcome,
) -> RiboResult<Vec<(String, PathBuf)>> {
  let work_dir = &outcome.harness.root;
  let mut valid = Vec::with_capacity(outcome.fs_mounts.mounts.len());
  for (name, root) in &outcome.fs_mounts.mounts {
    if !crate::config::schema::is_valid_domain_id(name)
      || RESERVED_MOUNT_NAMES.contains(&name.as_str())
    {
      return Err(ra_core::error::RiboError::new(
        CONFIG_DOMAIN,
        "mount_invalid",
        format!("invalid fs mount name `{name}`"),
      ));
    }
    if !root.is_absolute() || !root.is_dir() {
      return Err(ra_core::error::RiboError::new(
        CONFIG_DOMAIN,
        "mount_invalid",
        format!(
          "fs mount `{name}` root must be an existing absolute directory"
        ),
      ));
    }
    let canonical_root = root.canonicalize().unwrap_or_else(|_| root.clone());
    let canonical_work =
      work_dir.canonicalize().unwrap_or_else(|_| work_dir.clone());
    if canonical_root.starts_with(&canonical_work) {
      return Err(ra_core::error::RiboError::new(
        CONFIG_DOMAIN,
        "mount_invalid",
        format!(
          "fs mount `{name}` root must not be inside work directory {}",
          work_dir.display()
        ),
      ));
    }
    valid.push((name.clone(), canonical_root));
  }
  Ok(valid)
}

/// 按声明序构建具名根表注入 fs（全部只读）。
pub(crate) fn build_named_roots(
  mounts: &[(String, PathBuf)],
  main_root: &Path,
) -> RiboResult<FsRoot> {
  let mut fs_root = FsRoot::new(main_root)?;
  for (name, root) in mounts {
    fs_root.add_named_root(name.clone(), FsRoot::named(name, root, true)?);
  }
  Ok(fs_root)
}

/// 校验插件 wasm 路径：canonicalize + harness.root 沙箱归属判定。
///
/// 词法判定（`escapes_root`）只挡得住配置中的绝对路径 / `..`；符号链接
/// 与目录联接须在规范化后复核归属，否则**扫描项与清单项**都能指向沙箱
/// 之外的文件。返回规范化路径供去重使用。
///
/// # Errors
/// - wasm 文件不存在或不可读 → `config.plugin_file_missing`；
/// - 规范化后路径不在 harness.root 之下 → `config.plugin_load_failed`。
pub(crate) fn validate_plugin_path(
  full: &Path,
  sandbox: Option<&Path>,
) -> RiboResult<PathBuf> {
  let canonical = std::fs::canonicalize(full).map_err(|e| {
    ra_core::error::RiboError::new(
      CONFIG_DOMAIN,
      "plugin_file_missing",
      format!("plugin wasm {} missing: {e}", full.display()),
    )
  })?;
  if let Some(root) = sandbox
    && !is_within(root, &canonical)
  {
    return Err(ra_core::error::RiboError::new(
      CONFIG_DOMAIN,
      "plugin_load_failed",
      format!("plugin path escapes harness.root: {}", canonical.display()),
    ));
  }
  Ok(canonical)
}
