//! ra-cli 入口：参数解析与启动。
//!
//! 薄壳：装配 → 日志落文件 → REPL 主循环；逻辑见 lib（`ribo_cli`
//! crate 内部模块）。

use std::{path::PathBuf, process::ExitCode};

use clap::Parser;
use ra_cli::cli_commands::{SubCommand, execute};
use ra_core::error::for_error;

use ra_cli::app::{Repl, StdinLineSource};
use ra_cli::config::{LoadOutcome, resolve_config_path};
use ra_cli::headless;
use ra_cli::logging::init_file_logging_with_fallback;
use ra_cli::render::TerminalRenderer;

/// ra-cli 启动参数。
#[derive(Debug, Parser)]
#[command(name = "ribo", version, about = "Ribo Agent 命令行交互层")]
pub struct CliArgs {
  /// 配置文件路径；未指定时自动探测 ribo.toml
  #[arg(short, long, value_name = "PATH")]
  pub config: Option<PathBuf>,

  /// 覆盖配置中的工作空间根目录（harness 层 `root`）
  #[arg(long, value_name = "PATH")]
  pub root: Option<PathBuf>,

  /// 覆盖全局域目录（默认平台配置目录 + `/ribo`）
  #[arg(long, value_name = "PATH")]
  pub global_dir: Option<PathBuf>,

  /// 允许跨源重复的 plugin_id（首声明胜出；默认拒绝并启动致命）
  #[arg(long)]
  pub allow_duplicate_plugin_id: bool,

  /// 一次性子命令（无子命令 → 进入 REPL）
  #[command(subcommand)]
  pub command: Option<SubCommand>,
}

#[tokio::main]
async fn main() -> ExitCode {
  // 参数与配置加载
  let args = CliArgs::parse();
  // 未指定 --config 时向上探测；显式指定但文件不存在 → 报错退出
  let config_path = match resolve_config_path(args.config.as_deref()) {
    Ok(p) => p,
    Err(e) => {
      tracing::error!(error = %e, "resolve config path failed");
      eprintln!("配置路径错误：{}", for_error(&e));
      return ExitCode::FAILURE;
    }
  };

  // serve 是长驻异步服务：先加载配置 + 装配 Harness，再交给服务层。
  if let Some(ra_cli::cli_commands::SubCommand::Serve { bind }) = &args.command
  {
    return run_serve(&args, bind.as_deref()).await;
  }

  // 三种无头模式：装配 Harness 后驱动单次运行或 RPC 命令循环。
  let headless_mode = match &args.command {
    Some(ra_cli::cli_commands::SubCommand::Print { prompt, session }) => {
      Some(HeadlessMode::Print {
        prompt: prompt.clone(),
        session: session.clone(),
      })
    }
    Some(ra_cli::cli_commands::SubCommand::Json { prompt, session }) => {
      Some(HeadlessMode::Json {
        prompt: prompt.clone(),
        session: session.clone(),
      })
    }
    Some(ra_cli::cli_commands::SubCommand::Rpc { session }) => {
      Some(HeadlessMode::Rpc {
        session: session.clone(),
      })
    }
    _ => None,
  };
  if let Some(mode) = headless_mode {
    return run_headless(&args, mode).await;
  }

  // 一次性子命令（装配前执行、打印后退出）
  if let Some(command) = &args.command {
    match execute(
      command,
      config_path.as_deref(),
      args.root.as_deref(),
      args.global_dir.as_deref(),
    ) {
      Ok(output) => {
        println!("{output}");
        return ExitCode::SUCCESS;
      }
      Err(e) => {
        tracing::error!(error = %e, "one-shot command failed");
        eprintln!("命令失败：{}", for_error(&e));
        return ExitCode::FAILURE;
      }
    }
  }

  let outcome = LoadOutcome::load_with_global(
    config_path.as_deref(),
    args.root.as_deref(),
    args.global_dir.as_deref(),
  );
  // release 构建下三类配置异常为致命错误
  if let Some(err) = &outcome.fatal_error {
    tracing::error!(error = %err, "fatal config error");
    eprintln!("配置错误：{}", for_error(err));
    return ExitCode::FAILURE;
  }

  // 日志落文件（stdout 只留对话渲染）
  // guard 持有到进程结束：非阻塞写入线程随 guard drop 停止，
  // 提前 drop 会丢尾部日志
  // [global].logs_to_global 独立选择：默认项目 .ribo/logs，
  // 显式开启才写全局目录；失败回退项目 .ribo/logs
  let _log_guard = match init_file_logging_with_fallback(
    &outcome.log_root(),
    &outcome.log_fallback_root(),
  ) {
    Ok(guard) => guard,
    Err(e) => {
      eprintln!("日志初始化失败：{e}");
      return ExitCode::FAILURE;
    }
  };
  // 启动摘要补记到日志文件：订阅器此刻才就绪，此前配置加载
  // 产生的 tracing 记录不会落盘，故 mode / warnings 在此集中补记。
  tracing::info!(
    mode = ?outcome.mode,
    providers = outcome.provider.providers.len(),
    warnings = outcome.warnings.len(),
    "config loaded"
  );
  for w in &outcome.warnings {
    tracing::warn!(warning = %w, "config warning");
  }

  // 装配（REPL 交互形态：装配审批通道桥）
  let options = ra_cli::config::assemble::AssembleOptions {
    allow_duplicate_plugin_id: args.allow_duplicate_plugin_id,
    interactive_approval: true,
    http_approval: false,
  };
  let mut session = match ra_cli::config::assemble::assemble_with_options(
    &outcome,
    Vec::new(),
    options,
  ) {
    Ok(session) => session,
    Err(e) => {
      tracing::error!(error = %e, "assemble failed");
      eprintln!("装配失败：{}", for_error(&e));
      return ExitCode::FAILURE;
    }
  };
  // 插件事件分发 task：入口在 runtime 内 spawn（装配层只构造、不 spawn）
  session.spawn_event_dispatcher();

  // REPL 主循环
  let repl = Repl::new(
    StdinLineSource::new(),
    session,
    Box::new(TerminalRenderer::new()),
  );
  match repl.run().await {
    Ok(()) => ExitCode::SUCCESS,
    Err(e) => {
      tracing::error!(error = %e, "repl run failed");
      eprintln!("错误：{}", for_error(&e));
      ExitCode::FAILURE
    }
  }
}

