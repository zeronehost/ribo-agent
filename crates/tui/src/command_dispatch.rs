//! 命令分派与补全：`on_submit` 的 15 个 `Command` 分支 + Tab 补全。
//!
//! 接受 `&mut AppState` + `&CliSession`，供既有 `App` 门面与
//! ratatui-kit 运行时共用，保证命令语义逐字节一致。

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ra_cli::commands::{Command, parse_line};
use ra_cli::config::assemble::CliSession;
use ra_tools::approval::{ApprovalOutcome, GrantSpec, GrantSpecKind};

use crate::approval;
use crate::event_reducer;
use crate::input::completion;
use crate::session_history;
use crate::state::{AppState, TurnState};
use crate::turn as turn_ctl;
use crate::view::input as input_view;

/// Submit 命中需要异步 IO 的命令：同步部分（清编辑器等）已就地处理，
/// 异步部分由调用方在**不持任何 State 锁**时执行。
///
/// kit 事件循环若持 `state.write()` 守卫跨 await，渲染循环会被同步锁
/// 堵死 → 整个 UI 冻结（2026-12-27 Real 模式输入冻结事故根因）。
pub enum PendingCommand {
  /// `/sessions [name]`：None = 列出全部会话。
  Sessions(Option<String>),
  /// `/stop`：请求取消在途回合。
  Stop,
}

/// 状态访问窗口抽象：把「对 `AppState` 的同步临界区」与「临界区之间的
/// 异步 IO」分开——同一套流程代码在两条宿主上运行：
///
/// - [`OwnedWindow`]（App 门面）：窗口即直接可变借用，跨 await 无碍；
/// - [`KitWindow`]（ratatui-kit 事件循环）：窗口为 `state.read()/write()`
///   短守卫，await 一律在窗口外。
pub trait StateWindow {
  fn read_with<R>(&self, f: impl FnOnce(&AppState) -> R) -> R;
  fn write_with<R>(&mut self, f: impl FnOnce(&mut AppState) -> R) -> R;
}

/// 门面窗口：独占可变借用（无共享锁）。
#[cfg_attr(not(test), allow(dead_code))] // App 门面 / 测试专用入口（kit 事件循环不再经过）
pub struct OwnedWindow<'a>(pub &'a mut AppState);

impl StateWindow for OwnedWindow<'_> {
  fn read_with<R>(&self, f: impl FnOnce(&AppState) -> R) -> R {
    f(self.0)
  }
  fn write_with<R>(&mut self, f: impl FnOnce(&mut AppState) -> R) -> R {
    f(&mut *self.0)
  }
}

/// kit 窗口：每次访问一个短守卫，await 前必然释放。
pub struct KitWindow<'a>(pub &'a ratatui_kit::State<AppState>);

impl StateWindow for KitWindow<'_> {
  fn read_with<R>(&self, f: impl FnOnce(&AppState) -> R) -> R {
    f(&self.0.read())
  }
  fn write_with<R>(&mut self, f: impl FnOnce(&mut AppState) -> R) -> R {
    f(&mut self.0.write())
  }
}

/// 执行异步命令：全部 IO 在窗口外，状态写入用短窗口。
pub async fn run_pending<W: StateWindow>(
  window: &mut W,
  session: &CliSession,
  cmd: PendingCommand,
) {
  match cmd {
    PendingCommand::Sessions(name) => {
      sessions_flow(window, session, name).await
    }
    PendingCommand::Stop => stop_flow(window, session).await,
  }
}

