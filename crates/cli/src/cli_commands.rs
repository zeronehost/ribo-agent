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

const DOMAIN: &str = "config";

fn cmd_error(code: &'static str, message: impl Into<String>) -> RiboError {
  RiboError::new(DOMAIN, code, message).with_severity(Severity::Error)
}

/// 一次性子命令（无子命令 → REPL）。
#[derive(Debug, Subcommand)]
pub enum SubCommand {
  /// 凭证管理：`auth login|status|logout <provider>`
  Auth {
    /// 凭证子动作（login / status / logout）。
    #[command(subcommand)]
    action: AuthAction,
  },
  /// 信任管理：`trust add|remove|list <path>`
  Trust {
    /// 信任子动作（add / remove / list）。
    #[command(subcommand)]
    action: TrustAction,
  },
  /// 工具授权：`grants add|list|revoke`（临时 / 限时授权）
  Grants {
    /// 授权子动作（add / list / revoke）。
    #[command(subcommand)]
    action: GrantsAction,
  },
  /// 配置诊断：`config --show-origin | --explain`
  Config {
    /// 显示每个字段的来源域
    #[arg(long)]
    show_origin: bool,
    /// 显示字段来源与冲突解释（show-origin 的超集）
    #[arg(long)]
    explain: bool,
  },
  /// 插件概览：`plugins list`
  Plugins {
    /// 插件子动作（list）。
    #[command(subcommand)]
    action: PluginsAction,
  },
  /// 健康自检：静态检查配置 / 凭证 / 技能 / 插件 / 工作区；`--live` 加连通探测
  Doctor {
    /// 开启真实模型连通探测（默认关闭，不访问网络、不要求密钥）
    #[arg(long)]
    live: bool,
  },
  /// HTTP 服务模式：多用户隔离，按 token 分配会话命名空间
  Serve {
    /// 覆盖 `[server].bind` 的监听地址
    #[arg(long, value_name = "ADDR")]
    bind: Option<String>,
  },
  /// 无头单次运行：stdout 只输出最终助手文本，错误摘要走 stderr
  Print {
    /// 用户提示文本
    prompt: String,
    /// 会话键（默认 `default`）
    #[arg(long, value_name = "KEY", default_value = "default")]
    session: String,
  },
  /// 无头单次运行：stdout 输出 NDJSON 事件流，末行附 run_end 摘要
  Json {
    /// 用户提示文本
    prompt: String,
    /// 会话键（默认 `default`）
    #[arg(long, value_name = "KEY", default_value = "default")]
    session: String,
  },
  /// 无头 RPC：stdin 逐行读 NDJSON 命令，stdout 逐行回 NDJSON 响应与事件
  Rpc {
    /// 未显式指定 session 时使用的会话键
    #[arg(long, value_name = "KEY", default_value = "default")]
    session: String,
  },
  /// 调试回放：只读回放历史 run，逐步推进停在工具调用边界
  Replay {
    /// 会话键
    #[arg(long, value_name = "KEY")]
    session: String,
    /// 指定 run（缺省时列出该会话的全部 run）
    #[arg(long, value_name = "RUN_ID")]
    run: Option<String>,
    /// 分支会话的回放路径节点 id（缺省活跃叶；旧会话线性回放）
    #[arg(long, value_name = "NODE_ID")]
    leaf: Option<String>,
    /// NDJSON 事件流输出（外部工具消费），不进入交互单步
    #[arg(long)]
    json: bool,
    /// 追加压缩前后对比视图（需要会话含 compaction 记录）
    #[arg(long)]
    show_compaction: bool,
    /// 连续播放，不在工具调用边界暂停
    #[arg(long)]
    no_pause: bool,
  },
}

/// 凭证管理子动作：写入 / 查看 / 删除 provider 的 API key。
#[derive(Debug, Subcommand)]
pub enum AuthAction {
  /// 设置 provider 的 API key（交互提示从 stdin 读取）
  Login {
    /// provider id
    provider: String,
    /// API key（可选；省略时交互提示从 stdin 读取一行）
    #[arg(long, value_name = "KEY")]
    api_key: Option<String>,
  },
  /// 列出已配置 provider（不显示密钥）
  Status,
  /// 删除 provider
  Logout {
    /// provider id
    provider: String,
  },
}

/// 代码信任子动作：授予 / 撤销 / 列出项目信任记录。
#[derive(Debug, Subcommand)]
pub enum TrustAction {
  /// 授予项目代码信任
  Add {
    /// 项目路径
    path: PathBuf,
    /// 备注
    #[arg(long)]
    note: Option<String>,
  },
  /// 撤销项目代码信任
  Remove {
    /// 项目路径
    path: PathBuf,
  },
  /// 列出所有信任记录
  List,
}

/// 工具授权子动作：添加 / 列出 / 撤销临时或限时授权。
#[derive(Debug, Subcommand)]
pub enum GrantsAction {
  /// 添加工具授权（默认 oneshot；授权动作本身写审计）
  Add {
    /// 精确工具名（如 fs.write；不做参数谓词模式授权）
    tool: String,
    /// 范围：oneshot（默认，命中一次即失效）| ttl（限时）
    #[arg(long, value_name = "SCOPE")]
    scope: Option<String>,
    /// ttl 有效秒数（仅 --scope ttl 时允许）
    #[arg(long, value_name = "SECS")]
    ttl_secs: Option<u64>,
    /// 会话限定（仅 ttl：该授权只在指定会话键生效）
    #[arg(long, value_name = "KEY")]
    session: Option<String>,
    /// 备注（审批人信息等）
    #[arg(long)]
    note: Option<String>,
  },
  /// 列出全部授权
  List,
  /// 撤销指定 id 的授权
  Revoke {
    /// 授权 id（grants list 查看）
    id: String,
  },
}

/// 插件子动作：当前仅查看。
#[derive(Debug, Subcommand)]
pub enum PluginsAction {
  /// 列出插件条目与只读挂载点（取代插件域）
  List,
}

