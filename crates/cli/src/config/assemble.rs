//! schema → 运行时对象装配：Gateway / LoopDeps / Harness / CliSession。

use std::{
  collections::HashSet,
  net::ToSocketAddrs,
  path::{Path, PathBuf},
  sync::Arc,
  time::{Duration, Instant},
};

use ra_agent::{
  adapter::ToolManagerAdapter,
  agent::BaseAgent,
  events::AgentEvent,
  traits::ContextProvider,
  types::{CheckpointPolicy, LoopDeps},
  usage::BudgetConfig,
};
use ra_core::{
  error::{RiboError, RiboResult},
  path::{is_lexically_safe, is_within},
};
use ra_harness::{
  CompactionConfig, Compactor, ContextConfig, FileMemoryStore, Harness,
  HarnessContext, InstructionRoot, JsonlSessionStore, LlmExtractor,
  MemoryConfig, MemoryExtractor, MemoryStore, PersistentSessionProvider,
  RuleExtractor, SkillDiagnosticCode, SkillRoot, SkillsLoader,
  SystemPromptBuilder, load_instructions,
};

use crate::audit::{AuditKind, AuditLogger, AuditRecord};
use crate::config::grants::{GRANTS_FILE_NAME, GrantHook};
use ra_plugins::acl::{PluginAcl, UrlPolicy};
use ra_plugins::dispatcher::{
  DispatcherHandle, PluginEventDispatcher, Subscriptions,
};
use ra_plugins::events::PluginEventKind;
use ra_plugins::provenance::{
  SignedAuthority, TrustedKeys, VerificationPolicy,
};
use ra_plugins::registry::{PluginRegistry, plugin_aware_tool_manager_config};
use ra_plugins::wasm::host::WasmPluginHost;
use ra_provider::{
  adapters::{
    anthropic::AnthropicProvider, mock::MockStep,
    openai::completion::OpenAiCompatibleAdapter,
    openai::responses::OpenAiResponsesAdapter,
  },
  compat::{CompatConfig, MaxTokensField},
  gateway::{
    FallbackMatch, FallbackRule, FallbackTarget, Gateway, GatewayConfig,
    RouteMap,
  },
  ids::{ModelId, ProviderId},
  model::Model,
  retry::RetryPolicy,
};
use ra_tools::manager::ToolManager;

use super::{ConfigMode, LoadOutcome, PluginAclSchema};
use crate::config::schema::{
  FallbackTargetSchema, MemoryExtractorSchema, ProviderEntry,
};

use ra_tools::{
  fs::FsRoot,
  skill::{SkillEntry, SkillIndex},
};

/// CLI 内置系统提示模板（不提供配置入口）。
const DEFAULT_CLI_TEMPLATE: &str = "\
You are a capable AI agent operating in a terminal workspace. \
Use the available tools to inspect files and run commands; \
prefer minimal, verifiable changes and report what you did.";

/// mock 模式的模型名（与 `ProviderSchema::default()` 对齐）。
const MOCK_MODEL: &str = "mock-model";

/// 子代理固定系统提示（完整 system prompt，不继承父会话设定）。
const SUBAGENT_SYSTEM_PROMPT: &str = "\
You are a focused sub-agent executing one delegated task in a terminal \
workspace. The task description contains everything you need; you cannot \
see the parent conversation. Use the available tools to complete the task, \
then reply with a concise final answer.";

