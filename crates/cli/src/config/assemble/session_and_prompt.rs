use super::*;

pub(crate) const DEFAULT_CLI_TEMPLATE: &str = "\
You are a capable AI agent operating in a terminal workspace. \
Use the available tools to inspect files and run commands; \
prefer minimal, verifiable changes and report what you did.";

/// mock 模式的模型名（与 `ProviderSchema::default()` 对齐）。
pub(crate) const MOCK_MODEL: &str = "mock-model";

/// 子代理固定系统提示（完整 system prompt，不继承父会话设定）。
pub(crate) const SUBAGENT_SYSTEM_PROMPT: &str = "\
You are a focused sub-agent executing one delegated task in a terminal \
workspace. The task description contains everything you need; you cannot \
see the parent conversation. Use the available tools to complete the task, \
then reply with a concise final answer.";

/// 按 `[session] planning` 装配系统提示组装器：开启时静态注入
/// 「按任务复杂度使用 plan 规划」指引段，关闭时不注入。
pub(crate) fn cli_system_prompt_builder(
  outcome: &LoadOutcome,
  instructions: ra_harness::instructions::Instructions,
) -> SystemPromptBuilder {
  SystemPromptBuilder::new()
    .with_template(DEFAULT_CLI_TEMPLATE)
    .with_instructions(instructions)
    .with_planning(outcome.session.planning)
    .with_subagent_guidance()
}

/// 用 [`Harness`] 实现 [`SubagentRunner`](ra_agent::subagent::SubagentRunner)：
/// 跑一个子回合并落盘（`prompt_messages_with_attribution`，parent_id 固定
/// `None`——子会话是独立会话，不挂父消息树）。
pub(crate) struct HarnessSubagentRunner {
  pub(crate) harness: Arc<Harness>,
}

#[async_trait::async_trait]
impl ra_agent::subagent::SubagentRunner for HarnessSubagentRunner {
  async fn run(
    &self,
    session_key: &str,
    messages: Vec<ra_core::message::Message>,
    attribution: ra_agent::types::RunAttribution,
  ) -> RiboResult<Vec<ra_core::message::Message>> {
    self
      .harness
      .prompt_messages_with_attribution(session_key, messages, attribution)
      .await
  }
}

/// 装配期配置域：装配层自造错误的 `RiboError::domain`（错误码以
/// `config.*` 集中管理；插件自身的 `plugin.plugin_*` 错误由
/// ra-plugins 的错误域产生，不经此处）。
pub(crate) const CONFIG_DOMAIN: &str = "config";

/// 宿主原生扩展装配错误的领域与错误码。
pub(crate) const EXTENSION_DOMAIN: &str = "sdk";
pub(crate) const EXTENSION_FAILED_CODE: &str = "extension_failed";

