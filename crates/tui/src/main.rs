//! ra-tui 入口：参数解析 → 配置/装配 → raw mode → 主循环 → 退出码。
//!
//!
//! 启动失败（配置 / 装配）在 raw mode 进入**之前**用 stderr 报错退出
//!；渲染路径禁止 `println!`，tracing 走文件通道。
//!
//! **Tokio 上下文**：入口用 `#[tokio::main]` 让整个 main 体运行在
//! multi-thread runtime 中。键盘 task 的 `spawn_blocking` 经
//! `Handle::current()` 取 runtime，若在 runtime 之外启动会 panic
//! 「there is no reactor running」；若改回手工构建 `Runtime`，必须把
//! 构建与 `enter()` 提前到启动键盘 task **之前**。

use std::io::IsTerminal as _;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;
use ra_cli::config::assemble::{
  AssembleOptions, CliSession, assemble_with_options,
};
use ra_config::{LoadOutcome, resolve_config_path};
use ra_core::error::for_error;

mod app;
mod approval;
mod command_dispatch;
mod event_reducer;
mod input;
mod input_dispatch;
mod kit;
mod lifecycle;
mod render_helpers;
mod session_history;
mod state;
mod trust_gate;
mod turn;
mod view;

use ratatui_kit::{element, prelude::*};

/// ra-tui 启动参数。
#[derive(Debug, Parser)]
#[command(name = "ribo-tui", version, about = "Ribo Agent 终端 TUI")]
pub struct TuiArgs {
  /// 配置文件路径；未指定时自动探测 ribo.toml
  ///（与 ra-cli 共用 `ra_config::resolve_config_path`）。
  #[arg(short, long, value_name = "PATH")]
  pub config: Option<PathBuf>,

  /// 覆盖配置中的工作空间根目录（harness 层 `root`）。
  #[arg(long, value_name = "PATH")]
  pub root: Option<PathBuf>,

  /// 覆盖全局域目录（默认平台配置目录 + `/ribo`）。
  #[arg(long, value_name = "PATH")]
  pub global_dir: Option<PathBuf>,

  /// 允许跨源重复的 plugin_id（首声明胜出；默认拒绝并启动致命）。
  #[arg(long)]
  pub allow_duplicate_plugin_id: bool,
}

