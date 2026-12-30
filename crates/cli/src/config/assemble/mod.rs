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
mod assemble_core;
pub(crate) use assemble_core::{CoreAssembly, assemble_core};

mod assemble_tools;
pub(crate) use assemble_tools::assemble_tools_and_plugins;

mod session_and_prompt;
pub use session_and_prompt::CliSession;
pub(crate) use session_and_prompt::*;

mod config_validation;
pub(crate) use config_validation::*;

mod gateway_and_mounts;
pub(crate) use gateway_and_mounts::*;

mod plugin_loading;
pub use plugin_loading::TurnHandle;
pub(crate) use plugin_loading::*;

mod assemble_entrypoints;
pub(crate) use assemble_entrypoints::*;
pub use assemble_entrypoints::{
  AssembleOptions, assemble, assemble_with_extensions, assemble_with_options,
  assemble_with_steps,
};

mod assemble_pipeline;
pub(crate) use assemble_pipeline::*;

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
    let outcome = load_outcome("[budget]\nsession_max_cost = nan\n");
    let err = validate_budget(&outcome).expect_err("must reject");
    assert_eq!(err.code(), "invalid_budget");
  }

  #[test]
  fn zero_and_positive_budget_limits_accepted() {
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

  #[test]
  fn empty_rules_compile_to_none() {
    let outcome = load_outcome("");
    assert!(
      compile_risk_policy(&outcome.approval)
        .expect("空规则编译成功")
        .is_none()
    );
  }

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

  #[test]
  fn zero_threshold_disables_that_dimension() {
    assert_eq!(normalize_threshold(0), usize::MAX);
    assert_eq!(normalize_threshold(50), 50);
    assert_eq!(normalize_threshold(1), 1);
  }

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

  #[test]
  fn compat_defaults_preserve_behavior() {
    let config = compat_config_for(&entry("openai-chat", None)).unwrap();
    assert!(config.supports_usage_in_streaming);
    assert_eq!(config.max_tokens_field, MaxTokensField::Auto);
    assert!(config.supports_strict_mode);
  }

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

  #[tokio::test]
  async fn extension_tool_is_registered_and_hook_receives_audit() {
    let manager = ToolManager::new();
    let ext = StubPlugin::with_tools("ext-a", vec![EchoTool::new("demo.echo")]);
    register_host_extensions(&manager, &[ext]).expect("register");

    // 工具可检索：与既有检索规则一致（schema().name）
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

  #[test]
  fn legal_ids_pass_validation() {
    let (outcome, _keep) = mock_outcome();
    assert!(validate_model_ids(&outcome).is_ok());
  }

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
