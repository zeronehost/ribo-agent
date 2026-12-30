//! 配置层：默认 → 文件逐层覆盖 → 环境变量（仅密钥）→ 校验 → 模式显式化。
//!
//! 只承载配置模型、加载合并、来源追踪、凭据与代码信任数据；
//! 运行时装配与授权钩子留在应用层（`ra-cli`）。

use std::{
  collections::HashSet,
  path::{Path, PathBuf},
};

use serde::de::DeserializeOwned;

use self::code_trust::CodeTrustContext;
use schema::ProviderWithOrigin;

use self::credentials::AuthConfig;

pub mod code_trust;
pub mod credentials;
pub mod origin;
pub mod schema;
pub mod trust;
pub use origin::{ConfigOrigin, ConfigOrigins};
pub use schema::{
  ApprovalSchema, BudgetSchema, CompressionSchema, FsMountsSchema,
  GlobalSchema, HarnessLayerSchema, InputGuardSchema, MemorySchema,
  PluginAclSchema, PluginEntrySchema, PluginVerifySchema, PluginsSchema,
  ProviderEntry, ProviderSchema, RetrySchema, RoutingSchema, ServerSchema,
  SessionSchema, ToolsSchema, WebhookEndpointSchema, WebhooksSchema,
};

mod path_discovery;
pub(crate) use path_discovery::*;
pub use path_discovery::{
  ConfigMode, DEFAULT_CONFIG_FILE, GlobalDomain, LoadOutcome, LogRootChoice,
  resolve_config_path, resolve_global_dir,
};

mod auth_loading;
pub(crate) use auth_loading::*;

mod load_orchestration;
#[allow(unused_imports)]
pub(crate) use load_orchestration::*;

