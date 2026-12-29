//! 输入子系统：键位表 / 补全、事件映射与 `to_app_input` 事件过滤。
//!
//! 键盘与鼠标事件由 ratatui-kit 渲染循环读取（`terminal.next_event()`），经
//! 根组件 Global handler 过滤后投喂 `Runtime` 输入通道——不再自建
//! `spawn_blocking` 读取 task。

pub mod completion;
pub mod keybindings;

use crossterm::event::{Event, MouseButton, MouseEventKind};

/// 运行时输入事件（根组件 handler 经 mpsc 投喂事件循环）。
#[derive(Debug, Clone)]
pub enum AppInput {
  /// 键盘按键（raw mode 下含 Ctrl-C 字节 0x03）。
  Key(crossterm::event::KeyEvent),
  /// 鼠标滚轮：负数上滚，正数下滚，绝对值为滚动行数。
  MouseScroll(i32),
  /// 鼠标左键按下（0-based 终端坐标）。
  MouseDown(u16, u16),
  /// 鼠标左键按住拖动（0-based 终端坐标）。
  MouseDrag(u16, u16),
  /// 鼠标移动（悬停高亮，0-based 终端坐标）。
  MouseMove(u16, u16),
  /// 鼠标左键松开（结束滚动条拖拽或文本拖选）。
  MouseUp,
  /// 终端尺寸变化。
  Resize(u16, u16),
  /// 内部异步动作：读取子会话轨迹并内联进折叠面板 `(气泡 id, session_key)`。
  LoadSubagentSession(u64, String),
}

/// 过滤出键盘 / 鼠标 / 尺寸事件（其余事件直接忽略）。
pub fn to_app_input(event: Event) -> Option<AppInput> {
  match event {
    Event::Key(key) => Some(AppInput::Key(key)),
    Event::Mouse(mouse) => match mouse.kind {
      MouseEventKind::ScrollUp => Some(AppInput::MouseScroll(-1)),
      MouseEventKind::ScrollDown => Some(AppInput::MouseScroll(1)),
      MouseEventKind::Down(MouseButton::Left) => {
        Some(AppInput::MouseDown(mouse.column, mouse.row))
      }
      MouseEventKind::Drag(MouseButton::Left) => {
        Some(AppInput::MouseDrag(mouse.column, mouse.row))
      }
      MouseEventKind::Moved => {
        Some(AppInput::MouseMove(mouse.column, mouse.row))
      }
      MouseEventKind::Up(MouseButton::Left) => Some(AppInput::MouseUp),
      _ => None,
    },
    Event::Resize(w, h) => Some(AppInput::Resize(w, h)),
    _ => None,
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent};

  // 场景：滚轮映射为滚动增量，左键按下/拖动/松开用于滚动条拖拽与文本选区，
  // 普通移动用于悬停高亮，其余按键的鼠标事件忽略。
  #[test]
  fn mouse_events_map_to_app_input() {
    let make = |kind| {
      Event::Mouse(MouseEvent {
        kind,
        column: 1,
        row: 2,
        modifiers: KeyModifiers::NONE,
      })
    };
    assert!(matches!(
      to_app_input(make(MouseEventKind::ScrollUp)),
      Some(AppInput::MouseScroll(-1))
    ));
    assert!(matches!(
      to_app_input(make(MouseEventKind::ScrollDown)),
      Some(AppInput::MouseScroll(1))
    ));
    assert!(matches!(
      to_app_input(make(MouseEventKind::Down(MouseButton::Left))),
      Some(AppInput::MouseDown(1, 2))
    ));
    assert!(matches!(
      to_app_input(make(MouseEventKind::Drag(MouseButton::Left))),
      Some(AppInput::MouseDrag(1, 2))
    ));
    assert!(matches!(
      to_app_input(make(MouseEventKind::Up(MouseButton::Left))),
      Some(AppInput::MouseUp)
    ));
    assert!(matches!(
      to_app_input(make(MouseEventKind::Moved)),
      Some(AppInput::MouseMove(1, 2))
    ));
    assert!(
      to_app_input(make(MouseEventKind::Down(MouseButton::Right))).is_none()
    );

    assert!(matches!(
      to_app_input(Event::Key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE))),
      Some(AppInput::Key(_))
    ));
    assert!(matches!(
      to_app_input(Event::Resize(80, 24)),
      Some(AppInput::Resize(80, 24))
    ));
  }
}
