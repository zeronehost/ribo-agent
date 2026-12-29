//! 分层配置 schema：每层独立、层间零交叉，聚合层负责拼接与校验
//! 默认模型为 `[routing].default` 二元组。

use std::{collections::HashMap, path::PathBuf};

use serde::Deserialize;

/// budget 层：按会话 / 模型限额熔断，0 = 不限额。
///
/// 单独成层（而非塞进 `[session]`）：预算是独立策略维度，后续可加维度
/// 而不牵动会话配置。缺省全 0 与旧配置行为一致。
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(default)]
pub struct BudgetSchema {
  /// 会话累计 token 上限；0 = 不限额。
  pub session_max_tokens: i64,
  /// 会话累计费用上限（美元）；0 = 不限额。
  pub session_max_cost: f64,
  /// 单模型累计 token 上限；0 = 不限额。
  pub model_max_tokens: i64,
}

impl Default for BudgetSchema {
  fn default() -> Self {
    Self {
      session_max_tokens: 0,
      session_max_cost: 0.0,
      model_max_tokens: 0,
    }
  }
}

/// server 层：HTTP 服务模式的绑定地址、token → 用户映射与公网防护上限。
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(default)]
pub struct ServerSchema {
  /// 监听地址（默认 `127.0.0.1:8080`）。
  pub bind: String,
  /// token → 用户标识；空表时 `serve` 拒绝启动。
  pub tokens: HashMap<String, String>,
  /// SSE 客户端断开时是否取消进行中的回合（默认 `true`）。
  /// 置 `false` 后回合跑完为止，适合「发起后关连接、稍后读历史」。
  pub cancel_on_disconnect: bool,
  /// 全局每分钟最大请求数（不配置 = 不限；公网部署建议设置）。
  /// 超限返回 429 与 `server.rate_limited`，带 `Retry-After` 头。
  pub rate_limit_per_minute: Option<u32>,
  /// 并发 SSE 连接上限（不配置 = 不限；公网部署建议设置）。
  /// 占满后新连接返回 429 与 `server.sse_limit`。
  pub max_sse_connections: Option<usize>,
}

impl Default for ServerSchema {
  fn default() -> Self {
    Self {
      bind: "127.0.0.1:8080".to_string(),
      tokens: HashMap::new(),
      cancel_on_disconnect: true,
      rate_limit_per_minute: None,
      max_sse_connections: None,
    }
  }
}

/// `[webhooks]` 层：终态事件 Webhook 投递配置（默认空列表 = 不投递）。
///
/// 独立成段而非挂 `[server]`：Webhook 不只在 serve 模式用，CLI 单次
/// 运行同样投递。URL / token 的 `$ENV` 展开与地址范围校验在装配期完成
///（`config.invalid_webhook` fail-fast），本层只收原始值。
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(default)]
pub struct WebhooksSchema {
  /// 投递端点列表。
  pub endpoints: Vec<WebhookEndpointSchema>,
  /// 投递并发上限（进程级，所有端点共享）；0 视为 1。
  pub max_concurrency: usize,
  /// 是否允许内网 / 回环 / 链路本地目标，默认 `false`（公网部署保持
  /// `false` 防 SSRF；本地与内网 CI 显式开启）。开启后装配期与投递前
  /// 的地址复验均跳过。
  pub allow_private_hosts: bool,
}

impl Default for WebhooksSchema {
  fn default() -> Self {
    Self {
      endpoints: Vec::new(),
      max_concurrency: 4,
      allow_private_hosts: false,
    }
  }
}

/// `[[webhooks.endpoints]]` 单条目。
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(default)]
pub struct WebhookEndpointSchema {
  /// 目标 URL；支持 `$ENV_NAME` 占位（装配期展开，未设置即启动报错）。
  pub url: String,
  /// 触发投递的事件标签；第一版只支持 `agent_end`，其他值忽略并记
  /// debug。空列表视为默认 `["agent_end"]`。
  pub events: Vec<String>,
  /// Bearer token；支持 `$ENV_NAME` 引用，投递时作为
  /// `Authorization: Bearer <token>` 发出，不落日志。第一版只做静态
  /// bearer，不做 HMAC 签名（跨信任域投递需求另排）。
  pub auth_token: Option<String>,
  /// 单次请求超时秒数。
  pub timeout_secs: u64,
  /// 最大重试次数（不含首次）；仅网络错误与 5xx 重试，4xx 不重试。
  pub max_retries: u32,
  /// 重试基础退避毫秒（指数退避 + 抖动，封顶 30s）。
  pub retry_backoff_ms: u64,
}

impl Default for WebhookEndpointSchema {
  fn default() -> Self {
    Self {
      url: String::new(),
      events: vec!["agent_end".to_string()],
      auth_token: None,
      timeout_secs: 10,
      max_retries: 3,
      retry_backoff_ms: 500,
    }
  }
}

/// global 层：全局域开关、目录与日志根选择。
///
/// `enabled` 默认 `true`，但全局目录不存在时自动禁用（非致命，不主动创建），
/// 控制全局配置层、凭证与代码信任闸门；`logs_to_global` 默认 `false`，
/// 独立控制运行日志是否写全局目录，不影响信任闸门。
/// `dir` 由 `--global-dir` 覆盖；未设置时用平台默认配置目录 + `/ribo`。
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(default)]
pub struct GlobalSchema {
  /// 是否启用全局域（默认 `true`；目录不存在时仍会自动禁用）。
  pub enabled: bool,
  /// 全局域目录；`None` 表示走平台默认配置目录。
  pub dir: Option<PathBuf>,
  /// 日志是否写全局域目录（默认 `false` → `<harness.root>/.ribo/logs`）。
  /// 与 `enabled` 独立：关闭全局域仍可显式开启全局日志，反之亦然。
  pub logs_to_global: bool,
}

impl Default for GlobalSchema {
  fn default() -> Self {
    Self {
      enabled: true,
      dir: None,
      logs_to_global: false,
    }
  }
}

/// provider 层：默认模型为 `[routing].default` 二元组，
/// `[[providers]]` 条目经 `models` 数组声明多模型。
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ProviderSchema {
  /// 提供方列表。
  pub providers: Vec<ProviderEntry>,
  /// routing 段（默认二元组 + 降级规则）。
  pub routing: RoutingSchema,
}

