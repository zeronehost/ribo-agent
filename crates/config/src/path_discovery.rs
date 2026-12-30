use super::*;

/// 默认配置文件名：`--config` 未指定时自动探测。
pub const DEFAULT_CONFIG_FILE: &str = "ribo.toml";

/// 解析本次启动实际生效的配置文件路径（显式 --config 缺失报错）。
///
/// - **显式指定** `--config <PATH>`：必须存在且是普通文件，否则
///   `Err(config.config_file_missing)`——不再静默降级；
/// - **未指定**：从 cwd 向上探测 `ribo.toml`（`.git` 处停止），命中即采用；
///   否则返回 `Ok(None)`，由 [`LoadOutcome::load`] 走全默认 mock（开发）或
///   release 下由致命错误拦截。
///
/// `ribo` 与 `ribo-tui` 共用此函数，保证两个入口的探测规则一致。
pub fn resolve_config_path(
  specified: Option<&Path>,
) -> ra_core::error::RiboResult<Option<PathBuf>> {
  resolve_with_default(specified, Path::new(DEFAULT_CONFIG_FILE))
}

/// 可注入默认路径的纯逻辑：单测无需改动进程工作目录。
pub(crate) fn resolve_with_default(
  specified: Option<&Path>,
  default: &Path,
) -> ra_core::error::RiboResult<Option<PathBuf>> {
  match specified {
    Some(path) => {
      if !path.is_file() {
        return Err(ra_core::error::RiboError::new(
          "config",
          "config_file_missing",
          format!("config file not found or not a file: {}", path.display()),
        ));
      }
      Ok(Some(path.to_path_buf()))
    }
    None => Ok(find_config_upwards(default)),
  }
}

/// 从 cwd 向上探测配置文件：命中第一个即返回；`.git` 所在目录参与探测
/// 且遇到即停；无 git 仓库探到文件系统根；无命中返回 None（回退 cwd）。
pub(crate) fn find_config_upwards(default: &Path) -> Option<PathBuf> {
  let cwd = std::env::current_dir().ok()?;
  find_config_upwards_from(&cwd, default)
}

/// 可注入起点的纯逻辑（单测无需改动进程工作目录）。
pub(crate) fn find_config_upwards_from(
  start: &Path,
  default: &Path,
) -> Option<PathBuf> {
  let mut dir = start.to_path_buf();
  loop {
    let candidate = dir.join(default);
    if candidate.is_file() {
      return Some(candidate);
    }
    if dir.join(".git").exists() {
      return None;
    }
    if !dir.pop() {
      return None;
    }
  }
}

/// 全局域：跨项目共享的用户级配置根。
///
/// 目录发现遵循"`--global-dir` > 平台默认配置目录 + `/ribo`"，目录不存在
/// 时域禁用（非致命，不主动创建、不报错）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlobalDomain {
  /// 全局域根目录（已由发现逻辑确认为存在的目录）。
  pub root: PathBuf,
}

impl GlobalDomain {
  /// 默认目录名：平台配置目录之下的子目录。
  pub const DIR_NAME: &'static str = "ribo";
  /// 全局默认配置文件名。
  pub const SETTINGS_FILE: &'static str = "settings.toml";

  /// 发现全局域：`cli_dir` > `dirs::config_dir()/ribo`；目录不存在返回 `None`。
  ///
  /// `enabled == false` 时直接禁用（对应 `[global] enabled`）。本函数**不做
  /// 任何创建目录的 IO**，仅检查存在性与目录类型。
  pub fn discover(cli_dir: Option<&Path>, enabled: bool) -> Option<Self> {
    if !enabled {
      return None;
    }
    let root = match cli_dir {
      Some(dir) => dir.to_path_buf(),
      None => dirs::config_dir()?.join(Self::DIR_NAME),
    };
    if root.is_dir() {
      tracing::info!(global_root = %root.display(), "global domain discovered");
      Some(Self { root })
    } else {
      None
    }
  }

  /// 全局默认配置文件路径（`root/settings.toml`）。
  pub fn settings_path(&self) -> PathBuf {
    self.root.join(Self::SETTINGS_FILE)
  }
}