/// 解析全局域根：`--global-dir` > 平台默认配置目录 + /ribo。
///
/// 与 `GlobalDomain::discover` 不同，本函数**会创建目录**（首次使用即
/// 创建）——子命令是用户显式操作，创建目录天经地义。
pub fn resolve_or_create_global_root(
  cli_dir: Option<&Path>,
  config_path: Option<&Path>,
) -> RiboResult<PathBuf> {
  // 与读取端共用同一解析真值（--global-dir > [global].dir > 默认）。
  let table = config_path
    .and_then(|p| std::fs::read_to_string(p).ok())
    .and_then(|text| text.parse::<toml::Table>().ok());
  let root = crate::config::resolve_global_dir(cli_dir, table.as_ref())
    .ok_or_else(|| {
      cmd_error(
        "global_dir_unavailable",
        "cannot determine platform config directory; use --global-dir",
      )
    })?;
  std::fs::create_dir_all(&root).map_err(|e| {
    cmd_error(
      "global_dir_unwritable",
      format!("cannot create global dir {}: {e}", root.display()),
    )
  })?;
  Ok(root)
}

/// 执行子命令，返回面向用户的输出文本（main.rs 打印后退出）。
///
/// # Errors
///
/// 文件 IO / TOML 解析失败 → `config.*` 错误码。
pub fn execute(
  command: &SubCommand,
  config_path: Option<&Path>,
  cli_root: Option<&Path>,
  global_dir: Option<&Path>,
) -> RiboResult<String> {
  match command {
    // serve 与三种无头模式都需装配 Harness，由 main 异步入口拦截。
    SubCommand::Serve { .. } => Err(cmd_error(
      "serve.not_in_sync_path",
      "serve must be started from the async entrypoint",
    )),
    SubCommand::Print { .. }
    | SubCommand::Json { .. }
    | SubCommand::Rpc { .. } => Err(cmd_error(
      "headless.not_in_sync_path",
      "headless modes must be started from the async entrypoint",
    )),
    SubCommand::Auth { action } => {
      execute_auth(action, global_dir, config_path)
    }
    SubCommand::Trust { action } => {
      execute_trust(action, global_dir, config_path)
    }
    SubCommand::Grants { action } => {
      execute_grants(action, global_dir, config_path)
    }
    SubCommand::Config {
      show_origin,
      explain,
    } => execute_config(
      *show_origin || *explain,
      config_path,
      cli_root,
      global_dir,
    ),
    SubCommand::Plugins { action } => {
      execute_plugins(action, config_path, cli_root, global_dir)
    }
    SubCommand::Doctor { live } => {
      let outcome =
        LoadOutcome::load_with_global(config_path, cli_root, global_dir);
      Ok(execute_doctor(&outcome, *live, config_path, global_dir))
    }
    SubCommand::Replay {
      session,
      run,
      leaf,
      json,
      show_compaction,
      no_pause,
    } => execute_replay(&ReplayArgs {
      session: session.clone(),
      run: run.clone(),
      leaf: leaf.clone(),
      json: *json,
      show_compaction: *show_compaction,
      no_pause: *no_pause,
      config_path: config_path.map(Path::to_path_buf),
      cli_root: cli_root.map(Path::to_path_buf),
      global_dir: global_dir.map(Path::to_path_buf),
    }),
  }
}

/// auth 子命令。
fn execute_auth(
  action: &AuthAction,
  global_dir: Option<&Path>,
  config_path: Option<&Path>,
) -> RiboResult<String> {
  let root = resolve_or_create_global_root(global_dir, config_path)?;
  let path = root.join("auth.toml");
  let mut cfg = AuthConfig::load(&path)?;
  match action {
    AuthAction::Login { provider, api_key } => {
      let key = match api_key {
        Some(k) => k.clone(),
        None => {
          // 提示用标准库 print!（Windows 控制台 UTF-8 正常）；
          // 密钥用 rpassword 从 TTY 无回显读取（不回显到终端）。
          // rpassword::prompt_password 的内部输出通道在 Windows
          // 会把 UTF-8 中文按 GBK 解码导致乱码，故提示与读取分离。
          use std::io::Write;
          print!("请输入 provider `{provider}` 的 API key：");
          std::io::stdout()
            .flush()
            .map_err(|e| cmd_error("auth_key_read_failed", e.to_string()))?;
          let key = rpassword::read_password()
            .map_err(|e| cmd_error("auth_key_read_failed", e.to_string()))?;
          let trimmed = key.trim().to_string();
          if trimmed.is_empty() {
            return Err(cmd_error("auth_key_invalid", "empty API key"));
          }
          trimmed
        }
      };
      cfg.set_api_key(provider, &key);
      cfg.save(&path)?;
      Ok(format!("已设置 provider `{provider}` 的 API key"))
    }
    AuthAction::Status => {
      let ids = cfg.provider_ids();
      if ids.is_empty() {
        return Ok(format!(
          "未配置任何 provider（auth.toml: {}）",
          path.display()
        ));
      }
      let mut out = format!("已配置的 provider（{}）：\n", path.display());
      for id in ids {
        out.push_str(&format!("  - {id}\n"));
      }
      Ok(out)
    }
    AuthAction::Logout { provider } => {
      let removed = cfg.remove_provider(provider);
      if removed {
        cfg.save(&path)?;
        Ok(format!("已删除 provider `{provider}`"))
      } else {
        Ok(format!("provider `{provider}` 不存在，无需删除"))
      }
    }
  }
}