/// `/sessions` 全流程：无锁 IO + 短窗口写回。
async fn sessions_flow<W: StateWindow>(
  w: &mut W,
  session: &CliSession,
  name: Option<String>,
) {
  let Some(name) = name else {
    // 无参：列出会话 + 用法提示
    tracing::info!("sessions command: listing");
    let keys = session.harness.list_sessions().await;
    tracing::info!(count = keys.len(), "sessions command: listed");
    w.write_with(|s| {
      let mut text = String::new();
      let current = &s.status.session_key;
      if keys.is_empty() {
        text.push_str("（无会话）\n");
      }
      for key in &keys {
        let marker = if key == current { "→ " } else { "  " };
        text.push_str(&format!("{marker}{key}\n"));
      }
      text.push_str("用法：/sessions <名称> 切换或新建");
      event_reducer::set_overlay(s, text);
    });
    return;
  };
  // 带参：切换会话（不存在则新建）；在途拒绝
  let rejected = w.write_with(|s| {
    if matches!(s.turn, TurnState::Running { .. }) {
      event_reducer::set_overlay(s, "回合进行中：/stop 取消后再切换会话。");
      true
    } else {
      false
    }
  });
  if rejected {
    return;
  }
  let existed = session
    .harness
    .list_sessions()
    .await
    .iter()
    .any(|k| k == &name);
  let switched = w.write_with(|s| {
    if s.status.session_key == name {
      event_reducer::set_overlay(s, format!("已在会话 {name}。"));
      false
    } else {
      s.status.session_key = name.clone();
      let message = if existed {
        format!("已切换到会话 {name}")
      } else {
        format!("会话 {name} 不存在，已新建（空白历史）")
      };
      event_reducer::set_overlay(s, message);
      true
    }
  });
  if !switched {
    return;
  }
  // 切换会话后立即重建对话区（回放该会话的历史气泡）+ ctx 占比；
  // 两个 IO 均不持锁，完成后短窗口一次性写回
  tracing::info!(%name, "sessions command: loading history");
  let messages = session_history::fetch_session_history(session, &name).await;
  let compaction =
    session_history::fetch_compaction_stats(session, &name).await;
  w.write_with(|s| {
    match &messages {
      Ok(messages) => {
        session_history::apply_session_history(s, &name, messages)
      }
      Err(err) => {
        tracing::warn!(%name, %err, "load session history failed");
        event_reducer::set_overlay(s, "会话历史加载失败，显示为空");
      }
    }
    session_history::apply_context_stats(s, session, compaction);
  });
}

/// `/stop` 全流程：停止请求无锁发送，写回用短窗口。
async fn stop_flow<W: StateWindow>(w: &mut W, session: &CliSession) {
  let target = w.read_with(|s| {
    if let TurnState::Running { key, .. } = &s.turn {
      Some(key.clone())
    } else {
      None
    }
  });
  if let Some(key) = &target {
    let _ = session.harness.stop(key).await;
  }
  w.write_with(|s| {
    let message = if target.is_some() {
      "已请求取消在途回合。"
    } else {
      "没有进行中的回合。"
    };
    input_view::clear_editor(s);
    event_reducer::set_overlay(s, message.to_string());
  });
}

