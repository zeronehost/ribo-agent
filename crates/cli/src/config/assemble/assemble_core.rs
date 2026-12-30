use super::*;

/// 第一阶段装配产物：网关、持久化、技能与上下文骨架。
pub(crate) struct CoreAssembly {
  pub(crate) gateway: Arc<Gateway>,
  pub(crate) model: Model,
  pub(crate) store: Arc<JsonlSessionStore>,
  pub(crate) context: Arc<HarnessContext>,
  pub(crate) compactor: Arc<Compactor>,
  pub(crate) branch_summary_model: ModelId,
  pub(crate) memory_store: Option<Arc<dyn MemoryStore>>,
  pub(crate) memory_config: MemoryConfig,
  pub(crate) webhook_egress: Option<ra_agent::webhook::WebhookEgress>,
  pub(crate) context_window: u32,
  pub(crate) provider: Arc<PersistentSessionProvider>,
  pub(crate) provider_id: String,
  pub(crate) model_name: String,
  pub(crate) skill_names: Vec<String>,
  pub(crate) skill_origins: Vec<String>,
  pub(crate) skill_diagnostics: Vec<String>,
  pub(crate) allowlist: Option<std::collections::HashSet<String>>,
  pub(crate) skill_index: Option<Arc<SkillIndex>>,
}

