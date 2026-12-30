//! 纯状态映射：`AgentEvent` / 滚动 / 浮层 / 统计 → `AppState`。
//!
//! 全部为不依赖 `CliSession` 与终端的纯函数，供 ratatui-kit 运行时的
//! `State<AppState>` 写入与既有 `App` 门面共用，保证两套驱动路径
//! 行为逐字节一致（折行缓存失效、事件去重、统计规则共用实现）。

use ra_agent::events::AgentEvent;
use ra_agent::turn_state::TurnProgress;

use crate::collapse::{file_lines_summary, tool_lines_seed};
use crate::render_helpers;
use crate::state::{
  AppState, ChatBubbleBody, SubagentMeta, ToolLinesSeed, TurnState,
};
use crate::view::input as input_view;

mod overlay_helpers;
pub(crate) use overlay_helpers::*;
pub use overlay_helpers::{
  approval_card, dialog_visible_rows, on_lagged, scroll_by, scroll_page,
  set_overlay, warnings_overlay_text,
};

mod event_application;
#[allow(unused_imports)]
pub(crate) use event_application::*;
#[allow(unused_imports)]
pub use event_application::{accumulate_usage, apply_event, usage_totals};
