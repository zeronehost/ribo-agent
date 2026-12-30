//! 一次性 CLI 子命令。
//!
//! 子命令在 REPL 装配**之前**执行：读取配置 → 执行动作 → 打印 → 退出。
//! 无子命令时 main.rs 直接进 REPL（现状零破坏）。
//!
//! **首次使用即创建**：`auth login` / `trust add` 会创建全局域目录与
//! 对应 TOML（无 migrate 概念）。

use std::path::{Path, PathBuf};

use clap::Subcommand;

use ra_core::error::{RiboError, RiboResult, Severity};
use ra_harness::{SkillDiagnosticCode, SkillsLoader};

use crate::audit::{AuditKind, AuditLogger, AuditRecord};
use crate::config::credentials::AuthConfig;
use crate::config::grants::{GRANTS_FILE_NAME, GrantInput, GrantScope, Grants};
use crate::config::trust::TrustedProjects;
use crate::config::{ConfigMode, ConfigOrigin, LoadOutcome};

mod global_commands;
pub(crate) use global_commands::*;
pub use global_commands::{
  AuthAction, GrantsAction, PluginsAction, SubCommand, TrustAction, execute,
  resolve_or_create_global_root,
};

mod config_commands;
pub(crate) use config_commands::*;

mod doctor_checks_config;
pub(crate) use doctor_checks_config::*;