/// 启动 HTTP 服务模式：加载配置 → 装配 Harness → 交给 `ra-server`。
async fn run_serve(args: &CliArgs, bind_override: Option<&str>) -> ExitCode {
  let config_path = match resolve_config_path(args.config.as_deref()) {
    Ok(path) => path,
    Err(err) => {
      eprintln!("配置路径错误：{}", for_error(&err));
      return ExitCode::FAILURE;
    }
  };
  let outcome = LoadOutcome::load_with_global(
    config_path.as_deref(),
    args.root.as_deref(),
    args.global_dir.as_deref(),
  );
  if let Some(err) = &outcome.fatal_error {
    eprintln!("配置错误：{}", for_error(err));
    return ExitCode::FAILURE;
  }

  let bind = bind_override
    .map(str::to_string)
    .unwrap_or_else(|| outcome.server.bind.clone());
  let bind = match bind.parse() {
    Ok(addr) => addr,
    Err(err) => {
      eprintln!("监听地址 `{bind}` 非法：{err}");
      return ExitCode::FAILURE;
    }
  };
  let limits = ra_server::ServerLimits {
    rate_limit_per_minute: outcome.server.rate_limit_per_minute,
    max_sse_connections: outcome.server.max_sse_connections,
  };
  let config = match ra_server::ServerConfig::new(
    bind,
    outcome.server.tokens.clone(),
    limits,
    outcome.server.cancel_on_disconnect,
  ) {
    Ok(config) => config,
    Err(err) => {
      eprintln!("服务配置错误：{}", for_error(&err));
      return ExitCode::FAILURE;
    }
  };

  let _log_guard = match init_file_logging_with_fallback(
    &outcome.log_root(),
    &outcome.log_fallback_root(),
  ) {
    Ok(guard) => guard,
    Err(err) => {
      eprintln!("日志初始化失败：{err}");
      return ExitCode::FAILURE;
    }
  };

  let options = ra_cli::config::assemble::AssembleOptions {
    allow_duplicate_plugin_id: args.allow_duplicate_plugin_id,
    // 服务模式：审批决策经 HTTP 端点回传、通知经 SSE approval_request 帧
    interactive_approval: false,
    http_approval: true,
  };
  let session = match ra_cli::config::assemble::assemble_with_options(
    &outcome,
    Vec::new(),
    options,
  ) {
    Ok(session) => session,
    Err(err) => {
      tracing::error!(error = %for_error(&err), "serve harness assembly failed");
      eprintln!("装配失败：{}", for_error(&err));
      return ExitCode::FAILURE;
    }
  };
  tracing::info!(address = %bind, "serve harness assembled");
  // 审批路由注入服务状态：通知经会话事件中心广播、决策经审批端点回传
  let approval_enabled = session.http_approval.is_some();
  let state = match session.http_approval.clone() {
    Some(router) => ra_server::server_state(session.harness.clone(), config)
      .with_approval_router(router),
    None => ra_server::server_state(session.harness.clone(), config),
  };
  tracing::info!(
    address = %bind,
    approval_enabled,
    "http approval channel wired into server state"
  );
  match ra_server::serve_state(state).await {
    Ok(()) => ExitCode::SUCCESS,
    Err(err) => {
      tracing::error!(error = %for_error(&err), "http server stopped with error");
      eprintln!("服务错误：{}", for_error(&err));
      ExitCode::FAILURE
    }
  }
}

/// 无头模式：装配 Harness 后按 print / json / rpc 分流。
enum HeadlessMode {
  Print { prompt: String, session: String },
  Json { prompt: String, session: String },
  Rpc { session: String },
}