/// 配置模式（启动横幅显式展示）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigMode {
  /// 真实 provider 模式。
  Real,
  /// mock 模式（无配置/占位/校验失败兜底）。
  Mock,
}

/// 日志根选择：与全局域/代码信任闸门（`code_trust`）解耦的独立开关。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum LogRootChoice {
  /// 默认：项目内部目录 `<harness.root>/.ribo/`（logging 层拼 `logs/`）。
  #[default]
  ProjectRibo,
  /// 全局目录（`--global-dir` > `[global].dir` > 平台默认配置目录 + `/ribo`）。
  Global(PathBuf),
}

/// 装配输入：六层 schema + 模式与降级原因。
#[derive(Debug, Clone)]
pub struct LoadOutcome {
  /// provider 层：模型路由与 compat 开关。
  pub provider: ProviderSchema,
  /// retry 层：请求重试与降级规则。
  pub retry: RetrySchema,
  /// compression 层：上下文压缩参数。
  pub compression: CompressionSchema,
  /// session 层：会话与 checkpoint 策略。
  pub session: SessionSchema,
  /// budget 层：预算限额与熔断（默认全 0 = 不限额）。
  pub budget: BudgetSchema,
  /// tools 层：内置工具开关与输出截断配置。
  pub tools: ToolsSchema,
  /// plugins 层：wasm 插件开关与加载选项。
  pub plugins: PluginsSchema,
  /// harness 层：工作区根与指令加载配置。
  pub harness: HarnessLayerSchema,
  /// memory 层：长期记忆（默认关闭）。
  pub memory: MemorySchema,
  /// approval 层：人工审批（HITL）风险策略规则（缺省无规则 = 不干预）。
  pub approval: ApprovalSchema,
  /// input_guard 层：输入侧脱敏与注入检测开关（默认全开）。
  pub input_guard: InputGuardSchema,
  /// server 层：HTTP 服务模式的绑定地址与 token 映射。
  pub server: ServerSchema,
  /// webhooks 层：终态事件 Webhook 投递端点（默认空 = 不投递）。
  pub webhooks: WebhooksSchema,
  /// 运行模式。
  pub mode: ConfigMode,
  /// 局部降级与回退原因（启动横幅逐条展示）。
  pub warnings: Vec<String>,
  /// 字段级来源标记：`--show-origin` / `--explain` 的数据源。
  /// 零配置时为空（所有字段隐含来源为 `default`）。
  pub origins: ConfigOrigins,
  /// 代码信任判定上下文。`None` = 无 Global 域 / 兼容入口，
  /// 装配层退化为「自动加载」的旧语义（回滚开关）。
  pub code_trust: Option<CodeTrustContext>,
  /// fs 只读挂载点（取代资源域；仅全局 settings.toml 声明）。
  pub fs_mounts: FsMountsSchema,
  /// 日志根选择（由项目 `[global].logs_to_global` 独立控制，默认项目 `.ribo/`）。
  pub log_root_choice: LogRootChoice,
  /// release 构建下的致命配置错误：main 入口须检查并退出。
  /// debug 构建恒为 None（保留 mock 降级）。
  pub fatal_error: Option<ra_core::error::RiboError>,
}

/// 单层反序列化：损坏 → warning + 保留默认（局部降级）。
pub(crate) fn load_layer<T: DeserializeOwned + Default>(
  table: Option<&toml::Table>,
  key: &str,
  warnings: &mut Vec<String>,
) -> T {
  let Some(value) = table.and_then(|t| t.get(key)) else {
    return T::default();
  };
  match value.clone().try_into() {
    Ok(layer) => layer,
    Err(err) => {
      warnings.push(format!("{key} layer parse failed: {err}"));
      T::default()
    }
  }
}