/// 按 `[session] planning` 装配系统提示组装器：开启时静态注入
/// 「按任务复杂度使用 plan 规划」指引段，关闭时不注入。
fn cli_system_prompt_builder(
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
struct HarnessSubagentRunner {
  harness: Arc<Harness>,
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
const CONFIG_DOMAIN: &str = "config";

/// 宿主原生扩展装配错误的领域与错误码。
const EXTENSION_DOMAIN: &str = "sdk";
const EXTENSION_FAILED_CODE: &str = "extension_failed";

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
fn mid(raw: &str) -> ModelId {
  ModelId::parse(raw).expect("valid model id")
}

/// 把配置阈值归一化为 checkpoint 策略值：`0` 表示禁用该维度，映射为
/// `usize::MAX` 使 `>=` 判定永不成立；其余值原样返回。
fn normalize_threshold(value: usize) -> usize {
  if value == 0 { usize::MAX } else { value }
}

/// 把 `[tools.output]` 的字符串策略解析为枚举；非法值回退 Head 并告警。
fn parse_truncate_strategy(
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
fn output_limit_from(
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
fn tool_manager_config_from(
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
struct ConfigRiskPolicy {
  /// 已编译规则（声明顺序保持，命中即停）。
  rules: Vec<ra_tools::approval::RiskRule>,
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
fn compile_risk_policy(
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

/// 由 session schema 的两个阈值构造 checkpoint 策略，装配与测试共用同一路径。
fn checkpoint_policy_from(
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
fn pid(raw: &str) -> ProviderId {
  ProviderId::parse(raw).expect("valid provider id")
}

/// 构造满足网关注册校验的模型。
///
/// `context_window` 由调用方给出：真实模式取 `[providers].context_window`
///（缺省 8192），mock 模式用演示窗口；该值同时作为状态行 ctx 占比分母。
fn model_of(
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
fn default_max_output_tokens(outcome: &LoadOutcome) -> Option<u64> {
  let default = &outcome.provider.routing.default;
  outcome
    .provider
    .providers
    .iter()
    .find(|entry| entry.provider_id == default.provider)
    .and_then(|entry| entry.models.iter().find(|m| m.id == default.model))
    .and_then(|m| m.max_tokens)
}

/// 装配期 compression 配置校验。
///
/// 校验数值范围与摘要模型注册；错误码 `config.compression_invalid`。
/// 仅 Real 模式校验摘要模型注册（mock 模式无真实 provider 目录）。
///
/// # Errors
///
/// 任一范围非法或摘要模型未注册 → `config.compression_invalid` fail-fast。
fn validate_compression(outcome: &LoadOutcome) -> RiboResult<()> {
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
fn validate_budget(outcome: &LoadOutcome) -> RiboResult<()> {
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
///   [`ra_agent::webhook::is_restricted_addr`] 同一口径）；
/// - `events` 只支持 `agent_end`：不含该标签的端点整体跳过（记 debug，
///   不报错）；列表中其他标签忽略；
/// - 端点列表为空 → 返回空 `Vec`（不构造 egress，零开销）。
///
/// # Errors
///
/// 任一端点 URL / 地址非法 → `config.invalid_webhook` fail-fast。
fn validate_webhooks(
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
fn validate_model_ids(outcome: &LoadOutcome) -> RiboResult<()> {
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

fn validate_routing_refs(outcome: &LoadOutcome) -> RiboResult<()> {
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
fn compat_config_for(entry: &ProviderEntry) -> RiboResult<CompatConfig> {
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
fn build_real_gateway(outcome: &LoadOutcome) -> RiboResult<(Gateway, Model)> {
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
fn build_mock_gateway(steps: Vec<MockStep>) -> RiboResult<(Gateway, Model)> {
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
fn build_plugin_acl(acl: &PluginAclSchema) -> PluginAcl {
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
struct PluginSpec {
  /// wasm 文件完整路径（harness.root 已拼接）。
  full: PathBuf,
  config: Option<serde_json::Value>,
  acl: PluginAclSchema,
  /// 权威清单 + 侧载签名（来源校验；roots 扫描项为 None）。
  authority: Option<SignedAuthority>,
  /// 来源校验策略（同一进程内由 [plugins.verify] 统一构造）。
  verify_policy: VerificationPolicy,
  /// 来源域标记（装配期 plugin_id 冲突检测错误信息用）。
  source: String,
}

/// 路径是否逃逸沙箱基准（词法判定）：绝对路径或含 `..` 逃逸组件。
///
/// 与 `plugins.entries` / fs 工具族同一沙箱纪律——配置层给出的
/// 相对路径不得脱离 harness.root。注意本判定只看**词法**形态：符号链接
/// 与目录联接的逃逸由规范化后的归属校验兜底（见 [`collect_plugin_specs`]）。
/// 判定逻辑复用 [`is_lexically_safe`] 统一原语，避免与 fs 沙箱 / 技能路径漂移。
fn escapes_root(path: &Path) -> bool {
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
const RESERVED_MOUNT_NAMES: &[&str] =
  &["ribo", "resources", "fs", "http", "https"];

pub(crate) fn validate_fs_mounts(
  outcome: &LoadOutcome,
) -> RiboResult<Vec<(String, PathBuf)>> {
  let work_dir = &outcome.harness.root;
  let mut valid = Vec::with_capacity(outcome.fs_mounts.mounts.len());
  for (name, root) in &outcome.fs_mounts.mounts {
    if !super::schema::is_valid_domain_id(name)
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
fn build_named_roots(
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
fn validate_plugin_path(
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

/// 构造来源校验策略：读取宿主侧载的 Ed25519 公钥白名单。
///
/// 路径纪律与 wasm / manifest 一致——相对 harness.root、词法无逃逸、
/// canonicalize 后仍归属沙箱。生产模式缺配置或文件不可读即启动致命，
/// 不以「空列表」静默降级（空列表会让所有签名校验失败，掩盖配置错误）。
fn build_verify_policy(
  outcome: &LoadOutcome,
) -> RiboResult<VerificationPolicy> {
  let verify = &outcome.plugins.verify;
  if !verify.require_signature {
    // 插件已启用但来源校验关闭：manifest 与 wasm 可被任何有文件写权限
    // 的主体替换。兼容性考虑不改动默认值，但必须给出显著警告
    tracing::warn!(
      plugins_enabled = outcome.plugins.enabled,
      "plugin signature verification is DISABLED; wasm and manifest files are trusted as-is. Set [plugins.verify] require_signature = true for untrusted sources"
    );
    return Ok(VerificationPolicy::development());
  }
  // 公钥白名单固定为相对 harness.root 的 .ribo/trusted_keys.json
  let keys_path = Path::new(".ribo/trusted_keys.json");
  if escapes_root(keys_path) {
    return Err(ra_core::error::RiboError::new(
      CONFIG_DOMAIN,
      "plugin_load_failed",
      format!(
        "trusted keys path must be relative under harness.root: {}",
        keys_path.display()
      ),
    ));
  }
  let full = outcome.harness.root.join(keys_path);
  let canonical = std::fs::canonicalize(&full).map_err(|e| {
    // 语义区分：文件不存在（尚未配置信任清单）与存在但不可读（权限 /
    // IO 故障）分别报码，便于运维定位；两者均为启动致命（见函数文档）。
    let code = if e.kind() == std::io::ErrorKind::NotFound {
      "plugin_trusted_keys_missing"
    } else {
      "plugin_trusted_keys_unreadable"
    };
    ra_core::error::RiboError::new(
      CONFIG_DOMAIN,
      code,
      format!("trusted keys {} unreadable: {e}", full.display()),
    )
  })?;
  if let Some(root) = std::fs::canonicalize(&outcome.harness.root).ok()
    && !is_within(&root, &canonical)
  {
    return Err(ra_core::error::RiboError::new(
      CONFIG_DOMAIN,
      "plugin_load_failed",
      format!(
        "trusted keys path escapes harness.root: {}",
        canonical.display()
      ),
    ));
  }
  let bytes = std::fs::read(&full).map_err(|e| {
    ra_core::error::RiboError::new(
      CONFIG_DOMAIN,
      "plugin_trusted_keys_unreadable",
      format!("trusted keys {} unreadable: {e}", full.display()),
    )
  })?;
  let keys = TrustedKeys::from_json(&bytes).map_err(|e| {
    ra_core::error::RiboError::new(
      CONFIG_DOMAIN,
      "plugin_trusted_keys_invalid",
      format!("trusted keys {} invalid: {}", full.display(), e.message()),
    )
  })?;
  if keys.is_empty() {
    return Err(ra_core::error::RiboError::new(
      CONFIG_DOMAIN,
      "plugin_trusted_keys_invalid",
      format!("trusted keys {} contains no keys", full.display()),
    ));
  }
  Ok(VerificationPolicy::production(keys))
}

/// 从 plugins 层配置收集全部插件声明（固定目录扫描 + 显式清单）。
///
/// 目录扫描项取最小权限（ACL 全关、无注入 config）；需要授予能力 /
/// 注入 config 的插件应走 `[[plugins.entries]]` 清单。同一文件被
/// 固定扫描与 entries 同时引用时按规范化路径只保留一份（canonicalize
/// 兼做存在性检查，缺失即启动致命）。
///
/// 沙箱纪律（与 fs 工具族同源）：插件 wasm 恒位于 harness.root
/// 之下，两道防线——
///
/// 1. **词法**：扫描目录（固定 `.ribo/plugins`）与 entries 的路径必须是
///    root 下的相对子路径（绝对路径或 `..` 逃逸组件直接拒绝）。`Path::join`
///    遇绝对路径会替换基址，故 roots 的校验是扫描目录不越界的必要条件；
/// 2. **归属**：规范化（canonicalize）后的路径必须仍在规范化后的
///    harness.root 之下——堵住词法合法但经符号链接 / 目录联接指向沙箱
///    外的路径。扫描项在加入 `specs` 前即由 [`validate_plugin_path`]
///    校验，清单项在去重阶段由同一校验器复核。
///
/// # Errors
/// - 扫描目录不可读 → `config.plugin_dir_unreadable`；
/// - roots / 清单路径为绝对路径或含 `..` 逃逸组件 → `config.plugin_load_failed`；
/// - 规范化后路径逃逸 harness.root → `config.plugin_load_failed`；
/// - wasm 文件缺失 → `config.plugin_file_missing`。
fn collect_plugin_specs(outcome: &LoadOutcome) -> RiboResult<Vec<PluginSpec>> {
  let cfg = &outcome.plugins;
  // 规范化后的 harness.root 即沙箱边界；root 不存在时 canonicalize 失败
  // （None），此时 root 下的文件同样不存在——逐条 canonicalize 会以
  // `plugin_file_missing` 终结，故边界缺失按「无边界」处理即可。
  let sandbox = std::fs::canonicalize(&outcome.harness.root).ok();

  // 来源校验策略：信任清单是进程级唯一信任锚
  // 生产模式（require_signature = true）必须配置非空公钥清单；公钥文件与
  // wasm / manifest 同属 harness.root 沙箱，路径逃逸一律启动致命。
  let verify_policy = build_verify_policy(outcome)?;
  let mut specs: Vec<PluginSpec> = Vec::new();

  // 目录扫描：固定 .ribo/plugins 下全部 *.wasm（确定性排序）
  {
    let root = Path::new(".ribo/plugins");
    let dir = outcome.harness.root.join(root);
    let mut scanned: Vec<PathBuf> = Vec::new();
    // 固定路径不存在属正常（项目可只用 entries 清单）——跳过扫描
    if let Ok(entries) = std::fs::read_dir(&dir) {
      for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_some_and(|ext| ext == "wasm") {
          scanned.push(path);
        }
      }
    }
    scanned.sort();
    for path in scanned {
      validate_plugin_path(&path, sandbox.as_deref())?;
      specs.push(PluginSpec {
        full: path,
        config: None,
        acl: PluginAclSchema::default(),
        authority: None,
        verify_policy: verify_policy.clone(),
        source: format!("plugin root `{}`", root.display()),
      });
    }
  }

  // 显式清单：路径安全校验（与 fs 沙箱纪律同源）
  for entry in &cfg.entries {
    if escapes_root(&entry.path) {
      return Err(ra_core::error::RiboError::new(
        CONFIG_DOMAIN,
        "plugin_load_failed",
        format!(
          "plugin path must be relative under harness.root: {}",
          entry.path.display()
        ),
      ));
    }
    // 权威清单侧载：相对 root 解析，缺失 / 解析失败 =
    // 启动致命（信任链不完整不如明确失败）
    let manifest_bytes = match entry.manifest.as_ref() {
      Some(mpath) => {
        if escapes_root(mpath) {
          return Err(ra_core::error::RiboError::new(
            CONFIG_DOMAIN,
            "plugin_load_failed",
            format!(
              "authority manifest path must be relative under harness.root: {}",
              mpath.display()
            ),
          ));
        }
        let mfull = outcome.harness.root.join(mpath);
        let bytes = std::fs::read(&mfull).map_err(|e| {
          ra_core::error::RiboError::new(
            CONFIG_DOMAIN,
            "plugin_manifest_unreadable",
            format!("authority manifest {} unreadable: {e}", mfull.display()),
          )
        })?;
        Some(bytes)
      }
      None => None,
    };
    // 侧载签名块（来源校验）：相对 root、沙箱归属校验同 manifest。
    let provenance_bytes = match entry.provenance.as_ref() {
      Some(ppath) => {
        if escapes_root(ppath) {
          return Err(ra_core::error::RiboError::new(
            CONFIG_DOMAIN,
            "plugin_load_failed",
            format!(
              "provenance path must be relative under harness.root: {}",
              ppath.display()
            ),
          ));
        }
        let pfull = outcome.harness.root.join(ppath);
        let canonical = std::fs::canonicalize(&pfull).map_err(|e| {
          ra_core::error::RiboError::new(
            CONFIG_DOMAIN,
            "plugin_provenance_unreadable",
            format!("provenance {} unreadable: {e}", pfull.display()),
          )
        })?;
        if let Some(root) = std::fs::canonicalize(&outcome.harness.root).ok()
          && !is_within(&root, &canonical)
        {
          return Err(ra_core::error::RiboError::new(
            CONFIG_DOMAIN,
            "plugin_load_failed",
            format!(
              "provenance path escapes harness.root: {}",
              canonical.display()
            ),
          ));
        }
        Some(std::fs::read(&pfull).map_err(|e| {
          ra_core::error::RiboError::new(
            CONFIG_DOMAIN,
            "plugin_provenance_unreadable",
            format!("provenance {} unreadable: {e}", pfull.display()),
          )
        })?)
      }
      None => None,
    };
    let authority = match manifest_bytes {
      Some(bytes) => Some(
        SignedAuthority::from_json(&bytes, provenance_bytes.as_deref())
          .map_err(|e| {
            ra_core::error::RiboError::new(
              CONFIG_DOMAIN,
              "plugin_manifest_invalid",
              format!("authority manifest invalid: {}", e.message()),
            )
          })?,
      ),
      None => None,
    };
    specs.push(PluginSpec {
      full: outcome.harness.root.join(&entry.path),
      config: entry.config.clone(),
      acl: entry.acl.clone(),
      authority,
      verify_policy: verify_policy.clone(),
      source: format!("plugin entry `{}`", entry.path.display()),
    });
  }

  // 按规范化路径去重（归属校验统一由 validate_plugin_path 承担）
  // 扫描项已在 push 前校验；清单项在此统一复核（避免改变 manifest /
  // provenance 的错误优先级）。校验器同时产出规范化路径，供 roots /
  // entries 指向同一文件时去重。
  let mut seen: HashSet<PathBuf> = HashSet::new();
  let mut deduped: Vec<PluginSpec> = Vec::new();
  for spec in specs {
    let canonical = validate_plugin_path(&spec.full, sandbox.as_deref())?;
    if seen.insert(canonical) {
      deduped.push(spec);
    }
  }
  Ok(deduped)
}

/// 加载并注册全部插件（失败语义 = **启动致命**）。
///
/// `PluginRuntime::global()` 为 `OnceLock` 单例，首次初始化失败即
/// 毒化整个进程——半装配状态只会把问题推迟到首次工具调用，故任何
/// 插件加载 / 注册失败都直接上抛，由启动流程终结。
///
/// `allow_duplicate_plugin_id`（逃生舱口）：`false` 时在注册前检测
/// 跨源 `plugin_id` 冲突并**致命**（列出全部来源）；`true` 时降级为
/// Warning + 首声明胜出（与 registry 二道防线行为一致）。
///
/// 同时返回事件订阅白名单（`plugin_id → 已授权事件种类`）：来自
/// `SignedAuthority.manifest.event_subscribe`（宿主侧载，guest 自述不参与
/// 订阅授权；未知 kind 已在 `AuthorityManifest::from_json` 装配期
/// Fail-Fast）。此处做第二层**投影可达性校验**：kind 合法但当前无对应
/// 投影 → `warn!` 而非运行时静默丢弃。
///
/// # Errors
/// - wasm 文件读取失败（`config.plugin_load_failed`）；
/// - [`WasmPluginHost::load`] 失败（编译 / manifest / 命名，`plugin.plugin_*`）；
/// - [`PluginRegistry::register`] 失败（重复 ID / schema 非法 / 批量注入）；
/// - plugin_id 跨源冲突且未传逃生舱口 → `config.plugin_duplicate_id`。
fn load_and_register_plugins(
  outcome: &LoadOutcome,
  registry: &PluginRegistry,
  allow_duplicate_plugin_id: bool,
) -> RiboResult<(Vec<String>, Subscriptions)> {
  let specs = collect_plugin_specs(outcome)?;
  let host = WasmPluginHost::new()?;
  let mut loaded = Vec::with_capacity(specs.len());
  let mut subscriptions: Subscriptions = Vec::new();
  let mut seen: std::collections::HashMap<String, String> =
    std::collections::HashMap::new();
  let mut duplicates: Vec<(String, Vec<String>)> = Vec::new();
  for spec in specs {
    let started = std::time::Instant::now();
    let wasm = std::fs::read(&spec.full).map_err(|e| {
      ra_core::error::RiboError::new(
        CONFIG_DOMAIN,
        "plugin_load_failed",
        format!("read plugin wasm {} failed: {e}", spec.full.display()),
      )
    })?;
    let acl = build_plugin_acl(&spec.acl);
    let plugin = host.load_verified(
      &wasm,
      spec.config.clone(),
      &acl,
      spec.authority.as_ref(),
      &spec.verify_policy,
    )?;
    let plugin_id = plugin.id().to_string();
    tracing::info!(
      plugin = %plugin_id,
      duration_ms = started.elapsed().as_millis() as u64,
      "plugin loaded"
    );

    // 装配期 plugin_id 冲突检测
    if let Some(first_source) = seen.get(&plugin_id) {
      tracing::warn!(
        plugin = %plugin_id,
        first = %first_source,
        later = %spec.source,
        "duplicate plugin_id across sources"
      );
      if allow_duplicate_plugin_id {
        continue; // 首声明胜出，跳过本条
      }
      duplicates.push((
        plugin_id.clone(),
        vec![first_source.clone(), spec.source.clone()],
      ));
    } else {
      seen.insert(plugin_id.clone(), spec.source.clone());
      registry.register(Arc::clone(&plugin))?;
      tracing::info!(plugin = %plugin_id, "plugin registered");
      loaded.push(plugin_id.clone());
      // 事件订阅白名单：仅在插件实际注册时提取（首声明胜出语义一致）
      if let Some(authority) = spec.authority.as_ref() {
        let kinds: HashSet<PluginEventKind> = authority
          .manifest
          .event_subscribe
          .iter()
          .copied()
          .inspect(|kind| {
            if !kind.projectable() {
              // 有授权但无投影：装配期显式告警，不进入运行时静默丢弃
              tracing::warn!(
                plugin = %plugin_id,
                kind = kind.type_tag(),
                "subscribed event kind has no projection; events will be dropped"
              );
            }
          })
          .collect();
        if !kinds.is_empty() {
          subscriptions.push((plugin_id, kinds));
        }
      }
    }
  }
  if !duplicates.is_empty() && !allow_duplicate_plugin_id {
    let mut msg = String::from("duplicate plugin_id from multiple sources:\n");
    for (id, sources) in &duplicates {
      msg.push_str(&format!("  - \"{id}\"\n"));
      for src in sources {
        msg.push_str(&format!("      {src}\n"));
      }
    }
    msg.push_str(
      "Resolve by renaming one plugin, or pass --allow-duplicate-plugin-id \
       to load with the first declaration winning (not recommended).",
    );
    return Err(ra_core::error::RiboError::new(
      CONFIG_DOMAIN,
      "plugin_duplicate_id",
      msg,
    ));
  }
  Ok((loaded, subscriptions))
}

/// 回合在途句柄：TUI 与 CLI 共用 prompt 发起逻辑。
///
/// `done` 的类型为 `RiboResult<()>`（即 `Result<(), RiboError>`），
/// **不是** `Result<(), RiboResult<()>>`——避免嵌套 Result。
///
/// `done` 通道用于测试或主循环**可选**地观察回合结果（成功 / 失败原因）；
/// **Ctrl-C 退出流程直接 `await handle.task` 等待落盘，不消费 `done`**——
/// 任务本身在 `prompt` 返回后才结束，任务结束即等于「一轮对话落盘完成」。
pub struct TurnHandle {
  /// prompt 任务句柄（任务结束 = 落盘完成）。
  pub task: tokio::task::JoinHandle<()>,
  /// 回合结果通道（容量 1；任务在 `prompt` 返回后先投递再结束）。
  pub done: tokio::sync::mpsc::Receiver<RiboResult<()>>,
}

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
fn register_host_extensions(
  manager: &ToolManager,
  extensions: &[Arc<dyn ra_sdk::NativePlugin>],
) -> RiboResult<()> {
  // ===== 逐扩展注册阶段 =====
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
    // ===== 工具与钩子接线阶段 =====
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
fn plugin_allowlist(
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
fn builtin_plugin_enabled(
  tools: &crate::config::schema::ToolsSchema,
  allowlist: Option<&HashSet<String>>,
  plugin_id: &str,
) -> bool {
  tools.builtin_enabled && allowlist.is_none_or(|ids| ids.contains(plugin_id))
}

/// 构造候选原生插件（内置在前、外部在后）并按 id 白名单过滤。
fn select_native_plugins(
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
fn filter_native_plugins(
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

/// 装配实现体（四入口共用的唯一实现）。
///
/// # Errors
///
/// 网关 / 域校验 / 插件装配 / 扩展注册任一失败 → 启动致命。
fn assemble_impl(
  outcome: &LoadOutcome,
  steps: Vec<MockStep>,
  options: AssembleOptions,
  custom_providers: Vec<Arc<dyn ra_provider::traits::Provider>>,
  host_extensions: Vec<Arc<dyn ra_sdk::NativePlugin>>,
) -> RiboResult<CliSession> {
  // 用户配置模型 ID 合法性校验（手误 → 结构化错误而非装配期 panic）
  validate_model_ids(outcome)?;
  // routing 引用校验（Real 模式 fail-fast）
  // 仅 Real 模式校验——mock 模式无 provider 注册，规则本就悬空属预期。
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
  for provider in &custom_providers {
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

  // 上下文装配（compression 层 → ContextConfig.compaction 唯一真值）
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
  // 输入侧防护开关：`[input_guard]` 层唯一真值（默认全开）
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
    allowlist.as_ref(),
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
    allowlist.as_ref(),
    fs_root,
    skill_index,
    &host_extensions,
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

  // BaseAgent + Harness + CliSession
  let deps = LoopDeps {
    gateway: gateway.clone(),
    model: mid(&outcome.provider.routing.default.model),
    tools,
    context_provider: context.clone() as Arc<dyn ContextProvider>,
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
  let agent = BaseAgent::new(deps, provider.clone())
    .with_max_iterations(outcome.session.max_iterations)
    .with_budget(budget.clone())
    .with_planning(outcome.session.planning)
    .with_reflection(outcome.session.reflection)
    .with_tool_notes(outcome.session.tool_notes)
    .with_max_output_tokens(max_output_tokens)
    .with_webhook_egress(webhook_egress);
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
  // 订阅共用同一组会话通道）；Global 域启用时接线即席授权落盘。
  let http_approval = if options.http_approval {
    let router =
      ra_server::approval::HttpApprovalRouter::new(agent.session_event_hub());
    let router = match grants_handle.as_ref() {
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
      let bridge = match grants_handle.as_ref() {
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
    Arc::clone(&provider),
    Arc::clone(&store),
    checkpoint_policy.clone(),
  );
  // 会话关闭清理：session scope 授权随会话移除失效（裸键精确匹配；
  // HTTP 规范化键的残留为死记录——评估永不命中，启动清理兜底）
  if let Some(handle) = &grants_handle {
    let handle = Arc::clone(handle);
    harness = harness.with_on_session_removed(Arc::new(move |key: &str| {
      handle.remove_session_grants(key);
    }));
  }
  // 写后投影与注入共享同一 Store；提取器按 [memory].extractor 选择。
  // LLM 版复用主模型标识，不额外引入配置项。
  if let Some(memory) = &memory_store {
    let extractor: Arc<dyn MemoryExtractor> = match outcome.memory.extractor {
      MemoryExtractorSchema::Rule => Arc::new(RuleExtractor),
      MemoryExtractorSchema::Llm => {
        Arc::new(LlmExtractor::new(gateway.clone(), model.id.clone()))
      }
    };
    harness =
      harness.with_memory_projection(memory.clone(), extractor, memory_config);
  }
  // 回滚分支摘要与上下文压缩共享同一 Compactor（仅消费渲染文本）。
  harness = harness.with_compactor(compactor, Some(branch_summary_model));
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

  // ===== 子代理装配（晚注册打破 SubagentTool → runner 的依赖环）=====
  // 父 ToolManager 已在 Arc 共享下（register 是 &self + 内部同步），
  // 子工具在首次 prompt 前注册完，模型不会看到半装配状态。
  // 白名单取父工具全集（内置 + 插件 + 扩展），subagent 尚未注册、
  // 天然不在内——嵌套派生在入口层不可达。
  let subagent_names: Vec<String> = manager
    .get_tool_schemas()
    .into_iter()
    .map(|schema| schema.name)
    .collect();
  let subagent_tools = Arc::new(ra_agent::adapter::FilteringToolProvider::new(
    Arc::clone(&manager),
    subagent_names,
  ));
  // 子 agent 独立 system prompt：passthrough 无压缩 / 技能 / 环境段，
  // 不继承父的角色设定与记忆；任务要求走 task 消息。
  let subagent_context: Arc<dyn ContextProvider> =
    Arc::new(HarnessContext::passthrough(SUBAGENT_SYSTEM_PROMPT));
  let subagent_deps = LoopDeps {
    gateway: Arc::clone(&gateway),
    model: mid(&outcome.provider.routing.default.model),
    tools: subagent_tools,
    context_provider: subagent_context,
  };
  let subagent_agent = BaseAgent::new(
    subagent_deps,
    Arc::clone(&provider) as Arc<dyn ra_agent::traits::SessionProvider>,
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
    Arc::clone(&provider),
    Arc::clone(&store),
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
    Arc::clone(&provider) as Arc<dyn ra_agent::traits::SessionProvider>,
  )
  // 子 key 确定时向父会话频道发通知，TUI 据此实时订阅子会话事件流
  .with_session_event_hub(harness.session_event_hub());
  manager
    .register(Arc::new(subagent_tool) as Arc<dyn ra_tools::traits::AgentTool>)?;
  tracing::info!("subagent runtime assembled and registered");

  // plan 工具仅在 planning 开启时提供：由模型按任务自行决定是否调用，
  // 不再每回合强制规划。注册在子代理白名单快照之后，子代理不暴露 plan。
  if outcome.session.planning {
    manager.register(Arc::new(ra_agent::planning::PlanTool::new())
      as Arc<dyn ra_tools::traits::AgentTool>)?;
    tracing::info!("plan tool registered");
  }

  // 人类参与工具：模型不确定决策时弹框提问或给出选项（含强制自定义项）。
  // 注册在子代理白名单快照之后，仅主会话可用；非交互形态无通道时降级为
  // 「自行决策」文本，不影响 print / json 行为。
  manager.register(Arc::new(ra_agent::human::AskUserTool::new())
    as Arc<dyn ra_tools::traits::AgentTool>)?;
  tracing::info!("ask_user tool registered");

  // 高危工具兜底留痕：观察事件源，无钩子注册也留痕。
  // 高危名单 = fs.write / fs.edit，与钩子审计通道互为补充，不共用过滤。
  if let Some(logger) = audit_logger.as_ref() {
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
  let event_dispatcher = match plugin_registry.as_ref() {
    Some(registry) if !subscriptions.is_empty() => {
      Some(PluginEventDispatcher::new(
        Arc::clone(registry),
        harness.subscribe(), // 与 CliSession.events 独立的 receiver
        subscriptions,
        tokio_util::sync::CancellationToken::new(),
      ))
    }
    _ => None,
  };

  Ok(CliSession {
    harness,
    events,
    mode: outcome.mode,
    warnings,
    approval_bridge,
    approval_rx,
    http_approval,
    context_window,
    provider_id,
    model_name,
    default_key: outcome.session.default_key.clone(),
    skills: skill_names,
    skill_origins,
    skill_diagnostics,
    plugin_registry,
    loaded_plugins,
    event_dispatcher,
    event_dispatcher_handle: None,
    subagent: Some(subagent_runtime),
  })
}

/// 会话目录硬切换到 `.ribo/sessions/`，旧布局
/// `<root>/sessions/` 不读取、不迁移、不兼容。
#[test]
fn t3_sessions_live_under_ribo_dir() {
  let root = Path::new("/proj");
  assert_eq!(sessions_dir(root), Path::new("/proj/.ribo/sessions"));
  assert_ne!(sessions_dir(root), root.join("sessions"));
}

/// 长期记忆目录硬切换到 `.ribo/memory/`，旧布局
/// `<root>/memory/` 不读取、不迁移、不兼容。
#[test]
fn t3b_memory_lives_under_ribo_dir() {
  let root = Path::new("/proj");
  assert_eq!(memory_dir(root), Path::new("/proj/.ribo/memory"));
  assert_ne!(memory_dir(root), root.join("memory"));
}

/// 场景：compression 配置校验。
///
/// 覆盖五类非法值 → `compression_invalid`（裸码断言）、老配置新字段
/// 取默认值、Real 模式摘要模型未注册拒绝、Mock 模式跳过注册校验。
#[cfg(test)]
mod compression_validation_tests {
  use super::*;
  use crate::config::LoadOutcome;

  /// 写临时 TOML 并加载 outcome（cli_root=None，单文件 Project 层）。
  fn load_outcome(toml_text: &str) -> LoadOutcome {
    let dir = tempfile::tempdir().expect("temp");
    let path = dir.path().join("ribo.toml");
    std::fs::write(&path, toml_text).expect("write config");
    // TempDir 在函数结束前保持存活：路径在 load 内即时消费，无跨生命周期引用
    LoadOutcome::load(Some(&path), None)
  }

  const BASE: &str = r#"
[routing]
default = { provider = "p", model = "m" }

[[providers]]
provider_id = "p"
adapter = "openai-chat"
base_url = "https://real"
api_key = "sk-1"

[[providers.models]]
id = "m"

[compression]
enabled = true
"#;

  #[test]
  fn trigger_ratio_out_of_range_rejected() {
    let outcome =
      load_outcome("[compression]\nenabled = true\ntrigger_ratio = 1.5\n");
    let err = validate_compression(&outcome).expect_err("must reject");
    assert_eq!(err.code(), "compression_invalid");
  }

  #[test]
  fn hysteresis_ratio_out_of_band_rejected() {
    let outcome =
      load_outcome("[compression]\nenabled = true\nhysteresis_ratio = 20.0\n");
    let err = validate_compression(&outcome).expect_err("must reject");
    assert_eq!(err.code(), "compression_invalid");
  }

  #[test]
  fn cooldown_checks_over_limit_rejected() {
    let outcome =
      load_outcome("[compression]\nenabled = true\ncooldown_checks = 200\n");
    let err = validate_compression(&outcome).expect_err("must reject");
    assert_eq!(err.code(), "compression_invalid");
  }

  #[test]
  fn keep_recent_ratio_out_of_range_rejected() {
    for value in ["0.01", "0.95"] {
      let outcome = load_outcome(&format!(
        "[compression]\nenabled = true\nkeep_recent_ratio = {value}\n"
      ));
      let err = validate_compression(&outcome).expect_err("must reject");
      assert_eq!(err.code(), "compression_invalid");
    }
  }

  #[test]
  fn summary_timeout_out_of_range_rejected() {
    for value in [4, 601] {
      let outcome = load_outcome(&format!(
        "[compression]\nenabled = true\nsummary_timeout_secs = {value}\n"
      ));
      let err = validate_compression(&outcome).expect_err("must reject");
      assert_eq!(err.code(), "compression_invalid");
    }
  }

  #[test]
  fn rebuild_every_out_of_range_rejected() {
    let outcome = load_outcome(
      "[compression]\nenabled = true\nincremental_rebuild_every = 64\n",
    );
    let err = validate_compression(&outcome).expect_err("must reject");
    assert_eq!(err.code(), "compression_invalid");
  }

  #[test]
  fn negative_budget_limits_rejected() {
    // 场景：三个限额分别填负值，均无对应语义。
    // 预期：装配期 fail-fast，错误码 config.invalid_budget。
    for text in [
      "[budget]\nsession_max_tokens = -1\n",
      "[budget]\nsession_max_cost = -0.5\n",
      "[budget]\nmodel_max_tokens = -1\n",
    ] {
      let outcome = load_outcome(text);
      let err = validate_budget(&outcome).expect_err("must reject");
      assert_eq!(err.code(), "invalid_budget");
    }
  }

  #[test]
  fn nan_cost_limit_rejected() {
    // 场景：费用限额为 NaN（TOML 合法字面量）。
    // 预期：与负值同样拒绝，避免静默当作不限。
    let outcome = load_outcome("[budget]\nsession_max_cost = nan\n");
    let err = validate_budget(&outcome).expect_err("must reject");
    assert_eq!(err.code(), "invalid_budget");
  }

  #[test]
  fn zero_and_positive_budget_limits_accepted() {
    // 场景：0（不限）与正数两种合法取值。
    // 预期：校验通过，不误伤现有配置。
    let outcome = load_outcome(
      "[budget]\nsession_max_tokens = 0\nsession_max_cost = 10.5\nmodel_max_tokens = 500\n",
    );
    validate_budget(&outcome).expect("valid budget");
  }

  #[test]
  fn legacy_config_gains_new_field_defaults() {
    // 仅旧 5 字段：serde default 补齐新字段，且校验通过
    let outcome = load_outcome(
      "[compression]\nenabled = true\ntrigger_ratio = 0.75\nmax_summary_chars = 2048\n",
    );
    validate_compression(&outcome).expect("legacy config must pass");
    assert!((outcome.compression.hysteresis_ratio - 1.10).abs() < f64::EPSILON);
    assert_eq!(outcome.compression.cooldown_checks, 2);
    assert!(outcome.compression.enable_incremental);
    assert_eq!(outcome.compression.incremental_rebuild_every, 8);
    assert_eq!(outcome.compression.max_summary_input_tokens, 0);
  }

  #[test]
  fn real_mode_unregistered_summarizer_model_rejected() {
    let text = format!("{BASE}summarizer_model = \"ghost-model\"\n");
    let outcome = load_outcome(&text);
    assert_eq!(outcome.mode, ConfigMode::Real);
    let err = validate_compression(&outcome).expect_err("must reject");
    assert_eq!(err.code(), "compression_invalid");
  }

  #[test]
  fn real_mode_registered_summarizer_model_passes() {
    let text = format!("{BASE}summarizer_model = \"m\"\n");
    let outcome = load_outcome(&text);
    assert_eq!(outcome.mode, ConfigMode::Real);
    validate_compression(&outcome).expect("registered model must pass");
  }

  #[test]
  fn mock_mode_skips_summarizer_registration_check() {
    // 无 provider → Mock 模式；摘要模型悬空属预期，不拒绝
    let outcome = load_outcome(
      "[compression]\nenabled = true\nsummarizer_model = \"ghost\"\n",
    );
    assert_eq!(outcome.mode, ConfigMode::Mock);
    validate_compression(&outcome).expect("mock mode skips registration check");
  }
}

/// 场景：`[approval]` 层装配接线——规则编译求值、调优参数进
/// ToolManagerConfig、非法动作装配期 fail-fast、空规则不干预。
#[cfg(test)]
mod approval_policy_tests {
  use super::*;
  use crate::config::LoadOutcome;
  use ra_tools::approval::RiskAction;

  /// 写临时 TOML 并加载 outcome（无 provider 时降级 Mock，不影响
  /// approval 层解析）。
  fn load_outcome(toml_text: &str) -> LoadOutcome {
    let dir = tempfile::tempdir().expect("temp");
    let path = dir.path().join("ribo.toml");
    std::fs::write(&path, toml_text).expect("write config");
    LoadOutcome::load(Some(&path), None)
  }

  const APPROVAL_BASE: &str = r#"
[approval]
timeout_secs = 60
max_edit_retries = 5

[[approval.rules]]
tool = "fs.rm"
action = "deny"
params = { path = "/critical/*" }
note = "禁止删除关键系统文件"

[[approval.rules]]
tool = "fs.write"
action = "ask_with_edit"
params = { path = "/etc/*" }
edit_suggestion = { path = "/tmp/safe_write" }
note = "系统目录写入需要人工审批"
"#;

  // 场景：规则编译与求值。
  // 预期：deny 命中（前缀通配）理由取 note；ask_with_edit 命中携带
  // 改参建议；谓词不匹配 / 工具不匹配返回 None（放行）。
  #[test]
  fn approval_rules_compile_and_evaluate() {
    let outcome = load_outcome(APPROVAL_BASE);
    let policy = compile_risk_policy(&outcome.approval)
      .expect("合法规则编译成功")
      .expect("非空规则应产出策略");
    let deny = policy
      .evaluate("fs.rm", &serde_json::json!({ "path": "/critical/db" }))
      .expect("deny 规则应命中");
    assert!(
      matches!(deny, RiskAction::Deny { ref reason }
        if reason.contains("禁止删除关键系统文件")),
      "拒绝理由应取规则 note，实际 {deny:?}"
    );
    let ask = policy
      .evaluate("fs.write", &serde_json::json!({ "path": "/etc/hosts" }))
      .expect("ask 规则应命中");
    assert!(
      matches!(ask, RiskAction::Ask { ref suggested_edit, .. }
        if suggested_edit
          .as_ref()
          .and_then(|v| v.get("path"))
          .and_then(|p| p.as_str())
          == Some("/tmp/safe_write")),
      "改参建议应原样携带，实际 {ask:?}"
    );
    // 路径不匹配（通配未命中）与工具不匹配：均未命中 → None
    assert!(
      policy
        .evaluate("fs.rm", &serde_json::json!({ "path": "/tmp/x" }))
        .is_none()
    );
    assert!(policy.evaluate("echo", &serde_json::json!({})).is_none());
  }

  // 场景：配置无 [approval] 段（缺省空规则）。
  // 预期：不产出策略（manager 维持 None，老配置零行为变化）。
  #[test]
  fn empty_rules_compile_to_none() {
    let outcome = load_outcome("");
    assert!(
      compile_risk_policy(&outcome.approval)
        .expect("空规则编译成功")
        .is_none()
    );
  }

  // 场景：规则动作值非法。
  // 预期：`config.approval_invalid` fail-fast（装配期拦截）。
  #[test]
  fn invalid_action_fails_fast() {
    let outcome = load_outcome(
      "[[approval.rules]]\ntool = \"fs.rm\"\naction = \"maybe\"\n",
    );
    let err = match compile_risk_policy(&outcome.approval) {
      Err(err) => err,
      Ok(_) => panic!("非法动作应报错"),
    };
    assert_eq!(err.code(), "approval_invalid");
  }

  // 场景：timeout_secs / max_edit_retries 进入 ToolManagerConfig。
  // 预期：显式值生效；缺省回 120s / 3（DEFAULT_* 常量）。
  #[test]
  fn approval_tuning_reaches_manager_config() {
    let outcome = load_outcome(APPROVAL_BASE);
    let config = tool_manager_config_from(&outcome);
    assert_eq!(config.approval_timeout, Duration::from_secs(60));
    assert_eq!(config.max_edit_retries, 5);

    let outcome = load_outcome("");
    let config = tool_manager_config_from(&outcome);
    assert_eq!(
      config.approval_timeout,
      ra_tools::approval::DEFAULT_APPROVAL_TIMEOUT
    );
    assert_eq!(
      config.max_edit_retries,
      ra_tools::approval::DEFAULT_MAX_EDIT_RETRIES
    );
  }
}

/// 场景（ctx 占比分母）：装配把 `[[providers]].context_window` 传入
/// `CliSession`（状态行 ctx 用），mock 装配缺省 8192。
#[cfg(test)]
mod context_window_tests {
  use super::*;
  use crate::config::LoadOutcome;

  #[test]
  fn context_window_flows_into_session() {
    let dir = tempfile::tempdir().expect("temp");
    let path = dir.path().join("ribo.toml");
    std::fs::write(
      &path,
      r#"
[routing]
default = { provider = "p", model = "m" }

[[providers]]
provider_id = "p"
adapter = "openai-chat"
base_url = "https://real"
api_key = "sk-1"

[[providers.models]]
id = "m"
context_window = 131072
"#,
    )
    .expect("write");
    let outcome = LoadOutcome::load(Some(&path), None);
    let session = assemble_with_steps(&outcome, Vec::new()).expect("assemble");
    assert_eq!(session.context_window, 131072);
  }

  #[test]
  fn mock_session_uses_default_window() {
    let dir = tempfile::tempdir().expect("temp");
    let outcome = LoadOutcome::load(None, Some(dir.path()));
    let session = assemble_with_steps(&outcome, Vec::new()).expect("assemble");
    assert_eq!(session.context_window, 8192);
  }

  // 场景：[session] 三开关全开，装配层把同一份 outcome.session 同时
  // 传给 HarnessContext::with_reasoning 与 BaseAgent 的三个 builder。
  // 预期：配置解析与装配成功，无降级告警；同源接线不反向依赖配置层。
  #[test]
  fn reasoning_flags_assemble_from_single_session_schema() {
    let dir = tempfile::tempdir().expect("temp");
    let path = dir.path().join("ribo.toml");
    std::fs::write(
      &path,
      r#"
[session]
planning = true
reflection = true
tool_notes = true
"#,
    )
    .expect("write");
    let outcome = LoadOutcome::load(Some(&path), None);
    assert!(outcome.session.planning);
    assert!(outcome.session.reflection);
    assert!(outcome.session.tool_notes);
    let session = assemble_with_steps(&outcome, Vec::new())
      .expect("assemble with reasoning");
    assert!(
      !session.warnings.iter().any(|w| {
        w.contains("planning")
          || w.contains("reflection")
          || w.contains("tool_notes")
      }),
      "推理开关本身不应产生降级告警：{:?}",
      session.warnings
    );
  }

  // 场景：[session] planning 开/关两种配置。
  // 预期：仅开启时注入「按任务复杂度使用 plan 规划」指引；子代理委派指引
  // 恒注入、与 planning 开关无关；关闭时系统提示不含规划指引段。
  #[test]
  fn planning_flag_controls_system_prompt_guidance() {
    use ra_core::message::Content;
    use ra_harness::{PLANNING_INSTRUCTION, instructions::Instructions};

    let load = |toml: &str| {
      let dir = tempfile::tempdir().expect("temp");
      let path = dir.path().join("ribo.toml");
      std::fs::write(&path, toml).expect("write");
      LoadOutcome::load(Some(&path), None)
    };
    let prompt_text = |outcome: &LoadOutcome| {
      let built = cli_system_prompt_builder(
        outcome,
        Instructions {
          content: String::new(),
          sources: Vec::new(),
        },
      )
      .build(&[], None);
      match &built[0] {
        Content::Text(t) => t.content.clone(),
        _ => panic!("expected text content"),
      }
    };

    let on = load("[session]\nplanning = true\n");
    assert!(on.session.planning);
    let on_text = prompt_text(&on);
    assert!(on_text.contains(PLANNING_INSTRUCTION));
    assert!(on_text.contains(ra_harness::SUBAGENT_INSTRUCTION));
    assert!(on_text.contains("根据任务复杂度"));

    let off = load("[session]\nplanning = false\n");
    assert!(!off.session.planning);
    let off_text = prompt_text(&off);
    assert!(!off_text.contains("<planning-guidance>"));
    assert!(off_text.contains(ra_harness::SUBAGENT_INSTRUCTION));
  }
}

#[cfg(test)]
mod mount_tests {
  use super::*;
  use crate::config::LoadOutcome;
  use std::path::PathBuf;

  fn outcome_with_mounts(
    mounts: Vec<(String, PathBuf)>,
  ) -> (LoadOutcome, tempfile::TempDir) {
    // 临时目录须存活到测试结束——作为 harness.root，挂载路径校验依赖其存在
    let tmp = tempfile::tempdir().expect("temp");
    let mut outcome = LoadOutcome::load(None, Some(tmp.path()));
    outcome.fs_mounts.mounts = mounts.into_iter().collect();
    (outcome, tmp)
  }

  #[test]
  fn t5_valid_mount_is_accepted() {
    let dir = tempfile::tempdir().expect("temp");
    let (outcome, _tmp) =
      outcome_with_mounts(vec![("datasets".into(), dir.path().to_path_buf())]);
    let mounts = validate_fs_mounts(&outcome).expect("valid mount");
    assert_eq!(mounts.len(), 1);
    assert_eq!(mounts[0].0, "datasets");
  }

  #[test]
  fn t6_mount_is_always_read_only() {
    let dir = tempfile::tempdir().expect("temp");
    let named = FsRoot::named("datasets", dir.path(), true).expect("named");
    assert!(named.resolve_for_write("x.txt", "write").is_err());
  }

  #[test]
  fn t7_mount_inside_work_dir_is_rejected() {
    let tmp = tempfile::tempdir().expect("temp");
    let inside = tmp.path().join("data");
    std::fs::create_dir(&inside).expect("mkdir");
    // harness.root 与 outcome_with_mounts 的不同——直接手工构造对齐
    let mut outcome = LoadOutcome::load(None, Some(tmp.path()));
    outcome.fs_mounts.mounts =
      [("data".to_string(), inside)].into_iter().collect();
    let err = validate_fs_mounts(&outcome).expect_err("must reject");
    assert_eq!(err.code(), "mount_invalid");
  }

  #[test]
  fn t8_reserved_mount_name_is_rejected() {
    let dir = tempfile::tempdir().expect("temp");
    let (outcome, _tmp) =
      outcome_with_mounts(vec![("ribo".into(), dir.path().to_path_buf())]);
    let err = validate_fs_mounts(&outcome).expect_err("reserved");
    assert_eq!(err.code(), "mount_invalid");
  }

  #[test]
  fn t9_invalid_mount_name_is_rejected() {
    let dir = tempfile::tempdir().expect("temp");
    let (outcome, _tmp) =
      outcome_with_mounts(vec![("my-mount".into(), dir.path().to_path_buf())]);
    let err = validate_fs_mounts(&outcome).expect_err("invalid name");
    assert_eq!(err.code(), "mount_invalid");
  }
}

#[cfg(test)]
mod checkpoint_threshold_tests {
  use super::*;
  use crate::config::schema::SessionSchema;

  /// 场景：`0` 映射为 `usize::MAX` 禁用该维度，正数原样返回。
  #[test]
  fn zero_threshold_disables_that_dimension() {
    assert_eq!(normalize_threshold(0), usize::MAX);
    assert_eq!(normalize_threshold(50), 50);
    assert_eq!(normalize_threshold(1), 1);
  }

  /// 场景：只把字节阈值设为 0，另一维度保持默认，策略构造不 panic。
  #[test]
  fn zero_byte_threshold_keeps_turn_threshold() {
    let session = SessionSchema {
      checkpoint_max_bytes: 0,
      ..SessionSchema::default()
    };
    let policy = checkpoint_policy_from(&session);
    assert_eq!(policy.max_bytes, usize::MAX);
    assert_eq!(
      policy.max_turns,
      ra_agent::types::CheckpointPolicy::DEFAULT_MAX_TURNS
    );
  }

  /// 场景：两个阈值都为 0 时装配层仍构造出合法策略（全量落盘逻辑不受影响）。
  #[test]
  fn both_zero_thresholds_still_assemble() {
    let session = SessionSchema {
      checkpoint_max_bytes: 0,
      checkpoint_max_turns: 0,
      ..SessionSchema::default()
    };
    let policy = checkpoint_policy_from(&session);
    assert_eq!(policy.max_bytes, usize::MAX);
    assert_eq!(policy.max_turns, usize::MAX);
  }

  /// 场景：显式正数阈值经装配函数原样进入策略。
  #[test]
  fn explicit_threshold_reaches_policy() {
    let session = SessionSchema {
      checkpoint_max_bytes: 1024,
      checkpoint_max_turns: 7,
      ..SessionSchema::default()
    };
    let policy = checkpoint_policy_from(&session);
    assert_eq!(policy.max_bytes, 1024);
    assert_eq!(policy.max_turns, 7);
  }
}

#[cfg(test)]
mod output_limit_config_tests {
  use super::*;
  use crate::config::schema::{ToolOutputLimitsSchema, ToolOutputSchema};

  #[test]
  fn strategy_parsing_head_tail_and_fallback() {
    use ra_tools::output_limit::TruncateStrategy;
    assert_eq!(parse_truncate_strategy("head"), TruncateStrategy::Head);
    assert_eq!(
      parse_truncate_strategy("tail"),
      ra_tools::output_limit::TruncateStrategy::Tail
    );
    // 非法值回退 Head，不 panic。
    assert_eq!(parse_truncate_strategy("bogus"), TruncateStrategy::Head);
  }

  /// 场景：`[tools.output]` 显式阈值经装配进入 ToolManagerConfig。
  #[test]
  fn output_config_reaches_manager_config() {
    let mut outcome = LoadOutcome::load(None, None);
    outcome.tools = crate::config::schema::ToolsSchema {
      builtin_enabled: true,
      enabled_plugins: None,
      profile: None,
      output: ToolOutputLimitsSchema {
        max_lines: 50,
        max_bytes: 4096,
        strategy: "tail".to_string(),
        per_tool: [(
          "verbose".to_string(),
          ToolOutputSchema {
            max_lines: 5,
            max_bytes: 128,
            strategy: "head".to_string(),
          },
        )]
        .into_iter()
        .collect(),
      },
    };
    let config = tool_manager_config_from(&outcome);
    assert_eq!(config.default_output_limit.max_lines, 50);
    assert_eq!(config.default_output_limit.max_bytes, 4096);
    assert_eq!(
      config.default_output_limit.strategy,
      ra_tools::output_limit::TruncateStrategy::Tail
    );
    let per = &config.per_tool_limits["verbose"];
    assert_eq!(per.max_lines, 5);
    assert_eq!(per.strategy, ra_tools::output_limit::TruncateStrategy::Head);
  }
}

#[cfg(test)]
mod compat_config_tests {
  use super::*;
  use crate::config::schema::{CompatSchema, ModelEntry, ProviderEntry};

  /// 构造带 compat 的 provider 条目。
  fn entry(adapter: &str, compat: Option<CompatSchema>) -> ProviderEntry {
    ProviderEntry {
      provider_id: "gw".into(),
      adapter: adapter.into(),
      base_url: "https://gw.internal/v1".into(),
      api_key: "k".into(),
      models: vec![ModelEntry {
        id: "m".into(),
        context_window: 8192,
        max_tokens: None,
      }],
      compat,
    }
  }

  /// 场景：compat 整体缺省 → 现行为默认值（防漂移核心断言）。
  #[test]
  fn compat_defaults_preserve_behavior() {
    let config = compat_config_for(&entry("openai-chat", None)).unwrap();
    assert!(config.supports_usage_in_streaming);
    assert_eq!(config.max_tokens_field, MaxTokensField::Auto);
    assert!(config.supports_strict_mode);
  }

  /// 场景：openai-chat 显式映射（字段名覆盖与 none 下发省略）。
  #[test]
  fn chat_explicit_mapping_passes_through() {
    let schema = CompatSchema {
      supports_usage_in_streaming: false,
      max_tokens_field: "max_completion_tokens".into(),
      supports_strict_mode: false,
      ..Default::default()
    };
    let config = compat_config_for(&entry("openai-chat", Some(schema)))
      .expect("chat accepts all variants");
    assert!(!config.supports_usage_in_streaming);
    assert_eq!(config.max_tokens_field, MaxTokensField::MaxCompletionTokens);
    assert!(!config.supports_strict_mode);
  }

  /// 场景：anthropic + `max_tokens_field = "none"` → 装配期报
  /// `config.invalid_compat`（max_tokens 是必填字段，不进运行期）。
  #[test]
  fn anthropic_none_rejected_at_assembly() {
    for value in ["none", "max_completion_tokens", "max_output_tokens"] {
      let schema = CompatSchema {
        supports_usage_in_streaming: true,
        max_tokens_field: value.into(),
        supports_strict_mode: true,
        ..Default::default()
      };
      let err = compat_config_for(&entry("anthropic", Some(schema)))
        .expect_err("anthropic must reject incompatible field names");
      assert_eq!(err.code(), "config.invalid_compat");
    }
    // auto 与显式 max_tokens 合法
    for value in ["", "auto", "max_tokens"] {
      let schema = CompatSchema {
        supports_usage_in_streaming: true,
        max_tokens_field: value.into(),
        supports_strict_mode: true,
        ..Default::default()
      };
      assert!(
        compat_config_for(&entry("anthropic", Some(schema))).is_ok(),
        "anthropic must accept `{value}`"
      );
    }
  }

  /// 场景：未认识的字段名 → `config.invalid_compat`，不静默忽略。
  #[test]
  fn unknown_field_name_rejected() {
    let schema = CompatSchema {
      supports_usage_in_streaming: true,
      max_tokens_field: "bogus".into(),
      supports_strict_mode: true,
      ..Default::default()
    };
    let err =
      compat_config_for(&entry("openai-chat", Some(schema))).unwrap_err();
    assert_eq!(err.code(), "config.invalid_compat");
    assert!(err.to_string().contains("bogus"));
  }
}

/// 场景：宿主原生扩展装配（[`register_host_extensions`]）。
///
/// 覆盖四件事：扩展工具可被 manager 检索、钩子能收到审计事件、
/// 跨扩展同名工具注册报错且错误归因到扩展、扩展自身 register
/// 失败的错误带扩展 id。
#[cfg(test)]
mod host_extension_tests {
  use std::sync::{Arc, Mutex};

  use async_trait::async_trait;
  use ra_core::message::{ToolCall, ToolSchema};
  use ra_sdk::NativePluginRegistry;
  use ra_tools::context::ToolContext;
  use ra_tools::hook::{AfterDecision, BeforeDecision, ToolHook};
  use ra_tools::manager::ToolManager;
  use ra_tools::traits::AgentTool;
  use ra_tools::types::{ToolExecutionResult, ToolOutput};

  use super::*;

  /// 测试桩工具：执行回显入参 text 字段。
  struct EchoTool {
    schema: ToolSchema,
  }

  impl EchoTool {
    fn new(name: &'static str) -> Arc<Self> {
      Arc::new(Self {
        schema: ToolSchema {
          name: name.to_string(),
          description: "echo test tool".to_string(),
          input_schema: ra_core::message::Schema(serde_json::json!({
            "type": "object"
          })),
          constrained_sampling: None,
        },
      })
    }
  }

  #[async_trait]
  impl AgentTool for EchoTool {
    fn schema(&self) -> &ToolSchema {
      &self.schema
    }

    fn label(&self) -> &str {
      "Echo"
    }

    async fn execute(
      &self,
      _tool_call_id: &str,
      args: serde_json::Value,
      _ctx: &ToolContext,
    ) -> RiboResult<ToolExecutionResult> {
      Ok(ToolExecutionResult {
        content: vec![ToolOutput::Text(ra_core::message::TextContent {
          content: args["text"].as_str().unwrap_or_default().to_string(),
          signature: None,
        })],
        details: None,
        usage: None,
        added_tool_names: Vec::new(),
        terminate: false,
      })
    }
  }

  /// 测试桩钩子：before 相位把标签与工具名追加进共享记录，其余放行。
  struct RecordingHook {
    tag: &'static str,
    seen: Arc<Mutex<Vec<String>>>,
  }

  #[async_trait]
  impl ToolHook for RecordingHook {
    async fn before_tool_call(
      &self,
      call: &ToolCall,
      _ctx: &ToolContext,
    ) -> BeforeDecision {
      self
        .seen
        .lock()
        .expect("lock poisoned")
        .push(format!("{}:{}", self.tag, call.name));
      BeforeDecision::Allow { args: None }
    }

    async fn after_tool_call(
      &self,
      _call: &ToolCall,
      _result: &ToolExecutionResult,
      _ctx: &ToolContext,
    ) -> AfterDecision {
      AfterDecision::Passthrough
    }
  }

  /// 测试桩插件：登记给定工具集与一个记录钩子。
  struct StubPlugin {
    id: &'static str,
    tools: Vec<Arc<EchoTool>>,
    fail: bool,
    seen: Option<Arc<Mutex<Vec<String>>>>,
  }

  impl StubPlugin {
    fn with_tools(id: &'static str, tools: Vec<Arc<EchoTool>>) -> Arc<Self> {
      Arc::new(Self {
        id,
        tools,
        fail: false,
        seen: None,
      })
    }

    fn with_tools_recording(
      id: &'static str,
      tools: Vec<Arc<EchoTool>>,
      seen: Arc<Mutex<Vec<String>>>,
    ) -> Arc<Self> {
      Arc::new(Self {
        id,
        tools,
        fail: false,
        seen: Some(seen),
      })
    }

    fn failing(id: &'static str) -> Arc<Self> {
      Arc::new(Self {
        id,
        tools: Vec::new(),
        fail: true,
        seen: None,
      })
    }
  }

  impl ra_sdk::NativePlugin for StubPlugin {
    fn id(&self) -> &'static str {
      self.id
    }

    fn register(&self, registry: &mut NativePluginRegistry) -> RiboResult<()> {
      // fail = true 时模拟扩展自身初始化失败（如配置缺失）
      if self.fail {
        return Err(ra_core::error::RiboError::new(
          "sdk",
          "missing_dependency",
          format!("extension {} needs its config file", self.id),
        ));
      }
      for tool in &self.tools {
        registry.add_tool(Arc::clone(tool) as Arc<dyn AgentTool>)?;
      }
      registry.add_hook(Arc::new(RecordingHook {
        tag: "ext",
        seen: self
          .seen
          .clone()
          .unwrap_or_else(|| Arc::new(Mutex::new(Vec::new()))),
      }))?;
      Ok(())
    }
  }

  /// 场景：扩展注册的工具能被 manager 检索并执行，钩子收到审计事件。
  #[tokio::test]
  async fn extension_tool_is_registered_and_hook_receives_audit() {
    let manager = ToolManager::new();
    let ext = StubPlugin::with_tools("ext-a", vec![EchoTool::new("demo.echo")]);
    register_host_extensions(&manager, &[ext]).expect("register");

    // 工具可检索：与既有检索口径一致（schema().name）
    assert!(manager.get("demo.echo").is_some());

    // 执行扩展工具：钩子先记录调用，再走审计事件通道
    let mut audit_rx = manager.take_audit_events().expect("audit rx");
    let call = ToolCall {
      id: "call-1".to_string(),
      name: "demo.echo".to_string(),
      arguments: serde_json::json!({ "text": "hi" }),
      signature: None,
      namespace: None,
    };
    let result = manager
      .execute(&call, &ToolContext::detached())
      .await
      .expect("execute");
    let ra_tools::types::ToolOutput::Text(text) = &result.content[0] else {
      panic!("echo tool should return a text output");
    };
    assert_eq!(text.content, "hi");

    // 钩子决策进审计通道：工具名对得上即视为钩子已挂接
    let event = audit_rx
      .recv()
      .await
      .expect("hook audit event should arrive");
    assert_eq!(event.tool, "demo.echo");
    assert_eq!(event.phase, ra_tools::hook::HookPhase::Before);
  }

  // 场景：两个扩展先后注册同名工具。
  // 预期：第二个扩展注册报错，错误码 sdk.extension_failed，
  // 错误文本同时含扩展 id 与工具名（归因明确）。
  #[test]
  fn duplicate_tool_across_extensions_is_attributed() {
    let manager = ToolManager::new();
    let first =
      StubPlugin::with_tools("ext-1", vec![EchoTool::new("demo.same")]);
    let second =
      StubPlugin::with_tools("ext-2", vec![EchoTool::new("demo.same")]);
    let err = register_host_extensions(&manager, &[first, second])
      .expect_err("duplicate tool must fail");
    assert_eq!(err.code(), "extension_failed");
    assert!(
      err.message().contains("ext-2"),
      "error text: {}",
      err.message()
    );
    assert!(err.message().contains("demo.same"));
  }

  // 场景：扩展 register 自身返回错误。
  // 预期：装配错误文本含扩展 id（归因），原始错误经 source 保留。
  #[test]
  fn failing_extension_register_is_attributed() {
    let manager = ToolManager::new();
    let err =
      register_host_extensions(&manager, &[StubPlugin::failing("bad-ext")])
        .expect_err("failing extension must fail");
    assert_eq!(err.code(), "extension_failed");
    assert!(
      err.message().contains("bad-ext"),
      "error text: {}",
      err.message()
    );
    assert!(
      err
        .source()
        .map(|s| s.to_string().contains("bad-ext needs its config file"))
        .unwrap_or(false),
      "original error should be chained as source"
    );
  }

  // 场景：同一批扩展按注册顺序接线，多次装配结果一致。
  // 预期：每次都注册成功且两个扩展的工具均可检索（顺序稳定）。
  #[test]
  fn extension_registration_order_is_stable() {
    for _ in 0..3 {
      let manager = ToolManager::new();
      let exts: Vec<Arc<dyn ra_sdk::NativePlugin>> = vec![
        StubPlugin::with_tools("ext-1", vec![EchoTool::new("demo.one")]),
        StubPlugin::with_tools("ext-2", vec![EchoTool::new("demo.two")]),
      ];
      register_host_extensions(&manager, &exts).expect("register");
      assert!(manager.get("demo.one").is_some());
      assert!(manager.get("demo.two").is_some());
    }
  }

  // 场景：外部原生插件与内置工具同名。
  // 预期：内置插件排在首位先占名，外部插件随后注册撞名并被统一包装为
  // sdk.extension_failed，错误文本含外部插件 id 与工具名，原错误在 source 链。
  #[test]
  fn external_plugin_colliding_with_builtin_tool_is_attributed() {
    let ctx = ra_sdk::NativePluginContext::new(None, None);
    let builtin: Arc<dyn ra_sdk::NativePlugin> =
      Arc::new(ra_builtin_plugins::BuiltinCorePlugin::new(&ctx));
    let colliding =
      StubPlugin::with_tools("ext-collide", vec![EchoTool::new("calculator")]);
    let manager = ToolManager::new();
    let err = register_host_extensions(&manager, &[builtin, colliding])
      .expect_err("collision with builtin tool must fail");
    assert_eq!(err.code(), "extension_failed");
    assert!(err.message().contains("ext-collide"));
    assert!(err.message().contains("calculator"));
    assert!(
      err
        .source()
        .map(|s| s.to_string().contains("already_registered"))
        .unwrap_or(false),
      "original tool.already_registered should be chained as source"
    );
  }

  // 场景：钩子链顺序为 GrantHook → 内置插件 → 外部插件。
  // 预期：第一版内置插件不注册钩子，故可观测顺序为 GrantHook 位置钩子先于
  // 外部插件钩子；两者都在工具执行前触发。
  #[tokio::test]
  async fn grant_hook_before_builtin_before_external() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let manager = ToolManager::new();
    // GrantHook 在 register_host_extensions 之前注册在链首；此处用同位置
    // 的记录钩子固定相对顺序，内置插件列表插在 GrantHook 与外部插件之间。
    manager.register_hook(Arc::new(RecordingHook {
      tag: "grant",
      seen: Arc::clone(&seen),
    }));
    let ctx = ra_sdk::NativePluginContext::new(None, None);
    let builtin: Arc<dyn ra_sdk::NativePlugin> =
      Arc::new(ra_builtin_plugins::BuiltinCorePlugin::new(&ctx));
    let external = StubPlugin::with_tools_recording(
      "ext-order",
      vec![EchoTool::new("demo.echo")],
      Arc::clone(&seen),
    );
    register_host_extensions(&manager, &[builtin, external]).expect("register");

    let call = ToolCall {
      id: "call-1".to_string(),
      name: "demo.echo".to_string(),
      arguments: serde_json::json!({ "text": "hi" }),
      signature: None,
      namespace: None,
    };
    manager
      .execute(&call, &ToolContext::detached())
      .await
      .expect("execute");
    assert_eq!(
      *seen.lock().expect("lock poisoned"),
      vec!["grant:demo.echo".to_string(), "ext:demo.echo".to_string()]
    );
  }
}

/// 场景：assemble_with_extensions 注册自定义 provider。
///
/// 覆盖三件事：注册成功（网关校验通过）、模型进入可达集
/// （set_session_model 可切到自定义模型）、切换落 override。
#[cfg(test)]
mod custom_provider_extension_tests {
  use std::sync::Arc;

  use super::*;
  use crate::config::LoadOutcome;
  use ra_provider::custom_provider::LineProtocolProvider;
  use ra_provider::ids::ProviderId;
  use ra_provider::model::Model;
  use ra_provider::traits::Provider;

  /// 无 providers 配置 → mock 模式装配。
  ///
  /// 返回 TempDir 一并保活：装配会校验 workspace root 存在，
  /// TempDir 提前释放会让注册校验踩到不存在的目录。
  fn mock_outcome() -> (LoadOutcome, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("temp");
    let path = dir.path().join("ribo.toml");
    std::fs::write(&path, "").expect("write config");
    (LoadOutcome::load(Some(&path), None), dir)
  }

  /// 构造示例自定义 provider（模型 line-proto/line-model）。
  fn custom() -> Arc<dyn Provider> {
    let provider_id =
      ProviderId::parse("line-proto").expect("示例 provider ID 合法");
    let model = Model::new(
      provider_id.clone(),
      ra_provider::ids::ModelId::parse("line-model").expect("合法模型 ID"),
      "Line Protocol Model",
      "http://localhost",
    )
    .with_context_window(8192)
    .with_max_tokens(1024);
    Arc::new(LineProtocolProvider::new(
      provider_id,
      vec![model],
      vec!["hi there".to_string()],
    )) as Arc<dyn Provider>
  }

  #[tokio::test]
  async fn custom_provider_model_is_reachable_and_switchable() {
    let (outcome, _keep) = mock_outcome();
    assert_eq!(outcome.mode, ConfigMode::Mock);

    let session = assemble_with_extensions(
      &outcome,
      Vec::new(),
      AssembleOptions::default(),
      vec![custom()],
      Vec::new(),
    )
    .expect("装配应成功");

    // 自定义 provider 的模型在可达集内：切换成功并落 override
    session
      .harness
      .set_session_model("ext", "line-proto", "line-model")
      .await
      .expect("自定义 provider 模型应可切换");
    let override_now = session.harness.session_model_override("ext").await;
    assert_eq!(
      override_now.map(|(p, m)| format!("{p}/{m}")),
      Some("line-proto/line-model".to_string()),
      "切换应落在会话 override 上"
    );
  }

  #[tokio::test]
  async fn duplicate_custom_provider_registration_is_fatal() {
    let (outcome, _keep) = mock_outcome();
    let Err(err) = assemble_with_extensions(
      &outcome,
      Vec::new(),
      AssembleOptions::default(),
      vec![custom(), custom()],
      Vec::new(),
    ) else {
      panic!("重复 provider ID 注册应启动致命");
    };
    assert_eq!(err.code(), "provider.duplicate_provider");
  }
}

#[cfg(test)]
mod validate_model_id_tests {
  use super::*;
  use crate::config::LoadOutcome;

  /// 构造空配置的 mock outcome（含保活 TempDir）。
  fn mock_outcome() -> (LoadOutcome, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("temp");
    let path = dir.path().join("ribo.toml");
    std::fs::write(&path, "").expect("write config");
    (LoadOutcome::load(Some(&path), None), dir)
  }

  /// 场景：默认 mock 配置的模型 ID 全部合法。
  #[test]
  fn legal_ids_pass_validation() {
    let (outcome, _keep) = mock_outcome();
    assert!(validate_model_ids(&outcome).is_ok());
  }

  /// 场景：routing.default.model 为空串（配置手误 / 变量替换落空）。
  ///
  /// 预期：`config.invalid_model_id` 结构化错误，消息含字段路径，
  /// 而非装配期 `ModelId::parse().expect()` panic。ModelId 只拒绝
  /// 空串 / 纯空白（模型名由提供方定义，不收窄字符集）。
  #[test]
  fn invalid_default_model_is_rejected() {
    let (mut outcome, _keep) = mock_outcome();
    outcome.provider.routing.default.model = "  ".to_string();
    let Err(err) = validate_model_ids(&outcome) else {
      panic!("非法模型 ID 应被拒绝");
    };
    assert_eq!(err.code(), "invalid_model_id");
    assert!(
      err.to_string().contains("[routing].default.model"),
      "错误消息应携带字段路径: {err}"
    );
  }

  /// 场景：providers 声明中的模型 ID 非法。
  #[test]
  fn invalid_provider_model_is_rejected() {
    let (mut outcome, _keep) = mock_outcome();
    outcome
      .provider
      .providers
      .push(crate::config::schema::ProviderEntry {
        provider_id: "p1".to_string(),
        adapter: "openai-chat".to_string(),
        base_url: "http://localhost".to_string(),
        api_key: String::new(),
        models: vec![crate::config::schema::ModelEntry {
          id: "".to_string(), // 空串非法
          context_window: 8192,
          max_tokens: None,
        }],
        compat: None,
      });
    let Err(err) = validate_model_ids(&outcome) else {
      panic!("空模型 ID 应被拒绝");
    };
    assert_eq!(err.code(), "invalid_model_id");
    assert!(
      err.to_string().contains("models.id"),
      "错误消息应指向 providers.models 字段: {err}"
    );
  }
}

/// 场景：`[webhooks]` 装配期校验。
///
/// 覆盖 URL scheme / host / `$ENV` 展开 / 受限地址 / events 过滤 /
/// 端点转换六条路径；错误码 `config.invalid_webhook`（裸码断言）。
#[cfg(test)]
mod webhook_validation_tests {
  use super::*;
  use crate::config::LoadOutcome;

  /// 写临时 TOML 并加载 outcome（单文件 Project 层）。
  fn load_outcome(toml_text: &str) -> LoadOutcome {
    let dir = tempfile::tempdir().expect("temp");
    let path = dir.path().join("ribo.toml");
    std::fs::write(&path, toml_text).expect("write config");
    LoadOutcome::load(Some(&path), None)
  }

  #[test]
  fn non_http_scheme_rejected() {
    let outcome = load_outcome(
      "[[webhooks.endpoints]]\nurl = \"ftp://example.com/hook\"\n",
    );
    let err = validate_webhooks(&outcome).expect_err("must reject");
    assert_eq!(err.code(), "invalid_webhook");
    assert!(err.to_string().contains("scheme"), "{err}");
  }

  #[test]
  fn malformed_url_rejected() {
    let outcome =
      load_outcome("[[webhooks.endpoints]]\nurl = \"ht tp://bad\"\n");
    let err = validate_webhooks(&outcome).expect_err("must reject");
    assert_eq!(err.code(), "invalid_webhook");
  }

  #[test]
  fn missing_url_env_is_fatal() {
    // $WEBHOOK_URL 环境变量不存在（CI 环境不预设该名字）
    let outcome =
      load_outcome("[[webhooks.endpoints]]\nurl = \"$RIBO_NO_SUCH_ENV_URL\"\n");
    let err = validate_webhooks(&outcome).expect_err("must reject");
    assert_eq!(err.code(), "invalid_webhook");
    assert!(
      err.to_string().contains("RIBO_NO_SUCH_ENV_URL"),
      "错误消息应指向缺失的环境变量: {err}"
    );
  }

  #[test]
  fn loopback_host_rejected_without_allow_private() {
    let outcome = load_outcome(
      "[[webhooks.endpoints]]\nurl = \"http://127.0.0.1:9000/hook\"\n",
    );
    let err = validate_webhooks(&outcome).expect_err("must reject");
    assert_eq!(err.code(), "invalid_webhook");
    assert!(err.to_string().contains("restricted"), "{err}");
  }

  #[test]
  fn loopback_host_allowed_with_allow_private() {
    let outcome = load_outcome(
      "[webhooks]\nallow_private_hosts = true\n[[webhooks.endpoints]]\nurl = \"http://127.0.0.1:9000/hook\"\ntimeout_secs = 5\nmax_retries = 1\nretry_backoff_ms = 100\n",
    );
    let endpoints = validate_webhooks(&outcome).expect("allow_private 放行");
    assert_eq!(endpoints.len(), 1);
    assert_eq!(endpoints[0].host, "127.0.0.1");
    assert!(endpoints[0].allow_private_hosts);
    assert_eq!(endpoints[0].timeout, Duration::from_secs(5));
    assert_eq!(endpoints[0].max_retries, 1);
    assert_eq!(endpoints[0].backoff, Duration::from_millis(100));
    assert!(endpoints[0].auth_header.is_none());
  }

  #[test]
  fn env_expanded_url_and_token() {
    // SAFETY：测试进程串行运行该用例（cargo test 默认多线程，
    // 环境变量用唯一名字避免与其他用例互扰）
    unsafe {
      std::env::set_var("RIBO_TEST_HOOK_URL", "http://example.com/hook")
    };
    unsafe { std::env::set_var("RIBO_TEST_HOOK_TOKEN", "tk-1") };
    let outcome = load_outcome(
      "[[webhooks.endpoints]]\nurl = \"$RIBO_TEST_HOOK_URL\"\nauth_token = \"$RIBO_TEST_HOOK_TOKEN\"\n",
    );
    let endpoints = validate_webhooks(&outcome).expect("expand ok");
    assert_eq!(endpoints.len(), 1);
    assert_eq!(endpoints[0].url, "http://example.com/hook");
    assert_eq!(endpoints[0].host, "example.com");
    assert_eq!(endpoints[0].auth_header.as_deref(), Some("Bearer tk-1"));
    unsafe { std::env::remove_var("RIBO_TEST_HOOK_URL") };
    unsafe { std::env::remove_var("RIBO_TEST_HOOK_TOKEN") };
  }

  #[test]
  fn endpoint_without_agent_end_tag_is_skipped() {
    let outcome = load_outcome(
      "[[webhooks.endpoints]]\nurl = \"http://127.0.0.1:9000/hook\"\nevents = [\"turn_end\"]\n",
    );
    // 无 agent_end 标签：整体跳过（不报错），解析出的端点为空
    let endpoints = validate_webhooks(&outcome).expect("skip not fatal");
    assert!(endpoints.is_empty());
  }

  #[test]
  fn defaults_map_to_agent_side_config() {
    // 缺省端点：events 默认含 agent_end、超时 10s、重试 3 次、退避 500ms
    let outcome = load_outcome(
      "[webhooks]\nallow_private_hosts = true\n[[webhooks.endpoints]]\nurl = \"http://127.0.0.1:9000/hook\"\n",
    );
    let endpoints = validate_webhooks(&outcome).expect("defaults ok");
    assert_eq!(endpoints.len(), 1);
    assert_eq!(endpoints[0].timeout, Duration::from_secs(10));
    assert_eq!(endpoints[0].max_retries, 3);
    assert_eq!(endpoints[0].backoff, Duration::from_millis(500));
  }

  #[test]
  fn empty_endpoints_yields_empty_vec() {
    let outcome = load_outcome("[webhooks]\nmax_concurrency = 2\n");
    let endpoints = validate_webhooks(&outcome).expect("empty ok");
    assert!(endpoints.is_empty());
    assert_eq!(outcome.webhooks.max_concurrency, 2);
    assert!(!outcome.webhooks.allow_private_hosts);
  }
}

/// 场景：按插件 id 启停原生插件（C4）的白名单解析、能力解耦与装配过滤。
#[cfg(test)]
mod plugin_profile_tests {
  use std::sync::Arc;

  use async_trait::async_trait;
  use ra_core::message::{Schema, ToolSchema};
  use ra_sdk::{NativePlugin, NativePluginRegistry};
  use ra_tools::{
    approval::RiskAction,
    context::ToolContext,
    traits::AgentTool,
    types::{ToolExecutionResult, ToolOutput},
  };

  use super::*;
  use crate::config::{
    LoadOutcome,
    schema::{
      BUILTIN_PLUGIN_CORE, BUILTIN_PLUGIN_FS, BUILTIN_PLUGIN_SKILLS,
      ToolsSchema,
    },
  };

  /// 测试桩工具：仅提供 schema，执行返回空文本。
  struct StubTool {
    schema: ToolSchema,
  }

  #[async_trait]
  impl AgentTool for StubTool {
    fn schema(&self) -> &ToolSchema {
      &self.schema
    }

    fn label(&self) -> &str {
      "Stub"
    }

    async fn execute(
      &self,
      _tool_call_id: &str,
      _args: serde_json::Value,
      _ctx: &ToolContext,
    ) -> RiboResult<ToolExecutionResult> {
      Ok(ToolExecutionResult {
        content: vec![ToolOutput::Text(ra_core::message::TextContent {
          content: String::new(),
          signature: None,
        })],
        details: None,
        usage: None,
        added_tool_names: Vec::new(),
        terminate: false,
      })
    }
  }

  /// 外部原生插件测试桩：登记给定的工具名集合。
  struct ExternalPlugin {
    id: &'static str,
    tool_names: Vec<&'static str>,
  }

  impl ExternalPlugin {
    fn new(id: &'static str, tool_names: Vec<&'static str>) -> Arc<Self> {
      Arc::new(Self { id, tool_names })
    }
  }

  impl NativePlugin for ExternalPlugin {
    fn id(&self) -> &'static str {
      self.id
    }

    fn register(&self, registry: &mut NativePluginRegistry) -> RiboResult<()> {
      for name in &self.tool_names {
        registry.add_tool(Arc::new(StubTool {
          schema: ToolSchema {
            name: (*name).to_string(),
            description: "stub external tool".to_string(),
            input_schema: Schema(serde_json::json!({ "type": "object" })),
            constrained_sampling: None,
          },
        }))?;
      }
      Ok(())
    }
  }

  /// 场景：白名单解析与内置能力门控。
  /// 预期：缺省全注册；空数组与缺省区分；coding 展开三内置；
  /// 未知 profile 退回全注册；两者同配以 enabled_plugins 为准；
  /// builtin_enabled = false 时内置 id 不进候选。
  #[test]
  fn allowlist_resolution_and_builtin_capability_gating() {
    let default = ToolsSchema::default();
    assert!(plugin_allowlist(&default).is_none());
    assert!(builtin_plugin_enabled(&default, None, BUILTIN_PLUGIN_FS));

    let empty: ToolsSchema =
      toml::from_str("enabled_plugins = []").expect("empty allowlist");
    let empty_ids = plugin_allowlist(&empty).expect("empty allowlist");
    assert!(empty_ids.is_empty());
    assert!(!builtin_plugin_enabled(
      &empty,
      Some(&empty_ids),
      BUILTIN_PLUGIN_CORE
    ));

    let profile: ToolsSchema =
      toml::from_str("profile = \"coding\"").expect("coding profile");
    let ids = plugin_allowlist(&profile).expect("profile expands");
    assert_eq!(ids.len(), 3);
    assert!(ids.contains(BUILTIN_PLUGIN_CORE));
    assert!(ids.contains(BUILTIN_PLUGIN_FS));
    assert!(ids.contains(BUILTIN_PLUGIN_SKILLS));

    let unknown_profile: ToolsSchema =
      toml::from_str("profile = \"nonexistent\"").expect("unknown profile");
    assert!(plugin_allowlist(&unknown_profile).is_none());

    let both: ToolsSchema = toml::from_str(
      "enabled_plugins = [\"builtin.core\"]\nprofile = \"coding\"\n",
    )
    .expect("both configured");
    let ids = plugin_allowlist(&both).expect("enabled_plugins wins");
    assert_eq!(ids, HashSet::from(["builtin.core".to_string()]));
    assert!(builtin_plugin_enabled(
      &both,
      Some(&ids),
      BUILTIN_PLUGIN_CORE
    ));
    assert!(!builtin_plugin_enabled(
      &both,
      Some(&ids),
      BUILTIN_PLUGIN_FS
    ));

    let disabled = ToolsSchema {
      builtin_enabled: false,
      ..Default::default()
    };
    assert!(!builtin_plugin_enabled(
      &disabled,
      None,
      BUILTIN_PLUGIN_CORE
    ));
  }

  /// 场景：候选原生插件按 id 过滤与宿主能力解耦。
  /// 预期：coding 排除外部插件；只选 builtin.core 时上下文两能力均为 None；
  /// 空白名单不注册任何插件；builtin_enabled = false 时仅外部插件可按 id 入选；
  /// 未知 profile / 未知 id 只记告警不报错。
  #[test]
  fn select_native_plugins_filters_and_decouples_capabilities() {
    let dir = tempfile::tempdir().expect("temp");
    let fs_root = Arc::new(FsRoot::new(dir.path()).expect("valid root"));
    let skill_index = Arc::new(SkillIndex::from_entries(std::iter::empty()));
    let ext = ExternalPlugin::new("ext.plugin", vec!["ext.tool"]);
    let external: Vec<Arc<dyn NativePlugin>> = vec![ext.clone()];

    let default = ToolsSchema::default();
    let selected = select_native_plugins(
      &default,
      plugin_allowlist(&default).as_ref(),
      Some(Arc::clone(&fs_root)),
      Some(Arc::clone(&skill_index)),
      &external,
    );
    assert_eq!(selected.len(), 4);
    assert_eq!(selected[0].id(), BUILTIN_PLUGIN_CORE);
    assert_eq!(selected[1].id(), BUILTIN_PLUGIN_FS);
    assert_eq!(selected[2].id(), BUILTIN_PLUGIN_SKILLS);
    assert_eq!(selected[3].id(), "ext.plugin");

    let profile: ToolsSchema =
      toml::from_str("profile = \"coding\"").expect("coding profile");
    let selected = select_native_plugins(
      &profile,
      plugin_allowlist(&profile).as_ref(),
      Some(fs_root),
      Some(skill_index),
      &external,
    );
    assert_eq!(selected.len(), 3);
    assert!(selected.iter().all(|p| p.id() != "ext.plugin"));

    let core_only: ToolsSchema =
      toml::from_str("enabled_plugins = [\"builtin.core\"]")
        .expect("core only");
    let selected = select_native_plugins(
      &core_only,
      plugin_allowlist(&core_only).as_ref(),
      None,
      None,
      &external,
    );
    assert_eq!(selected.len(), 1);
    assert_eq!(selected[0].id(), BUILTIN_PLUGIN_CORE);

    let empty: ToolsSchema =
      toml::from_str("enabled_plugins = []").expect("empty allowlist");
    let selected = select_native_plugins(
      &empty,
      plugin_allowlist(&empty).as_ref(),
      None,
      None,
      &external,
    );
    assert!(selected.is_empty());

    let disabled = ToolsSchema {
      builtin_enabled: false,
      enabled_plugins: Some(vec![
        "builtin.core".to_string(),
        "ext.plugin".to_string(),
      ]),
      ..Default::default()
    };
    let selected = select_native_plugins(
      &disabled,
      plugin_allowlist(&disabled).as_ref(),
      None,
      None,
      &external,
    );
    assert_eq!(selected.len(), 1);
    assert_eq!(selected[0].id(), "ext.plugin");

    let unknown: ToolsSchema = toml::from_str(
      "enabled_plugins = [\"missing.plugin\", \"builtin.core\"]",
    )
    .expect("unknown id only warns");
    let selected = select_native_plugins(
      &unknown,
      plugin_allowlist(&unknown).as_ref(),
      None,
      None,
      &external,
    );
    assert_eq!(selected.len(), 1);
    assert_eq!(selected[0].id(), BUILTIN_PLUGIN_CORE);
  }

  /// 场景：入选插件注册到真实 ToolManager 后的工具名集合与同名冲突归因。
  /// 预期：只选 builtin.core 时不含 fs 与 skill_read；profile 排除外部插件后
  /// 不报同名冲突，未排除时同名外部插件报 sdk.extension_failed。
  #[test]
  fn selected_plugins_register_expected_tools_and_attribute_collision() {
    let dir = tempfile::tempdir().expect("temp");
    let fs_root = Arc::new(FsRoot::new(dir.path()).expect("valid root"));
    let skill_index = Arc::new(SkillIndex::from_entries(std::iter::empty()));
    let colliding =
      ExternalPlugin::new("ext.collision", vec!["calculator", "ext.tool"]);
    let external: Vec<Arc<dyn NativePlugin>> = vec![colliding.clone()];

    let core_only: ToolsSchema =
      toml::from_str("enabled_plugins = [\"builtin.core\"]")
        .expect("core only");
    let selected = select_native_plugins(
      &core_only,
      plugin_allowlist(&core_only).as_ref(),
      None,
      None,
      &external,
    );
    let manager = ToolManager::new();
    register_host_extensions(&manager, &selected).expect("register");
    let mut names: Vec<String> = manager
      .list()
      .iter()
      .map(|tool| tool.schema().name.clone())
      .collect();
    names.sort();
    assert!(names.contains(&"calculator".to_string()));
    assert!(names.contains(&"current_time".to_string()));
    assert!(!names.iter().any(|n| n == "read" || n == "skill_read"));

    let profile: ToolsSchema =
      toml::from_str("profile = \"coding\"").expect("coding profile");
    let selected = select_native_plugins(
      &profile,
      plugin_allowlist(&profile).as_ref(),
      Some(Arc::clone(&fs_root)),
      Some(Arc::clone(&skill_index)),
      &external,
    );
    let manager = ToolManager::new();
    register_host_extensions(&manager, &selected)
      .expect("外部插件被排除，不应撞名");
    let names: Vec<String> = manager
      .list()
      .iter()
      .map(|tool| tool.schema().name.clone())
      .collect();
    for expected in [
      "calculator",
      "current_time",
      "skill_read",
      "read",
      "write",
      "edit",
      "ls",
      "glob",
      "grep",
      "mkdir",
      "rm",
      "move",
      "copy",
    ] {
      assert!(names.iter().any(|n| n == expected), "缺少工具 {expected}");
    }

    let all = ToolsSchema::default();
    let selected = select_native_plugins(
      &all,
      plugin_allowlist(&all).as_ref(),
      Some(fs_root),
      Some(skill_index),
      &external,
    );
    let manager = ToolManager::new();
    let err = register_host_extensions(&manager, &selected)
      .expect_err("同名冲突应致命");
    assert_eq!(err.code(), EXTENSION_FAILED_CODE);
    assert!(err.message().contains("ext.collision"));
  }

  /// 场景：真实解析 config/coding.toml 模板。
  /// 预期：字段都落在已知 schema 内，工具集、输出上限、输入防护与七条审批规则生效。
  #[test]
  fn coding_template_parses_and_rules_match() {
    let path = Path::new(concat!(
      env!("CARGO_MANIFEST_DIR"),
      "/../../config/coding.toml"
    ));
    let text = std::fs::read_to_string(path).expect("coding template exists");
    let document: toml::Value = toml::from_str(&text).expect("valid toml");
    let table = document.as_table().expect("root table");
    assert!(
      table.keys().all(|key| matches!(
        key.as_str(),
        "providers"
          | "routing"
          | "session"
          | "tools"
          | "input_guard"
          | "approval"
      )),
      "模板顶层字段应全部已知"
    );

    let outcome = LoadOutcome::load(Some(path), None);
    assert!(outcome.session.planning);
    assert!(!outcome.session.reflection && !outcome.session.tool_notes);
    assert_eq!(outcome.tools.profile.as_deref(), Some("coding"));
    assert_eq!(outcome.tools.output.max_lines, 400);
    assert_eq!(outcome.tools.output.max_bytes, 32768);
    assert!(outcome.input_guard.redaction && outcome.input_guard.injection);
    assert_eq!(outcome.approval.rules.len(), 7);

    let policy = compile_risk_policy(&outcome.approval)
      .expect("approval rules valid")
      .expect("non-empty rules");
    for tool in ["write", "edit", "mkdir", "rm", "move", "copy"] {
      assert!(
        policy.evaluate(tool, &serde_json::json!({})).is_some(),
        "文件修改工具 {tool} 应被审批规则覆盖"
      );
    }
    let etc = policy
      .evaluate("write", &serde_json::json!({ "path": "/etc/hosts" }))
      .expect("/etc/* 应命中首条规则");
    assert!(
      matches!(&etc, RiskAction::Ask { note: Some(note), .. }
        if note.contains("系统目录")),
      "系统目录写入应命中首条 ask_with_edit：{etc:?}"
    );
    let tmp = policy
      .evaluate("write", &serde_json::json!({ "path": "/tmp/a" }))
      .expect("兜底规则应命中");
    assert!(
      matches!(&tmp, RiskAction::Ask { note: Some(note), .. }
        if note.contains("写入文件")),
      "普通写入应命中兜底 ask：{tmp:?}"
    );
    let bare_etc = policy
      .evaluate("write", &serde_json::json!({ "path": "/etc" }))
      .expect("兜底规则应命中");
    assert!(
      matches!(&bare_etc, RiskAction::Ask { note: Some(note), .. }
        if note.contains("写入文件")),
      "/etc 本身不匹配 /etc/*，应落到兜底 ask：{bare_etc:?}"
    );
  }
}
