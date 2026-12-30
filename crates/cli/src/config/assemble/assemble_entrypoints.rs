use super::*;

impl CliSession {
  /// 启动插件事件分发 task（由 CLI/TUI 入口在 runtime 上下文内调用；
  /// 装配层不 spawn）。
  ///
  /// 无订阅插件（`event_dispatcher == None`）时为 no-op——零开销、
  /// 零行为变化。
  pub fn spawn_event_dispatcher(&mut self) {
    if let Some(dispatcher) = self.event_dispatcher.take() {
      self.event_dispatcher_handle = Some(dispatcher.spawn());
    }
  }

  /// 优雅关停插件事件分发 task（Repl / TUI 退出路径调用）。
  ///
  /// `tokio::select!` 监听取消令牌，无新事件时也即时收敛；`await join`
  /// 回收 task。未 spawn（`None`）时为 no-op。
  pub async fn shutdown_event_dispatcher(&mut self) {
    if let Some(handle) = self.event_dispatcher_handle.take() {
      handle.shutdown().await;
    }
  }

  /// 发起一轮对话并返回在途句柄（结果通道为复位权威，对齐 Repl.turn_done_rx）。
  ///
  /// **Send 边界**：`tokio::spawn` 要求闭包 Future 为 `Send`；`harness`
  /// 为 `Arc<Harness>`，`Harness::prompt` 的 await 链均为 `Send`，故闭包
  /// 满足 `Send`。若未来 `prompt` 引入非 `Send` 局部（如 `Rc`/`RefCell`
  /// 跨 await），须改用 `spawn_local` 或 `LocalSet`。
  ///
  /// # Examples
  ///
  /// ```no_run
  /// # use ra_cli::config::LoadOutcome;
  /// # async fn demo(outcome: LoadOutcome) -> Result<(), ra_core::error::RiboError> {
  /// let session = ra_cli::config::assemble::assemble(&outcome)?;
  /// let handle = session.spawn_turn("default", "hello");
  /// // 等待落盘完成：任务结束即等于一轮对话完成
  /// handle.task.await.expect("prompt 任务不 panic");
  /// # Ok(())
  /// # }
  /// ```
  pub fn spawn_turn(&self, key: &str, text: &str) -> TurnHandle {
    let (tx, rx) = tokio::sync::mpsc::channel(1);
    let harness = self.harness.clone(); // Arc<Harness>，Send
    let key = key.to_string();
    let text = text.to_string();
    // prompt 返回后先把结果塞进 done（容量 1，缓冲即返回，不阻塞任务
    // 结束），再让 task 结束——任务结束即「落盘完成」
    let task = tokio::spawn(async move {
      let result = harness.prompt(&key, &text).await.map(|_| ());
      let _ = tx.send(result).await;
    });
    TurnHandle { task, done: rx }
  }
}

/// 由 LoadOutcome 装配 REPL 会话。
///
/// mock 模式使用空脚本；E2E 需要按回合供给脚本时走
/// [`assemble_with_steps`]。
///
/// # Errors
///
/// 网关装配失败（provider 注册校验不通过等）时返回错误。
pub fn assemble(outcome: &LoadOutcome) -> RiboResult<CliSession> {
  assemble_with_steps(outcome, Vec::new())
}

/// 装配选项：控制装配期策略开关。
#[derive(Debug, Clone, Copy, Default)]
pub struct AssembleOptions {
  /// 允许跨源重复 plugin_id（首声明胜出，降级 Warning）。
  pub allow_duplicate_plugin_id: bool,
  /// 装配审批通道桥并注入 agent（REPL / TUI 交互形态传 true）；
  /// print / json 等非交互形态保持 false——`Ask` 维持 fail-closed
  /// 拒绝。
  pub interactive_approval: bool,
  /// 装配 HTTP 审批路由并注入 agent（serve 模式传 true）：通知经
  /// 会话事件中心广播为 SSE `approval_request` 帧，决策经
  /// `POST /v1/sessions/{key}/approvals/{request_id}` 回传。
  pub http_approval: bool,
}

/// 带选项的装配入口：CLI/TUI 传入 `--allow-duplicate-plugin-id` 等开关。
///
/// # Errors
///
/// 同 [`assemble`]。
pub fn assemble_with_options(
  outcome: &LoadOutcome,
  steps: Vec<MockStep>,
  options: AssembleOptions,
) -> RiboResult<CliSession> {
  assemble_impl(outcome, steps, options, Vec::new(), Vec::new())
}