impl Default for ProviderSchema {
  /// 默认 = mock 模式：无 provider、default 指向 mock 通道。
  fn default() -> Self {
    Self {
      providers: Vec::new(),
      routing: RoutingSchema::default(),
    }
  }
}

/// 默认模型二元组。
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct RoutingRef {
  /// 提供方 ID。
  pub provider: String,
  /// 模型 ID。
  pub model: String,
}

/// `[[providers]]` 单条目（通道声明：base_url / api_key / adapter）。
#[derive(Debug, Clone, Deserialize)]
pub struct ProviderEntry {
  /// 提供方 ID（用于注册与路由引用）。
  pub provider_id: String,
  /// 适配器类型：`openai-chat` | `openai-responses` | `anthropic`。
  pub adapter: String,
  /// 基础端点（适配器自动拼接路径）。
  pub base_url: String,
  /// 支持 `$ENV_NAME` 占位（解析期读取环境变量）。
  /// 缺省为空串：Global 来源从 auth.toml 补、Project 必须显式。
  #[serde(default)]
  pub api_key: String,
  /// 该通道可用的模型清单（必填非空）：声明顺序 = same_provider
  /// 隐式备选序；第一个为该通道默认模型。
  pub models: Vec<ModelEntry>,
  /// per-provider 兼容开关。`None` 表示配置整体缺省
  ///（doctor 用来给「未显式声明」提示）；装配期按
  /// `unwrap_or_default()` 取现行为默认值，旧配置零变化。
  #[serde(default)]
  pub compat: Option<CompatSchema>,
}

/// `[providers.compat]` 兼容开关声明。
///
/// 字段名解析与 per-adapter 合法性校验在装配期完成
///（`config.invalid_compat`），schema 层只收原始值——TOML 解析期
/// 报错会让 provider 整条被静默跳过，排错成本高于启动即报。
///
/// `Default` 手写而非派生：缺省值必须与 serde `default = ...` 一致
///（布尔开关缺省 `true`，派生 Default 会给出 `false`）。
#[derive(Debug, Clone, Deserialize)]
pub struct CompatSchema {
  /// 流式请求是否下发 `stream_options.include_usage`，默认 `true`。
  #[serde(default = "default_true")]
  pub supports_usage_in_streaming: bool,
  /// 输出上限字段名：`auto`（默认）| `max_tokens` |
  /// `max_completion_tokens` | `max_output_tokens` | `none`。
  #[serde(default)]
  pub max_tokens_field: String,
  /// 结构化输出是否下发 strict 语义，默认 `true`。
  #[serde(default = "default_true")]
  pub supports_strict_mode: bool,
  /// 请求侧 prompt caching 开关，默认 `false`。开启后 Anthropic
  /// adapter 在 system content block 的 text block 上附 `cache_control`
  ///（ephemeral，5 分钟档）；OpenAI 系 adapter 无对应能力，静默跳过。
  /// 放 compat 段而非独立 `[providers.cache]` 的理由：缓存是 provider
  /// 能力兼容项，与本段既有开关语义一致，不为此新建配置段。
  #[serde(default)]
  pub prompt_cache: bool,
}

impl Default for CompatSchema {
  fn default() -> Self {
    Self {
      supports_usage_in_streaming: true,
      max_tokens_field: String::new(),
      supports_strict_mode: true,
      prompt_cache: false,
    }
  }
}

/// serde 缺省 true（compat 布尔开关的默认值语义）。
fn default_true() -> bool {
  true
}

/// 单模型声明：窗口随模型走。
#[derive(Debug, Clone, Deserialize)]
pub struct ModelEntry {
  /// 真实模型 ID：同时作为网关模型 ID 与请求线 `model` 字段。
  pub id: String,
  /// 模型上下文窗口（token）：状态行 ctx 占比分母与压缩阈值共用。
  #[serde(default = "default_context_window")]
  pub context_window: u32,
  /// 单次生成的最大输出 token 数；缺省 `None` 表示沿用提供方默认。
  /// 显式配置后会下发到请求体，并作为硬预算门禁的输出预留。
  #[serde(default)]
  pub max_tokens: Option<u64>,
}

/// `context_window` 缺省值（与装配历史基线一致）。
fn default_context_window() -> u32 {
  8192
}

/// 带来源标记的 provider 声明（内部类型）。
///
/// `pub(crate)` 当前足够（只在 `ra-config` 内部使用）；若未来需跨
/// crate 暴露（如插件系统需知道 provider 来源），再升为 `pub`。
#[derive(Debug, Clone)]
pub(crate) struct ProviderWithOrigin {
  /// provider 声明本体。
  pub entry: ProviderEntry,
  /// 来源域（Global / Project）。
  pub origin: crate::origin::ConfigOrigin,
}

/// 从 TOML 表解析 `[[providers]]` 数组（新增辅助函数）。
///
/// 单条解析失败的条目静默跳过（与 `load_layer` 的局部降级语义一致）；
/// `providers` 键缺失或非数组时返回空列表。
pub(crate) fn providers_from_table(table: &toml::Table) -> Vec<ProviderEntry> {
  let Some(array) = table.get("providers").and_then(|v| v.as_array()) else {
    return Vec::new();
  };
  array
    .iter()
    .filter_map(|v| v.clone().try_into().ok())
    .collect()
}

/// routing 段：默认二元组 + 统一降级规则列表。
#[derive(Debug, Clone, Deserialize)]
pub struct RoutingSchema {
  /// 默认模型二元组：`(provider, model)` 必须存在于 providers 的
  /// models 中（装配期校验）。
  pub default: RoutingRef,
  /// 降级规则列表：按声明顺序，首条 `match` 命中生效。
  #[serde(default)]
  pub fallback: Vec<FallbackRuleSchema>,
}

impl Default for RoutingSchema {
  /// 默认 = mock 通道（ProviderSchema::default 的 mock 模式配套）。
  fn default() -> Self {
    Self {
      default: RoutingRef {
        provider: "mock".to_string(),
        model: "mock-model".to_string(),
      },
      fallback: Vec::new(),
    }
  }
}