/// REPL 唯一运行时句柄（命名避开 `ra_agent::session::Session`）。
/// `harness` 为 `Arc<Harness>`：`prompt(&self)` 需跨 spawn 任务共享
///（Harness 全 Arc 字段，包装零成本）。
pub struct CliSession {
  /// 运行时句柄：会话驱动、历史与上下文装配都经它调用。
  pub harness: Arc<Harness>,
  /// 全局事件广播接收端（REPL / TUI 渲染消费）。
  pub events: tokio::sync::broadcast::Receiver<ra_agent::events::AgentEvent>,
  /// 配置模式（mock / real，启动横幅展示）。
  pub mode: ConfigMode,
  /// 装配期诊断（代码信任降级等；交互形态进启动横幅）。
  pub warnings: Vec<String>,
  /// 审批桥（REPL / TUI 交互形态装配；print / json 为默认值——通道
  /// 未注入，`Ask` 维持 fail-closed 拒绝）。
  pub approval_bridge: crate::approval::ApprovalBridge,
  /// 审批请求流（REPL 主循环消费；未装配时为 `None`）。
  pub approval_rx: Option<
    tokio::sync::mpsc::UnboundedReceiver<ra_tools::approval::ApprovalRequest>,
  >,
  /// HTTP 审批路由（serve 模式装配；通知经会话事件中心广播、决策经
  /// 审批端点回传。入口把它注入 `ServerState`；未装配时为 `None`，
  /// `Ask` 维持 fail-closed 拒绝）。
  pub http_approval: Option<ra_server::approval::HttpApprovalRouter>,
  /// 状态行数据：当前主模型归属的 provider（装配期取自 `[routing].default`）。
  pub provider_id: String,
  /// 状态行数据：当前主模型名。
  pub model_name: String,
  /// 主模型上下文窗口（状态行 ctx 占比的分母；0 = 未知）。
  pub context_window: u32,
  /// 初始会话键（session 层 `default_key`；`/sessions <名称>` 切换基准）。
  pub default_key: String,
  /// 装配期加载的技能名（`/skills` 输出）。
  pub skills: Vec<String>,
  /// 每个技能的来源域标签（与 `skills` 平行）。
  pub skill_origins: Vec<String>,
  /// 装配期技能诊断（已格式化为单行，`/skills` 输出）。
  pub skill_diagnostics: Vec<String>,
  /// 装配期插件注册表（`plugins.enabled = false` 时为 `None`，且进程
  /// 未触碰 wasmtime 初始化）。插件本体由 `PluginToolAdapter` 经
  /// `ToolManager` 持有，此处保留引用以支撑后续热重载与状态查询。
  pub plugin_registry: Option<Arc<PluginRegistry>>,
  /// 装配期加载成功的插件 ID（启动横幅 / 装配摘要展示）。
  pub loaded_plugins: Vec<String>,
  /// 装配期构造的插件事件分发器（**已构造、未 spawn**）：`tokio::spawn`
  /// 上移到入口（`spawn_event_dispatcher`），装配层保持零 runtime 依赖。
  /// 无授权订阅的插件 → `None`（零开销、零行为变化）。
  pub event_dispatcher: Option<PluginEventDispatcher>,
  /// 入口 spawn 后的分发器句柄（退出路径 `shutdown_event_dispatcher`
  /// 取消并回收 task）。
  pub event_dispatcher_handle: Option<DispatcherHandle>,
  /// 子代理运行时（runner 强引用持有者；与本结构同生命周期）。drop
  /// 时 runner 释放、子 Harness 随之释放，父工具表残留的 `Weak` 升级
  /// 失败但工具已不再被调用。
  pub subagent: Option<ra_agent::subagent::SubagentRuntime>,
}

/// 解析示例用模型 ID。
pub(crate) fn mid(raw: &str) -> ModelId {
  ModelId::parse(raw).expect("valid model id")
}

/// 把配置阈值归一化为 checkpoint 策略值：`0` 表示禁用该维度，映射为
/// `usize::MAX` 使 `>=` 判定永不成立；其余值原样返回。
pub(crate) fn normalize_threshold(value: usize) -> usize {
  if value == 0 { usize::MAX } else { value }
}

/// 把 `[tools.output]` 的字符串策略解析为枚举；非法值回退 Head 并告警。
pub(crate) fn parse_truncate_strategy(
  raw: &str,
) -> ra_tools::output_limit::TruncateStrategy {
  match raw {
    "tail" => ra_tools::output_limit::TruncateStrategy::Tail,
    "head" => ra_tools::output_limit::TruncateStrategy::Head,
    other => {
      tracing::warn!(
        strategy = other,
        "unknown tools.output strategy, falling back to head"
      );
      ra_tools::output_limit::TruncateStrategy::Head
    }
  }
}

/// 由 schema 的单个 output 子段构造 ToolOutputLimit。
pub(crate) fn output_limit_from(
  raw: &crate::config::schema::ToolOutputSchema,
) -> ra_tools::output_limit::ToolOutputLimit {
  ra_tools::output_limit::ToolOutputLimit {
    max_lines: raw.max_lines,
    max_bytes: raw.max_bytes,
    strategy: parse_truncate_strategy(&raw.strategy),
  }
}

/// 装配工具管理器配置：插件白名单基础上注入输出截断配置；
/// 审批等待超时与改参重试上限取自 `[approval]` 层。
pub(crate) fn tool_manager_config_from(
  outcome: &LoadOutcome,
) -> ra_tools::manager::ToolManagerConfig {
  let mut config = plugin_aware_tool_manager_config();
  let output = &outcome.tools.output;
  config.default_output_limit = ra_tools::output_limit::ToolOutputLimit {
    max_lines: output.max_lines,
    max_bytes: output.max_bytes,
    strategy: parse_truncate_strategy(&output.strategy),
  };
  config.per_tool_limits = output
    .per_tool
    .iter()
    .map(|(name, raw)| (name.clone(), output_limit_from(raw)))
    .collect();
  // [approval] 层：审批等待超时（fail-closed 兜底）与改参重试上限
  config.approval_timeout = Duration::from_secs(outcome.approval.timeout_secs);
  config.max_edit_retries = outcome.approval.max_edit_retries;
  config
}