/// trust 子命令。
fn execute_trust(
  action: &TrustAction,
  global_dir: Option<&Path>,
  config_path: Option<&Path>,
) -> RiboResult<String> {
  let root = resolve_or_create_global_root(global_dir, config_path)?;
  let path = root.join("trusted_projects.toml");
  let mut trust = TrustedProjects::load(&path)?;
  match action {
    TrustAction::Add {
      path: project,
      note,
    } => {
      let key = project.to_string_lossy();
      trust.add_project(&key, note.as_deref());
      trust.save(&path)?;
      audit_global_action(&root, |logger| {
        let mut record =
          AuditRecord::now(AuditKind::TrustChange, key.to_string(), "add");
        record.reason = note.clone();
        logger.log(record);
      });
      Ok(format!("已授予项目 `{key}` 代码信任"))
    }
    TrustAction::Remove { path: project } => {
      let key = project.to_string_lossy();
      let ok = trust.revoke_project(&key);
      if ok {
        trust.save(&path)?;
        audit_global_action(&root, |logger| {
          logger.log(AuditRecord::now(
            AuditKind::TrustChange,
            key.to_string(),
            "revoke",
          ));
        });
        Ok(format!("已撤销项目 `{key}` 的代码信任"))
      } else {
        Ok(format!("项目 `{key}` 无信任记录，无需撤销"))
      }
    }
    TrustAction::List => {
      let projects = trust.projects();
      if projects.is_empty() {
        return Ok(format!(
          "无信任记录（trusted_projects.toml: {}）",
          path.display()
        ));
      }
      let mut out = String::from("代码信任记录：\n");
      for entry in projects {
        out.push_str(&format!(
          "  - {} = {}\n",
          entry.path,
          if entry.code_trust {
            "trusted"
          } else {
            "denied"
          }
        ));
      }
      Ok(out)
    }
  }
}

/// global 根目录上的审计动作：打开临时 AuditLogger 写一条记录。
///
/// CLI 子命令是短命进程：logger Drop 时写线程排空后才退出，保证
/// 落盘。审计目录不可用 → 降级 disabled（不中断子命令主流程）。
fn audit_global_action(root: &Path, write: impl FnOnce(&AuditLogger)) {
  let logger = AuditLogger::open(&root.join(crate::audit::AUDIT_DIR_NAME))
    .unwrap_or_else(|err| {
      tracing::warn!(error = %err, "audit disabled: cannot open audit dir");
      AuditLogger::disabled()
    });
  write(&logger);
  // Drop 排空写线程。
}

/// grants 子命令：工具授权管理（临时 / 限时授权的 CLI 入口）。
fn execute_grants(
  action: &GrantsAction,
  global_dir: Option<&Path>,
  config_path: Option<&Path>,
) -> RiboResult<String> {
  let root = resolve_or_create_global_root(global_dir, config_path)?;
  let path = root.join(GRANTS_FILE_NAME);
  match action {
    GrantsAction::Add {
      tool,
      scope,
      ttl_secs,
      session,
      note,
    } => {
      // scope 校验：oneshot / ttl / session 三种
      let scope = match scope.as_deref().unwrap_or("oneshot") {
        "oneshot" => GrantScope::Oneshot,
        "ttl" => GrantScope::Ttl,
        "session" => GrantScope::Session,
        other => {
          return Err(cmd_error(
            "grants_invalid_scope",
            format!("未知 scope `{other}`；可选值：oneshot | ttl | session"),
          ));
        }
      };
      if scope == GrantScope::Ttl && ttl_secs.is_none() {
        return Err(cmd_error(
          "grants_ttl_requires_secs",
          "--scope ttl 需要 --ttl-secs N",
        ));
      }
      if scope == GrantScope::Session && session.is_none() {
        return Err(cmd_error(
          "grants_session_requires_key",
          "--scope session 需要 --session <key>（会话键必填）",
        ));
      }
      if scope == GrantScope::Oneshot && ttl_secs.is_some() {
        return Err(cmd_error(
          "grants_oneshot_rejects_ttl",
          "--ttl-secs 仅在 --scope ttl 时有效",
        ));
      }
      if scope == GrantScope::Oneshot && session.is_some() {
        return Err(cmd_error(
          "grants_oneshot_rejects_session",
          "--session 仅在 --scope ttl 时有效（会话限定维度）",
        ));
      }
      let mut grants = Grants::load(&path)?;
      let input = GrantInput {
        tool: tool.clone(),
        scope,
        expires_at: ttl_secs
          .map(|secs| jiff::Timestamp::now().as_second() + secs as i64),
        session_key: session.clone(),
        note: note.clone(),
      };
      let added = grants.add(input);
      grants.save(&path)?;
      let scope_text = match added.scope {
        GrantScope::Oneshot => "oneshot".to_string(),
        GrantScope::Ttl => format!(
          "ttl（至 {}）",
          jiff::Timestamp::from_second(added.expires_at.unwrap_or_default())
            .map(|t| t.to_string())
            .unwrap_or_else(|_| "invalid".into())
        ),
        GrantScope::Session => "session（会话关闭即失效）".to_string(),
      };
      audit_global_action(&root, |logger| {
        let mut record =
          AuditRecord::now(AuditKind::GrantChange, &added.tool, "add");
        record.reason = note.clone();
        record.args_digest =
          Some(serde_json::json!({ "id": added.id, "scope": scope_text }));
        logger.log(record);
      });
      Ok(format!(
        "已添加授权 {}：{} {}{}",
        added.id,
        added.tool,
        scope_text,
        added
          .session_key
          .as_ref()
          .map(|s| format!("，限定会话 {s}"))
          .unwrap_or_default()
      ))
    }
    GrantsAction::List => {
      let grants = Grants::load(&path)?;
      let list = grants.list();
      if list.is_empty() {
        return Ok(format!("无授权记录（{}）", path.display()));
      }
      let mut out = String::from("工具授权：\n");
      for grant in list {
        let scope_text = match grant.scope {
          GrantScope::Oneshot => "oneshot".to_string(),
          GrantScope::Session => {
            "session（进程内生成，重启即失效）".to_string()
          }
          GrantScope::Ttl => {
            let expired = grant
              .expires_at
              .is_some_and(|e| e <= jiff::Timestamp::now().as_second());
            format!("ttl{}", if expired { "（已过期）" } else { "" })
          }
        };
        out.push_str(&format!(
          "  - {} {} {}{}{}\n",
          grant.id,
          grant.tool,
          scope_text,
          grant
            .session_key
            .as_ref()
            .map(|s| format!(" @ {s}"))
            .unwrap_or_default(),
          grant
            .note
            .as_ref()
            .map(|n| format!("（{n}）"))
            .unwrap_or_default()
        ));
      }
      Ok(out)
    }
    GrantsAction::Revoke { id } => {
      let mut grants = Grants::load(&path)?;
      let ok = grants.revoke(id);
      if ok {
        grants.save(&path)?;
        audit_global_action(&root, |logger| {
          logger.log(AuditRecord::now(
            AuditKind::GrantChange,
            id.clone(),
            "revoke",
          ));
        });
        Ok(format!("已撤销授权 `{id}`"))
      } else {
        Ok(format!("授权 `{id}` 不存在，无需撤销"))
      }
    }
  }
}