/// 检测 `[compression]` 层的废弃配置键并记警告。
///
/// serde 会静默忽略未知的旧字段名，用户可能以为旧配置仍然生效；
/// 此处在原始合并表上显式检测并提示迁移目标。仅作用于 compression
/// 层，不对其他层的同名键误报。
pub(crate) fn warn_deprecated_compression_keys(
  table: Option<&toml::Table>,
  warnings: &mut Vec<String>,
) {
  const DEPRECATED: &[(&str, &str)] = &[
    ("keep_recent_turns", "keep_recent_ratio"),
    ("cooldown_turns", "cooldown_checks"),
  ];
  let Some(sub) = table
    .and_then(|t| t.get("compression"))
    .and_then(|v| v.as_table())
  else {
    return;
  };
  for (old, new) in DEPRECATED {
    if sub.contains_key(*old) {
      let message =
        format!("compression.{old} is deprecated and ignored; use {new}");
      warnings.push(message.clone());
      tracing::warn!(warning = %message, "deprecated compression config key");
    }
  }
}

/// 解析 TOML 文本 → 表；解析失败返回 `None`（调用方按降级处理）。
pub(crate) fn parse_table(text: Option<String>) -> Option<toml::Table> {
  text.and_then(|t| match toml::from_str::<toml::Table>(&t) {
    Ok(table) => Some(table),
    Err(err) => {
      tracing::warn!(error = %err, "config layer parse failed");
      None
    }
  })
}

/// 记录一个 TOML 值内所有叶子字段的来源（子表递归，路径以 `.` 连接）。
///
/// 数组（如 `[[providers]]`）视为整体字段，只记录数组名本身——来源标记
/// 服务于 `--show-origin`，无需细分到数组元素。
pub(crate) fn record_origin(
  prefix: &str,
  value: &toml::Value,
  origin: ConfigOrigin,
  origins: &mut ConfigOrigins,
) {
  match value {
    toml::Value::Table(sub) => {
      for (key, v) in sub {
        record_origin(&format!("{prefix}.{key}"), v, origin, origins);
      }
    }
    _ => origins.set(prefix, origin),
  }
}

/// 递归逐字段合并两层 TOML 表：`project` 覆盖 `global`，记录每个叶子来源。
///
/// 语义：
/// - 双方同键且都是子表 → **递归合并**（子表内字段各自覆写：
///   `[retry]` 只写 `max_retries` 时不应抹掉 global 的 `initial_backoff_ms`）；
/// - 其余情况（标量 / 数组 / 类型不同）→ project 整体覆盖，来源 `Project`；
/// - 仅 global 有的键 → 沿用，来源 `Global`；
/// - TOML 无 `null`："删键 = 未设置 = 沿用父层"，不做显式清空。
///
/// 本函数只合并**已存在的键**，不展开默认值——缺省字段在后续 `load_layer`
/// 中由各 schema 的 `Default` 填充，来源隐含为 `Default`。
pub(crate) fn merge_tables(
  global: Option<&toml::Table>,
  project: Option<&toml::Table>,
  origins: &mut ConfigOrigins,
) -> Option<toml::Table> {
  match (global, project) {
    (None, None) => None,
    (Some(g), None) => {
      for (key, value) in g {
        record_origin(key, value, ConfigOrigin::Global, origins);
      }
      Some(g.clone())
    }
    (None, Some(p)) => {
      for (key, value) in p {
        record_origin(key, value, ConfigOrigin::Project, origins);
      }
      Some(p.clone())
    }
    (Some(g), Some(p)) => {
      let mut merged = g.clone();
      // project 的键逐字段覆盖
      for (key, p_value) in p {
        let merged_value = match (g.get(key), p_value) {
          (Some(toml::Value::Table(g_sub)), toml::Value::Table(p_sub)) => {
            // 双方都是子表 → 递归合并
            let mut sub = g_sub.clone();
            for (sk, sv) in p_sub {
              sub.insert(sk.clone(), sv.clone());
              record_origin(
                &format!("{key}.{sk}"),
                sv,
                ConfigOrigin::Project,
                origins,
              );
            }
            // 子表内仅 global 有的字段
            for sk in g_sub.keys() {
              if !p_sub.contains_key(sk) {
                let gv = &g_sub[sk];
                record_origin(
                  &format!("{key}.{sk}"),
                  gv,
                  ConfigOrigin::Global,
                  origins,
                );
              }
            }
            toml::Value::Table(sub)
          }
          _ => {
            record_origin(key, p_value, ConfigOrigin::Project, origins);
            p_value.clone()
          }
        };
        merged.insert(key.clone(), merged_value);
      }
      // 仅 global 有的顶层键
      for (key, g_value) in g {
        if !p.contains_key(key) {
          record_origin(key, g_value, ConfigOrigin::Global, origins);
        }
      }
      Some(merged)
    }
  }
}