/// `[[routing.fallback]]` 单条规则：`match` → `targets`。
#[derive(Debug, Clone, Deserialize)]
pub struct FallbackRuleSchema {
  /// 匹配条件（TOML 键 `match`；Rust 保留字用 rename）。
  #[serde(rename = "match")]
  pub match_rule: FallbackMatchSchema,
  /// 有序目标列表（必填；缺失 serde 失败、空数组装配期拒绝）。
  pub targets: Vec<FallbackTargetSchema>,
}

/// 规则匹配条件两形态：`{ provider, model }` 精确 / `{ provider }` 通配。
#[derive(Debug, Clone, Deserialize)]
pub struct FallbackMatchSchema {
  /// 匹配的提供方 ID。
  pub provider: String,
  /// 匹配的模型 ID；`None` = provider 级通配。
  #[serde(default)]
  pub model: Option<String>,
}

/// 目标两形态（untagged）：
/// `{ provider, model }` 显式二元组 / `{ provider }` 两级解析（同名→目标默认）。
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum FallbackTargetSchema {
  /// 显式二元组（跨命名体系精确降级）。
  Model {
    /// 目标 provider id。
    provider: String,
    /// 目标模型名。
    model: String,
  },
  /// 仅指定通道（同名 → 目标默认）。
  Provider {
    /// 目标 provider id。
    provider: String,
  },
}

/// retry 层：仅暴露三个常用字段，`RetryPolicy` 其余字段取 Default。
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct RetrySchema {
  /// 最大重试次数（不含首次请求）。
  pub max_retries: u32,
  /// 首次重试基础退避（毫秒）。
  pub initial_backoff_ms: u64,
  /// 抖动比例。
  pub jitter_ratio: f64,
}

impl Default for RetrySchema {
  fn default() -> Self {
    Self {
      max_retries: ra_core::defaults::RETRY_MAX_RETRIES,
      initial_backoff_ms: ra_core::defaults::RETRY_INITIAL_BACKOFF_MS,
      jitter_ratio: ra_core::defaults::RETRY_JITTER_RATIO,
    }
  }
}

/// compression 层：字段与 `ra_harness::CompactionConfig` 一一对应。
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct CompressionSchema {
  /// 是否启用压缩。
  pub enabled: bool,
  /// 触发比例。
  pub trigger_ratio: f64,
  /// recent 保留预算占可用输入预算的比例（默认 0.25）。
  pub keep_recent_ratio: f64,
  /// 摘要模型；None 时使用当前主模型摘要。
  pub summarizer_model: Option<String>,
  /// 摘要最大字符数。
  pub max_summary_chars: usize,
  /// 滞回比率（默认 1.10）：估算需达到上次触发的该倍数才重算。
  pub hysteresis_ratio: f64,
  /// 两次有效压缩动作之间的最小判定间隔（默认 2）：冷却期复用摘要、不调用 LLM。
  pub cooldown_checks: u32,
  /// 是否启用增量压缩（默认 true）；关闭则每次全量摘要。
  pub enable_incremental: bool,
  /// 每 N 次增量后强制全量重建（默认 8，范围 `[1,32]`；1 = 每次全量）。
  pub incremental_rebuild_every: u32,
  /// 摘要输入 token 上限（默认 0 = 自动取 `min(模型窗口 70%, 可用输入预算)`）。
  pub max_summary_input_tokens: usize,
  /// 摘要链路总截止时间（秒，默认 120，范围 `[5, 600]`）。
  pub summary_timeout_secs: u64,
}

impl Default for CompressionSchema {
  fn default() -> Self {
    Self {
      enabled: false,
      trigger_ratio: 0.75,
      keep_recent_ratio: 0.25,
      summarizer_model: None,
      max_summary_chars: 2048,
      hysteresis_ratio: 1.10,
      cooldown_checks: 2,
      enable_incremental: true,
      incremental_rebuild_every: 8,
      max_summary_input_tokens: 0,
      summary_timeout_secs: 120,
    }
  }
}

/// session 层：REPL 会话行为。
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct SessionSchema {
  /// 初始会话键（`/sessions <名称>` 切换基准）。
  pub default_key: String,
  /// 单回合最大迭代轮数（一轮 = 一次助手响应 + 其工具批）。
  /// 超限返回 `agent.max_iterations`；已产出消息保留在转录供续跑。
  /// 默认 150，与 `LoopConfig::DEFAULT_MAX_ITERATIONS` 对齐。
  pub max_iterations: usize,
  /// 逐轮落盘的未落盘字节阈值；0 表示禁用该维度。
  /// 默认与 `CheckpointPolicy::DEFAULT_MAX_BYTES` 对齐（关闭字节触发），
  /// 避免两处常量漂移。
  pub checkpoint_max_bytes: usize,
  /// 逐轮落盘的轮次阈值；0 表示禁用该维度。
  /// 默认与 `CheckpointPolicy::DEFAULT_MAX_TURNS` 对齐（每轮落盘）。
  pub checkpoint_max_turns: usize,
  /// 按需规划开关；默认 `false`。
  /// 开启后向模型注册 `plan` 工具（`goal` + 非空 `steps`），由模型按任务
  /// 自行决定是否规划；不再每回合强制多一次 LLM 调用。同时启用 A1 进度注入，
  /// 与 `reflection` 同开时启用 A2 失败重规划。
  pub planning: bool,
  /// 失败触发的反思阶段开关；默认 `false`。
  /// 连续 3 个失败工具批次或剩余轮数不足 10 且本回合已有失败批次时，
  /// 在下一轮 LLM 调用前插入一次结构化反思；预算不足或调用失败自动降级。
  pub reflection: bool,
  /// 本会话工具失败经验注入开关；默认 `false`。
  /// 记录脱敏后的失败摘要并在请求上下文末尾追加临时经验段，
  /// 不进转录、不落盘、不跨会话。
  pub tool_notes: bool,
}