/// 校验配置并装配网关、会话存储、技能、上下文与压缩器。
pub(crate) fn assemble_core(
  outcome: &LoadOutcome,
  steps: Vec<MockStep>,
  custom_providers: &[Arc<dyn ra_provider::traits::Provider>],
) -> RiboResult<CoreAssembly> {
  // 用户配置模型 ID 合法性校验（手误 → 结构化错误而非装配期 panic）
  validate_model_ids(outcome)?;
  // routing 引用校验（Real 模式 fail-fast）
  // 仅 Real 模式校验——mock 模式无 provider 注册，该配置本就悬空。
  if outcome.mode == ConfigMode::Real {
    validate_routing_refs(outcome)?;
  }
  // compression 数值范围校验（摘要模型注册校验按模式在函数内判定）
  validate_compression(outcome)?;
  // budget 限额非负校验（0 = 不限，负值无语义）
  validate_budget(outcome)?;
  // webhooks 端点校验与 `$ENV` 展开（非法 URL / 受限地址 fail-fast）
  let webhook_endpoints = validate_webhooks(outcome)?;
  let webhook_egress = ra_agent::webhook::WebhookEgress::spawn(
    webhook_endpoints,
    outcome.webhooks.max_concurrency,
  );
  if let Some(egress) = &webhook_egress {
    tracing::info!(
      endpoints = egress.endpoint_hosts().len(),
      "webhook egress configured"
    );
  }
  // 网关
  let (mut gateway, model) = match outcome.mode {
    ConfigMode::Real => build_real_gateway(outcome)?,
    ConfigMode::Mock => build_mock_gateway(steps)?,
  };
  // 自定义 provider 注册：与内置适配器同批受网关
  // 合法性校验约束，注册失败即启动致命。
  for provider in custom_providers {
    gateway.register(provider.clone())?;
  }
  let gateway = Arc::new(gateway);
  // ctx 占比分母 / 侧栏 provider·model：model 后续移入 Compactor，先留存
  let context_window = model.context_window;
  let provider_id = model.provider.to_string();
  let model_name = model.name.clone();

  // 持久化 + 技能
  let store =
    Arc::new(JsonlSessionStore::new(sessions_dir(&outcome.harness.root)));
  // provider 延后创建（需绑定上下文统计估算器，冷启动回放后写三态）
  // 两域技能汇总（Project > Global）：SkillsLoader 按 roots 顺序
  // 首个胜出，故此处按优先级排列。无插件域技能并入。
  let skill_roots = doctor_skill_roots(outcome);
  let global_root = outcome
    .code_trust
    .as_ref()
    .and_then(|ctx| ctx.global_root())
    .map(Path::to_path_buf);
  let (skills, diagnostics) = SkillsLoader::with_origins(skill_roots).load();
  for d in &diagnostics {
    // 技能目录尚未创建属预期状态，降级为 debug；读取失败等真实异常仍告警，
    // 并打印 message 以便区分 NotFound、权限与类型错误。
    if d.code == SkillDiagnosticCode::RootMissing {
      tracing::debug!(
        code = ?d.code,
        path = ?d.location,
        message = %d.message,
        "skill diagnostic"
      );
    } else {
      tracing::warn!(
        code = ?d.code,
        path = ?d.location,
        message = %d.message,
        "skill diagnostic"
      );
    }
  }
  // 诊断格式化留给输出层：/skills 逐条单行展示
  let skill_diagnostics = diagnostics
    .iter()
    .map(|d| {
      let location = d
        .location
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "<root>".to_string());
      format!("{:?} {location}: {}", d.code, d.message)
    })
    .collect::<Vec<_>>();
  let skill_names: Vec<String> =
    skills.iter().map(|s| s.name.clone()).collect();
  let skill_origins: Vec<String> =
    skills.iter().map(|s| s.origin.clone()).collect();

  // 原生插件白名单：决定内置 fs / skills 是否构造宿主能力。
  let allowlist = plugin_allowlist(&outcome.tools);
  let enable_builtin_skills = builtin_plugin_enabled(
    &outcome.tools,
    allowlist.as_ref(),
    crate::config::schema::BUILTIN_PLUGIN_SKILLS,
  );
  // 技能索引快照（懒加载）：loader 成功集合 → skill_read 工具的
  // 内存快照；诊断技能不进索引（诊断责任在 loader）。运行期不重读盘。
  // skills 随后移交 HarnessContext，索引须在此之前构造。
  let skill_index = if enable_builtin_skills {
    Some(Arc::new(SkillIndex::from_entries(skills.iter().map(|s| {
      SkillEntry::new(
        s.name.clone(),
        s.location.display().to_string(),
        s.content.clone(),
      )
    }))))
  } else {
    None
  };

  // 域内 AGENTS.md 拼接
  // 顺序 Global → Project → Plugin[* prompts/all]（后写更具体）；
  // 文档级资源默认加载，与代码信任无关。
  let mut instruction_roots: Vec<InstructionRoot> = Vec::new();
  if let Some(groot) = &global_root {
    instruction_roots.push(InstructionRoot::new(groot.clone(), "global"));
  }
  instruction_roots.push(InstructionRoot::new(
    outcome.harness.root.clone(),
    "project",
  ));
  let instructions = load_instructions(&instruction_roots);
  for src in &instructions.sources {
    if src.truncated {
      eprintln!(
        "WARN AGENTS.md from {} exceeds 32KB and was truncated",
        src.origin
      );
    }
  }

  // 上下文装配（compression 层 → 以 ContextConfig.compaction 为准）
  let ctx_cfg = ContextConfig {
    compaction: CompactionConfig {
      enabled: outcome.compression.enabled,
      trigger_ratio: outcome.compression.trigger_ratio,
      keep_recent_ratio: outcome.compression.keep_recent_ratio,
      summarizer_model: outcome
        .compression
        .summarizer_model
        .as_ref()
        .map(|m| mid(m)),
      max_summary_chars: outcome.compression.max_summary_chars,
      hysteresis_ratio: outcome.compression.hysteresis_ratio,
      cooldown_checks: outcome.compression.cooldown_checks,
      enable_incremental: outcome.compression.enable_incremental,
      incremental_rebuild_every: outcome.compression.incremental_rebuild_every,
      max_summary_input_tokens: outcome.compression.max_summary_input_tokens,
      summary_timeout_secs: outcome.compression.summary_timeout_secs,
    },
    include_environment: outcome.harness.include_environment,
  };
  // 分支摘要复用同一 Compactor 与摘要模型；未配置摘要模型时跟随主模型
  //（主模型 id 在装配期已构造可得）。
  let branch_summary_model = ctx_cfg
    .compaction
    .summarizer_model
    .clone()
    .unwrap_or_else(|| model.id.clone());
  // 长期记忆：Store 在注入（HarnessContext）与
  // 写后投影（Harness）之间共享同一 Arc；默认关闭（`[memory] enabled`）。
  // Store 初始化失败只降级为禁用，不阻断启动。
  let memory_config = MemoryConfig {
    enabled: outcome.memory.enabled,
    max_items: outcome.memory.max_items,
    max_chars: outcome.memory.max_chars,
    min_score: outcome.memory.min_score,
  };
  let memory_store: Option<Arc<dyn MemoryStore>> = if memory_config.enabled {
    match FileMemoryStore::new(memory_dir(&outcome.harness.root)) {
      Ok(store) => Some(Arc::new(store) as Arc<dyn MemoryStore>),
      Err(err) => {
        tracing::warn!(
          error = %err,
          "memory store init failed; long-term memory disabled"
        );
        None
      }
    }
  } else {
    None
  };
  // 绑定 store，启用摘要记录写入与重启恢复（与 provider 共享同一 Arc）。
  // effective summarizer 的窗口元数据按配置解析：显式指定且注册表可查时
  // 用该模型窗口（小窗口摘要模型的输入上限随之收紧）；None / 同 id /
  // 查不到时回退主模型窗口并记 warn。装配期统一 max_tokens 基线。
  let summarizer_window = match &ctx_cfg.compaction.summarizer_model {
    Some(summarizer) if summarizer.as_str() != model.id.as_str() => {
      match outcome
        .provider
        .providers
        .iter()
        .flat_map(|provider| provider.models.iter())
        .find(|entry| entry.id == summarizer.as_str())
      {
        Some(entry) => entry.context_window,
        None => {
          tracing::warn!(
            summarizer = %summarizer,
            "summarizer model window not found in registry; using main model window"
          );
          model.context_window
        }
      }
    }
    _ => model.context_window,
  };
  let compactor = Arc::new(
    Compactor::new(gateway.clone(), model.clone())
      .with_summarizer_model_meta(summarizer_window, model.max_tokens)
      .with_store(store.clone()),
  );
  // 手动摘要输入上限受 effective summarizer 可用输入预算约束（fail-fast）
  if let Err(reason) =
    compactor.validate_summary_input_config(&ctx_cfg.compaction)
  {
    return Err(ra_core::error::RiboError::new(
      CONFIG_DOMAIN,
      "compression_invalid",
      reason,
    ));
  }
  let mut context = HarnessContext::new(
    cli_system_prompt_builder(outcome, instructions),
    Some(compactor.clone()),
    skills,
    ctx_cfg,
  )
  // 输入侧防护开关：以 `[input_guard]` 层为准（默认全开）
  .with_input_guard(ra_harness::input_check::InputGuardConfig {
    redaction: outcome.input_guard.redaction,
    injection: outcome.input_guard.injection,
  })
  // 推理临时注入段开关：与 BaseAgent 共享同一个 `[session]` 配置来源
  .with_reasoning(outcome.session.planning, outcome.session.tool_notes);
  if let Some(memory) = &memory_store {
    context = context.with_memory(memory.clone(), memory_config.clone());
  }
  let context = Arc::new(context);
  // 冷启动统计估算器：provider 回放后按当前转录估算压缩三态（不压缩），
  // 使首次对话前 TUI 侧栏 / CLI `/status` 也有上下文数值。
  let provider = Arc::new(
    PersistentSessionProvider::new(store.clone())
      .with_stats_estimator(context.clone()),
  );

  Ok(CoreAssembly {
    gateway,
    model,
    store,
    context,
    compactor,
    branch_summary_model,
    memory_store,
    memory_config,
    webhook_egress,
    context_window,
    provider,
    provider_id,
    model_name,
    skill_names,
    skill_origins,
    skill_diagnostics,
    allowlist,
    skill_index,
  })
}
