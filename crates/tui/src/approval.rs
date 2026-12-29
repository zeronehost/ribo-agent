//! 审批控制器：挂起登记、决策送达、按键决策映射。
//!
//! 接受 `&mut AppState` + `&CliSession`，供既有 `App` 门面与
//! ratatui-kit 运行时共用，保证审批 fail-closed 与迟到请求丢弃语义一致。

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind};
use ra_cli::config::assemble::CliSession;
use ra_tools::approval::{
  ApprovalOutcome, ApprovalRequest, GrantSpec, GrantSpecKind, HumanAnswer,
  HumanQuestion,
};

use crate::event_reducer;
use crate::state::{AppState, TurnState};
use crate::view::input as input_view;

/// 收到审批请求：登记挂起态（浮层接管按键）。
///
/// 回合已收尾（审批请求与回合结束竞态）：丢弃请求——manager 侧
/// pending 无人应答将随超时 fail-closed，与 CLI 行为一致。
/// 返回是否登记成功（供调用方决定是否触发重绘）。
pub fn on_approval_request(state: &mut AppState, req: ApprovalRequest) -> bool {
  if matches!(state.turn, TurnState::Idle) {
    tracing::warn!(
      request_id = %req.request_id,
      "approval request arrived after turn end; dropped");
    event_reducer::set_overlay(
      state,
      "回合已结束，该审批请求已丢弃（超时将 fail-closed）。",
    );
    return true; // 提示浮层变化，需要重绘
  }
  tracing::info!(
    request_id = %req.request_id,
    tool = %req.tool,
    "approval request shown in tui");
  state.pending_approval = Some(Box::new(req));
  state.approval_editing = false;
  state.question_editing = false;
  state.overlay_scroll = 0;
  true
}

/// 送出审批决策：按当前挂起请求的 `request_id` 取走 oneshot 发送。
///
/// 迟到决策（请求已应答 / 已丢弃）经 bridge 静默忽略；决策送达后
/// 挂起态复位，浮层随之关闭。
pub fn send_approval_decision(
  state: &mut AppState,
  session: &CliSession,
  outcome: ApprovalOutcome,
) {
  let Some(req) = state.pending_approval.take() else {
    event_reducer::set_overlay(state, "当前没有待审批请求。");
    return;
  };
  state.approval_editing = false;
  if std::mem::take(&mut state.question_editing) {
    input_view::clear_editor(state);
  }
  if let Some(sender) = session.approval_bridge.take(&req.request_id) {
    let _ = sender.send(outcome);
    tracing::info!(request_id = %req.request_id, "approval decided in tui");
    event_reducer::set_overlay(
      state,
      format!("决策已送达（{} 等待执行结果）。", req.tool),
    );
  } else {
    event_reducer::set_overlay(state, "决策未送达（请求已被丢弃或已应答）。");
  }
}

/// 审批浮层态的按键决策（仅响应按下事件，conPTY 双发）。
///
/// 返回 `true` 表示按键已被审批浮层消费（含 y/n/s/e 决策与滚动键），
/// 调用方不再传给键位表 / 编辑器。
pub fn handle_approval_key(
  state: &mut AppState,
  session: &CliSession,
  key: &KeyEvent,
) -> bool {
  let is_question = state
    .pending_approval
    .as_ref()
    .is_some_and(|req| req.question.is_some());
  if is_question {
    handle_question_key(state, session, key);
    return true;
  }
  if state.pending_approval.is_none() || state.approval_editing {
    return false;
  }
  if key.kind != crossterm::event::KeyEventKind::Press {
    return true;
  }
  use crate::input::keybindings::{self, Action};
  if let Some(action) = keybindings::map_key(key) {
    match action {
      // 审批浮层态允许 Exit（Ctrl-C 走退出流程）与滚动键；
      // 其余动作键（Esc / 提交 / 补全）在浮层态忽略：审批必须被应答
      Action::Exit => state.exiting = true,
      Action::ScrollUp => {
        state.overlay_scroll = state.overlay_scroll.saturating_sub(1);
      }
      Action::ScrollDown => {
        state.overlay_scroll = state.overlay_scroll.saturating_add(1);
      }
      Action::PageUp => {
        state.overlay_scroll = state.overlay_scroll.saturating_sub(10);
      }
      Action::PageDown => {
        state.overlay_scroll = state.overlay_scroll.saturating_add(10);
      }
      _ => {}
    }
    return true;
  }
  match key.code {
    KeyCode::Char('y') => {
      send_approval_decision(
        state,
        session,
        ApprovalOutcome::Approve { grant: None },
      );
    }
    KeyCode::Char('n') => {
      send_approval_decision(
        state,
        session,
        ApprovalOutcome::Deny { note: None },
      );
    }
    KeyCode::Char('s') => {
      // 会话级即席授权：工具名取当前挂起请求
      let tool = state
        .pending_approval
        .as_ref()
        .map(|req| req.tool.clone())
        .unwrap_or_default();
      send_approval_decision(
        state,
        session,
        ApprovalOutcome::Approve {
          grant: Some(GrantSpec {
            kind: GrantSpecKind::Session,
            tool,
            note: None,
          }),
        },
      );
    }
    KeyCode::Char('e') => {
      // 改参批准：浮层收起，编辑器预填改参命令（完整参数 JSON
      // 由用户补齐后回车提交；Esc 收起编辑回浮层）
      state.approval_editing = true;
      input_view::set_editor_text(state, "/approve-edit ");
      state
        .editor
        .lock()
        .expect("editor mutex poisoned")
        .input(KeyEvent::new(
          KeyCode::End,
          crossterm::event::KeyModifiers::NONE,
        ));
    }
    _ => {}
  }
  true
}