impl Default for SessionSchema {
  fn default() -> Self {
    Self {
      default_key: "default".to_string(),
      max_iterations: ra_core::defaults::MAX_ITERATIONS,
      checkpoint_max_bytes: ra_core::defaults::CHECKPOINT_MAX_BYTES,
      checkpoint_max_turns: ra_core::defaults::CHECKPOINT_MAX_TURNS,
      planning: false,
      reflection: false,
      tool_notes: false,
    }
  }
}

/// 内置原生插件 id：`builtin.core`。
pub const BUILTIN_PLUGIN_CORE: &str = "builtin.core";
/// 内置原生插件 id：`builtin.fs`。
pub const BUILTIN_PLUGIN_FS: &str = "builtin.fs";
/// 内置原生插件 id：`builtin.skills`。
pub const BUILTIN_PLUGIN_SKILLS: &str = "builtin.skills";

/// 预置命名工具集 profile：名称 → 原生插件 id 列表。
pub const PLUGIN_PROFILES: &[(&str, &[&str])] = &[(
  "coding",
  &[
    BUILTIN_PLUGIN_CORE,
    BUILTIN_PLUGIN_FS,
    BUILTIN_PLUGIN_SKILLS,
  ],
)];

/// 按名称查找预置 profile 的插件 id 列表。
pub fn plugin_profile_ids(name: &str) -> Option<&'static [&'static str]> {
  PLUGIN_PROFILES
    .iter()
    .find(|(profile, _)| *profile == name)
    .map(|(_, ids)| *ids)
}

/// tools 层。
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ToolsSchema {
  /// 是否注册内置原生插件（`builtin.core` / `builtin.fs` / `builtin.skills`）。
  pub builtin_enabled: bool,
  /// 按插件 id 启停全部原生插件（内置三插件 + 外部原生插件）。
  /// 缺省为全部注册；空列表表示不注册任何原生插件；与 `profile` 同配时本项优先。
  pub enabled_plugins: Option<Vec<String>>,
  /// 命名工具集 profile，展开为一组插件 id；与 `enabled_plugins` 二选一。
  pub profile: Option<String>,
  /// 工具输出进入模型上下文前的统一截断配置（`[tools.output]`）。
  pub output: ToolOutputLimitsSchema,
}

/// `[tools.output]`：工具输出统一截断层的配置。
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ToolOutputLimitsSchema {
  /// 单个文本块最多保留的行数，0 = 不按行限制。
  pub max_lines: usize,
  /// 单个文本块最多保留的字节数，0 = 不按字节限制。
  pub max_bytes: usize,
  /// 截断方向：`head`（保留开头）或 `tail`（保留结尾）。
  pub strategy: String,
  /// 按工具名精确覆盖的上限；未命中的工具用上面三个字段。
  pub per_tool: HashMap<String, ToolOutputSchema>,
}

/// `[tools.output.per_tool.<name>]`：单个工具的截断配置。
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ToolOutputSchema {
  /// 输出行数上限（0 = 不按行截断）。
  pub max_lines: usize,
  /// 输出字节上限（0 = 不按字节截断）。
  pub max_bytes: usize,
  /// 截断保留策略（`head` / `tail`）。
  pub strategy: String,
}

impl Default for ToolOutputLimitsSchema {
  fn default() -> Self {
    Self {
      max_lines: 1000,
      max_bytes: 256 * 1024,
      strategy: "head".to_string(),
      per_tool: HashMap::new(),
    }
  }
}

impl Default for ToolOutputSchema {
  fn default() -> Self {
    Self {
      max_lines: 1000,
      max_bytes: 256 * 1024,
      strategy: "head".to_string(),
    }
  }
}

impl Default for ToolsSchema {
  fn default() -> Self {
    Self {
      builtin_enabled: true,
      enabled_plugins: None,
      profile: None,
      output: ToolOutputLimitsSchema::default(),
    }
  }
}

/// `fs` 层：项目外只读挂载点（取代资源域）。
///
/// 仅全局 settings.toml 声明；名字 → 绝对路径。项目配置无权声明
/// （项目内路径本就可读，项目外路径的暴露决定权只属用户）。
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct FsMountsSchema {
  /// 挂载名 → 绝对路径（校验见 `assemble.rs::validate_fs_mounts`）。
  pub mounts: std::collections::HashMap<String, PathBuf>,
}

/// `[input_guard]`：输入侧防护——消息进模型上下文前的敏感字段脱敏
/// 与注入模式检测。
///
/// 默认全开：脱敏只作用于上下文展示副本（不写回转录、不改工具参数
/// 执行真值），注入命中只记日志（不拒绝、不追加系统提示文本——追加
/// 会破坏 system 段 prompt caching）。关闭即回到无防护的旧行为。
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(default)]
pub struct InputGuardSchema {
  /// 是否对结构化 JSON 展示值做敏感字段脱敏（按键名匹配）。
  pub redaction: bool,
  /// 是否做注入模式检测（命中标记 + 日志，不拒绝输入）。
  pub injection: bool,
}

impl Default for InputGuardSchema {
  fn default() -> Self {
    Self {
      redaction: true,
      injection: true,
    }
  }
}

/// 记忆提取器类型：规则提取或模型提取。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MemoryExtractorSchema {
  /// 规则提取器：只认显式偏好 / 身份句式，无模型调用。
  Rule,
  /// 模型提取器：调用主模型做结构化提取，产生额外 token 成本。
  Llm,
}

/// memory 层：长期记忆。
///
/// 默认全部关闭 / 与 `MemoryConfig::default()` 对齐——注入改变模型输入，
/// 属高影响行为，必须显式开启。
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct MemorySchema {
  /// 是否启用长期记忆（投影 + 系统提示注入）。
  pub enabled: bool,
  /// 每次注入的最大记忆条数。
  pub max_items: usize,
  /// 注入段的最大字符数。
  pub max_chars: usize,
  /// 命中分数下限。
  pub min_score: f32,
  /// 提取器类型。非法取值由配置解析层降级为 `rule` 并告警。
  pub extractor: MemoryExtractorSchema,
}

impl Default for MemorySchema {
  fn default() -> Self {
    Self {
      enabled: false,
      max_items: 5,
      max_chars: 1024,
      min_score: 0.3,
      extractor: MemoryExtractorSchema::Rule,
    }
  }
}

