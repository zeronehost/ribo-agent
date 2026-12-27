//! 输入子系统：键位表 / 补全与 `to_app_input` 事件过滤。
//!
//! 键盘事件由 ratatui-kit 渲染循环读取（`terminal.next_event()`），经
//! 根组件 Global handler 过滤后投喂 `Runtime` 输入通道——不再自建
//! `spawn_blocking` 读取 task。

pub mod completion;
pub mod keybindings;

use crossterm::event::Event;

/// 运行时输入事件（根组件 handler 经 mpsc 投喂事件循环）。
#[derive(Debug, Clone)]
pub enum AppInput {
  /// 键盘按键（raw mode 下含 Ctrl-C 字节 0x03）。
  Key(crossterm::event::KeyEvent),
  /// 终端尺寸变化。
  Resize(u16, u16),
}

/// 过滤出键盘 / 尺寸事件（其余鼠标等事件直接忽略）。
pub fn to_app_input(event: Event) -> Option<AppInput> {
  match event {
    Event::Key(key) => Some(AppInput::Key(key)),
    Event::Resize(w, h) => Some(AppInput::Resize(w, h)),
    _ => None,
  }
}
