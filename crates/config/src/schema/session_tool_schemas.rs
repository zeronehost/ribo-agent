use super::*;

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
/// 实际值），注入命中只记日志（不拒绝、不追加系统提示文本——追加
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