/// `[approval]`：人工审批（HITL）风险策略层。
///
/// 规则按声明顺序求值、命中即停；缺省整段为空（无规则 = 不干预），
/// 装配层据此不注入链尾策略，老配置零行为变化。
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(default)]
pub struct ApprovalSchema {
  /// 审批等待超时秒数，到期 fail-closed 拒绝。
  pub timeout_secs: u64,
  /// 同一请求改参校验失败上限，超限 fail-closed 拒绝。
  pub max_edit_retries: usize,
  /// 风险策略规则（按声明顺序求值）。
  pub rules: Vec<ApprovalRuleSchema>,
}

impl Default for ApprovalSchema {
  fn default() -> Self {
    Self {
      timeout_secs: 120,
      max_edit_retries: 3,
      rules: Vec::new(),
    }
  }
}

/// `[[approval.rules]]`：单条风险策略规则。
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct ApprovalRuleSchema {
  /// 工具名（精确匹配，必填）。
  pub tool: String,
  /// 参数谓词：顶层键 → 值模式（`*` 全段 / `前缀*` 前缀 / 精确）。
  #[serde(default)]
  pub params: HashMap<String, String>,
  /// 动作：`allow` / `deny` / `ask` / `ask_with_edit`。
  pub action: String,
  /// 改参预填建议（仅 `ask_with_edit` 有意义；缺省时该动作退化为
  /// `ask`，装配层输出警告）。
  #[serde(default)]
  pub edit_suggestion: Option<HashMap<String, String>>,
  /// 策略说明（deny 理由与审批卡片展示）。
  #[serde(default)]
  pub note: Option<String>,
}

/// harness 层：存储与技能目录（不含 compaction）。
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct HarnessLayerSchema {
  /// 工作空间根目录（会话存储、日志、技能扫描与内置工具沙箱的统一
  /// 基准；默认 `.`（进程 cwd）；`--root` 参数可覆盖）。
  pub root: PathBuf,
  /// 环境段注入开关（默认 true，与 `ContextConfig::default()` 对齐）。
  pub include_environment: bool,
}

impl Default for HarnessLayerSchema {
  fn default() -> Self {
    Self {
      root: PathBuf::from("."),
      include_environment: true,
    }
  }
}

/// plugins 层：WASM 插件装配声明。
///
/// 层间零交叉纪律：本层只描述「加载什么文件、授予什么能力」，与
/// `ra_plugins::acl::PluginAcl` 的运行时转换在装配层（assemble）完成；
/// 能力语义保持一致——ACL 由宿主注入，不信任 guest 自述。
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct PluginsSchema {
  /// 是否启用插件装配（默认 false：不扫描、不加载，现有配置与 TUI
  /// 测试零行为变化；也未触碰 `PluginRuntime` 的 wasmtime 初始化）。
  pub enabled: bool,
  /// 显式插件清单（相对 harness.root 解析），可逐插件声明 ACL 与 config。
  pub entries: Vec<PluginEntrySchema>,
  /// 来源校验策略（签名校验）：生产须 `require_signature = true`
  /// 并提供非空公钥白名单；默认关闭，保持既有配置零行为变化。
  pub verify: PluginVerifySchema,
}

impl Default for PluginsSchema {
  /// 默认 = 关闭。
  fn default() -> Self {
    Self {
      enabled: false,
      entries: Vec::new(),
      verify: PluginVerifySchema::default(),
    }
  }
}

/// 校验 fs 挂载名 / 域 id 是否匹配 `^[a-z][a-z0-9_]{0,31}$`（纯 std，无需 regex 依赖）。
/// 资源域已移除，本函数由 `[fs.mounts]` 挂载名校验复用。
pub fn is_valid_domain_id(id: &str) -> bool {
  let mut chars = id.chars();
  if !chars.next().is_some_and(|c| c.is_ascii_lowercase()) {
    return false;
  }
  let tail: Vec<char> = chars.collect();
  tail.len() <= 31
    && tail
      .iter()
      .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '_')
}

/// `[plugins.verify]` 来源校验配置。
#[derive(Debug, Clone, Default, Deserialize)]
pub struct PluginVerifySchema {
  /// 是否强制每条插件声明提供有效 Ed25519 签名与权威清单。
  pub require_signature: bool,
}

/// `[[plugins.entries]]` 显式清单单条目。
#[derive(Debug, Clone, Deserialize)]
pub struct PluginEntrySchema {
  /// wasm 模块文件路径（相对 harness.root 解析；绝对路径与含 `..`
  /// 逃逸组件的取值在装配期直接拒绝——与 fs 工具同一沙箱纪律）。
  pub path: PathBuf,
  /// 注入插件的 config（经 args 信封在每次 `execute` 生效）。
  pub config: Option<serde_json::Value>,
  /// 权威清单文件（可选）：相对 harness.root 的
  /// manifest.json（与 guest ABI 同构）。提供时宿主以其为信任源，
  /// guest `list_tools()` 自述与之不符即拒绝加载；缺省维持采信自述的
  /// 语义（开发 / CI 模式）。
  pub manifest: Option<PathBuf>,
  /// 侧载签名块（provenance.json，相对 harness.root）：含签名者 ID、
  /// Ed25519 签名与 wasm 摘要；仅在 `manifest` 存在时有意义。生产策略下
  /// 缺签名块即启动致命。
  pub provenance: Option<PathBuf>,
  /// 本插件被授予的能力声明（映射为 `PluginAcl`；默认全关）。
  #[serde(default)]
  pub acl: PluginAclSchema,
}

/// 插件能力声明（schema 层镜像 `ra_plugins::acl::PluginAcl` 的可配置子集）。
#[derive(Debug, Clone, Default, Deserialize)]
pub struct PluginAclSchema {
  /// 允许调用 `log` host function。
  pub log: bool,
  /// 允许调用 `storage_get` / `storage_put` host function。
  pub storage: bool,
  /// 允许调用 `http_proxy` host function（须同时提供非空 `http_hosts`）。
  pub http: bool,
  /// http 出站域名白名单（大小写不敏感；仅 `http = true` 时生效）。
  pub http_hosts: Vec<String>,
  /// 线性内存覆写（字节；只能收紧进程默认 32MB，放大被 min 掉）。
  pub memory_limit_bytes: Option<usize>,
  /// 单插件 storage 总配额覆写（字节；只能收紧进程默认 1MB）。
  pub storage_quota_bytes: Option<usize>,
  /// 单工具执行超时上限覆写（毫秒；只能收紧，与进程 60s ceiling 取 min）。
  pub timeout_ceiling_ms: Option<u64>,
}

