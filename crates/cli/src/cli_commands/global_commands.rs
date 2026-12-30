use super::*;

pub(crate) const DOMAIN: &str = "config";

pub(crate) fn cmd_error(
  code: &'static str,
  message: impl Into<String>,
) -> RiboError {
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
  // 与读取端共用解析函数（--global-dir > [global].dir > 默认）。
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
pub(crate) fn execute_auth(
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
pub(crate) fn execute_trust(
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
pub(crate) fn audit_global_action(
  root: &Path,
  write: impl FnOnce(&AuditLogger),
) {
  let logger = AuditLogger::open(&root.join(crate::audit::AUDIT_DIR_NAME))
    .unwrap_or_else(|err| {
      tracing::warn!(error = %err, "audit disabled: cannot open audit dir");
      AuditLogger::disabled()
    });
  write(&logger);
  // Drop 排空写线程。
}