/// 提交的同步部分：立即处理全部同步命令；命中异步命令时返回
/// [`PendingCommand`] 供调用方在不持锁时执行 [`run_pending`]。
pub fn on_submit_sync(
  state: &mut AppState,
  session: &CliSession,
) -> Option<PendingCommand> {
  let text = input_view::editor_text(state);
  match parse_line(&text) {
    Ok(Command::Chat(chat)) if !chat.is_empty() => {
      let submitted = turn_ctl::submit(state, session);
      if !submitted {
        event_reducer::set_overlay(state, "回合进行中：/stop 取消后可继续。");
      }
      None
    }
    Ok(Command::Chat(_)) => None, // 空输入忽略
    Ok(Command::Help) => {
      state.help_open = true;
      input_view::clear_editor(state);
      None
    }
    Ok(Command::Sessions(name)) => {
      input_view::clear_editor(state);
      Some(PendingCommand::Sessions(name))
    }
    Ok(Command::Stop | Command::Cancel) => Some(PendingCommand::Stop),
    Ok(Command::Skills) => {
      let mut text = String::new();
      if session.skills.is_empty() && session.skill_diagnostics.is_empty() {
        text.push_str("（无技能）");
      }
      for (skill, origin) in
        session.skills.iter().zip(session.skill_origins.iter())
      {
        let origin_label = match origin.as_str() {
          "project" => "来自项目".to_string(),
          "global" => "来自全局".to_string(),
          other if other.starts_with("plugin:") => {
            format!("来自插件 {}", &other["plugin:".len()..])
          }
          other => other.to_string(),
        };
        text.push_str(&format!("skill: {skill}（{origin_label}）\n"));
      }
      for diagnostic in &session.skill_diagnostics {
        text.push_str(&format!("diagnostic: {diagnostic}\n"));
      }
      event_reducer::set_overlay(state, text);
      input_view::clear_editor(state);
      None
    }
    // CliOnly 命令（status、/history）在 TUI 中降级为指引提示：
    // 状态由侧栏常驻、历史即对话区本身
    Ok(Command::Status) => {
      event_reducer::set_overlay(
        state,
        "/status 仅 CLI 可用——TUI 左侧栏已常驻显示会话/模式/模型/token/上下文占比。",
      );
      input_view::clear_editor(state);
      None
    }
    Ok(Command::History(_)) => {
      event_reducer::set_overlay(
        state,
        "/history 仅 CLI 可用——TUI 对话区即完整历史，PgUp/PgDn 翻页查看。",
      );
      input_view::clear_editor(state);
      None
    }
    Ok(Command::Usage) => {
      event_reducer::set_overlay(
        state,
        "/usage 仅 CLI 可用——用量聚合请在 CLI REPL 中执行。",
      );
      input_view::clear_editor(state);
      None
    }
    // CliOnly 的快照 / 回滚 / 切模型命令在 TUI 中同样降级为指引
    Ok(
      Command::Snapshot(_)
      | Command::Snapshots
      | Command::Rollback(_)
      | Command::Model(_),
    ) => {
      event_reducer::set_overlay(
        state,
        "/snapshot、/snapshots、/rollback、/model 仅 CLI 可用——会话快照回滚与切模型请在 CLI REPL 中执行。",
      );
      input_view::clear_editor(state);
      None
    }
    // 审批命令：按当前挂起请求送出决策（无挂起提示，对齐 CLI）
    Ok(Command::Approve { .. }) => {
      input_view::clear_editor(state);
      approval::send_approval_decision(
        state,
        session,
        ApprovalOutcome::Approve { grant: None },
      );
      None
    }
    Ok(Command::Deny { note }) => {
      input_view::clear_editor(state);
      approval::send_approval_decision(
        state,
        session,
        ApprovalOutcome::Deny { note },
      );
      None
    }
    Ok(Command::ApproveEdit(json_text)) => {
      match serde_json::from_str::<serde_json::Value>(&json_text) {
        Ok(args) => {
          input_view::clear_editor(state);
          state.approval_editing = false;
          approval::send_approval_decision(
            state,
            session,
            ApprovalOutcome::Edit { args, note: None },
          );
        }
        // 解析失败保持挂起，等待再次决策（浮层 / 编辑态均不变）
        Err(err) => event_reducer::set_overlay(
          state,
          format!("参数 JSON 解析失败：{err}"),
        ),
      }
      None
    }
    Ok(Command::ApproveSession { note }) => {
      input_view::clear_editor(state);
      // 会话级即席授权：工具名取当前挂起请求
      let tool = state
        .pending_approval
        .as_ref()
        .map(|req| req.tool.clone())
        .unwrap_or_default();
      approval::send_approval_decision(
        state,
        session,
        ApprovalOutcome::Approve {
          grant: Some(GrantSpec {
            kind: GrantSpecKind::Session,
            tool,
            note,
          }),
        },
      );
      None
    }
    Ok(Command::Exit) => {
      state.exiting = true;
      None
    }
    Err(err) => {
      event_reducer::set_overlay(state, err.to_string());
      input_view::clear_editor(state);
      None
    }
  }
}

/// Tab 补全：命令 token（行首 `/`）候选 + 模糊匹配。
pub fn on_complete(state: &mut AppState) {
  let text = input_view::editor_text(state);
  let Some(completed) = completion::complete(&text) else {
    return;
  };
  // 命令 token 位于行首（补全仅支持首行命令）：整体重建编辑器内容，
  // End 键把光标移到行末（等价于「插入文本末」）
  input_view::set_editor_text(state, &completed.text);
  state
    .editor
    .lock()
    .expect("editor mutex poisoned")
    .input(KeyEvent::new(KeyCode::End, KeyModifiers::NONE));
  if completed.ambiguous {
    event_reducer::set_overlay(
      state,
      format!(
        "候选：{}",
        completed
          .alternatives
          .iter()
          .map(|m| m.name)
          .collect::<Vec<_>>()
          .join("  ")
      ),
    );
  } else {
    state.overlay_text = None;
  }
}