/// E2E 专用装配入口：mock 网关注入脚本步骤（步骤按 `stream` 调用
/// 次序逐回合消费）。默认拒绝跨源重复 plugin_id。
///
/// # Errors
///
/// 同 [`assemble`]。
pub fn assemble_with_steps(
  outcome: &LoadOutcome,
  steps: Vec<MockStep>,
) -> RiboResult<CliSession> {
  assemble_impl(
    outcome,
    steps,
    AssembleOptions::default(),
    Vec::new(),
    Vec::new(),
  )
}

/// SDK 扩展装配入口：注册自定义 API provider 与宿主原生扩展。
///
/// `custom_providers` 在装配层注册进 Gateway——宿主实现
/// [`ra_provider::traits::Provider`] 后把实例传入本入口。注册纪律：
/// 注册只发生在装配层，Gateway 是唯一持有者，Agent 只见
/// Gateway；自带重试的 provider 会被网关校验拒绝
/// （`RETRY_PROVIDER_REFUSED`），重复 ID 报 `DUPLICATE_PROVIDER`。
/// 注册实例的 `(provider, model)` 二元组同时进入可达模型集快照，
/// 因此 `/model`（[`Harness::set_session_model`]）可以切到自定义
/// provider 的模型。
///
/// `host_extensions` 为宿主侧原生插件（[`ra_sdk::NativePlugin`]）：
/// 装配期与内置插件一起按 `[tools].enabled_plugins` / `[tools].profile`
/// 过滤后逐个执行注册，提供的工具与钩子接进 `ToolManager`。
/// 任一插件注册失败 → 启动致命，错误带插件 id 归因。
///
/// 形态说明：这里取「传入实例列表」而非回调或可变引用——注册/校验
/// 路径与内置适配器完全一致，且可达模型集无需宿主手工申报。
///
/// # Errors
///
/// 同 [`assemble`]；任一 provider 注册校验失败或任一扩展注册
/// 失败 → 启动致命。
pub fn assemble_with_extensions(
  outcome: &LoadOutcome,
  steps: Vec<MockStep>,
  options: AssembleOptions,
  custom_providers: Vec<Arc<dyn ra_provider::traits::Provider>>,
  host_extensions: Vec<Arc<dyn ra_sdk::NativePlugin>>,
) -> RiboResult<CliSession> {
  assemble_impl(outcome, steps, options, custom_providers, host_extensions)
}

/// 宿主原生扩展装配：逐个执行扩展注册，工具与钩子接进工具管理器。
///
/// 每个扩展独立构建子注册表并在取走后立即接线：跨扩展的工具冲突由
/// `ToolManager` 的同名检查拦截，错误可归因到当前扩展；注册顺序即
/// 扩展列表顺序，钩子按同一顺序追加到链尾。工具 id 即
/// `schema().name`，钩子无 id、不去重（同实例多次注册执行多次）。
///
/// # Errors
///
/// 任一扩展 `register` 返回错误，或其登记的工具与既有工具同名 →
/// 返回 `sdk.extension_failed`，错误文本含扩展 id 与失败步骤，
/// 原始错误经 source 链保留。
pub(crate) fn register_host_extensions(
  manager: &ToolManager,
  extensions: &[Arc<dyn ra_sdk::NativePlugin>],
) -> RiboResult<()> {
  for extension in extensions {
    let mut registry = ra_sdk::NativePluginRegistry::default();
    extension.register(&mut registry).map_err(|err| {
      tracing::warn!(
        extension = extension.id(),
        error = %err.message(),
        "host extension registration failed"
      );
      RiboError::new(
        EXTENSION_DOMAIN,
        EXTENSION_FAILED_CODE,
        format!(
          "extension \"{}\" registration failed: {}",
          extension.id(),
          err.message()
        ),
      )
      .with_source(err)
    })?;
    let (tools, hooks) = registry.into_parts();
    for tool in tools {
      let name = tool.schema().name.clone();
      manager.register(tool).map_err(|err| {
        tracing::warn!(
          extension = extension.id(),
          tool = %name,
          error = %err.message(),
          "extension tool registration failed"
        );
        RiboError::new(
          EXTENSION_DOMAIN,
          EXTENSION_FAILED_CODE,
          format!(
            "extension \"{}\" tool registration failed (tool \"{name}\"): {}",
            extension.id(),
            err.message()
          ),
        )
        .with_source(err)
      })?;
      tracing::info!(extension = extension.id(), tool = %name, "extension tool registered");
    }
    for hook in &hooks {
      manager.register_hook(Arc::clone(hook));
    }
    if !hooks.is_empty() {
      tracing::info!(
        extension = extension.id(),
        hooks = hooks.len(),
        "extension hooks registered"
      );
    }
  }
  Ok(())
}

