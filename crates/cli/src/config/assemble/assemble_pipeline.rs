use super::*;

/// 装配实现体（四入口共用的唯一实现）。
///
/// # Errors
///
/// 网关 / 域校验 / 插件装配 / 扩展注册任一失败 → 启动致命。
pub(crate) fn assemble_impl(
  outcome: &LoadOutcome,
  steps: Vec<MockStep>,
  options: AssembleOptions,
  custom_providers: Vec<Arc<dyn ra_provider::traits::Provider>>,
  host_extensions: Vec<Arc<dyn ra_sdk::NativePlugin>>,
) -> RiboResult<CliSession> {
  let core = assemble_core(outcome, steps, &custom_providers)?;
  let assembled =
    assemble_tools_and_plugins(outcome, options, &core, &host_extensions)?;
  // BaseAgent + Harness + CliSession
  let deps = LoopDeps {
    gateway: core.gateway.clone(),
    model: mid(&outcome.provider.routing.default.model),
    tools: assembled.tools,
    context_provider: core.context.clone() as Arc<dyn ContextProvider>,
  };
  let budget = BudgetConfig {
    session_max_tokens: outcome.budget.session_max_tokens,
    session_max_cost: outcome.budget.session_max_cost,
    model_max_tokens: outcome.budget.model_max_tokens,
  };
  tracing::info!(
    session_max_tokens = budget.session_max_tokens,
    session_max_cost = budget.session_max_cost,
    model_max_tokens = budget.model_max_tokens,
    "budget limits configured"
  );
  let max_output_tokens = default_max_output_tokens(outcome);
  tracing::info!(?max_output_tokens, "model output limit configured");
  let agent = BaseAgent::new(deps, core.provider.clone())
    .with_max_iterations(outcome.session.max_iterations)
    .with_budget(budget.clone())
    .with_planning(outcome.session.planning)
    .with_reflection(outcome.session.reflection)
    .with_tool_notes(outcome.session.tool_notes)
    .with_max_output_tokens(max_output_tokens)
    .with_webhook_egress(core.webhook_egress);
  // 审批通道：交互形态（REPL / TUI）装配桥、serve 模式装配 HTTP 路由，
  // 两者互斥；其余非交互形态不注入——Ask 维持 fail-closed 拒绝。
  // 通道变量父子共用：子代理 agent 注入同一实例（审批决策统一出口）。
  let (approval_bridge, approval_rx) = if options.interactive_approval {
    let (bridge, rx) = crate::approval::ApprovalBridge::new();
    (bridge, Some(rx))
  } else {
    (crate::approval::ApprovalBridge::default(), None)
  };
  // HTTP 审批路由：取事件中心共享克隆作通知出口（与 Harness 的 SSE
  // 订阅共用组会话通道）；Global 域启用时接线即席授权落盘。
  let http_approval = if options.http_approval {
    let router =
      ra_server::approval::HttpApprovalRouter::new(agent.session_event_hub());
    let router = match assembled.grants_handle.as_ref() {
      Some(handle) => {
        let handle = Arc::clone(handle);
        router.with_grant_hook(Arc::new(move |spec, session_key| {
          if let Err(err) = handle.add_grant_inprocess(spec, session_key) {
            tracing::warn!(
              tool = %spec.tool,
              session_key = %session_key,
              error = %err.message(),
              "in-process grant persist failed; approval still honored"
            );
          }
        }))
      }
      None => router,
    };
    Some(router)
  } else {
    None
  };
  let approval_channel: Option<Arc<dyn ra_tools::approval::ApprovalChannel>> =
    if options.interactive_approval {
      // Global 域启用时接线即席授权落盘（批准 /approve-session 生效）
      let bridge = match assembled.grants_handle.as_ref() {
        Some(handle) => approval_bridge
          .clone()
          .with_grant_writer(Arc::clone(handle)),
        None => approval_bridge.clone(),
      };
      Some(Arc::new(bridge))
    } else if let Some(router) = &http_approval {
      Some(Arc::new(router.clone()))
    } else {
      None
    };
  let agent = match &approval_channel {
    Some(channel) => agent.with_approval(Arc::clone(channel)),
    None => agent,
  };
  // checkpoint 软阈值：0 表示该维度禁用（映射 usize::MAX），其余原样注入。
  let checkpoint_policy = checkpoint_policy_from(&outcome.session);
  tracing::info!(
    checkpoint_max_bytes = checkpoint_policy.max_bytes,
    checkpoint_max_turns = checkpoint_policy.max_turns,
    "checkpoint policy configured"
  );
  let mut harness = Harness::new_with_checkpoint_policy(
    agent,
    Arc::clone(&core.provider),
    Arc::clone(&core.store),
    checkpoint_policy.clone(),
  );
  // 写后投影与注入共享同一 Store；提取器按 [memory].extractor 选择。
  // LLM 版复用主模型标识，不额外引入配置项。
  if let Some(memory) = &core.memory_store {
    let extractor: Arc<dyn MemoryExtractor> = match outcome.memory.extractor {
      MemoryExtractorSchema::Rule => Arc::new(RuleExtractor),
      MemoryExtractorSchema::Llm => Arc::new(LlmExtractor::new(
        core.gateway.clone(),
        core.model.id.clone(),
      )),
    };
    harness = harness.with_memory_projection(
      memory.clone(),
      extractor,
      core.memory_config,
    );
  }
  // 回滚分支摘要与上下文压缩共享同一 Compactor（仅消费渲染文本）。
  harness =
    harness.with_compactor(core.compactor, Some(core.branch_summary_model));
  // 可达模型集快照：注册表全部 (provider, model) 二元组，
  // 供 `set_session_model` 校验。Gateway 不提供运行期查询接口，
  // 装配期快照与路由实际可用集一致。
  let reachable_models: HashSet<(ProviderId, ModelId)> = {
    let mut set: HashSet<(ProviderId, ModelId)> = match outcome.mode {
      ConfigMode::Real => outcome
        .provider
        .providers
        .iter()
        .flat_map(|entry| {
          entry
            .models
            .iter()
            .map(move |m| (pid(&entry.provider_id), mid(&m.id)))
        })
        .collect(),
      ConfigMode::Mock => HashSet::from([(pid("mock"), mid(MOCK_MODEL))]),
    };
    // 自定义 provider 的模型同步进可达集：注册即切换可达。
    for provider in &custom_providers {
      for m in provider.models() {
        set.insert((provider.id().clone(), m.id.clone()));
      }
    }
    set
  };
  harness = harness.with_reachable_models(reachable_models);
  let harness = Arc::new(harness);
  let events = harness.subscribe(); // 透传

  // 父 ToolManager 已在 Arc 共享下（register 是 &self + 内部同步），
  // 子工具在首次 prompt 前注册完，模型不会看到半装配状态。
  // 白名单取父工具全集（内置 + 插件 + 扩展），subagent 尚未注册、
  // 天然不在内——嵌套派生在入口层不可达。
  let subagent_names: Vec<String> = assembled
    .manager
    .get_tool_schemas()
    .into_iter()
    .map(|schema| schema.name)
    .collect();
  let subagent_tools = Arc::new(ra_agent::adapter::FilteringToolProvider::new(
    Arc::clone(&assembled.manager),
    subagent_names,
  ));
  // 子 agent 独立 system prompt：passthrough 无压缩 / 技能 / 环境段，
  // 不继承父的角色设定与记忆；任务要求走 task 消息。
  let subagent_context: Arc<dyn ContextProvider> =
    Arc::new(HarnessContext::passthrough(SUBAGENT_SYSTEM_PROMPT));
  let subagent_deps = LoopDeps {
    gateway: Arc::clone(&core.gateway),
    model: mid(&outcome.provider.routing.default.model),
    tools: subagent_tools,
    context_provider: subagent_context,
  };
  let subagent_agent = BaseAgent::new(
    subagent_deps,
    Arc::clone(&core.provider) as Arc<dyn ra_agent::traits::SessionProvider>,
  )
  // planning 关闭：子任务边界由 task 消息给定，规划消息会进子转录
  // 干扰结果提取
  .with_max_iterations(outcome.session.max_iterations)
  .with_budget(budget.clone());
  let subagent_agent = match &approval_channel {
    Some(channel) => subagent_agent.with_approval(Arc::clone(channel)),
    None => subagent_agent,
  }
  // 共享父的会话事件中心：子循环事件进子 key 频道，父全局广播
  // （BroadcastEmitter）保持独立，父流只看到 subagent 工具事件
  .with_session_event_hub(harness.session_event_hub());
  let subagent_harness = Arc::new(Harness::new_with_checkpoint_policy(
    subagent_agent,
    Arc::clone(&core.provider),
    Arc::clone(&core.store),
    checkpoint_policy,
  ));
  // runner 强引用由 runtime 持有，挂到 CliSession 顶层状态（同生命周期）
  let subagent_runner = Arc::new(HarnessSubagentRunner {
    harness: Arc::clone(&subagent_harness),
  });
  let subagent_runtime =
    ra_agent::subagent::SubagentRuntime::new(subagent_runner);
  let subagent_tool = ra_agent::subagent::SubagentTool::new(
    subagent_runtime.downgrade(),
    Arc::clone(&core.provider) as Arc<dyn ra_agent::traits::SessionProvider>,
  )
  // 子 key 确定时向父会话频道发通知，TUI 据此实时订阅子会话事件流
  .with_session_event_hub(harness.session_event_hub());
  assembled
    .manager
    .register(Arc::new(subagent_tool) as Arc<dyn ra_tools::traits::AgentTool>)?;
  tracing::info!("subagent runtime assembled and registered");

  // plan 工具仅在 planning 开启时提供：由模型按任务自行决定是否调用，
  // 不再每回合强制规划。注册在子代理白名单快照之后，子代理不暴露 plan。
  if outcome.session.planning {
    assembled
      .manager
      .register(Arc::new(ra_agent::planning::PlanTool::new())
        as Arc<dyn ra_tools::traits::AgentTool>)?;
    tracing::info!("plan tool registered");
  }

  // 人类参与工具：模型不确定决策时弹框提问或给出选项（含强制自定义项）。
  // 注册在子代理白名单快照之后，仅主会话可用；非交互形态无通道时降级为
  // 「自行决策」文本，不影响 print / json 行为。
  assembled
    .manager
    .register(Arc::new(ra_agent::human::AskUserTool::new())
      as Arc<dyn ra_tools::traits::AgentTool>)?;
  tracing::info!("ask_user tool registered");

  // 高危工具兜底留痕：观察事件源，无钩子注册也留痕。
  // 高危名单 = fs.write / fs.edit，与钩子审计通道互为补充，不共用过滤。
  if let Some(logger) = assembled.audit_logger.as_ref() {
    let logger = Arc::clone(logger);
    let mut rx = harness.subscribe();
    // 同钩子排空：专用线程 + blocking_recv，不依赖调用方 runtime。
    let spawned = std::thread::Builder::new()
      .name("audit-high-risk".into())
      .spawn(move || {
        loop {
          match rx.blocking_recv() {
            Ok(AgentEvent::ToolExecutionStart {
              tool_name, args, ..
            }) => {
              if matches!(tool_name.as_str(), "fs.write" | "fs.edit") {
                let mut record =
                  AuditRecord::now(AuditKind::ToolCall, tool_name, "start");
                record.args_digest = Some(crate::audit::args_digest(&args));
                logger.log(record);
              }
            }
            Ok(_) => {}
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
              continue;
            }
            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
          }
        }
      });
    if spawned.is_err() {
      tracing::warn!("audit high-risk watcher thread spawn failed");
    }
  }

  // 插件事件分发器（装配只构造、不 spawn；spawn 由入口负责）。
  // 无订阅插件 → None：不构造、零开销、零行为变化。
  let event_dispatcher = match assembled.plugin_registry.as_ref() {
    Some(registry) if !assembled.subscriptions.is_empty() => {
      Some(PluginEventDispatcher::new(
        Arc::clone(registry),
        harness.subscribe(), // 与 CliSession.events 独立的 receiver
        assembled.subscriptions,
        tokio_util::sync::CancellationToken::new(),
      ))
    }
    _ => None,
  };

  Ok(CliSession {
    harness,
    events,
    mode: outcome.mode,
    warnings: assembled.warnings,
    approval_bridge,
    approval_rx,
    http_approval,
    context_window: core.context_window,
    provider_id: core.provider_id,
    model_name: core.model_name,
    default_key: outcome.session.default_key.clone(),
    skills: core.skill_names,
    skill_origins: core.skill_origins,
    skill_diagnostics: core.skill_diagnostics,
    plugin_registry: assembled.plugin_registry,
    loaded_plugins: assembled.loaded_plugins,
    event_dispatcher,
    event_dispatcher_handle: None,
    subagent: Some(subagent_runtime),
  })
}