mod table_parsing;
#[allow(unused_imports)]
pub(crate) use table_parsing::*;

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn deprecated_compression_keys_warned() {
    let table: toml::Table = r#"
[compression]
enabled = true
keep_recent_turns = 4
cooldown_turns = 2

[session]
keep_recent_turns = 4
"#
    .parse()
    .expect("parse");

    let mut warnings = Vec::new();
    warn_deprecated_compression_keys(Some(&table), &mut warnings);
    assert_eq!(warnings.len(), 2, "two deprecated keys in compression only");
    assert!(warnings[0].contains("keep_recent_turns is deprecated"));
    assert!(warnings[0].contains("keep_recent_ratio"));
    assert!(warnings[1].contains("cooldown_turns is deprecated"));
    assert!(warnings[1].contains("cooldown_checks"));
  }

  #[test]
  fn deprecated_keys_absent_no_warning() {
    let table: toml::Table =
      "[compression]\nenabled = true\n".parse().expect("parse");
    let mut warnings = Vec::new();
    warn_deprecated_compression_keys(Some(&table), &mut warnings);
    assert!(warnings.is_empty());
    warn_deprecated_compression_keys(None, &mut warnings);
    assert!(warnings.is_empty());
  }

  #[test]
  fn old_config_with_deprecated_keys_loads() {
    let dir = tempfile::tempdir().expect("temp");
    let file = dir.path().join("ribo.toml");
    std::fs::write(
      &file,
      "[compression]\nenabled = true\nkeep_recent_turns = 4\n",
    )
    .expect("write");
    let outcome = LoadOutcome::load(Some(&file), None);
    assert!(
      outcome
        .warnings
        .iter()
        .any(|w| w.contains("keep_recent_turns is deprecated"))
    );
    assert!(outcome.compression.enabled);
    assert!(
      (outcome.compression.keep_recent_ratio - 0.25).abs() < f64::EPSILON
    );
  }

  #[test]
  fn resolve_config_path_behavior() {
    let dir = tempfile::tempdir().expect("temp");
    let default_file = dir.path().join("ribo.toml");
    let explicit = dir.path().join("custom.toml");

    // 显式指定但文件不存在 → Err(config_file_missing)
    let err = resolve_with_default(Some(&explicit), &default_file)
      .expect_err("missing explicit config must error");
    assert_eq!(err.code(), "config_file_missing");

    // 显式指定真实存在的文件 → 原样采用
    std::fs::write(&explicit, "[harness]\nroot = \"explicit-root\"\n")
      .expect("write explicit");
    assert_eq!(
      resolve_with_default(Some(&explicit), &default_file).expect("ok"),
      Some(explicit.clone())
    );

    // 默认文件存在 → 采用（None 分支）
    std::fs::write(&default_file, "[harness]\nroot = \"probe-root\"\n")
      .expect("write");
    let resolved = resolve_with_default(None, &default_file).expect("ok");
    assert_eq!(resolved, Some(default_file.clone()));
    let outcome = LoadOutcome::load(resolved.as_deref(), None);
    assert_eq!(
      outcome.harness.root,
      dir.path().join("probe-root"),
      "显式相对 root 以配置文件所在目录为基准解析"
    );

    // 默认路径是目录 → 不采用（is_file 语义）
    let dir_as_default = dir.path().join("a-dir");
    std::fs::create_dir(&dir_as_default).expect("mkdir");
    assert_eq!(
      resolve_with_default(None, &dir_as_default).expect("ok"),
      None
    );
  }

  #[test]
  fn t1_config_parent_becomes_work_dir() {
    let dir = tempfile::tempdir().expect("temp");
    let proj = dir.path().join("proj");
    std::fs::create_dir_all(&proj).expect("mkdir proj");
    let cfg = proj.join("ribo.toml");
    std::fs::write(&cfg, "[session]\ndefault_key = \"proj\"\n").expect("write");
    let outcome = LoadOutcome::load(Some(&cfg), None);
    assert_eq!(outcome.harness.root, proj.as_path());
    assert_eq!(outcome.origins.get("harness.root"), ConfigOrigin::Project);
  }

  #[test]
  fn t1_file_harness_root_wins_over_config_parent() {
    let dir = tempfile::tempdir().expect("temp");
    let proj = dir.path().join("proj");
    std::fs::create_dir_all(&proj).expect("mkdir proj");
    let cfg = proj.join("ribo.toml");
    std::fs::write(&cfg, "[harness]\nroot = \"./custom\"\n").expect("write");
    let outcome = LoadOutcome::load(Some(&cfg), None);
    assert_eq!(
      outcome.harness.root,
      proj.join("./custom"),
      "文件显式相对 root 以配置文件目录为基准解析（父目录推导不覆盖键来源）"
    );
  }

  ///（注入起点避免改动进程 cwd）。
  #[test]
  fn t1b_upward_probe_parent_becomes_work_dir() {
    let dir = tempfile::tempdir().expect("temp");
    let proj = dir.path().join("proj");
    let src = proj.join("src");
    std::fs::create_dir_all(&src).expect("mkdir src");
    std::fs::write(proj.join("ribo.toml"), "").expect("write");
    let found =
      find_config_upwards_from(&src, Path::new("ribo.toml")).expect("hit");
    assert_eq!(found, proj.join("ribo.toml"));
    let outcome = LoadOutcome::load(Some(&found), None);
    assert_eq!(outcome.harness.root, proj.as_path());
  }

  #[test]
  fn t1c_explicit_relative_root_resolves_against_config_dir() {
    let dir = tempfile::tempdir().expect("temp");
    let proj = dir.path().join("proj");
    let src = proj.join("src");
    std::fs::create_dir_all(&src).expect("mkdir src");
    std::fs::write(proj.join("ribo.toml"), "[harness]\nroot = \".\"\n")
      .expect("write");
    let found =
      find_config_upwards_from(&src, Path::new("ribo.toml")).expect("hit");
    let outcome = LoadOutcome::load(Some(&found), None);
    assert_eq!(
      outcome.harness.root,
      proj.as_path(),
      "显式 root=\".\" 应解析到配置文件目录（项目根），而非进程 cwd"
    );
  }

  #[test]
  fn t1_no_config_falls_back_to_cwd() {
    let outcome = LoadOutcome::load(None, None);
    assert_eq!(outcome.harness.root, std::path::Path::new("."));
    assert_eq!(outcome.origins.get("harness.root"), ConfigOrigin::Default);
  }

  #[test]
  fn t10_log_root_decoupled_from_code_trust() {
    let dir = tempfile::tempdir().expect("temp");
    let global_root = dir.path().join("global");
    std::fs::create_dir_all(&global_root).expect("mkdir global");
    let proj_root = dir.path().join("proj");

    let mut outcome = LoadOutcome::load(None, None);
    outcome.harness.root = proj_root.clone();
    assert_eq!(outcome.log_root(), proj_root.join(".ribo"));
    assert_eq!(outcome.log_fallback_root(), proj_root.join(".ribo"));

    // 全局域/信任闸门启用，但未开 logs_to_global → 仍落项目 .ribo/
    let ctx = CodeTrustContext::new(trust::TrustedProjects::empty())
      .with_global_root(&global_root);
    outcome.code_trust = Some(ctx);
    assert_eq!(outcome.log_root(), proj_root.join(".ribo"));

    // 显式切到全局日志（即使信任闸门关闭）→ 全局目录；兜底仍为项目 .ribo/
    outcome.code_trust = None;
    outcome.log_root_choice = LogRootChoice::Global(global_root.clone());
    assert_eq!(outcome.log_root(), global_root);
    assert_eq!(outcome.log_fallback_root(), proj_root.join(".ribo"));
  }

  #[test]
  fn load_defaults_then_file_overrides_per_layer() {
    // 无文件 → 全默认 mock
    let outcome = LoadOutcome::load(None, None);
    assert_eq!(outcome.mode, ConfigMode::Mock);
    assert_eq!(outcome.session.default_key, "default");
    assert_eq!(outcome.session.max_iterations, 150, "默认轮次 150");
    assert!(outcome.harness.include_environment);

    // 完整文件 → Real + 覆盖生效
    let dir = tempfile::tempdir().expect("temp");
    let path = dir.path().join("ribo.toml");
    std::fs::write(
      &path,
      r#"
unknown_top_level = 1

[routing]
default = { provider = "chat-primary", model = "glm-4.5-flash" }

[[providers]]
provider_id = "chat-primary"
adapter = "openai-chat"
base_url = "https://real"
api_key = "sk-1"

[[providers.models]]
id = "glm-4.5-flash"

[harness]
root = "custom-data"
include_environment = false

[tools]
fs_root = "tool-space"

[session]
default_key = "custom"
max_iterations = 200
"#,
    )
    .expect("write");
    let outcome = LoadOutcome::load(Some(&path), None);
    assert_eq!(outcome.mode, ConfigMode::Real);
    assert_eq!(
      outcome.harness.root,
      dir.path().join("custom-data"),
      "显式相对 root 以配置文件所在目录为基准解析"
    );
    assert!(!outcome.harness.include_environment);
    assert!(outcome.fs_mounts.mounts.is_empty());
    assert_eq!(outcome.session.default_key, "custom");
    assert_eq!(outcome.session.max_iterations, 200, "配置覆盖默认轮次");
    assert_eq!(outcome.provider.providers.len(), 1);
    assert_eq!(outcome.provider.providers[0].models[0].context_window, 8192); // 缺省

    // 显式 context_window → 落位（状态行 ctx 分母 / 压缩预算共用）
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
    assert_eq!(
      outcome.provider.providers[0].models[0].context_window,
      131072
    );

    // 坏层（compression 写成字符串）→ 保留默认 + warning，其余层正常
    std::fs::write(
      &path,
      r#"
compression = "broken"

[routing]
default = { provider = "chat-primary", model = "glm-4.5-flash" }

[[providers]]
provider_id = "chat-primary"
adapter = "openai-chat"
base_url = "https://real"
api_key = "sk-1"

[[providers.models]]
id = "glm-4.5-flash"
"#,
    )
    .expect("write");
    let outcome = LoadOutcome::load(Some(&path), None);
    assert_eq!(outcome.mode, ConfigMode::Real);
    assert!(!outcome.compression.enabled); // 默认
    assert!(
      outcome
        .warnings
        .iter()
        .any(|w| w.contains("compression layer parse failed"))
    );
  }

  #[test]
  fn load_env_key_placeholder_and_root_override() {
    let dir = tempfile::tempdir().expect("temp");

    // 占位 → 整体 Mock
    let path = dir.path().join("p1.toml");
    std::fs::write(
      &path,
      r#"
[routing]
default = { provider = "p1", model = "m" }

[[providers]]
provider_id = "p1"
adapter = "openai-chat"
base_url = "https://api.example.com"
api_key = "k"

[[providers.models]]
id = "m"
"#,
    )
    .expect("write");
    let outcome = LoadOutcome::load(Some(&path), None);
    assert_eq!(outcome.mode, ConfigMode::Mock);
    assert!(outcome.warnings.iter().any(|w| w.contains("placeholder")));

    // $ENV 未设置 → provider 跳过 → default 悬空 → Mock
    let path = dir.path().join("p2.toml");
    std::fs::write(
      &path,
      r#"
[routing]
default = { provider = "p1", model = "m" }

[[providers]]
provider_id = "p1"
adapter = "openai-chat"
base_url = "https://real"
api_key = "$RIBO_CLI_MISSING_KEY"

[[providers.models]]
id = "m"
"#,
    )
    .expect("write");
    let outcome = LoadOutcome::load(Some(&path), None);
    assert_eq!(outcome.mode, ConfigMode::Mock);
    assert!(
      outcome
        .warnings
        .iter()
        .any(|w| w.contains("default model no longer exposed"))
    );

    // $ENV 设置 → Real；--root 覆盖 harness 层（edition 2024 下
    // set_var 为 unsafe；键名唯一且测试进程环境无并发读取方）
    #[allow(unsafe_code)]
    unsafe {
      std::env::set_var("RIBO_CLI_CFG_KEY", "sk-live");
    }
    let path = dir.path().join("p3.toml");
    std::fs::write(
      &path,
      r#"
[routing]
default = { provider = "p1", model = "m" }

[[providers]]
provider_id = "p1"
adapter = "openai-chat"
base_url = "https://real"
api_key = "$RIBO_CLI_CFG_KEY"

[[providers.models]]
id = "m"
"#,
    )
    .expect("write");
    let outcome =
      LoadOutcome::load(Some(&path), Some(Path::new("cli-override")));
    assert_eq!(outcome.mode, ConfigMode::Real);
    assert_eq!(outcome.provider.providers[0].api_key, "sk-live");
    assert_eq!(outcome.harness.root, Path::new("cli-override"));
    #[allow(unsafe_code)]
    unsafe {
      std::env::remove_var("RIBO_CLI_CFG_KEY");
    }
  }

  #[test]
  fn global_domain_discover_respects_enabled_and_existence() {
    let dir = tempfile::tempdir().expect("temp");
    let global_root = dir.path().join("global");
    std::fs::create_dir_all(&global_root).expect("mkdir global");

    let discovered = GlobalDomain::discover(Some(&global_root), true)
      .expect("should discover");
    assert_eq!(discovered.root, global_root);
    assert_eq!(
      discovered.settings_path(),
      global_root.join(GlobalDomain::SETTINGS_FILE)
    );

    // enabled=false → 禁用
    assert!(GlobalDomain::discover(Some(&global_root), false).is_none());
    // 目录不存在 → 禁用
    assert!(
      GlobalDomain::discover(Some(&dir.path().join("missing")), true).is_none()
    );
  }

  #[test]
  fn load_with_global_merges_fields_and_tracks_origin() {
    let dir = tempfile::tempdir().expect("temp");
    let global_root = dir.path().join("global");
    std::fs::create_dir_all(&global_root).expect("mkdir global");
    std::fs::write(
      global_root.join("settings.toml"),
      r#"
[retry]
max_retries = 9
initial_backoff_ms = 123

[session]
default_key = "from-global"
"#,
    )
    .expect("write global settings");

    let project = dir.path().join("ribo.toml");
    std::fs::write(
      &project,
      r#"
[retry]
max_retries = 3

[harness]
root = "./proj"
"#,
    )
    .expect("write project");

    let outcome =
      LoadOutcome::load_with_global(Some(&project), None, Some(&global_root));

    // project 覆盖 global
    assert_eq!(outcome.retry.max_retries, 3);
    assert_eq!(
      outcome.origins.get("retry.max_retries"),
      ConfigOrigin::Project
    );
    // 仅 global 有的字段沿用
    assert_eq!(outcome.retry.initial_backoff_ms, 123);
    assert_eq!(
      outcome.origins.get("retry.initial_backoff_ms"),
      ConfigOrigin::Global
    );
    assert_eq!(outcome.session.default_key, "from-global");
    assert_eq!(
      outcome.origins.get("session.default_key"),
      ConfigOrigin::Global
    );
    // 项目字段来源 project（相对 root 以项目文件目录为基准解析）
    assert_eq!(outcome.harness.root, dir.path().join("./proj"));
    assert_eq!(outcome.origins.get("harness.root"), ConfigOrigin::Project);
  }

  #[test]
  fn load_with_global_missing_domain_keeps_project_alive() {
    let dir = tempfile::tempdir().expect("temp");
    let missing_global = dir.path().join("absent-global");
    let project = dir.path().join("ribo.toml");
    std::fs::write(
      &project,
      "[session]\ndefault_key = \"project-session\"\n[harness]\nroot = \"./work\"\n",
    )
    .expect("write project");

    let outcome = LoadOutcome::load_with_global(
      Some(&project),
      None,
      Some(&missing_global),
    );
    assert_eq!(outcome.session.default_key, "project-session");
    assert_eq!(outcome.harness.root, dir.path().join("./work"));
    assert_eq!(
      outcome.origins.get("session.default_key"),
      ConfigOrigin::Project
    );
    // 全局域缺失不应产生 fatal；mock warning 属正常（无 provider）
    assert!(outcome.warnings.iter().all(|w| !w.contains("global")));
  }

  #[test]
  fn load_with_global_cli_root_wins_with_cli_origin() {
    let dir = tempfile::tempdir().expect("temp");
    let project = dir.path().join("ribo.toml");
    std::fs::write(&project, "[harness]\nroot = \"./from-file\"\n")
      .expect("write project");
    let cli_root = Path::new("/tmp/cli-root");

    let outcome =
      LoadOutcome::load_with_global(Some(&project), Some(cli_root), None);
    assert_eq!(outcome.harness.root, cli_root);
    assert_eq!(outcome.origins.get("harness.root"), ConfigOrigin::Cli);
  }

  #[test]
  fn load_with_global_zero_config_degrades_to_defaults() {
    let dir = tempfile::tempdir().expect("temp");
    let missing_global = dir.path().join("no-global-here");
    let outcome =
      LoadOutcome::load_with_global(None, None, Some(&missing_global));
    assert!(outcome.origins.is_empty());
    assert_eq!(outcome.harness.root, Path::new("."));
    assert_eq!(outcome.origins.get("harness.root"), ConfigOrigin::Default);
  }

  #[test]
  fn load_with_global_respects_enabled_false() {
    let dir = tempfile::tempdir().expect("temp");
    let global_root = dir.path().join("global");
    std::fs::create_dir_all(&global_root).expect("mkdir global");
    std::fs::write(
      global_root.join("settings.toml"),
      "[session]\ndefault_key = \"should-not-load\"\n",
    )
    .expect("write global settings");

    let project = dir.path().join("ribo.toml");
    std::fs::write(&project, "[global]\nenabled = false\n")
      .expect("write project");

    let outcome =
      LoadOutcome::load_with_global(Some(&project), None, Some(&global_root));
    assert_eq!(outcome.session.default_key, "default");
    assert_eq!(
      outcome.origins.get("session.default_key"),
      ConfigOrigin::Default
    );
  }

  #[test]
  fn global_enabled_and_logs_to_global_are_independent() {
    let dir = tempfile::tempdir().expect("temp");
    let global_root = dir.path().join("global");
    std::fs::create_dir_all(&global_root).expect("mkdir global");
    let proj_root = dir.path().join("proj");

    // 1) 默认：全局域启用（信任闸门在）→ 日志仍落项目 .ribo/
    let project = dir.path().join("ribo.toml");
    std::fs::write(&project, "").expect("write empty project");
    let outcome = LoadOutcome::load_with_global(
      Some(&project),
      Some(&proj_root),
      Some(&global_root),
    );
    assert!(outcome.code_trust.is_some(), "trust gate stays enabled");
    assert_eq!(outcome.log_root(), proj_root.join(".ribo"));

    // 2) enabled=true + logs_to_global=true → 信任闸门与全局日志同时启用
    std::fs::write(
      &project,
      "[global]\nenabled = true\nlogs_to_global = true\n",
    )
    .expect("write project");
    let outcome = LoadOutcome::load_with_global(
      Some(&project),
      Some(&proj_root),
      Some(&global_root),
    );
    assert!(outcome.code_trust.is_some());
    assert_eq!(outcome.log_root(), global_root);

    // 3) enabled=false + logs_to_global=true → 信任闸门关闭，日志仍写全局
    std::fs::write(
      &project,
      "[global]\nenabled = false\nlogs_to_global = true\n",
    )
    .expect("write project");
    let outcome = LoadOutcome::load_with_global(
      Some(&project),
      Some(&proj_root),
      Some(&global_root),
    );
    assert!(outcome.code_trust.is_none(), "trust gate disabled");
    assert_eq!(outcome.log_root(), global_root);
    assert_eq!(outcome.log_fallback_root(), proj_root.join(".ribo"));

    // 4) enabled=false（无日志开关）→ 两者皆关闭
    std::fs::write(&project, "[global]\nenabled = false\n")
      .expect("write project");
    let outcome = LoadOutcome::load_with_global(
      Some(&project),
      Some(&proj_root),
      Some(&global_root),
    );
    assert!(outcome.code_trust.is_none());
    assert_eq!(outcome.log_root(), proj_root.join(".ribo"));
  }

  #[test]
  fn project_fs_declaration_is_ignored_with_warning() {
    let dir = tempfile::tempdir().expect("temp");
    let global_root = dir.path().join("global");
    std::fs::create_dir_all(&global_root).expect("mkdir global");
    let mount_src = tempfile::tempdir().expect("mount temp");
    // TOML 字面量字符串（单引号）防 Windows 路径反斜杠转义
    std::fs::write(
      global_root.join("settings.toml"),
      format!("[fs.mounts]\ndatasets = '{}'\n", mount_src.path().display()),
    )
    .expect("write global settings");
    let project = dir.path().join("ribo.toml");
    std::fs::write(&project, "[fs.mounts]\nhack = '/etc'\n")
      .expect("write project");

    let outcome =
      LoadOutcome::load_with_global(Some(&project), None, Some(&global_root));
    // 全局声明的挂载生效；项目声明的被忽略
    assert!(outcome.fs_mounts.mounts.contains_key("datasets"));
    assert!(!outcome.fs_mounts.mounts.contains_key("hack"));
    assert!(
      outcome
        .warnings
        .iter()
        .any(|w| w.contains("ignored") && w.contains("global settings.toml")),
      "warnings: {:?}",
      outcome.warnings
    );
  }

  #[test]
  fn legacy_load_ignores_global_domain() {
    let dir = tempfile::tempdir().expect("temp");
    let global_root = dir.path().join("global");
    std::fs::create_dir_all(&global_root).expect("mkdir global");
    std::fs::write(
      global_root.join("settings.toml"),
      "[session]\ndefault_key = \"legacy-should-ignore\"\n",
    )
    .expect("write global settings");

    // 旧入口只接受 config/root 两参数，无法传 global_dir → 不发现全局域
    let outcome = LoadOutcome::load(None, None);
    assert!(outcome.origins.is_empty());
    assert_eq!(outcome.session.default_key, "default");
  }

  /// 无 provider —— debug 降级 mock / release 致命
  #[test]
  fn d7_no_providers_mode() {
    let outcome = LoadOutcome::load(None, None);
    #[cfg(debug_assertions)]
    {
      assert_eq!(outcome.mode, ConfigMode::Mock, "debug keeps mock fallback");
      assert!(outcome.fatal_error.is_none());
    }
    #[cfg(not(debug_assertions))]
    {
      let err = outcome.fatal_error.expect("release must be fatal");
      assert_eq!(err.code(), "no_providers_in_release");
    }
  }

  /// 单 provider 缺 key 被跳过 —— 两模式都保留 warning
  #[test]
  fn d7_partial_provider_skip_never_fatal() {
    let dir = tempfile::tempdir().expect("temp");
    let path = dir.path().join("ribo.toml");
    std::fs::write(
      &path,
      r#"
[routing]
default = { provider = "good", model = "m" }

[[providers]]
provider_id = "bad"
adapter = "openai-chat"
base_url = "https://x.invalid"
api_key = "your-key-placeholder"

[[providers]]
provider_id = "good"
adapter = "openai-chat"
base_url = "https://ok.invalid"
api_key = "sk-real"

[[providers.models]]
id = "m"
"#,
    )
    .expect("write");
    let outcome = LoadOutcome::load(Some(&path), None);
    assert!(
      outcome.fatal_error.is_none(),
      "single skip must never be fatal"
    );
  }
}