/// 计算原生插件白名单；`None` 表示不按 id 过滤。
pub(crate) fn plugin_allowlist(
  tools: &crate::config::schema::ToolsSchema,
) -> Option<HashSet<String>> {
  use crate::config::schema::plugin_profile_ids;
  match (&tools.enabled_plugins, &tools.profile) {
    (Some(ids), Some(_)) => {
      tracing::warn!(
        "both tools.enabled_plugins and tools.profile are set; enabled_plugins wins"
      );
      Some(ids.iter().cloned().collect())
    }
    (Some(ids), None) => Some(ids.iter().cloned().collect()),
    (None, Some(profile)) => match plugin_profile_ids(profile) {
      Some(ids) => Some(ids.iter().map(|id| (*id).to_string()).collect()),
      None => {
        tracing::warn!(
          profile = %profile,
          "unknown tools.profile; registering all candidate native plugins"
        );
        None
      }
    },
    (None, None) => None,
  }
}

/// 内置插件是否入选：受 `builtin_enabled` 与插件白名单共同约束。
pub(crate) fn builtin_plugin_enabled(
  tools: &crate::config::schema::ToolsSchema,
  allowlist: Option<&HashSet<String>>,
  plugin_id: &str,
) -> bool {
  tools.builtin_enabled && allowlist.is_none_or(|ids| ids.contains(plugin_id))
}

/// 构造候选原生插件（内置在前、外部在后）并按 id 白名单过滤。
pub(crate) fn select_native_plugins(
  tools: &crate::config::schema::ToolsSchema,
  allowlist: Option<&HashSet<String>>,
  fs_root: Option<Arc<FsRoot>>,
  skill_index: Option<Arc<SkillIndex>>,
  external_extensions: &[Arc<dyn ra_sdk::NativePlugin>],
) -> Vec<Arc<dyn ra_sdk::NativePlugin>> {
  let ctx = ra_sdk::NativePluginContext::new(fs_root, skill_index);
  let mut candidates: Vec<Arc<dyn ra_sdk::NativePlugin>> = Vec::new();
  if builtin_plugin_enabled(
    tools,
    allowlist,
    crate::config::schema::BUILTIN_PLUGIN_CORE,
  ) {
    candidates.push(Arc::new(ra_builtin_plugins::BuiltinCorePlugin::new(&ctx)));
  }
  if builtin_plugin_enabled(
    tools,
    allowlist,
    crate::config::schema::BUILTIN_PLUGIN_FS,
  ) {
    candidates.push(Arc::new(ra_builtin_plugins::BuiltinFsPlugin::new(&ctx)));
  }
  if builtin_plugin_enabled(
    tools,
    allowlist,
    crate::config::schema::BUILTIN_PLUGIN_SKILLS,
  ) {
    candidates
      .push(Arc::new(ra_builtin_plugins::BuiltinSkillsPlugin::new(&ctx)));
  }
  candidates.extend(external_extensions.iter().cloned());
  filter_native_plugins(candidates, allowlist, external_extensions)
}

/// 按插件 id 白名单过滤候选原生插件，未知 id 只记告警不报错。
pub(crate) fn filter_native_plugins(
  candidates: Vec<Arc<dyn ra_sdk::NativePlugin>>,
  allowlist: Option<&HashSet<String>>,
  external_extensions: &[Arc<dyn ra_sdk::NativePlugin>],
) -> Vec<Arc<dyn ra_sdk::NativePlugin>> {
  let Some(ids) = allowlist else {
    return candidates;
  };
  use crate::config::schema::{
    BUILTIN_PLUGIN_CORE, BUILTIN_PLUGIN_FS, BUILTIN_PLUGIN_SKILLS,
  };
  let known: HashSet<&str> = [
    BUILTIN_PLUGIN_CORE,
    BUILTIN_PLUGIN_FS,
    BUILTIN_PLUGIN_SKILLS,
  ]
  .into_iter()
  .chain(external_extensions.iter().map(|ext| ext.id()))
  .collect();
  for id in ids {
    if !known.contains(id.as_str()) {
      tracing::warn!(plugin = %id, "unknown native plugin id in tools config");
    }
  }
  candidates
    .into_iter()
    .filter(|plugin| ids.contains(plugin.id()))
    .collect()
}