/// config 子命令：来源标记 / 冲突解释。
fn execute_config(
  show_origin: bool,
  config_path: Option<&Path>,
  cli_root: Option<&Path>,
  global_dir: Option<&Path>,
) -> RiboResult<String> {
  if !show_origin {
    return Err(cmd_error(
      "config_arg_missing",
      "config requires --show-origin or --explain",
    ));
  }
  let outcome =
    LoadOutcome::load_with_global(config_path, cli_root, global_dir);
  let mut out = String::from("配置来源（未列出的字段为 default）：\n");
  for (field, origin) in outcome.origins.iter() {
    let label = match origin {
      ConfigOrigin::Default => "default",
      ConfigOrigin::Global => "global",
      ConfigOrigin::Project => "project",
      ConfigOrigin::Cli => "cli",
    };
    out.push_str(&format!("  {field} = {label}\n"));
  }
  Ok(out)
}

/// plugins 子命令：两栏列出条目与域。
fn execute_plugins(
  action: &PluginsAction,
  config_path: Option<&Path>,
  cli_root: Option<&Path>,
  global_dir: Option<&Path>,
) -> RiboResult<String> {
  match action {
    PluginsAction::List => {
      let outcome =
        LoadOutcome::load_with_global(config_path, cli_root, global_dir);
      let mut out = String::from("Plugin Entries:\n");
      for entry in &outcome.plugins.entries {
        out.push_str(&format!("  - {}  [project]\n", entry.path.display()));
      }
      if let Ok(mounts) = crate::config::assemble::validate_fs_mounts(&outcome)
        && !mounts.is_empty()
      {
        out.push_str("\nRead-only mounts:\n");
        for (name, root) in &mounts {
          out.push_str(&format!("  - {:<16} {}\n", name, root.display()));
        }
      }
      Ok(out)
    }
  }
}

/// 自检条目的状态标记。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CheckStatus {
  Ok,
  Warn,
  Fail,
  Skip,
}

impl CheckStatus {
  fn label(self) -> &'static str {
    match self {
      Self::Ok => "OK",
      Self::Warn => "WARN",
      Self::Fail => "FAIL",
      Self::Skip => "SKIP",
    }
  }
}

/// 自检报告：四段输出 + 状态计数。
#[derive(Debug, Default)]
struct DoctorReport {
  config: Vec<String>,
  credentials: Vec<String>,
  workspace: Vec<String>,
  audit: Vec<String>,
  ok: usize,
  warn: usize,
  fail: usize,
}

impl DoctorReport {
  fn add(&mut self, section: DoctorSection, status: CheckStatus, text: String) {
    match status {
      CheckStatus::Ok => self.ok += 1,
      CheckStatus::Warn => self.warn += 1,
      CheckStatus::Fail => self.fail += 1,
      // SKIP 项只展示，不计入通过 / 告警 / 失败汇总。
      CheckStatus::Skip => {}
    }
    let line = format!("  [{}] {text}", status.label());
    match section {
      DoctorSection::Config => self.config.push(line),
      DoctorSection::Credentials => self.credentials.push(line),
      DoctorSection::Workspace => self.workspace.push(line),
      DoctorSection::Audit => self.audit.push(line),
    }
  }

  fn render(&self) -> String {
    let mut out = String::from("配置\n");
    out.push_str(&self.config.join("\n"));
    out.push_str("\n\n凭证\n");
    out.push_str(&self.credentials.join("\n"));
    out.push_str("\n\n工作区\n");
    out.push_str(&self.workspace.join("\n"));
    out.push_str("\n\n审计\n");
    out.push_str(&self.audit.join("\n"));
    out.push_str(&format!(
      "\n\n{} 项通过 / {} 项告警 / {} 项失败",
      self.ok, self.warn, self.fail
    ));
    out
  }
}

/// `ribo replay` 的解析结果与配置定位。
///
/// 参数打包避免函数签名超长；三个路径原样透传
/// `LoadOutcome::load_with_global`。
struct ReplayArgs {
  session: String,
  run: Option<String>,
  leaf: Option<String>,
  json: bool,
  show_compaction: bool,
  no_pause: bool,
  config_path: Option<PathBuf>,
  cli_root: Option<PathBuf>,
  global_dir: Option<PathBuf>,
}

