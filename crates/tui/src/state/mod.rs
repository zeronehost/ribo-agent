//! `AppState` 状态树。
//!
//! 集中式状态：所有键盘事件与 `AgentEvent` 的最终落点。`editor` 为
//! [`Mutex`]\[`TextArea`\]，使 `AppState` 满足 `Send + Sync + Unpin + 'static`，
//! 可直接挂入 ratatui-kit 的响应式 `State<AppState>` 由渲染循环与异步
//! 事件任务共享（写时唤醒重绘，读时渲染视图）。

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::Duration;

use ra_agent::turn_state::{TurnPhase, TurnProgress};
use ra_cli::config::assemble::TurnHandle;
use ra_config::ConfigMode;
use ratatui_textarea::TextArea;

mod chat_state;
#[allow(unused_imports)]
pub(crate) use chat_state::*;
#[allow(unused_imports)]
pub use chat_state::{
  AppState, ChatBubble, ChatBubbleBody, ChatState, DialogSelection,
  ScrollbarDrag, ScrollbarHover, StatusLine, SubagentMeta, ToolLinesSeed,
  TranscriptLoadState, TurnState,
};

mod scroll_state;
pub use scroll_state::ChatScrollState;
#[allow(unused_imports)]
pub(crate) use scroll_state::*;