/// 配置规则编译出的链尾风险策略：纯判定，`evaluate_rules` 直通。
pub(crate) struct ConfigRiskPolicy {
  /// 已编译规则（声明顺序保持，命中即停）。
  pub(crate) rules: Vec<ra_tools::approval::RiskRule>,
}

impl ra_tools::approval::RiskPolicy for ConfigRiskPolicy {
  fn evaluate(
    &self,
    tool: &str,
    args: &serde_json::Value,
  ) -> Option<ra_tools::approval::RiskAction> {
    ra_tools::approval::evaluate_rules(&self.rules, tool, args)
  }
}

/// 把 `[approval]` 规则编译为链尾风险策略；空规则返回 `None`
/// （装配层据此不注入，老配置零行为变化）。
///
/// 动作映射：`ask_with_edit` 与 `ask` 同为 `Ask`，改参建议由规则的
/// `edit_suggestion` 字段携带（`ask` 缺省该字段即无建议）。
///
/// # Errors
///
/// 动作值不在 `allow` / `deny` / `ask` / `ask_with_edit` 之内 →
/// `config.approval_invalid` fail-fast。
pub(crate) fn compile_risk_policy(
  schema: &crate::config::schema::ApprovalSchema,
) -> RiboResult<Option<Arc<dyn ra_tools::approval::RiskPolicy>>> {
  if schema.rules.is_empty() {
    return Ok(None);
  }
  let mut rules = Vec::with_capacity(schema.rules.len());
  for raw in &schema.rules {
    let action = match raw.action.as_str() {
      "allow" => ra_tools::approval::RiskActionKind::Allow,
      "deny" => ra_tools::approval::RiskActionKind::Deny,
      "ask" | "ask_with_edit" => ra_tools::approval::RiskActionKind::Ask,
      other => {
        return Err(ra_core::error::RiboError::new(
          CONFIG_DOMAIN,
          "approval_invalid",
          format!("invalid approval rule action: {other}"),
        ));
      }
    };
    rules.push(ra_tools::approval::RiskRule {
      tool: raw.tool.clone(),
      params: raw
        .params
        .iter()
        .map(|(key, pattern)| (key.clone(), pattern.clone()))
        .collect(),
      action,
      // 改参建议：配置为键值表，原样编译为 JSON 对象（不插值、无通配）
      suggested_edit: raw.edit_suggestion.as_ref().map(|map| {
        serde_json::Value::Object(
          map
            .iter()
            .map(|(key, value)| {
              (key.clone(), serde_json::Value::String(value.clone()))
            })
            .collect(),
        )
      }),
      note: raw.note.clone(),
    });
  }
  Ok(Some(Arc::new(ConfigRiskPolicy { rules })))
}

/// 由 session schema 的两个阈值构造 checkpoint 策略，装配与测试共用路径。
pub(crate) fn checkpoint_policy_from(
  session: &crate::config::schema::SessionSchema,
) -> CheckpointPolicy {
  CheckpointPolicy {
    max_bytes: normalize_threshold(session.checkpoint_max_bytes),
    max_turns: normalize_threshold(session.checkpoint_max_turns),
  }
}

/// 按装配期同一套解析规则构造技能扫描根（Project → Global）。
///
/// `ribo doctor` 与装配路径共用本函数，避免命令侧另写一份路径拼接
/// 导致诊断结果与真实加载不一致。Global 域未启用时只有项目根。
pub(crate) fn doctor_skill_roots(outcome: &LoadOutcome) -> Vec<SkillRoot> {
  // 扫描根绝对化：技能目录尚不存在时 canonicalize 会失败，回退到
  // cwd 与 harness.root 的拼接，避免日志只留下 "./.ribo/skills" 相对路径。
  let project_root = outcome.harness.root.canonicalize().unwrap_or_else(|_| {
    std::env::current_dir()
      .unwrap_or_else(|_| std::path::PathBuf::from("."))
      .join(&outcome.harness.root)
  });
  let mut roots =
    vec![SkillRoot::new(project_root.join(".ribo/skills"), "project")];
  if let Some(groot) = outcome
    .code_trust
    .as_ref()
    .and_then(|ctx| ctx.global_root())
  {
    roots.push(SkillRoot::new(groot.join("skills"), "global"));
  }
  roots
}

