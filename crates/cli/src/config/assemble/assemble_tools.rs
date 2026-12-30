use super::*;

/// 第二阶段装配产物：工具管理器、审计与授权、插件注册表。
pub(crate) struct ToolsAssembly {
  pub(crate) manager: Arc<ToolManager>,
  pub(crate) tools: Arc<ToolManagerAdapter>,
  pub(crate) audit_logger: Option<Arc<AuditLogger>>,
  pub(crate) grants_handle: Option<Arc<crate::config::grants::GrantsHandle>>,
  pub(crate) plugin_registry: Option<Arc<PluginRegistry>>,
  pub(crate) loaded_plugins: Vec<String>,
  pub(crate) subscriptions: Subscriptions,
  pub(crate) warnings: Vec<String>,
}

/// 装配工具管理器、审计授权钩子与内置/外部插件。
pub(crate) fn assemble_tools_and_plugins(
  outcome: &LoadOutcome,
  options: AssembleOptions,
  core: &CoreAssembly,
  host_extensions: &[Arc<dyn ra_sdk::NativePlugin>],
) -> RiboResult<ToolsAssembly> {
  // 内置工具 + WASM 插件
  // 沙箱根：以 harness.root 为主根，
  // 沙箱恒位于工作空间之内。
  // 工具面熔断配置统一走插件感知白名单：插件未
  // 启用时白名单多余但无害（内置工具不会产生 plugin.plugin_* 错误码）。
  // 同时注入 `[tools.output]` 的截断配置（默认与内置工具上限对齐）。
  let manager =
    Arc::new(ToolManager::with_config(tool_manager_config_from(outcome)));
  // 链尾风险策略：[approval] 规则非空时注入（空规则 = 不干预，
  // manager 维持 None）；规则编译错误为装配期 fail-fast
  if let Some(policy) = compile_risk_policy(&outcome.approval)? {
    tracing::info!(
      rules = outcome.approval.rules.len(),
      "approval risk policy configured"
    );
    manager.set_risk_policy(policy);
  }
  // 审计与授权基座：Global 域启用时生效，目录来源与
  // 日志根目录一致。审计写入不走 tracing，写失败不中断。
  let audit_logger: Option<Arc<AuditLogger>> = outcome
    .code_trust
    .as_ref()
    .and_then(|ctx| ctx.global_root())
    .map(|root| {
      Arc::new(AuditLogger::open(&root.join(crate::audit::AUDIT_DIR_NAME)).unwrap_or_else(
        |err| {
          tracing::warn!(error = %err, "audit disabled: cannot open audit dir");
          AuditLogger::disabled()
        },
      ))
    });
  // 进程内授权句柄：Global 域启用时有值（启动清理 + 即席授权落盘 +
  // 会话关闭清理共用）
  let mut grants_handle: Option<Arc<crate::config::grants::GrantsHandle>> =
    None;
  if let Some(logger) = audit_logger.as_ref() {
    let global_root = outcome
      .code_trust
      .as_ref()
      .and_then(|ctx| ctx.global_root())
      .expect("global root exists when audit enabled");
    // GrantHook 注册在钩子链最前：命中改判 Allow
    // 不短路链，用户钩子的显式 Deny / Ask 仍然优先。
    let grants_path = global_root.join(GRANTS_FILE_NAME);
    // 启动清理：session scope 授权是进程内存态的落盘投影，重启无意义。
    let handle = Arc::new(crate::config::grants::GrantsHandle::new(
      grants_path.clone(),
      Some(Arc::clone(logger)),
    ));
    let cleaned = handle.cleanup_startup_session_grants();
    if cleaned > 0 {
      tracing::info!(
        removed = cleaned,
        "stale session grants cleaned during assemble"
      );
    }
    grants_handle = Some(handle);
    manager.register_hook(Arc::new(GrantHook::new(
      grants_path,
      Some(Arc::clone(logger)),
    )));
    // 钩子审计事件 → 审计文件（hook_decision 记录）。
    // 专用线程 + blocking_recv：装配可能在无 tokio runtime 的同步
    // 上下文被调用（skills_paths 等测试），不能依赖当前 runtime。
    if let Some(mut rx) = manager.take_audit_events() {
      let logger = Arc::clone(logger);
      std::thread::Builder::new()
        .name("audit-hook-drain".into())
        .spawn(move || {
          while let Some(event) = rx.blocking_recv() {
            logger.log(AuditRecord::from_hook_event(event));
          }
        })
        .map_err(|err| {
          tracing::warn!(error = %err, "audit hook drain thread spawn failed");
          err
        })
        .ok();
    }
  }
  let enable_builtin_fs = builtin_plugin_enabled(
    &outcome.tools,
    core.allowlist.as_ref(),
    crate::config::schema::BUILTIN_PLUGIN_FS,
  );
  let fs_root = if enable_builtin_fs {
    // fs 只读挂载点（取代资源域）
    let mounts = validate_fs_mounts(outcome)?;
    let main_root = outcome.harness.root.clone();
    let root = build_named_roots(&mounts, &main_root)?;
    if root.named_root_count() > 0 {
      tracing::info!(
        mounts = root.named_root_count(),
        "read-only mounts injected into fs"
      );
    }
    Some(Arc::new(root))
  } else {
    None
  };
  let selected = select_native_plugins(
    &outcome.tools,
    core.allowlist.as_ref(),
    fs_root,
    core.skill_index.clone(),
    host_extensions,
  );
  // 内置与外部插件统一经 register_host_extensions 注册：
  // GrantHook 已在链首，wasm 插件仍在最末；任一插件失败 → 启动致命。
  register_host_extensions(&manager, &selected)?;
  // 代码信任闸门
  // Project 插件须显式 code_trust 才加载；无 Global 域（code_trust=None）
  // 时退化为自动加载（回滚开关）。未信任不致命——只弃加载 + warning，
  // 技能与 AGENTS.md 仍照常加载（域故障隔离）。
  let mut warnings = outcome.warnings.clone();
  let project_code_trusted = match outcome.code_trust.as_ref() {
    Some(ctx) => {
      let trusted = ctx.is_project_code_trusted(&outcome.harness.root);
      if !trusted && outcome.plugins.enabled {
        let path = outcome.harness.root.display().to_string();
        warnings.push(format!(
          "project `{path}` has plugins but is not code-trusted. \
           Run `ribo trust add {path}` after reviewing the plugins. \
           Skills and AGENTS.md are still loaded."
        ));
        tracing::warn!("project plugins skipped: code trust not granted");
      }
      trusted
    }
    // 无 Global 域 → 兼容旧语义（自动加载）
    None => true,
  };

  let (plugin_registry, loaded_plugins, subscriptions) =
    if outcome.plugins.enabled && project_code_trusted {
      let registry = PluginRegistry::new(Arc::clone(&manager));
      // 插件加载留痕：成功逐条、失败整体，均写
      // plugin_load 审计记录（失败时装配中止，先留痕再返回错误）。
      let (loaded, subscriptions) = match load_and_register_plugins(
        outcome,
        &registry,
        options.allow_duplicate_plugin_id,
      ) {
        Ok((loaded, subscriptions)) => {
          if let Some(logger) = audit_logger.as_ref() {
            for pid in &loaded {
              logger.log(AuditRecord::now(
                AuditKind::PluginLoad,
                pid.clone(),
                "loaded",
              ));
            }
          }
          (loaded, subscriptions)
        }
        Err(err) => {
          if let Some(logger) = audit_logger.as_ref() {
            let mut record =
              AuditRecord::now(AuditKind::PluginLoad, "*", "failed");
            record.reason = Some(err.message().to_string());
            logger.log(record);
          }
          return Err(err);
        }
      };
      tracing::info!(plugins = ?loaded, "plugins assembled");
      (Some(Arc::new(registry)), loaded, subscriptions)
    } else {
      if outcome.plugins.enabled && !project_code_trusted {
        tracing::info!("plugins skipped: project not code-trusted");
      } else {
        tracing::debug!("plugins disabled, skipping wasm plugin loading");
      }
      (None, Vec::new(), Vec::new())
    };
  let tools = Arc::new(ToolManagerAdapter::new(Arc::clone(&manager)));

  Ok(ToolsAssembly {
    manager,
    tools,
    audit_logger,
    grants_handle,
    plugin_registry,
    loaded_plugins,
    subscriptions,
    warnings,
  })
}
