//! 分层配置 schema：每层独立、层间零交叉，聚合层负责拼接与校验
//! 默认模型为 `[routing].default` 二元组。

use std::{collections::HashMap, path::PathBuf};

use serde::Deserialize;

mod core_schemas;
pub(crate) use core_schemas::*;
pub use core_schemas::{
  BudgetSchema, CompatSchema, CompressionSchema, FallbackMatchSchema,
  FallbackRuleSchema, FallbackTargetSchema, GlobalSchema, ModelEntry,
  ProviderEntry, ProviderSchema, RetrySchema, RoutingRef, RoutingSchema,
  ServerSchema, WebhookEndpointSchema, WebhooksSchema,
};

mod session_tool_schemas;
#[allow(unused_imports)]
pub(crate) use session_tool_schemas::*;
pub use session_tool_schemas::{
  ADAPTER_TYPES, ApprovalRuleSchema, ApprovalSchema, BUILTIN_PLUGIN_CORE,
  BUILTIN_PLUGIN_FS, BUILTIN_PLUGIN_SKILLS, FsMountsSchema, HarnessLayerSchema,
  InputGuardSchema, MemoryExtractorSchema, MemorySchema, PLUGIN_PROFILES,
  PluginAclSchema, PluginEntrySchema, PluginVerifySchema, PluginsSchema,
  SessionSchema, ToolOutputLimitsSchema, ToolOutputSchema, ToolsSchema,
  is_valid_domain_id, plugin_profile_ids,
};

mod schema_validation;
#[allow(unused_imports)]
pub(crate) use schema_validation::*;
pub use schema_validation::{expand_api_key, validate_provider_entry};

#[cfg(test)]
mod tests {
  use super::*;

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
