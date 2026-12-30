use super::*;

impl LoadOutcome {
  /// 从合并后的表构造 outcome（含逐层反序列化、校验、mock 降级）。
  ///
  /// `mounts` 由调用方从**全局 settings.toml** 单独解析后传入——
  /// 项目配置无权声明 `[fs.mounts]`，故本函数不从合并表读取。
  /// `config_parent` 为已解析配置文件的所在目录：
  /// 仅当 `harness.root` 未被任何来源显式设置时，作为工作目录默认值。
  // 私有构造器、仅 load/load_with_global 两个调用点：参数直接
  // 对应 outcome 字段，抽参数结构体不减少信息量，allow 更直接。
  #[allow(clippy::too_many_arguments)]
  pub(crate) fn from_table(
    table: Option<toml::Table>,
    cli_root: Option<&Path>,
    mut warnings: Vec<String>,
    mut origins: ConfigOrigins,
    code_trust: Option<CodeTrustContext>,
    merged_providers: Vec<ProviderWithOrigin>,
    auth_config: AuthConfig,
    mounts: FsMountsSchema,
    config_parent: Option<&Path>,
  ) -> LoadOutcome {
    // 逐层反序列化（单层损坏保留默认）
    // provider 层特殊：[[providers]] / [routing] 均为根级键，
    // 直接从根表整体反序列化（其余五层走 [layer] 子表）
    let mut provider: ProviderSchema = match &table {
      Some(t) => match t.clone().try_into() {
        Ok(p) => p,
        Err(err) => {
          warnings.push(format!("provider layer parse failed: {err}"));
          ProviderSchema::default()
        }
      },
      None => ProviderSchema::default(),
    };

    // Global 来源空 key 从 auth.toml 补充
    // 配置文件来源的 api_key 已在 sourced_providers 中做过 $ENV 展开；
    // 此处只作用于 Global 来源且 trim 后为空的，且直接赋值不调 expand
    //（auth.toml 的值原样使用，即使恰为 "$FOO" 也不展开）。
    let mut merged = merged_providers;
    for p in merged.iter_mut() {
      if p.origin != ConfigOrigin::Global {
        continue; // Project 来源不查 auth.toml
      }
      if !p.entry.api_key.trim().is_empty() {
        continue; // 已配置（含 $ENV 展开后）不覆盖
      }
      let Some(cred) = auth_config.provider(&p.entry.provider_id) else {
        continue; // auth.toml 无对应 provider
      };
      if let Some(key) =
        cred.api_key.as_deref().filter(|k| !k.trim().is_empty())
      {
        p.entry.api_key = key.to_string(); // 原样赋值
      }
    }
    // origins 逐条记录 providers.<id>（整体键取第一个来源）
    // 兼容入口 load()（code_trust=None）不记录，保持 origins 恒空的契约。
    if code_trust.is_some() {
      let first_origin = merged.first().map(|p| p.origin);
      for p in &merged {
        origins.set(format!("providers.{}", p.entry.provider_id), p.origin);
      }
      if let Some(o) = first_origin {
        origins.set("providers", o); // 兼容键：第一个 provider 的来源
      }
    }
    provider.providers = merged.into_iter().map(|p| p.entry).collect();

    let retry: RetrySchema = load_layer(table.as_ref(), "retry", &mut warnings);
    let compression: CompressionSchema =
      load_layer(table.as_ref(), "compression", &mut warnings);
    warn_deprecated_compression_keys(table.as_ref(), &mut warnings);
    let session: SessionSchema =
      load_layer(table.as_ref(), "session", &mut warnings);
    let budget: BudgetSchema =
      load_layer(table.as_ref(), "budget", &mut warnings);
    let tools: ToolsSchema = load_layer(table.as_ref(), "tools", &mut warnings);
    let plugins: PluginsSchema =
      load_layer(table.as_ref(), "plugins", &mut warnings);

    let mut harness: HarnessLayerSchema =
      load_layer(table.as_ref(), "harness", &mut warnings);
    let memory: MemorySchema =
      load_layer(table.as_ref(), "memory", &mut warnings);
    let approval: ApprovalSchema =
      load_layer(table.as_ref(), "approval", &mut warnings);
    let input_guard: InputGuardSchema =
      load_layer(table.as_ref(), "input_guard", &mut warnings);
    let server: ServerSchema =
      load_layer(table.as_ref(), "server", &mut warnings);
    let webhooks: WebhooksSchema =
      load_layer(table.as_ref(), "webhooks", &mut warnings);
    if let Some(dir) = cli_root {
      harness.root = dir.to_path_buf(); // CLI 参数覆盖
      origins.set("harness.root", ConfigOrigin::Cli);
    } else if !table
      .as_ref()
      .is_some_and(|t| t.get("harness").and_then(|v| v.get("root")).is_some())
      && let Some(parent) = config_parent
    {
      // harness.root 未被显式设置（合并表中无该键——项目
      // 文件或全局 settings 均未给出）时，工作目录 = 配置文件所在目录
      //（--config 父目录 / 向上探测命中目录）。不查 origins：兼容入口
      // 的 origins 恒空，表键检查对两条入口语义一致。
      harness.root = parent.to_path_buf();
      origins.set("harness.root", ConfigOrigin::Project);
    } else if harness.root.is_relative()
      && let Some(parent) = config_parent
    {
      // 配置文件显式写了相对 root（如 `root = "."`）：以配置文件所在
      // 目录为基准解析，而非进程 cwd——配置探测支持从子目录向上命中，
      // 工作目录若仍按 cwd 解析，子目录启动会把 .ribo/ 会话与技能目录
      // 指向错误位置（静默空会话）。从项目根启动时 parent == cwd，行为
      // 不变；cli_root 已在上分支转绝对路径，不进此分支。
      harness.root = parent.join(&harness.root);
    }

    // 聚合 outcome（先按 Real 构造；各 mock 分支就地降级）
    let mut outcome = LoadOutcome {
      provider,
      retry,
      compression,
      session,
      budget,
      tools,
      plugins,
      harness,
      memory,
      approval,
      input_guard,
      server,
      webhooks,
      mode: ConfigMode::Real,
      warnings,
      origins,
      code_trust,
      fs_mounts: mounts,
      log_root_choice: LogRootChoice::default(),
      fatal_error: None,
    };

    // 无 provider：mock（release 致命）
    if outcome.provider.providers.is_empty() {
      #[cfg(not(debug_assertions))]
      {
        outcome.fatal_error = Some(ra_core::error::RiboError::new(
          "config",
          "no_providers_in_release",
          "no providers configured in release build",
        ));
        return outcome;
      }
      #[cfg(debug_assertions)]
      {
        outcome.warnings.push("no providers configured".to_string());
        outcome.warnings.push("running in mock mode".to_string());
        outcome.mode = ConfigMode::Mock;
        return outcome;
      }
    }

    // 逐条校验：占位 → 整体回退 mock
    for p in &outcome.provider.providers {
      let mut entry_warnings = Vec::new();
      if !schema::validate_provider_entry(p, &mut entry_warnings) {
        // 先判占位再合并（extend 会移动 entry_warnings）
        let is_placeholder =
          entry_warnings.iter().any(|w| w.contains("placeholder"));
        outcome.warnings.extend(entry_warnings);
        // 占位命中即整体不可信（harness_fallback 实测语义）
        if is_placeholder {
          #[cfg(not(debug_assertions))]
          {
            outcome.fatal_error = Some(ra_core::error::RiboError::new(
              "config",
              "placeholder_in_release",
              "placeholder config detected in release build",
            ));
            return outcome;
          }
          #[cfg(debug_assertions)]
          {
            outcome.warnings.push("running in mock mode".to_string());
            outcome.mode = ConfigMode::Mock;
            return outcome;
          }
        }
      }
    }
    // retain_mut 提供可变引用：expand_api_key 需要原地改写 api_key（$ENV
    // 展开）。warning 先收集到局部再并入 outcome——闭包持有 providers
    // 的可变借用，直接写 outcome.warnings 会撞 E0502。
    let mut prune_warnings = Vec::new();
    outcome.provider.providers.retain_mut(|p| {
      let mut w = Vec::new();
      // $ENV 展开已在 sourced_providers 完成；此处只 validate，
      // 避免 auth.toml 补充的值（可能恰为 "$FOO"）被二次展开。
      let ok = schema::validate_provider_entry(p, &mut w);
      prune_warnings.extend(w);
      ok
    });
    outcome.warnings.extend(prune_warnings);

    // default 悬空（唯一暴露者被跳过）→ 整体 mock
    if outcome.provider.providers.is_empty()
      || !outcome.provider.providers.iter().any(|p| {
        p.provider_id == outcome.provider.routing.default.provider
          && p
            .models
            .iter()
            .any(|m| m.id == outcome.provider.routing.default.model)
      })
    {
      #[cfg(not(debug_assertions))]
      {
        outcome.fatal_error = Some(ra_core::error::RiboError::new(
          "config",
          "query_model_unavailable_in_release",
          "default model no longer exposed after skip (release build)",
        ));
        return outcome;
      }
      #[cfg(debug_assertions)]
      {
        outcome
          .warnings
          .push("default model no longer exposed after skip".to_string());
        outcome.warnings.push("running in mock mode".to_string());
        outcome.mode = ConfigMode::Mock;
        return outcome;
      }
    }

    // 路由剔除引用被跳过 provider 的链
    let registered: HashSet<&str> = outcome
      .provider
      .providers
      .iter()
      .map(|p| p.provider_id.as_str())
      .collect();
    // warning 先收集到局部再并入 outcome——闭包持有 routing 的可变
    // 借用，直接写 outcome.warnings 会撞 E0502。
    let mut prune_warnings = Vec::new();
    let before = outcome.provider.routing.fallback.len();
    outcome.provider.routing.fallback.retain(|rule| {
      let ok = registered.contains(rule.match_rule.provider.as_str())
        && rule.targets.iter().all(|t| match t {
          crate::schema::FallbackTargetSchema::Model { provider, .. } => {
            registered.contains(provider.as_str())
          }
          crate::schema::FallbackTargetSchema::Provider { provider } => {
            registered.contains(provider.as_str())
          }
        });
      if !ok {
        prune_warnings.push(
          "fallback rule references skipped provider, pruned".to_string(),
        );
      }
      ok
    });
    if outcome.provider.routing.fallback.len() < before {
      prune_warnings.push(format!(
        "pruned {} fallback rule(s) referencing skipped providers",
        before - outcome.provider.routing.fallback.len()
      ));
    }
    outcome.warnings.extend(prune_warnings);
    outcome
  }
}