/// ra-tui 入口：整个函数体运行在 `#[tokio::main]` 的 runtime 上下文中。
#[tokio::main(flavor = "multi_thread")]
async fn main() -> ExitCode {
  // 参数与配置加载（raw mode 之前，失败 stderr 退出）
  let args = TuiArgs::parse();
  // 与 ra-cli 同规则：未指定 --config 时向上探测；显式缺失 → 报错退出
  let config_path = match resolve_config_path(args.config.as_deref()) {
    Ok(p) => p,
    Err(e) => {
      tracing::error!(error = %e, "resolve config path failed");
      eprintln!("配置路径错误：{}", for_error(&e));
      return ExitCode::FAILURE;
    }
  };
  let mut outcome = LoadOutcome::load_with_global(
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
  let root = outcome.harness.root.clone();

  // 日志落文件（stdout 由 TUI 全屏占用）
  // 全局域启用 → 日志写全局目录；否则写项目目录（失败自动回退）
  let log_guard = match ra_cli::logging::init_file_logging_with_fallback(
    &outcome.log_root(),
    &root,
  ) {
    Ok(guard) => guard,
    Err(err) => {
      eprintln!("日志初始化失败：{err}");
      return ExitCode::FAILURE;
    }
  };
  // 启动摘要补记：订阅器此刻才就绪，配置加载时的 tracing 不会落盘
  tracing::info!(
    mode = ?outcome.mode,
    providers = outcome.provider.providers.len(),
    warnings = outcome.warnings.len(),
    "config loaded"
  );
  for w in &outcome.warnings {
    tracing::warn!(warning = %w, "config warning");
  }
  tracing::info!(
    config = %config_path.as_ref().map(|p| p.display().to_string()).unwrap_or_default(),
    harness_root = %root.display(),
    cwd = %std::env::current_dir().map(|p| p.display().to_string()).unwrap_or_default(),
    "resolved harness root"
  );

  // Ctrl-C 超时（[tui] 层，读实际生效的配置文件）
  // 必须基于解析后的路径：未指定 --config 时 args.config 为 None，
  // 但默认 ribo.toml 可能已被探测并加载。
  let config_text = config_path
    .as_deref()
    .and_then(|path| std::fs::read_to_string(path).ok());
  let ctrl_c_timeout = lifecycle::parse_ctrl_c_timeout(config_text.as_deref());

  // 首次信任确认
  // 项目有插件但未 code-trust 时，raw mode 下读单个 y/n：
  // y → 写 trusted_projects.toml 并重载配置（插件正常加载）；
  // n → 保持未信任，装配层跳过插件（信任闸门拒绝），继续启动。
  if trust_gate::needs_prompt(&outcome) {
    let plugin_count = outcome.plugins.entries.len();
    let global_root = outcome
      .code_trust
      .as_ref()
      .and_then(|ctx| ctx.global_root())
      .map(std::path::Path::to_path_buf);
    if let Some(groot) = global_root {
      match trust_gate::prompt_and_grant(
        &groot,
        &outcome.harness.root,
        plugin_count,
      ) {
        Ok(trust_gate::TrustDecision::Granted) => {
          // 重新加载：让 code_trust 上下文看到刚写入的信任记录
          let reloaded = LoadOutcome::load_with_global(
            config_path.as_deref(),
            args.root.as_deref(),
            args.global_dir.as_deref(),
          );
          outcome = reloaded;
        }
        Ok(trust_gate::TrustDecision::Declined) => {
          eprintln!("已跳过插件加载（项目未授信）。");
        }
        Err(err) => {
          eprintln!("信任确认失败（{err}），本次跳过插件加载。");
        }
      }
    }
  }

  // 装配（失败在 guard 前 stderr 退出）
  let mut session: CliSession = match assemble_with_options(
    &outcome,
    Vec::new(),
    AssembleOptions {
      allow_duplicate_plugin_id: args.allow_duplicate_plugin_id,
      // TUI 装配交互审批通道：审批请求进浮层卡片（y/n/s/e 键盘决策，
      // /approve-edit 改参），Ask 挂起等待人工决策而非 fail-closed
      interactive_approval: true,
      http_approval: false,
    },
  ) {
    Ok(session) => session,
    Err(err) => {
      tracing::error!(error = %err, "assemble failed");
      eprintln!("装配失败：{}", for_error(&err));
      return ExitCode::FAILURE;
    }
  };
  // 插件事件分发 task：入口在 runtime 内 spawn（装配层只构造、不 spawn）
  session.spawn_event_dispatcher();

  // 终端可用性预检：TUI 需要真实 TTY（raw mode / 备用屏）。伪终端宿主
  // （内嵌代理终端、管道重定向）下 ratatui init 可能**静默阻塞**——
  // 与其卡死无输出，不如快速失败并给出明确指引。
  if !std::io::stdin().is_terminal() && !std::io::stdout().is_terminal() {
    eprintln!(
      "ribo-tui 需要在真实终端中运行（未检测到 TTY）。\n\
       请在真正的终端模拟器 / IDE 内置终端 / tmux 中启动，\
       不要通过管道或内嵌代理终端运行。"
    );
    return ExitCode::FAILURE;
  }

  // 初始化分步探针：与 kit `fullscreen()` 内部步骤一一对应的幂等预执行。
  // 任一步骤卡死/失败时，全局日志会停在最后一条 `tui init` 探针上，
  // 精确定位冻结点（18:48 复盘：装配完成后无任何日志 → 冻结在本区间）。
  tracing::info!("tui init: step1 raw mode");
  if let Err(err) = crossterm::terminal::enable_raw_mode() {
    eprintln!("终端 raw mode 初始化失败：{err}");
    return ExitCode::FAILURE;
  }
  tracing::info!("tui init: step1 ok");
  tracing::info!("tui init: step2 alt screen");
  if let Err(err) = crossterm::execute!(
    std::io::stdout(),
    crossterm::terminal::EnterAlternateScreen,
    crossterm::cursor::Hide
  ) {
    eprintln!("终端备用屏初始化失败：{err}");
    return ExitCode::FAILURE;
  }
  tracing::info!("tui init: step2 ok");
  // 注意：此处刻意不预创建 crossterm EventStream 探针——其构造/Drop 会
  // 触碰 crossterm 全局事件 reader 单例（INTERNAL_EVENT_READER），Drop 还
  // 会向全局 waker 注入假唤醒，污染后续 kit 框架自建 EventStream 的事件
  // 送达（PTY E2E 事故复盘：按键全无响应的头号嫌疑即此探针）。
  tracing::info!("tui init: step3 ok, entering fullscreen");

  // ratatui-kit 运行时：终端 raw mode / 备用屏 / 事件流 / 渲染循环由框架
  // 接管（RestoreGuard 恢复）；键盘事件由框架 `terminal.next_event()` 读取，
  // 经 RiboApp 的 Global handler 转投 `Runtime` 输入通道（不再 spawn_keyboard）。
  lifecycle::install_panic_hook();

  let runtime = std::sync::Arc::new(kit::Runtime::new(session, ctrl_c_timeout));
  // RiboApp 经 `use_context::<Arc<Runtime>>` 取会话服务：根上下文只有
  // SystemContext，必须用 ContextProvider 包裹注入。
  let run_result = element!(ContextProvider(value: Some(ratatui_kit::Context::owned(std::sync::Arc::clone(&runtime)))) {
    kit::RiboApp()
  })
  .fullscreen()
  .await;
  tracing::info!("tui init: fullscreen returned");

  let _log_guard = log_guard; // guard 持有至进程结束（非阻塞 writer）

  match run_result {
    Ok(()) => ExitCode::SUCCESS,
    Err(err) => {
      // 框架 RestoreGuard / panic hook 兜底恢复终端
      tracing::error!(error = %err, "tui run failed");
      eprintln!("TUI 运行错误：{err}");
      ExitCode::FAILURE
    }
  }
}