/// 解析全局域根目录。
///
/// 优先级：`--global-dir`（`cli_dir`）> 项目 `[global].dir` > 平台默认
/// 配置目录 + `/ribo`。**不创建目录、不校验存在性**——写入端由调用方
/// `create_dir_all`，读取端由 [`GlobalDomain::discover`] 做 `is_dir()` 校验。
///
/// `project_table` 为项目配置表（`ribo.toml` 解析结果）；`None` 表示无
/// 项目配置，此时只能走 CLI 参数或平台默认。
pub fn resolve_global_dir(
  cli_dir: Option<&Path>,
  project_table: Option<&toml::Table>,
) -> Option<PathBuf> {
  if let Some(d) = cli_dir {
    return Some(d.to_path_buf());
  }
  let dir_override = project_table
    .and_then(|t| t.get("global"))
    .and_then(|v| v.as_table())
    .and_then(|t| t.get("dir"))
    .and_then(|v| v.as_str())
    .map(PathBuf::from);
  if let Some(d) = dir_override {
    return Some(d);
  }
  dirs::config_dir().map(|d| d.join(GlobalDomain::DIR_NAME))
}

/// 合并两域 providers。
///
/// project 在前按声明序全部放入；global 在后只追加 provider_id 未冲突的；
/// 同名 project 整条胜出（不继承全局字段）。`array_overwrite` 环境变量
/// 走旧语义（项目非空则整体替换）；未知值 warn 后走默认 id-merge。
pub(crate) fn merge_providers(
  project: Vec<ProviderWithOrigin>,
  global: Vec<ProviderWithOrigin>,
  warnings: &mut Vec<String>,
) -> Vec<ProviderWithOrigin> {
  let mode = std::env::var("RIBO_PROVIDERS_MERGE_MODE").unwrap_or_default();
  if mode == "array_overwrite" {
    return if project.is_empty() { global } else { project };
  }
  if !mode.is_empty() {
    warnings.push(format!(
      "unknown RIBO_PROVIDERS_MERGE_MODE `{mode}`, using default id-merge"
    ));
  }
  let mut merged: Vec<ProviderWithOrigin> = Vec::new();
  let mut seen: HashSet<String> = HashSet::new();
  for p in project {
    seen.insert(p.entry.provider_id.clone());
    merged.push(p);
  }
  for p in global {
    if !seen.contains(&p.entry.provider_id) {
      merged.push(p);
    }
  }
  merged
}

/// 从 one 域 TOML 表解析 providers 并打来源标签。
///
/// 配置文件来源的 api_key 在此先做 `$ENV` 展开；auth.toml
/// 的值不走本函数（保证不展开）。展开失败的 provider 保留原值，交由
/// from_table 的校验链统一跳过。
pub(crate) fn sourced_providers(
  table: Option<&toml::Table>,
  origin: ConfigOrigin,
  warnings: &mut Vec<String>,
) -> Vec<ProviderWithOrigin> {
  let Some(t) = table else {
    return Vec::new();
  };
  schema::providers_from_table(t)
    .into_iter()
    .map(|mut entry| {
      let mut w = Vec::new();
      if !schema::expand_api_key(&mut entry, &mut w) {
        // $ENV 未设置：清空 key，交由后续统一处理——
        // Global 来源仍有 auth.toml 补充机会；Project 来源被 validate 跳过。
        entry.api_key.clear();
      }
      warnings.extend(w);
      ProviderWithOrigin { entry, origin }
    })
    .collect()
}