/// 人类参与提问态按键：选项选择 / 弹框内自定义输入 / 自由输入。
///
/// 提问挂起期间独占输入层，任何按键都被消费，避免穿透到编辑器。
fn handle_question_key(
  state: &mut AppState,
  session: &CliSession,
  key: &KeyEvent,
) {
  if key.kind != KeyEventKind::Press {
    return;
  }
  use crate::input::keybindings::{self, Action};
  if let Some(action) = keybindings::map_key(key) {
    match action {
      Action::Exit => state.exiting = true,
      Action::ScrollUp => {
        state.overlay_scroll = state.overlay_scroll.saturating_sub(1);
      }
      Action::ScrollDown => {
        state.overlay_scroll = state.overlay_scroll.saturating_add(1);
      }
      Action::PageUp => {
        state.overlay_scroll = state.overlay_scroll.saturating_sub(10);
      }
      Action::PageDown => {
        state.overlay_scroll = state.overlay_scroll.saturating_add(10);
      }
      Action::Submit if state.question_editing => {
        let text = input_view::editor_text(state).trim().to_string();
        if !text.is_empty() {
          send_approval_decision(
            state,
            session,
            ApprovalOutcome::Answer(HumanAnswer::custom(text)),
          );
        }
      }
      Action::Cancel if state.question_editing => {
        // 选项模式 Esc 退回选项；自由输入必须作答或 /stop 取消回合
        if state.pending_approval.as_ref().is_some_and(|req| {
          req.question.as_ref().is_some_and(|q| !q.options.is_empty())
        }) {
          state.question_editing = false;
          input_view::clear_editor(state);
        }
      }
      _ => {}
    }
    return;
  }
  if state.question_editing {
    state
      .editor
      .lock()
      .expect("editor mutex poisoned")
      .input(ratatui_textarea::Input::from(*key));
    return;
  }
  let options = state
    .pending_approval
    .as_ref()
    .and_then(|req| req.question.as_ref())
    .map(HumanQuestion::display_options)
    .unwrap_or_default();
  // 数字键 1-9 / 0（第 10 项），c / e 直达强制自定义项
  let index = match key.code {
    KeyCode::Char('c' | 'e') => Some(options.len()),
    KeyCode::Char('0') => Some(10),
    KeyCode::Char(ch @ '1'..='9') => Some(usize::from(ch as u8 - b'0')),
    _ => None,
  };
  let Some(index) = index else {
    return;
  };
  if index == options.len()
    && options
      .last()
      .is_some_and(|option| HumanQuestion::is_custom_option(option))
  {
    state.question_editing = true;
    input_view::clear_editor(state);
  } else if let Some(option) = options.get(index.saturating_sub(1)) {
    send_approval_decision(
      state,
      session,
      ApprovalOutcome::Answer(HumanAnswer::chosen(option.clone())),
    );
  }
}
