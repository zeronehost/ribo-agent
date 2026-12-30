use super::*;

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
pub(crate) fn default_true() -> bool {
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
pub(crate) fn default_context_window() -> u32 {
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