/// 适配器类型白名单。
pub const ADAPTER_TYPES: [&str; 3] =
  ["openai-chat", "openai-responses", "anthropic"];

/// 单条 provider 校验：返回是否可注册，问题写入 warnings。
///
/// 1. 五字段非空；2. adapter 白名单；3. 占位值检测（整体回退由调用方处理）；
/// 4. `$ENV` 密钥展开（未设置 → 跳过该 provider）。
pub fn validate_provider_entry(
  entry: &ProviderEntry,
  warnings: &mut Vec<String>,
) -> bool {
  if entry.provider_id.trim().is_empty()
    || entry.adapter.trim().is_empty()
    || entry.base_url.trim().is_empty()
    || entry.api_key.trim().is_empty()
  {
    warnings.push(format!("provider entry incomplete: {}", entry.provider_id));
    return false;
  }
  // models 必填非空且各 id 非空（空通道无意义）
  if entry.models.is_empty() {
    warnings.push(format!("provider models empty: {}", entry.provider_id));
    return false;
  }
  if entry.models.iter().any(|m| m.id.trim().is_empty()) {
    warnings.push(format!(
      "provider models contain empty id: {}",
      entry.provider_id
    ));
    return false;
  }
  let mut seen = std::collections::HashSet::new();
  if !entry.models.iter().all(|m| seen.insert(m.id.as_str())) {
    warnings.push(format!(
      "provider models duplicate id: {}",
      entry.provider_id
    ));
    return false;
  }
  if !ADAPTER_TYPES.contains(&entry.adapter.as_str()) {
    warnings.push(format!(
      "unsupported adapter type: {} ({})",
      entry.adapter, entry.provider_id
    ));
    return false;
  }
  // 占位值检测：整体回退 mock 的标记（调用方识别后统一处理）。
  if entry.api_key.starts_with("your-")
    || entry.base_url.contains("example.com")
  {
    warnings.push(format!(
      "placeholder config detected for {}",
      entry.provider_id
    ));
    return false;
  }
  true
}

