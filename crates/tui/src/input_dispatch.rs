//! 键盘分派：审批浮层接管 → 键位表 → 编辑器输入。
//!
//! 接受 `&mut AppState` + `&CliSession`，供既有 `App` 门面与
//! ratatui-kit 运行时共用，保证键位与模态语义逐字节一致。

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ra_cli::config::assemble::CliSession;

use crate::approval;
use crate::command_dispatch;
use crate::event_reducer;
use crate::input::keybindings::{self, Action};
use crate::state::AppState;
use crate::view::input as input_view;

/// 键盘分派：审批浮层接管 → 先查键位表 → 未命中交给编辑器。
///
/// App 门面入口（自有状态、无共享锁，异步命令直接续接执行）。
#[cfg_attr(not(test), allow(dead_code))] // App 门面 / 测试专用入口（kit 事件循环不再经过）
pub async fn handle_key(
  state: &mut AppState,
  session: &CliSession,
  key: KeyEvent,
) {
  match handle_key_sync(state, session, key) {
    None => {}
    Some(cmd) => {
      command_dispatch::run_pending(
        &mut command_dispatch::OwnedWindow(state),
        session,
        cmd,
      )
      .await;
    }
  }
}

/// kit 事件循环入口：**不持 State 守卫跨 await**。
///
/// 同步分支在一个短 `state.write()` 窗口内完成；仅当 Submit 命中异步
/// 命令（/sessions、/stop）时，释放守卫后经无锁窗口执行 IO 并写回。
/// 持守卫跨 await 会堵死渲染循环的同步锁 → 整个 UI 冻结
/// （2026-12-27 Real 模式输入冻结事故根因）。
pub async fn dispatch_key(
  state: &ratatui_kit::State<AppState>,
  session: &CliSession,
  key: KeyEvent,
) {
  let pending = {
    let mut guard = state.write();
    handle_key_sync(&mut guard, session, key)
  };
  if let Some(cmd) = pending {
    command_dispatch::run_pending(
      &mut command_dispatch::KitWindow(state),
      session,
      cmd,
    )
    .await;
  }
}

/// 键盘分派的同步部分：审批浮层接管 → 先查键位表 → 未命中交给编辑器。
///
/// 全部同步分支就地处理；Submit 命中异步命令时返回
/// [`command_dispatch::PendingCommand`]，由调用方在不持锁时执行。
pub fn handle_key_sync(
  state: &mut AppState,
  session: &CliSession,
  key: KeyEvent,
) -> Option<command_dispatch::PendingCommand> {
  if approval::handle_approval_key(state, session, &key) {
    return None;
  }
  // Alt+C：把当前鼠标选区（对话区优先，其次输入框）写入终端剪贴板
  if key.kind == KeyEventKind::Press
    && key.code == KeyCode::Char('c')
    && key.modifiers.contains(KeyModifiers::ALT)
  {
    crate::mouse::copy_selection(state);
    return None;
  }
  if state.approval_editing
    && key.kind == crossterm::event::KeyEventKind::Press
    && keybindings::map_key(&key) == Some(Action::Cancel)
  {
    state.approval_editing = false;
    return None;
  }
  let Some(action) = keybindings::map_key(&key) else {
    state
      .editor
      .lock()
      .expect("editor mutex poisoned")
      .input(ratatui_textarea::Input::from(key));
    return None;
  };
  match action {
    Action::Submit => command_dispatch::on_submit_sync(state, session),
    Action::Complete => {
      command_dispatch::on_complete(state);
      None
    }
    // Ctrl-C：exit_flow 统一处理 stop / 等待落盘 / 超时强退
    Action::Exit => {
      state.exiting = true;
      None
    }
    Action::ScrollUp => {
      scroll_active(state, -1, false);
      None
    }
    Action::ScrollDown => {
      scroll_active(state, 1, false);
      None
    }
    Action::PageUp => {
      scroll_active(state, -1, true);
      None
    }
    Action::PageDown => {
      scroll_active(state, 1, true);
      None
    }
    Action::Cancel => {
      if state.help_open || state.overlay_text.is_some() {
        state.help_open = false;
        state.overlay_text = None;
        state.overlay_scroll = 0;
      } else {
        input_view::clear_editor(state);
      }
      None
    }
  }
}

/// 滚动当前可见层：通用浮层（`/sessions` 等）优先，否则滚对话区。
fn scroll_active(state: &mut AppState, direction: i32, page: bool) {
  if state.overlay_text.is_some() {
    let lines = if page { direction * 10 } else { direction };
    crate::view::overlay::scroll_overlay(state, lines);
  } else if page {
    event_reducer::scroll_page(state, direction);
  } else {
    event_reducer::scroll_by(state, direction);
  }
}