mod doctor_checks_workspace;
pub(crate) use doctor_checks_workspace::*;

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn show_origin_on_zero_config_returns_report() {
    let dir = tempfile::tempdir().expect("temp dir");
    let empty_cfg = dir.path().join("no-config.toml");
    let out = execute(
      &SubCommand::Config {
        show_origin: true,
        explain: false,
      },
      Some(&empty_cfg),
      None,
      None,
    )
    .expect("show-origin succeeds on zero config");
    assert!(out.contains("配置来源"));
  }

  #[test]
  fn plugins_list_has_two_sections() {
    let dir = tempfile::tempdir().expect("temp dir");
    let mount_src = tempfile::tempdir().expect("mount temp dir");
    let cfg = dir.path().join("ribo.toml");
    std::fs::write(&cfg, "").expect("write config");
    // TOML 字面量字符串（单引号），避免 Windows 路径反斜杠被当作转义序列。
    std::fs::write(
      dir.path().join("settings.toml"),
      format!("[fs.mounts]\ndataset = '{}'\n", mount_src.path().display()),
    )
    .expect("write global settings");
    let out = execute(
      &SubCommand::Plugins {
        action: PluginsAction::List,
      },
      Some(&cfg),
      None,
      Some(dir.path()),
    )
    .expect("plugins list");
    assert!(out.contains("Plugin Entries:"));
    assert!(out.contains("Read-only mounts:"));
    assert!(out.contains("dataset"));
  }

  #[test]
  fn global_root_is_created_on_demand() {
    let dir = tempfile::tempdir().expect("temp dir");
    let target = dir.path().join("nested").join("ribo");
    let root = resolve_or_create_global_root(Some(&target), None)
      .expect("global root created");
    assert_eq!(root, target);
    assert!(target.is_dir());
  }

  #[test]
  fn trust_commands_roundtrip() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("trusted_projects.toml");
    let mut trust = TrustedProjects::load(&path).expect("missing → empty");
    trust.add_project("/proj", Some("note"));
    assert!(trust.is_code_trusted("/proj"));
    trust.save(&path).expect("save");
    let mut reloaded = TrustedProjects::load(&path).expect("reload");
    assert!(reloaded.is_code_trusted("/proj"));
    reloaded.revoke_project("/proj");
    assert!(!reloaded.is_code_trusted("/proj"));
  }

  #[test]
  fn doctor_on_zero_config_reports_all_sections() {
    let dir = tempfile::tempdir().expect("temp dir");
    let missing = dir.path().join("no-config.toml");
    let out = execute(
      &SubCommand::Doctor { live: false },
      Some(&missing),
      Some(dir.path()),
      Some(dir.path()),
    )
    .expect("doctor succeeds on zero config");
    for section in ["配置\n", "凭证\n", "工作区\n"] {
      assert!(out.contains(section), "缺少分组 {section}: {out}");
    }
    assert!(out.contains("项通过 /"), "缺少汇总行: {out}");
  }

  #[test]
  fn doctor_without_key_never_prints_secret() {
    let dir = tempfile::tempdir().expect("temp dir");
    let cfg = dir.path().join("ribo.toml");
    std::fs::write(
      &cfg,
      r#"
[routing]
default = { provider = "p", model = "m" }

[[providers]]
provider_id = "p"
adapter = "openai-chat"
base_url = "https://real"
api_key = "sk-SUPER-SECRET-CONFIG-12345"

[[providers.models]]
id = "m"
"#,
    )
    .expect("write config");
    let global = dir.path().join("global");
    std::fs::create_dir_all(&global).expect("global dir");
    std::fs::write(
      global.join("auth.toml"),
      "[providers.p]\napi_key = \"sk-SUPER-SECRET-AUTH-67890\"\n",
    )
    .expect("write auth");
    let out = execute(
      &SubCommand::Doctor { live: false },
      Some(&cfg),
      Some(dir.path()),
      Some(&global),
    )
    .expect("doctor");
    assert!(!out.contains("SUPER-SECRET"), "泄露密钥: {out}");
    assert!(
      out.contains("[WARN]") || out.contains("[OK]"),
      "无状态行: {out}"
    );
  }

  #[test]
  fn doctor_flags_missing_credentials() {
    let dir = tempfile::tempdir().expect("temp dir");
    let cfg = dir.path().join("ribo.toml");
    std::fs::write(
      &cfg,
      r#"
[routing]
default = { provider = "ghost", model = "m" }

[[providers]]
provider_id = "ghost"
adapter = "openai-chat"
base_url = "https://real"
api_key = "sk-ghost"

[[providers.models]]
id = "m"
"#,
    )
    .expect("write config");
    let global = dir.path().join("global");
    std::fs::create_dir_all(&global).expect("global dir");
    let out = execute(
      &SubCommand::Doctor { live: false },
      Some(&cfg),
      Some(dir.path()),
      Some(&global),
    )
    .expect("doctor");
    assert!(out.contains("[WARN]"), "缺少告警: {out}");
    assert!(out.contains("ribo auth login"), "缺少登录建议: {out}");
  }

  #[test]
  fn doctor_hints_on_budget() {
    let dir = tempfile::tempdir().expect("temp dir");
    let cfg = dir.path().join("ribo.toml");
    std::fs::write(&cfg, "").expect("write empty config");

    let out = execute(
      &SubCommand::Doctor { live: false },
      Some(&cfg),
      Some(dir.path()),
      Some(dir.path()),
    )
    .expect("doctor succeeds");
    assert!(
      out.contains("预算：未配置 [budget]，默认不限额"),
      "缺少预算 Skip 提示: {out}"
    );

    std::fs::write(
      &cfg,
      r#"
[budget]
session_max_tokens = 500000
session_max_cost = 10.0
model_max_tokens = 300000
"#,
    )
    .expect("write budget config");
    let out = execute(
      &SubCommand::Doctor { live: false },
      Some(&cfg),
      Some(dir.path()),
      Some(dir.path()),
    )
    .expect("doctor succeeds");
    assert!(
      out.contains("session_tokens=500000"),
      "缺少预算 OK 回显: {out}"
    );
  }

  #[test]
  fn doctor_hints_on_missing_compat() {
    let dir = tempfile::tempdir().expect("temp dir");
    let cfg = dir.path().join("ribo.toml");
    std::fs::write(
      &cfg,
      r#"
[routing]
default = { provider = "gw", model = "m" }

[[providers]]
provider_id = "gw"
adapter = "openai-chat"
base_url = "https://gw.internal/v1"
api_key = "sk-gw"

[providers.compat]
supports_usage_in_streaming = false

[[providers.models]]
id = "m"

[[providers]]
provider_id = "bare"
adapter = "openai-responses"
base_url = "https://bare.internal/v1"
api_key = "sk-bare"

[[providers.models]]
id = "m"

[[providers]]
provider_id = "anthropic-official"
adapter = "anthropic"
base_url = "https://api.anthropic.com"
api_key = "sk-anthropic"

[[providers.models]]
id = "m"
"#,
    )
    .expect("write config");
    let global = dir.path().join("global");
    std::fs::create_dir_all(&global).expect("global dir");
    let out = execute(
      &SubCommand::Doctor { live: false },
      Some(&cfg),
      Some(dir.path()),
      Some(&global),
    )
    .expect("doctor");

    // 已声明 → OK；未声明 → WARN；anthropic 不出现在提示里
    assert!(
      out.contains("provider gw compat 已显式声明"),
      "声明过的 provider 应 OK: {out}"
    );
    assert!(
      out.contains("provider bare 未显式声明"),
      "未声明的 provider 应 WARN: {out}"
    );
    assert!(
      !out.contains("provider anthropic-official 未显式声明"),
      "anthropic 不提示: {out}"
    );
  }

  #[test]
  fn doctor_detects_bad_skill_frontmatter() {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = dir.path().join("work");
    let skill_dir = root.join(".ribo/skills/bad");
    std::fs::create_dir_all(&skill_dir).expect("skill dir");
    std::fs::write(
      skill_dir.join("SKILL.md"),
      "no frontmatter here\njust body\n",
    )
    .expect("write bad skill");
    let cfg = dir.path().join("ribo.toml");
    std::fs::write(&cfg, "").expect("write empty config");
    let out = execute(
      &SubCommand::Doctor { live: false },
      Some(&cfg),
      Some(&root),
      Some(dir.path()),
    )
    .expect("doctor");
    assert!(out.contains("[FAIL]"), "坏技能应标 FAIL: {out}");
    assert!(out.contains("技能内容"), "缺少技能检查: {out}");
    assert!(out.contains("项通过 /"), "报告未走完: {out}");
  }

  #[test]
  fn doctor_live_flag_defaults_to_skip() {
    let dir = tempfile::tempdir().expect("temp dir");
    let out = execute(
      &SubCommand::Doctor { live: false },
      None,
      Some(dir.path()),
      Some(dir.path()),
    )
    .expect("doctor");
    assert!(out.contains("[SKIP]"), "缺少 SKIP: {out}");
    assert!(out.contains("--live"), "缺少加 --live 提示: {out}");
  }

  #[test]
  fn doctor_reports_untrusted_project_plugins() {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = dir.path().join("work");
    std::fs::create_dir_all(&root).expect("work dir");
    let cfg = dir.path().join("ribo.toml");
    std::fs::write(
      &cfg,
      r#"
[plugins]
enabled = true

[[plugins.entries]]
path = "plugin.wasm"
"#,
    )
    .expect("write config");
    let global = dir.path().join("global");
    std::fs::create_dir_all(&global).expect("global dir");
    let out = execute(
      &SubCommand::Doctor { live: false },
      Some(&cfg),
      Some(&root),
      Some(&global),
    )
    .expect("doctor");
    assert!(out.contains("ribo trust add"), "缺少信任建议: {out}");
  }
  #[test]
  fn grants_add_list_revoke_writes_audit() {
    let dir = tempfile::tempdir().expect("temp");
    let global = dir.path().join("global");
    std::fs::create_dir_all(&global).expect("mkdir");

    let added = execute(
      &SubCommand::Grants {
        action: GrantsAction::Add {
          tool: "fs.write".into(),
          scope: Some("ttl".into()),
          ttl_secs: Some(3600),
          session: Some("work".into()),
          note: Some("approved by alice".into()),
        },
      },
      None,
      None,
      Some(&global),
    )
    .expect("grants add");
    assert!(added.contains("g-"), "输出应含授权 id: {added}");
    assert!(added.contains("work"), "输出应含会话限定: {added}");

    let list = execute(
      &SubCommand::Grants {
        action: GrantsAction::List,
      },
      None,
      None,
      Some(&global),
    )
    .expect("grants list");
    assert!(list.contains("fs.write"), "list 应含工具名: {list}");

    // revoke
    // 输出形态 `已添加授权 g-<ts>：<tool> ...`（全角冒号连接），
    // 提取时按冒号切掉工具名。
    let id = added
      .split_whitespace()
      .find(|t| t.starts_with("g-"))
      .expect("id")
      .split('：')
      .next()
      .expect("id token")
      .to_string();
    let revoked = execute(
      &SubCommand::Grants {
        action: GrantsAction::Revoke { id: id.clone() },
      },
      None,
      None,
      Some(&global),
    )
    .expect("grants revoke");
    assert!(revoked.contains(&id), "revoke 输出应含 id: {revoked}");

    let list2 = execute(
      &SubCommand::Grants {
        action: GrantsAction::List,
      },
      None,
      None,
      Some(&global),
    )
    .expect("grants list after revoke");
    assert!(list2.contains("无授权记录"), "revoke 后应为空: {list2}");

    // 审计互留痕：add / revoke 各一条 grant_change。
    let audit_dir = global.join(crate::audit::AUDIT_DIR_NAME);
    let date = jiff::Timestamp::now().to_string()[..10].replace('-', "");
    let content =
      std::fs::read_to_string(audit_dir.join(format!("audit-{date}.jsonl")))
        .expect("审计文件存在");
    let kinds: Vec<String> = content
      .lines()
      .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
      .filter(|v| v["kind"] == "grant_change")
      .map(|v| v["decision"].as_str().expect("decision").to_string())
      .collect();
    assert_eq!(
      kinds,
      vec!["add".to_string(), "revoke".to_string()],
      "审计应含 add 与 revoke: {content}"
    );
  }

  #[test]
  fn grants_add_rejects_invalid_scope_combinations() {
    let dir = tempfile::tempdir().expect("temp");
    let global = dir.path().join("global");
    std::fs::create_dir_all(&global).expect("mkdir");

    // session scope 已解冻：缺 --session 键时拒绝（键必填）
    let session_scope = execute(
      &SubCommand::Grants {
        action: GrantsAction::Add {
          tool: "fs.write".into(),
          scope: Some("session".into()),
          ttl_secs: None,
          session: None,
          note: None,
        },
      },
      None,
      None,
      Some(&global),
    )
    .expect_err("session scope 需要 --session 键");
    assert_eq!(session_scope.code(), "grants_session_requires_key");

    let ttl_no_secs = execute(
      &SubCommand::Grants {
        action: GrantsAction::Add {
          tool: "fs.write".into(),
          scope: Some("ttl".into()),
          ttl_secs: None,
          session: None,
          note: None,
        },
      },
      None,
      None,
      Some(&global),
    )
    .expect_err("ttl 需要 --ttl-secs");
    assert_eq!(ttl_no_secs.code(), "grants_ttl_requires_secs");

    let oneshot_with_secs = execute(
      &SubCommand::Grants {
        action: GrantsAction::Add {
          tool: "fs.write".into(),
          scope: None,
          ttl_secs: Some(60),
          session: None,
          note: None,
        },
      },
      None,
      None,
      Some(&global),
    )
    .expect_err("oneshot 不接受 --ttl-secs");
    assert_eq!(oneshot_with_secs.code(), "grants_oneshot_rejects_ttl");

    let oneshot_with_session = execute(
      &SubCommand::Grants {
        action: GrantsAction::Add {
          tool: "fs.write".into(),
          scope: None,
          ttl_secs: None,
          session: Some("work".into()),
          note: None,
        },
      },
      None,
      None,
      Some(&global),
    )
    .expect_err("oneshot 不接受 --session");
    assert_eq!(
      oneshot_with_session.code(),
      "grants_oneshot_rejects_session"
    );
  }

  #[test]
  fn trust_add_remove_writes_audit() {
    let dir = tempfile::tempdir().expect("temp");
    let global = dir.path().join("global");
    std::fs::create_dir_all(&global).expect("mkdir");
    let project = dir.path().join("proj");

    execute(
      &SubCommand::Trust {
        action: TrustAction::Add {
          path: project.clone(),
          note: None,
        },
      },
      None,
      None,
      Some(&global),
    )
    .expect("trust add");
    execute(
      &SubCommand::Trust {
        action: TrustAction::Remove {
          path: project.clone(),
        },
      },
      None,
      None,
      Some(&global),
    )
    .expect("trust remove");

    let audit_dir = global.join(crate::audit::AUDIT_DIR_NAME);
    let date = jiff::Timestamp::now().to_string()[..10].replace('-', "");
    let content =
      std::fs::read_to_string(audit_dir.join(format!("audit-{date}.jsonl")))
        .expect("审计文件存在");
    let kinds: Vec<String> = content
      .lines()
      .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
      .filter(|v| v["kind"] == "trust_change")
      .map(|v| v["decision"].as_str().expect("decision").to_string())
      .collect();
    assert_eq!(
      kinds,
      vec!["add".to_string(), "revoke".to_string()],
      "审计应含 add 与 revoke: {content}"
    );
  }
}