/// 最小连通探测结果：只含可达性与耗时，不含响应正文或请求头。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ConnectivityProbe {
  /// 建流成功（HTTP 层拿到 2xx 响应头）即为可达。
  pub reachable: bool,
  /// 探测耗时（毫秒）。
  pub elapsed_ms: u128,
}

/// 对 `[routing].default` 指向的模型发一次最小请求，只判断可达性。
///
/// 复用装配期的 gateway 构造路径，不另起 HTTP 客户端。超时固定 5 秒、
/// 关闭重试，避免诊断命令被退避策略放大。错误只映射为 `reachable=false`，
/// 不回传消息文本，防止响应片段或端点信息进入输出。
pub(crate) async fn probe_default_model(
  outcome: &LoadOutcome,
) -> RiboResult<ConnectivityProbe> {
  let (gateway, model) = build_real_gateway(outcome)?;
  use ra_core::message::{Message, ToolChoice, UserContent, UserMessage};
  use ra_provider::{
    context::Context,
    options::{RetryOptions, StreamOptions},
  };
  let context = Context {
    system_prompt: Vec::new(),
    message: vec![Message::User(UserMessage {
      visibility: None,
      content: UserContent::Text("ping".to_string()),
      timestamp: ra_core::utils::time::now_ms(),
    })],
    tools: Vec::new(),
    tool_choice: ToolChoice::None,
  };
  let options = StreamOptions {
    timeout: Some(Duration::from_secs(5)),
    max_tokens: Some(1),
    retry: RetryOptions {
      max_retries: Some(0),
      ..RetryOptions::default()
    },
    ..StreamOptions::default()
  };
  let started = Instant::now();
  let reachable = gateway.stream(&model.id, &context, options).await.is_ok();
  Ok(ConnectivityProbe {
    reachable,
    elapsed_ms: started.elapsed().as_millis(),
  })
}

/// 会话持久化目录（硬切换——只写/只读 `.ribo/sessions/`，
/// 旧布局 `<root>/sessions/` 不读取、不迁移、不兼容）。
pub(crate) fn sessions_dir(root: &Path) -> PathBuf {
  root.join(".ribo/sessions")
}

/// 长期记忆持久化目录（硬切换——只写/只读 `.ribo/memory/`，
/// 旧布局 `<root>/memory/` 不读取、不迁移、不兼容）。
pub(crate) fn memory_dir(root: &Path) -> PathBuf {
  root.join(".ribo/memory")
}

/// 解析示例用提供方 ID。
pub(crate) fn pid(raw: &str) -> ProviderId {
  ProviderId::parse(raw).expect("valid provider id")
}

/// 构造满足网关注册校验的模型。
///
/// `context_window` 由调用方给出：真实模式取 `[providers].context_window`
///（缺省 8192），mock 模式用演示窗口；该值同时作为状态行 ctx 占比分母。
pub(crate) fn model_of(
  provider_id: &str,
  model_name: &str,
  base_url: impl Into<String>,
  context_window: u32,
) -> Model {
  Model::new(
    pid(provider_id),
    mid(model_name),
    model_name.to_string(),
    base_url.into(),
  )
  .with_context_window(context_window)
  .with_max_tokens(1024)
}

/// 读取默认模型声明的单次输出上限（`[[providers.models]].max_tokens`）。
///
/// 未显式配置时返回 `None`，请求体沿用提供方默认，硬预算门禁回退到
/// `Model.max_tokens` 的内部基线。
pub(crate) fn default_max_output_tokens(outcome: &LoadOutcome) -> Option<u64> {
  let default = &outcome.provider.routing.default;
  outcome
    .provider
    .providers
    .iter()
    .find(|entry| entry.provider_id == default.provider)
    .and_then(|entry| entry.models.iter().find(|m| m.id == default.model))
    .and_then(|m| m.max_tokens)
}