/// 展开 `$ENV` 密钥占位；未设置 → false（跳过该 provider）。
pub fn expand_api_key(
  entry: &mut ProviderEntry,
  warnings: &mut Vec<String>,
) -> bool {
  let Some(env_name) = entry.api_key.strip_prefix('$') else {
    return true; // 非占位：直接使用
  };
  match std::env::var(env_name) {
    Ok(key) if !key.trim().is_empty() => {
      entry.api_key = key;
      true
    }
    _ => {
      warnings.push(format!(
        "api key env not set, provider skipped: {}",
        entry.provider_id
      ));
      false
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  /// 场景：`[plugins]` 条目与 `[fs.mounts]` 只读挂载点共存解析。
  #[test]
  fn plugins_and_fs_mounts_coexist() {
    let text = r#"
[plugins]
enabled = true
[[plugins.entries]]
path = "foo.wasm"
[fs.mounts]
datasets = "/mnt/datasets"
refs = "/opt/refs"
"#;
    let table: toml::Table = toml::from_str(text).expect("valid TOML");
    let parsed: PluginsSchema = table["plugins"]
      .clone()
      .try_into()
      .expect("plugins table is valid");
    let mounts: FsMountsSchema =
      table["fs"].clone().try_into().expect("fs table is valid");
    assert!(parsed.enabled);
    assert_eq!(parsed.entries.len(), 1);
    assert_eq!(mounts.mounts.len(), 2);
    assert_eq!(
      mounts.mounts["datasets"],
      std::path::PathBuf::from("/mnt/datasets")
    );
  }

  /// 场景：`[memory]` 层解析与缺省关闭。
  #[test]
  fn memory_layer_parses_with_defaults() {
    // 缺省：全部默认、关闭
    let table: toml::Table = toml::from_str("").expect("valid TOML");
    let memory: MemorySchema = if let Some(v) = table.get("memory") {
      v.clone().try_into().expect("memory table is valid")
    } else {
      MemorySchema::default()
    };
    assert!(!memory.enabled);
    assert_eq!(memory.max_items, 5);
    assert_eq!(memory.max_chars, 1024);
    assert!((memory.min_score - 0.3).abs() < f32::EPSILON);
    assert_eq!(memory.extractor, MemoryExtractorSchema::Rule);

    // 显式开启 + 自定义参数
    let table: toml::Table = toml::from_str(
      r#"
[memory]
enabled = true
max_items = 8
max_chars = 2048
min_score = 0.5
extractor = "llm"
"#,
    )
    .expect("valid TOML");
    let memory: MemorySchema = table["memory"]
      .clone()
      .try_into()
      .expect("memory table is valid");
    assert!(memory.enabled);
    assert_eq!(memory.max_items, 8);
    assert_eq!(memory.max_chars, 2048);
    assert!((memory.min_score - 0.5).abs() < f32::EPSILON);
    assert_eq!(memory.extractor, MemoryExtractorSchema::Llm);
  }

  /// 场景：`[approval]` 层解析与缺省空规则。
  #[test]
  fn approval_layer_parses_with_defaults() {
    // 缺省：120s / 3 次 / 无规则
    let table: toml::Table = toml::from_str("").expect("valid TOML");
    let approval: ApprovalSchema = if let Some(v) = table.get("approval") {
      v.clone().try_into().expect("approval table is valid")
    } else {
      ApprovalSchema::default()
    };
    assert_eq!(approval.timeout_secs, 120);
    assert_eq!(approval.max_edit_retries, 3);
    assert!(approval.rules.is_empty());

    // 显式规则：ask_with_edit 携带建议；deny 携带说明
    let table: toml::Table = toml::from_str(
      r#"
[approval]
timeout_secs = 60
max_edit_retries = 5

[[approval.rules]]
tool = "fs.write"
params = { path = "/etc/*" }
action = "ask_with_edit"
edit_suggestion = { path = "/tmp/out" }
note = "系统目录写入需人工确认"

[[approval.rules]]
tool = "fs.rm"
action = "deny"
"#,
    )
    .expect("valid TOML");
    let approval: ApprovalSchema = table["approval"]
      .clone()
      .try_into()
      .expect("approval table is valid");
    assert_eq!(approval.timeout_secs, 60);
    assert_eq!(approval.max_edit_retries, 5);
    assert_eq!(approval.rules.len(), 2);
    assert_eq!(approval.rules[0].tool, "fs.write");
    assert_eq!(approval.rules[0].action, "ask_with_edit");
    assert_eq!(
      approval.rules[0]
        .edit_suggestion
        .as_ref()
        .expect("suggestion")["path"],
      "/tmp/out"
    );
    assert_eq!(
      approval.rules[0].note.as_deref(),
      Some("系统目录写入需人工确认")
    );
    assert_eq!(approval.rules[1].action, "deny");
    assert!(approval.rules[1].edit_suggestion.is_none());
    assert!(approval.rules[1].params.is_empty());
  }

  /// 场景：域 id 正则 `^[a-z][a-z0-9_]{0,31}$`。
  #[test]
  fn domain_id_regex_is_enforced() {
    assert!(is_valid_domain_id("dataset"));
    assert!(is_valid_domain_id("a"));
    assert!(is_valid_domain_id("company_plugins2"));
    assert!(is_valid_domain_id(&"a".repeat(32)));
    assert!(!is_valid_domain_id(""));
    assert!(!is_valid_domain_id("Dataset"));
    assert!(!is_valid_domain_id("_dataset"));
    assert!(!is_valid_domain_id("data-set"));
    assert!(!is_valid_domain_id(&"a".repeat(33)));
  }

  /// 场景：`[[providers.models]]` 解析与 `context_window` 缺省值。
  ///
  /// 预期：显式值落位；未配置时取 8192（历史演示基线）；多模型按
  /// 声明序排列。
  #[test]
  fn context_window_parses_with_default() {
    let table: toml::Table = r#"
[[providers]]
provider_id = "p"
adapter = "openai-chat"
base_url = "https://real"
api_key = "k"

[[providers.models]]
id = "m1"
context_window = 131072

[[providers.models]]
id = "m2"

[[providers]]
provider_id = "q"
adapter = "openai-chat"
base_url = "https://real"
api_key = "k"

[[providers.models]]
id = "m"
"#
    .parse()
    .expect("parse");
    let providers = providers_from_table(&table);
    assert_eq!(providers[0].models[0].context_window, 131072);
    assert_eq!(providers[0].models[1].context_window, 8192);
    assert_eq!(providers[1].models[0].id, "m");
  }

  /// 场景：占位值与 `$ENV` 展开识别。
  ///
  /// 预期：占位（your-*/example.com）命中检测；`$VAR` 设置成功展开、
  /// 未设置跳过 provider。
  #[test]
  fn placeholder_and_env_expansion_are_detected() {
    let mut warnings = Vec::new();
    let mut entry = ProviderEntry {
      provider_id: "p".into(),
      adapter: "openai-chat".into(),
      base_url: "https://api.example.com".into(),
      api_key: "k".into(),
      models: vec![ModelEntry {
        id: "m".into(),
        context_window: 8192,
        max_tokens: None,
      }],
      compat: None,
    };
    // 占位 base_url
    assert!(!validate_provider_entry(&entry, &mut warnings));
    assert!(warnings[0].contains("placeholder config detected"));

    // 占位 api_key 前缀
    entry.base_url = "https://real-endpoint".into();
    entry.api_key = "your-key".into();
    assert!(!validate_provider_entry(&entry, &mut warnings));

    // $ENV 设置 → 展开（edition 2024 下 set_var 为 unsafe；测试进程
    // 单线程执行本测试且键名唯一，无并发读环境变量风险）
    #[allow(unsafe_code)]
    unsafe {
      std::env::set_var("RIBO_CLI_TEST_KEY", "sk-test");
    }
    entry.api_key = "$RIBO_CLI_TEST_KEY".into();
    assert!(expand_api_key(&mut entry, &mut warnings));
    assert_eq!(entry.api_key, "sk-test");

    // $ENV 未设置 → 跳过
    entry.api_key = "$RIBO_CLI_TEST_MISSING".into();
    assert!(!expand_api_key(&mut entry, &mut warnings));
    assert!(warnings.iter().any(|w| w.contains("api key env not set")));
    #[allow(unsafe_code)]
    unsafe {
      std::env::remove_var("RIBO_CLI_TEST_KEY");
    }
  }

  /// 场景：`SessionSchema` 的两个 checkpoint 阈值默认与 `CheckpointPolicy`
  /// 常量一致，防止两处数字漂移导致缺省行为与未接线前不同。
  #[test]
  fn default_session_schema_matches_checkpoint_policy() {
    let session = SessionSchema::default();
    assert_eq!(
      session.checkpoint_max_bytes,
      ra_core::defaults::CHECKPOINT_MAX_BYTES
    );
    assert_eq!(
      session.checkpoint_max_turns,
      ra_core::defaults::CHECKPOINT_MAX_TURNS
    );
  }

  /// 场景：只含旧三个字段的 `[session]` 配置仍能解析，两个新字段取默认值。
  #[test]
  fn legacy_config_gains_checkpoint_defaults() {
    let session: SessionSchema = toml::from_str(
      r#"
default_key = "default"
max_iterations = 150
"#,
    )
    .expect("legacy session config is valid");
    assert_eq!(session.max_iterations, 150);
    assert_eq!(
      session.checkpoint_max_bytes,
      ra_core::defaults::CHECKPOINT_MAX_BYTES
    );
    assert_eq!(
      session.checkpoint_max_turns,
      ra_core::defaults::CHECKPOINT_MAX_TURNS
    );
  }

  /// 场景：旧 `[tools]` 配置缺 output 子段时，截断配置取默认值。
  #[test]
  fn legacy_tools_config_gains_output_defaults() {
    let tools: ToolsSchema =
      toml::from_str("builtin_enabled = true\n").expect("legacy tools config");
    assert!(tools.builtin_enabled);
    assert_eq!(tools.output.max_lines, 1000);
    assert_eq!(tools.output.max_bytes, 256 * 1024);
    assert_eq!(tools.output.strategy, "head");
    assert!(tools.output.per_tool.is_empty());
  }

  /// 场景：`[tools.output]` 与 per_tool 显式配置原样加载。
  #[test]
  fn tools_output_config_is_loaded() {
    let tools: ToolsSchema = toml::from_str(
      r#"
builtin_enabled = true
[output]
max_lines = 50
max_bytes = 1024
strategy = "tail"
[output.per_tool.verbose]
max_lines = 10
max_bytes = 512
strategy = "head"
"#,
    )
    .expect("tools output config");
    assert_eq!(tools.output.max_lines, 50);
    assert_eq!(tools.output.max_bytes, 1024);
    assert_eq!(tools.output.strategy, "tail");
    let verbose = tools
      .output
      .per_tool
      .get("verbose")
      .expect("per-tool entry");
    assert_eq!(verbose.max_lines, 10);
    assert_eq!(verbose.strategy, "head");
  }

  /// 场景：显式阈值（含 0）在 schema 层原样保留，0→usize::MAX 的映射只在装配层做。
  #[test]
  fn explicit_thresholds_are_loaded() {
    let session: SessionSchema = toml::from_str(
      r#"
max_iterations = 200
checkpoint_max_bytes = 0
checkpoint_max_turns = 7
"#,
    )
    .expect("explicit thresholds are valid");
    assert_eq!(session.max_iterations, 200);
    assert_eq!(session.checkpoint_max_bytes, 0);
    assert_eq!(session.checkpoint_max_turns, 7);
  }

  /// 场景：`[budget]` 段缺省时全 0（不限额），显式值原样加载。
  /// 预期：空表 → Default 与 serde 默认值一致；显式三值逐项生效。
  #[test]
  fn budget_defaults_and_explicit_values() {
    let empty: BudgetSchema = toml::from_str("").expect("空 budget 合法");
    assert_eq!(empty, BudgetSchema::default());
    assert!(empty.session_max_tokens == 0 && empty.session_max_cost == 0.0);

    let explicit: BudgetSchema = toml::from_str(
      r#"
session_max_tokens = 500000
session_max_cost = 10.5
model_max_tokens = 300000
"#,
    )
    .expect("explicit budget is valid");
    assert_eq!(explicit.session_max_tokens, 500000);
    assert_eq!(explicit.session_max_cost, 10.5);
    assert_eq!(explicit.model_max_tokens, 300000);
  }

  /// 场景：推理增强两开关默认关闭，可在 `[session]` 段独立开启。
  /// 预期：默认值全 false；显式配置逐项生效，不受其他开关影响。
  #[test]
  fn session_reasoning_flags_default_off_and_parse_independently() {
    let default = SessionSchema::default();
    assert!(!default.planning && !default.reflection && !default.tool_notes);

    let explicit: SessionSchema = toml::from_str(
      r#"
planning = true
reflection = true
tool_notes = false
"#,
    )
    .expect("session reasoning flags are valid");
    assert!(explicit.planning && explicit.reflection && !explicit.tool_notes);
  }

  /// 场景：`[tools]` 的 enabled_plugins / profile 七种输入解析与 profile 展开。
  /// 预期：缺省均为 None，空数组与缺省区分，两者同配原样保留由装配层裁决。
  #[test]
  fn tools_plugin_selection_inputs_are_loaded() {
    use super::{
      BUILTIN_PLUGIN_CORE, BUILTIN_PLUGIN_FS, BUILTIN_PLUGIN_SKILLS,
      plugin_profile_ids,
    };

    let default = ToolsSchema::default();
    assert!(default.enabled_plugins.is_none());
    assert!(default.profile.is_none());

    let builtins: ToolsSchema = toml::from_str(
      r#"enabled_plugins = ["builtin.core", "builtin.fs", "builtin.skills"]"#,
    )
    .expect("builtin id list");
    assert_eq!(
      builtins.enabled_plugins.as_deref(),
      Some(
        &[
          BUILTIN_PLUGIN_CORE.to_string(),
          BUILTIN_PLUGIN_FS.to_string(),
          BUILTIN_PLUGIN_SKILLS.to_string()
        ][..]
      )
    );

    let external: ToolsSchema = toml::from_str(
      r#"enabled_plugins = ["builtin.core", "my.native.plugin"]"#,
    )
    .expect("external plugin id");
    assert_eq!(external.enabled_plugins.as_ref().map(Vec::len), Some(2));

    let unknown_id: ToolsSchema =
      toml::from_str(r#"enabled_plugins = ["no.such.plugin"]"#)
        .expect("unknown id parsed in schema");
    assert_eq!(
      unknown_id.enabled_plugins.as_deref(),
      Some(&["no.such.plugin".to_string()][..])
    );

    let unknown_profile: ToolsSchema =
      toml::from_str(r#"profile = "not-a-profile""#)
        .expect("unknown profile parsed in schema");
    assert_eq!(unknown_profile.profile.as_deref(), Some("not-a-profile"));

    let empty: ToolsSchema =
      toml::from_str("enabled_plugins = []").expect("empty allowlist");
    assert!(empty.enabled_plugins.as_ref().is_some_and(Vec::is_empty));

    let both: ToolsSchema = toml::from_str(
      r#"
enabled_plugins = ["builtin.core"]
profile = "coding"
"#,
    )
    .expect("both configured");
    assert_eq!(both.enabled_plugins.as_ref().map(Vec::len), Some(1));
    assert_eq!(both.profile.as_deref(), Some("coding"));

    assert_eq!(
      plugin_profile_ids("coding"),
      Some(
        &[
          BUILTIN_PLUGIN_CORE,
          BUILTIN_PLUGIN_FS,
          BUILTIN_PLUGIN_SKILLS
        ][..]
      )
    );
    assert_eq!(plugin_profile_ids("unknown"), None);
  }
}