/// 调试回放：只读回放历史 run。
///
/// 流程：配置定位 sessions 目录 → `load_timeline` 解析 → 无 `--run`
/// 列出全部 run（单 run 自动选中）→ 事件重建 → `--json` NDJSON 输出
/// 或交互单步（工具边界暂停）→ `--show-compaction` 追加压缩对比视图。
/// 全程只读 JSONL：不写盘、不触发模型调用、不物化 Session。
fn execute_replay(args: &ReplayArgs) -> RiboResult<String> {
  use ra_harness::build_events;

  let outcome = LoadOutcome::load_with_global(
    args.config_path.as_deref(),
    args.cli_root.as_deref(),
    args.global_dir.as_deref(),
  );
  let session = args.session.as_str();
  let sessions = crate::config::assemble::sessions_dir(&outcome.harness.root);
  let store = ra_harness::JsonlSessionStore::new(sessions);
  let timeline = store.load_timeline(session)?;
  if timeline.messages.is_empty() {
    return Err(cmd_error(
      "replay_session_not_found",
      format!("session not found or empty: {session}"),
    ));
  }

  // 无 --run：列出全部 run；单 run 自动选中，多 run 提示指定
  let run_id: Option<String> = match args.run.as_deref() {
    Some(run) => Some(run.to_string()),
    None => {
      let runs = timeline.list_runs();
      if runs.len() == 1 {
        Some(runs[0].run_id.clone())
      } else {
        let mut listing =
          format!("session {session} has {} runs:\n", runs.len());
        for summary in &runs {
          listing.push_str(&format!(
            "  {}  lines {}-{}  {} msgs  {}\n",
            summary.run_id,
            summary.first_line,
            summary.last_line,
            summary.message_count,
            if summary.closed { "closed" } else { "unclosed" },
          ));
        }
        listing.push_str("use --run <RUN_ID> to replay one");
        return Ok(listing);
      }
    }
  };

  let (selected, legacy_linear) =
    timeline.select_messages(args.leaf.as_deref());
  let events = build_events(&timeline, &selected, run_id.as_deref());

  if args.json {
    // NDJSON 事件流（外部工具消费），不进交互单步
    let mut out = String::new();
    for event in &events {
      out.push_str(&serde_json::to_string(event).map_err(|err| {
        cmd_error("replay_serialize_failed", err.to_string())
      })?);
      out.push('\n');
    }
    return Ok(out);
  }

  // 交互视图：先打头部标注，再单步推进
  let mut stdout = std::io::stdout().lock();
  let _ = std::io::Write::write_all(
    &mut stdout,
    format!(
      "replay session={session} run={} events={}{}\n",
      run_id.as_deref().unwrap_or("(all)"),
      events.len(),
      if legacy_linear {
        "  [legacy linear session]"
      } else {
        ""
      },
    )
    .as_bytes(),
  );
  let mut source = std::io::stdin().lines().map_while(Result::ok);
  let options = crate::replay_view::StepOptions {
    no_pause: args.no_pause,
  };
  let exit = crate::replay_view::step_through(
    &events,
    &options,
    &mut source,
    &mut stdout,
  )
  .map_err(|err| {
    cmd_error("replay_io_failed", format!("replay terminal io: {err}"))
  })?;
  drop(source);

  // 压缩对比视图：边界 = 该 run 的末条消息（无 run 过滤时为路径末尾）
  let mut summary_lines = Vec::new();
  if args.show_compaction {
    let boundary = match &run_id {
      Some(run) => selected
        .iter()
        .rposition(|message| message.run_id == *run)
        .map_or(selected.len(), |position| position + 1),
      None => selected.len(),
    };
    if let Some(diff) = timeline.compaction_diff(&selected[..boundary]) {
      let mode = if diff.exact {
        "exact"
      } else {
        "reconstructed (approximate)"
      };
      summary_lines.push(format!(
        "compaction diff [{}]: removed={} kept={} model={}",
        mode,
        diff.removed,
        diff.kept.len(),
        diff.model,
      ));
      summary_lines.push(format!("summary:\n{}", diff.summary));
      for message in &diff.kept {
        summary_lines.push(render_kept_message(message));
      }
    } else {
      summary_lines
        .push("no compaction record in range; nothing to compare".to_string());
    }
  }

  let mut output = match exit {
    crate::replay_view::ReplayExit::Quit => "replay quit.".to_string(),
    crate::replay_view::ReplayExit::Completed => {
      format!("replay completed: {} events.", events.len())
    }
  };
  for line in summary_lines {
    output.push_str("\n\n");
    output.push_str(&line);
  }
  Ok(output)
}