/// 启动无头模式：加载配置 → 装配 Harness → 驱动对应入口。
async fn run_headless(args: &CliArgs, mode: HeadlessMode) -> ExitCode {
  let config_path = match resolve_config_path(args.config.as_deref()) {
    Ok(path) => path,
    Err(err) => {
      eprintln!("配置路径错误：{}", for_error(&err));
      return ExitCode::FAILURE;
    }
  };
  let outcome = LoadOutcome::load_with_global(
    config_path.as_deref(),
    args.root.as_deref(),
    args.global_dir.as_deref(),
  );
  if let Some(err) = &outcome.fatal_error {
    eprintln!("配置错误：{}", for_error(err));
    return ExitCode::FAILURE;
  }

  let _log_guard = match init_file_logging_with_fallback(
    &outcome.log_root(),
    &outcome.log_fallback_root(),
  ) {
    Ok(guard) => guard,
    Err(err) => {
      eprintln!("日志初始化失败：{err}");
      return ExitCode::FAILURE;
    }
  };
  tracing::info!(mode = ?outcome.mode, "headless mode config loaded");

  let options = ra_cli::config::assemble::AssembleOptions {
    allow_duplicate_plugin_id: args.allow_duplicate_plugin_id,
    // rpc 模式经 NDJSON 协议回传审批决策，装配审批桥；print / json
    // 无人工通道，Ask 维持 fail-closed 拒绝
    interactive_approval: matches!(mode, HeadlessMode::Rpc { .. }),
    http_approval: false,
  };
  let mut session = match ra_cli::config::assemble::assemble_with_options(
    &outcome,
    Vec::new(),
    options,
  ) {
    Ok(session) => session,
    Err(err) => {
      eprintln!("装配失败：{}", for_error(&err));
      return ExitCode::FAILURE;
    }
  };
  session.spawn_event_dispatcher();

  let result = match mode {
    HeadlessMode::Print {
      prompt,
      session: key,
    } => match headless::run_print(&session, &key, &prompt).await {
      Ok(text) => {
        println!("{text}");
        Ok(true)
      }
      Err(err) => {
        eprintln!("{}: {}", err.code(), err.message());
        Err(())
      }
    },
    HeadlessMode::Json {
      prompt,
      session: key,
    } => match headless::run_json(&session, &key, &prompt).await {
      Ok(ok) => Ok(ok),
      Err(err) => {
        eprintln!("{}: {}", err.code(), err.message());
        Err(())
      }
    },
    HeadlessMode::Rpc { session: key } => {
      // rpc 装配形态下审批流必然存在；take 后交给 run_rpc 主循环分发
      let approval = match session.approval_rx.take() {
        Some(rx) => Some((session.approval_bridge.clone(), rx)),
        None => None,
      };
      match headless::run_rpc(&session, &key, approval).await {
        Ok(()) => Ok(true),
        Err(err) => {
          eprintln!("{}: {}", err.code(), err.message());
          Err(())
        }
      }
    }
  };
  session.shutdown_event_dispatcher().await;
  match result {
    Ok(true) => ExitCode::SUCCESS,
    Ok(false) | Err(()) => ExitCode::FAILURE,
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  /// 场景：无子命令 → command=None（进 REPL，零破坏）。
  #[test]
  fn no_subcommand_keeps_repl_default() {
    let args = CliArgs::try_parse_from(["ribo"]).expect("parse");
    assert!(args.command.is_none());
  }

  /// 场景：各子命令可解析（clap 防漂移）。
  #[test]
  fn all_subcommands_parse() {
    let cases = [
      (vec!["ribo", "auth", "status"], "auth status"),
      (vec!["ribo", "auth", "login", "openai"], "auth login"),
      (vec!["ribo", "auth", "logout", "openai"], "auth logout"),
      (vec!["ribo", "trust", "add", "/proj"], "trust add"),
      (vec!["ribo", "trust", "remove", "/proj"], "trust remove"),
      (vec!["ribo", "trust", "list"], "trust list"),
      (
        vec!["ribo", "config", "--show-origin"],
        "config show-origin",
      ),
      (vec!["ribo", "config", "--explain"], "config explain"),
      (vec!["ribo", "plugins", "list"], "plugins list"),
      (vec!["ribo", "doctor"], "doctor"),
      (vec!["ribo", "doctor", "--live"], "doctor --live"),
      (vec!["ribo", "serve"], "serve"),
      (vec!["ribo", "print", "hi"], "print"),
      (vec!["ribo", "json", "hi"], "json"),
      (vec!["ribo", "rpc"], "rpc"),
      (vec!["ribo", "replay", "--session", "s"], "replay"),
    ];
    for (argv, label) in cases {
      let args = CliArgs::try_parse_from(argv)
        .unwrap_or_else(|e| panic!("{label}: {e}"));
      assert!(args.command.is_some(), "{label} 应有子命令");
    }
    // 结合全局开关
    let args = CliArgs::try_parse_from([
      "ribo",
      "--allow-duplicate-plugin-id",
      "plugins",
      "list",
    ])
    .expect("global flag before subcommand");
    assert!(args.allow_duplicate_plugin_id);
    assert!(args.command.is_some());
  }
}
