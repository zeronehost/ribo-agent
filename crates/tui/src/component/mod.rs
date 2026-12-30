//! ratatui-kit 组件外壳：应用生命周期、事件泵与输入分发由框架托管。
//!
//! `RiboApp` 是根组件，用 [`RunOptions::mouse`] 开启指针捕获，用
//! `use_event_handler` 接收键鼠与尺寸事件，用 `use_future` 驱动后台事件泵；
//! `AppCanvas` 把既有 `RootLayout` 的帧绘制接入 `ComponentDrawer`，并在对话区
//! 内区挂载 `DialogScrollbar`（框架的 `use_scrollbar` 负责悬停与拖拽）。
//! `ApprovalModal` 基于框架的 `Modal` 基础弹层绘制审批弹框并独占审批期输入。
//! 业务状态与交互逻辑仍集中在 [`crate::app::App`]，由此与测试共用实际值。

use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use ratatui_kit::ratatui::{
  layout::{Constraint, Rect},
  style::{Color, Modifier, Style},
  symbols::scrollbar::Set,
  text::Line,
  widgets::Paragraph,
};
use ratatui_kit::{layout_style::LayoutStyle, prelude::*};
use tokio::sync::{Mutex, broadcast, mpsc};

use crate::app::{self, App};
use crate::input::keybindings;
use crate::input::{AppInput, to_app_input};

mod canvas_components;
pub(crate) use canvas_components::*;
pub use canvas_components::{AppRuntime, RiboAppProps, AppCanvasProps, DialogScrollbarProps, AppCanvas, DialogScrollbar, ApprovalModalProps, ApprovalModal};

mod app_component;
pub(crate) use app_component::*;
pub use app_component::{RiboApp};