/// 压缩对比视图里保留消息的单行摘要。
fn render_kept_message(message: &ra_core::message::Message) -> String {
  use ra_core::message::{Content, Message, UserContent};
  let text = match message {
    Message::User(user) => match &user.content {
      UserContent::Text(text) => text.clone(),
      UserContent::Blocks(blocks) => blocks
        .iter()
        .filter_map(|block| match block {
          Content::Text(text) => Some(text.content.as_str()),
          _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n"),
    },
    Message::Assistant(assistant) => assistant
      .content
      .iter()
      .filter_map(|block| match block {
        Content::Text(text) => Some(text.content.as_str()),
        _ => None,
      })
      .collect::<Vec<_>>()
      .join("\n"),
    Message::ToolResult(result) => result.tool_name.clone(),
  };
  format!("  kept: {}", ra_harness::truncate_chars(&text, 120))
}

/// 自检输出的四个分组。
#[derive(Debug, Clone, Copy)]
enum DoctorSection {
  Config,
  Credentials,
  Workspace,
  Audit,
}

/// 把绝对路径收敛为相对工作区的展示形式，避免终端打印用户主目录。
fn relative_to_root(path: &Path, root: &Path) -> String {
  path
    .strip_prefix(root)
    .map(|p| {
      let s = p.to_string_lossy();
      if s.is_empty() {
        ".".to_string()
      } else {
        s.into_owned()
      }
    })
    .unwrap_or_else(|_| path.to_string_lossy().into_owned())
}

/// 静态检查 1：配置解析结果（fatal_error / warnings）。
fn check_config_parse(
  report: &mut DoctorReport,
  outcome: &LoadOutcome,
  config_path: Option<&Path>,
) {
  if let Some(err) = &outcome.fatal_error {
    // 错误 message 含具体文件路径，报告里只泄露错误码，路径由用户从配置自查。
    report.add(
      DoctorSection::Config,
      CheckStatus::Fail,
      format!("配置解析：{}（见 ribo config --explain）", err.code()),
    );
  } else {
    let name = config_path
      .map(|p| relative_to_root(p, &outcome.harness.root))
      .unwrap_or_else(|| "默认配置".to_string());
    report.add(
      DoctorSection::Config,
      CheckStatus::Ok,
      format!("配置解析：{name}"),
    );
  }
  for warning in &outcome.warnings {
    report.add(
      DoctorSection::Config,
      CheckStatus::Warn,
      format!("配置告警：{warning}"),
    );
  }
}

/// 静态检查 2：配置来源表（无失败态，仅展示）。
fn check_config_origin(report: &mut DoctorReport, outcome: &LoadOutcome) {
  let mut entries: Vec<(String, ConfigOrigin)> = outcome
    .origins
    .iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect();
  entries.sort_by(|a, b| a.0.cmp(&b.0));
  if entries.is_empty() {
    report.add(
      DoctorSection::Config,
      CheckStatus::Ok,
      "配置来源：全部为默认值".to_string(),
    );
    return;
  }
  let rendered = entries
    .iter()
    .map(|(field, origin)| format!("{field}={origin:?}"))
    .collect::<Vec<_>>()
    .join(", ");
  report.add(
    DoctorSection::Config,
    CheckStatus::Ok,
    format!("配置来源：{rendered}"),
  );
}

/// 静态检查 3：provider 声明与 `[routing].default` 二元组。
fn check_model_routing(report: &mut DoctorReport, outcome: &LoadOutcome) {
  let routing = &outcome.provider.routing.default;
  if outcome.provider.providers.is_empty() {
    report.add(
      DoctorSection::Config,
      CheckStatus::Fail,
      "模型声明：无 [[providers.models]]（ribo config --explain）".to_string(),
    );
    return;
  }
  let registered = outcome.provider.providers.iter().any(|p| {
    p.provider_id == routing.provider
      && p.models.iter().any(|m| m.id == routing.model)
  });
  if registered {
    let count: usize = outcome
      .provider
      .providers
      .iter()
      .map(|p| p.models.len())
      .sum();
    report.add(
      DoctorSection::Config,
      CheckStatus::Ok,
      format!(
        "模型与路由：{} 个模型，default = {}/{}",
        count, routing.provider, routing.model
      ),
    );
  } else {
    report.add(
      DoctorSection::Config,
      CheckStatus::Fail,
      format!(
        "模型与路由：[routing].default 指向未注册的 {}/{}",
        routing.provider, routing.model
      ),
    );
  }
  // compat 兼容开关提示。只提示不判定网关好坏——这是建议
  // 不是故障，避免 doctor 输出被误读为配置错误。anthropic 无此痛点
  //（max_tokens 必填、usage 与结构化输出机制不同），不提示。
  for entry in &outcome.provider.providers {
    match entry.adapter.as_str() {
      "openai-chat" | "openai-responses" => {
        if entry.compat.is_none() {
          report.add(
            DoctorSection::Config,
            CheckStatus::Warn,
            format!(
              "兼容开关：provider {} 未显式声明 [providers.compat]（网关不支持 stream_options / strict 时请在配置中关闭）",
              entry.provider_id
            ),
          );
        } else {
          report.add(
            DoctorSection::Config,
            CheckStatus::Ok,
            format!(
              "兼容开关：provider {} compat 已显式声明",
              entry.provider_id
            ),
          );
        }
      }
      _ => {}
    }
  }
}

/// 静态检查 4：凭证存在性。只读 auth.toml 的 id 列表，不读取任何密钥值。
///
/// 装配期因 key 缺失被跳过的 provider 会留 `provider entry incomplete: <id>`
/// 告警，这里按 id 点名提示，避免笼统一句「未配置」让人猜是哪个通道。
fn check_credentials(
  report: &mut DoctorReport,
  outcome: &LoadOutcome,
  global_dir: Option<&Path>,
  config_path: Option<&Path>,
) {
  let mut path = global_dir.map(Path::to_path_buf);
  if path.is_none()
    && let Some(table) = config_path
      .and_then(|p| std::fs::read_to_string(p).ok())
      .and_then(|text| text.parse::<toml::Table>().ok())
  {
    path = crate::config::resolve_global_dir(None, Some(&table));
  }
  let ids = match path {
    Some(root) => match AuthConfig::load(&root.join("auth.toml")) {
      Ok(cfg) => cfg.provider_ids(),
      Err(err) => {
        report.add(
          DoctorSection::Credentials,
          CheckStatus::Fail,
          format!("凭证文件：读取失败（{}）", err.code()),
        );
        return;
      }
    },
    None => Vec::new(),
  };
  // 配置声明了但装配期因 key 缺失被跳过的 provider（warning 携带 id）。
  let mut skipped: Vec<String> = outcome
    .warnings
    .iter()
    .filter_map(|w| w.strip_prefix("provider entry incomplete: "))
    .map(str::to_string)
    .collect();
  skipped.sort();
  skipped.dedup();
  for id in &skipped {
    report.add(
      DoctorSection::Credentials,
      CheckStatus::Warn,
      format!("凭证：{id} 未设置 API key（ribo auth login {id}）"),
    );
  }
  if ids.is_empty() {
    report.add(
      DoctorSection::Credentials,
      CheckStatus::Warn,
      "凭证：未设置任何 provider（ribo auth login <provider>）".to_string(),
    );
  } else {
    report.add(
      DoctorSection::Credentials,
      CheckStatus::Ok,
      format!("凭证：已配置 {} 个 provider（未显示密钥）", ids.len()),
    );
  }
}

/// 预算段提示：未配置限额时提示默认不限额（非故障）。
fn check_budget(report: &mut DoctorReport, outcome: &LoadOutcome) {
  let budget = &outcome.budget;
  if budget.session_max_tokens <= 0
    && budget.session_max_cost <= 0.0
    && budget.model_max_tokens <= 0
  {
    report.add(
      DoctorSection::Config,
      CheckStatus::Skip,
      "预算：未配置 [budget]，默认不限额".to_string(),
    );
    return;
  }
  report.add(
    DoctorSection::Config,
    CheckStatus::Ok,
    format!(
      "预算：session_tokens={} session_cost={} model_tokens={}",
      budget.session_max_tokens,
      budget.session_max_cost,
      budget.model_max_tokens
    ),
  );
}

fn check_fs_mounts(report: &mut DoctorReport, outcome: &LoadOutcome) {
  match crate::config::assemble::validate_fs_mounts(outcome) {
    Ok(mounts) => report.add(
      DoctorSection::Workspace,
      CheckStatus::Ok,
      format!("fs 只读挂载：{} 个合法挂载", mounts.len()),
    ),
    Err(err) => report.add(
      DoctorSection::Workspace,
      CheckStatus::Fail,
      format!("fs 只读挂载：{}", err.message()),
    ),
  }
}

/// 静态检查 6：插件声明路径与代码信任。
fn check_plugins(report: &mut DoctorReport, outcome: &LoadOutcome) {
  if outcome.plugins.entries.is_empty() {
    report.add(
      DoctorSection::Workspace,
      CheckStatus::Ok,
      "插件：无显式声明".to_string(),
    );
    return;
  }
  let mut bad = Vec::new();
  for entry in &outcome.plugins.entries {
    let full = outcome.harness.root.join(&entry.path);
    if !full.is_file() {
      bad.push(relative_to_root(&full, &outcome.harness.root));
    }
  }
  if bad.is_empty() {
    report.add(
      DoctorSection::Workspace,
      CheckStatus::Ok,
      format!(
        "插件：{} 个声明的 wasm 文件存在",
        outcome.plugins.entries.len()
      ),
    );
  } else {
    report.add(
      DoctorSection::Workspace,
      CheckStatus::Fail,
      format!("插件：wasm 文件缺失 {}", bad.join(", ")),
    );
  }
  // 项目声明了插件但没有代码信任记录 → 装配期会跳过加载，给出修复建议。
  let has_trust = outcome
    .code_trust
    .as_ref()
    .is_some_and(|ctx| ctx.is_project_code_trusted(&outcome.harness.root));
  if !has_trust {
    report.add(
      DoctorSection::Workspace,
      CheckStatus::Warn,
      format!(
        "插件信任：项目未授予代码信任（ribo trust add {}）",
        relative_to_root(&outcome.harness.root, &outcome.harness.root)
      ),
    );
  }
}

/// 静态检查 7：技能目录存在性与 frontmatter 可解析性。
fn check_skills(report: &mut DoctorReport, outcome: &LoadOutcome) {
  let roots = crate::config::assemble::doctor_skill_roots(outcome);
  let (skills, diagnostics) = SkillsLoader::with_origins(roots).load();
  let mut listing_failed = 0usize;
  let mut bad_files = Vec::new();
  for diag in diagnostics {
    match diag.code {
      SkillDiagnosticCode::RootMissing | SkillDiagnosticCode::ListFailed => {
        listing_failed += 1
      }
      other => {
        let name = diag
          .location
          .as_deref()
          .map(|p| relative_to_root(p, &outcome.harness.root))
          .unwrap_or_else(|| "<root>".to_string());
        bad_files.push(format!("{name}({other:?})"));
      }
    }
  }
  if !bad_files.is_empty() {
    report.add(
      DoctorSection::Workspace,
      CheckStatus::Fail,
      format!(
        "技能内容：{} 个坏文件 {}",
        bad_files.len(),
        bad_files.join(", ")
      ),
    );
  } else {
    report.add(
      DoctorSection::Workspace,
      CheckStatus::Ok,
      format!("技能目录：{} 个技能解析通过", skills.len()),
    );
  }
  if listing_failed > 0 {
    report.add(
      DoctorSection::Workspace,
      CheckStatus::Warn,
      format!("技能目录：{listing_failed} 个扫描目录不存在或不可读"),
    );
  }
}

/// 静态检查 9：审计目录可用性。
///
/// 审计不可被日志配置关闭（无开关），doctor 只报告落点状态：
/// Global 域未启用 → SKIP（审计与授权均未启用）；目录可创建 →
/// OK（列出既有审计文件数与授权记录数）；创建失败 → FAIL。
/// 写失败计数是进程内状态，doctor 独立进程不可见，仅报告静态可用性。
fn check_audit(report: &mut DoctorReport, outcome: &LoadOutcome) {
  let Some(global_root) = outcome
    .code_trust
    .as_ref()
    .and_then(|ctx| ctx.global_root())
  else {
    report.add(
      DoctorSection::Audit,
      CheckStatus::Skip,
      "审计：未启用（无 Global 域，审计与授权随 Global 域生效）".to_string(),
    );
    return;
  };
  let audit_dir = global_root.join(crate::audit::AUDIT_DIR_NAME);
  match crate::audit::AuditLogger::open(&audit_dir) {
    Ok(logger) => {
      drop(logger);
      let files = std::fs::read_dir(&audit_dir)
        .map(|entries| {
          entries
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().starts_with("audit-"))
            .count()
        })
        .unwrap_or(0);
      let grants_file =
        global_root.join(crate::config::grants::GRANTS_FILE_NAME);
      let grants_note = if grants_file.exists() {
        crate::config::grants::Grants::load(&grants_file)
          .map(|g| format!("，授权 {} 条", g.list().len()))
          .unwrap_or_else(|_| "，授权文件损坏（评估按空表处理）".to_string())
      } else {
        String::new()
      };
      report.add(
        DoctorSection::Audit,
        CheckStatus::Ok,
        format!(
          "审计：{} 可写（既有 {} 个按天文件{grants_note}）",
          audit_dir.display(),
          files
        ),
      );
    }
    Err(err) => {
      report.add(
        DoctorSection::Audit,
        CheckStatus::Fail,
        format!("审计：{} 不可用（{err}）", audit_dir.display()),
      );
    }
  }
}

/// 静态检查 8：工作区可写与会话目录可创建。
///
/// doctor 只读，不真正创建目录：逐层向上找第一个已存在的祖先，
/// 用 `readonly` 标志判定可写性，推断 `.ribo/sessions` 能否创建。
fn check_workspace(report: &mut DoctorReport, outcome: &LoadOutcome) {
  let root = &outcome.harness.root;
  if !root.is_dir() {
    report.add(
      DoctorSection::Workspace,
      CheckStatus::Fail,
      "工作区：harness.root 不是目录".to_string(),
    );
    return;
  }
  let sessions = crate::config::assemble::sessions_dir(root);
  let ancestor = std::iter::successors(Some(sessions.as_path()), |p| {
    p.parent().filter(|parent| !parent.as_os_str().is_empty())
  })
  .find(|p| p.exists());
  let writable = ancestor
    .and_then(|p| std::fs::metadata(p).ok())
    .is_some_and(|m| !m.permissions().readonly());
  if writable {
    report.add(
      DoctorSection::Workspace,
      CheckStatus::Ok,
      "工作区：.ribo/sessions 可创建".to_string(),
    );
  } else {
    report.add(
      DoctorSection::Workspace,
      CheckStatus::Fail,
      "工作区：.ribo/sessions 不可写（readonly 或祖先缺失）".to_string(),
    );
  }
}

/// 连通段：在 `--live` 下用默认模型发一次最小请求。
///
/// 子命令在 async main 中同步执行，这里起一个 current-thread runtime
/// 承载异步探测，避免与外层 runtime 冲突；结果只取可达性与耗时。
fn check_live(report: &mut DoctorReport, outcome: &LoadOutcome, live: bool) {
  if !live {
    report.add(
      DoctorSection::Config,
      CheckStatus::Skip,
      "模型连通：加 --live 检查".to_string(),
    );
    return;
  }
  // mock 模式无真实 provider，装配探测会在定位 default 时失败；按 SKIP 报告，
  // 不伪造一次网络调用。
  if outcome.mode == ConfigMode::Mock {
    report.add(
      DoctorSection::Config,
      CheckStatus::Skip,
      "模型连通：mock 模式无真实 provider".to_string(),
    );
    return;
  }
  let probe: Option<crate::config::assemble::ConnectivityProbe> =
    std::thread::scope(|scope| {
      scope
        .spawn(|| {
          let runtime = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
          {
            Ok(rt) => rt,
            Err(_) => return None,
          };
          runtime
            .block_on(crate::config::assemble::probe_default_model(outcome))
            .ok()
        })
        .join()
    })
    .unwrap_or_default();
  match probe {
    Some(p) if p.reachable => report.add(
      DoctorSection::Config,
      CheckStatus::Ok,
      format!("模型连通：可达（{} ms）", p.elapsed_ms),
    ),
    Some(p) => report.add(
      DoctorSection::Config,
      CheckStatus::Warn,
      format!("模型连通：不可达（{} ms）", p.elapsed_ms),
    ),
    None => report.add(
      DoctorSection::Config,
      CheckStatus::Fail,
      "模型连通：探测失败（装配错误，见 config --explain）".to_string(),
    ),
  }
}

/// doctor 子命令：拼装静态段与可选连通段的报告。
///
/// 有 FAIL 项时仍返回 `Ok(String)`，保证一次看全所有检查项；只有
/// 命令自身无法执行才走 `execute` 的 `Err` 契约。
fn execute_doctor(
  outcome: &LoadOutcome,
  live: bool,
  config_path: Option<&Path>,
  global_dir: Option<&Path>,
) -> String {
  let mut report = DoctorReport::default();
  check_config_parse(&mut report, outcome, config_path);
  check_config_origin(&mut report, outcome);
  check_model_routing(&mut report, outcome);
  check_budget(&mut report, outcome);
  check_credentials(&mut report, outcome, global_dir, config_path);
  check_fs_mounts(&mut report, outcome);
  check_plugins(&mut report, outcome);
  check_skills(&mut report, outcome);
  check_workspace(&mut report, outcome);
  check_audit(&mut report, outcome);
  check_live(&mut report, outcome, live);
  // 关键检查项名称与状态留痕；子命令阶段文件日志未初始化，仅进程内可见。
  tracing::debug!(
    passed = report.ok,
    warned = report.warn,
    failed = report.fail,
    "doctor checks completed"
  );
  report.render()
}

#[cfg(test)]
mod tests {
  use super::*;

  /// 场景：config --show-origin 零配置显示 default（无字段记录时不报错）。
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

  /// 场景：plugins list 输出（Plugin Entries / Read-only mounts）。
  ///
  /// 挂载点从全局 settings.toml 声明（第 4 参数即 global_dir）。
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

  /// 场景：全局域根创建（显式路径）。
  #[test]
  fn global_root_is_created_on_demand() {
    let dir = tempfile::tempdir().expect("temp dir");
    let target = dir.path().join("nested").join("ribo");
    let root = resolve_or_create_global_root(Some(&target), None)
      .expect("global root created");
    assert_eq!(root, target);
    assert!(target.is_dir());
  }

  /// 场景：trust add/list/remove 往返保留语义。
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

  /// 场景：零配置 doctor 跑完三段且汇总存在，不 panic。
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

  /// 场景：配置与 auth.toml 都带 api_key，报告不得泄露任何密钥片段。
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

  /// 场景：声明 provider 但 auth.toml 无对应 id → WARN + login 建议。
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

  /// 场景：预算提示——未配置给 Skip（非故障），
  /// 配置限额后给 OK 并回显三档数值。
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

  /// 场景：compat 提示——openai 系 provider 未声明 compat
  /// 给 WARN，已声明给 OK；anthropic 不提示。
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

  /// 场景：坏 frontmatter 的技能标 FAIL，其余检查仍执行。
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

  /// 场景：不带 --live 时连通项标 SKIP。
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

  /// 场景：声明插件但项目无代码信任 → 输出 trust 建议。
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
  /// 场景：grants add → list → revoke 全链路 + 审计互留痕。
  ///
  /// 预期：add 输出授权 id；list 可见同一条；revoke 后 list 为空；
  /// 审计文件含 add / revoke 两条 grant_change 记录（验收：授权
  /// 动作本身写审计）。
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

  /// 场景：scope 校验——session 冻结推迟、ttl 缺 --ttl-secs、
  /// oneshot 带 --ttl-secs / --session。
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

  /// 场景：trust add / remove 写 trust_change 审计。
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
