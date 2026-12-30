//! 通用浮层与审批卡片的几何、滚动窗口和滚动条绘制。
//!
//! `/sessions` 等命令输出走通用浮层：文本先按弹窗内宽预折行，再按
//! `overlay_scroll` 取可视窗口；折行宽度、滚动上限、滚动条与鼠标命中
//! 全部由 [`text_layout`] 给出，内容超出一屏时右侧显示滚动条。

use ratatui_kit::ratatui::{
  Frame,
  layout::{Constraint, Layout, Rect},
  widgets::{Block, Clear, Paragraph},
};

use crate::render_helpers::wrapped_text_rows;
use crate::state::AppState;

use super::dialog::{self, ScrollbarGeometry};

/// 弹窗最大宽度（与既有提示/审批卡片一致）。
const MAX_POPUP_WIDTH: u16 = 72;

/// 浮层右侧预留给滚动条的列数（内容不足一屏时仅留白）。
const SCROLLBAR_COLUMNS: u16 = 1;

/// 通用浮层布局：折行结果、可视窗口、滚动上限与滚动条几何同源。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverlayLayout {
  /// 居中弹窗区域（含边框）。
  pub popup: Rect,
  /// 折行后总行数。
  pub total: usize,
  /// 可视行数（= 弹窗内高）。
  pub viewport: usize,
  /// 最大滚动偏移。
  pub max_scroll: usize,
  /// 已 clamp 的滚动偏移。
  pub offset: usize,
  /// 当前可视窗口文本。
  pub visible: String,
  /// 内容超过一屏时的滚动条轨道几何。
  pub scrollbar: Option<ScrollbarGeometry>,
}

/// 居中弹窗屏幕区域（通用浮层与审批卡片共用）。
pub fn centered_popup(area: Rect, width: u16, height: u16) -> Rect {
  let width = width.min(area.width);
  let height = height.min(area.height);
  let x = area.x + area.width.saturating_sub(width) / 2;
  let y = area.y + area.height.saturating_sub(height) / 2;
  Rect::new(x, y, width, height)
}

/// 计算通用浮层布局：`clear` 之外的折行、裁窗与滚动条几何全在这里。
pub fn text_layout(text: &str, area: Rect, scroll: u16) -> OverlayLayout {
  let popup_width = area.width.min(MAX_POPUP_WIDTH);
  let inner_width = usize::from(popup_width.saturating_sub(2).max(1))
    .saturating_sub(usize::from(SCROLLBAR_COLUMNS))
    .max(1);
  let rows = wrapped_text_rows(text, inner_width);
  let max_inner = usize::from(area.height.saturating_sub(2));
  let height = (rows.len().min(max_inner) + 2).min(usize::from(area.height));
  let popup = centered_popup(area, popup_width, height as u16);
  let viewport = height.saturating_sub(2);
  let max_scroll = rows.len().saturating_sub(viewport);
  let offset = usize::from(scroll).min(max_scroll);
  let visible = rows
    .iter()
    .skip(offset)
    .take(viewport)
    .cloned()
    .collect::<Vec<_>>()
    .join("\n");
  let scrollbar = dialog::scrollbar_geometry(popup, rows.len(), offset);
  OverlayLayout {
    popup,
    total: rows.len(),
    viewport,
    max_scroll,
    offset,
    visible,
    scrollbar,
  }
}

/// 当前浮层滚动条几何（鼠标命中与渲染共用）；无浮层或内容不足一屏为 `None`。
pub fn overlay_scrollbar_geometry(
  state: &AppState,
) -> Option<ScrollbarGeometry> {
  text_layout(
    state.overlay_text.as_deref()?,
    state.overlay_area,
    state.overlay_scroll,
  )
  .scrollbar
}

/// 更新浮层滚动偏移并 clamp 到当前终端可滚范围，返回是否发生变化。
pub fn scroll_overlay(state: &mut AppState, delta: i32) -> bool {
  let Some(text) = state.overlay_text.clone() else {
    return false;
  };
  let max = text_layout(&text, state.overlay_area, state.overlay_scroll)
    .max_scroll
    .min(usize::from(u16::MAX)) as u16;
  let next =
    (i32::from(state.overlay_scroll) + delta).clamp(0, i32::from(max)) as u16;
  if next == state.overlay_scroll {
    return false;
  }
  state.overlay_scroll = next;
  true
}

/// 通用浮层渲染：`Clear` 清底 + 边框块展示当前可视窗口 + 右侧滚动条。
pub fn render_text_overlay(
  frame: &mut Frame,
  area: Rect,
  title: &str,
  text: &str,
  scroll: u16,
  hover: Option<crate::state::ScrollbarHover>,
) {
  let layout = text_layout(text, area, scroll);
  let block = Block::bordered().title(title);
  let inner = block.inner(layout.popup);
  let columns = Layout::horizontal([
    Constraint::Min(0),
    Constraint::Length(SCROLLBAR_COLUMNS),
  ])
  .split(inner);
  frame.render_widget(Clear, layout.popup);
  frame.render_widget(Paragraph::new(layout.visible), columns[0]);
  frame.render_widget(block, layout.popup);
  if let Some(geo) = layout.scrollbar {
    dialog::render_scrollbar(frame, &geo, hover);
  }
}

/// 按已计算好的几何绘制居中弹窗（Clear 清底 + 边框 + 预折行正文）。
pub(crate) fn render_card_popup(
  frame: &mut Frame,
  area: Rect,
  title: &str,
  width: u16,
  height: u16,
  visible: &str,
) {
  let popup = centered_popup(area, width, height);
  frame.render_widget(Clear, popup);
  let block = Block::bordered().title(title);
  let inner = block.inner(popup);
  frame.render_widget(block, popup);
  frame.render_widget(Paragraph::new(visible), inner);
}

/// 交互弹窗几何与可见正文窗口，供 `Modal` 基础弹层与测试共用。
///
/// 弹窗宽度封顶 72 列，高度 = 预折行内容行数 + 上下边框并封顶终端高度；
/// 按 `scroll` 取可视窗口，与 `App::on_key` / `on_mouse_scroll` 的偏移规则一致。
pub(crate) fn interaction_card_layout(
  req: &ra_tools::approval::ApprovalRequest,
  terminal_width: u16,
  terminal_height: u16,
  scroll: u16,
  question_editing: bool,
  editor_text: &str,
) -> (u16, u16, String) {
  card_layout(
    &super::interaction_card(req, question_editing, editor_text),
    terminal_width,
    terminal_height,
    scroll,
  )
}

fn card_layout(
  card: &str,
  terminal_width: u16,
  terminal_height: u16,
  scroll: u16,
) -> (u16, u16, String) {
  let popup_width = terminal_width.min(MAX_POPUP_WIDTH);
  let inner_width = usize::from(popup_width.saturating_sub(2).max(1));
  let rows = wrapped_text_rows(card, inner_width);
  let max_inner = usize::from(terminal_height.saturating_sub(2));
  let height =
    (rows.len().min(max_inner) + 2).min(usize::from(terminal_height));
  let inner_height = height.saturating_sub(2);
  let max_scroll = rows.len().saturating_sub(inner_height);
  let offset = usize::from(scroll).min(max_scroll);
  let visible = rows
    .iter()
    .skip(offset)
    .take(inner_height)
    .cloned()
    .collect::<Vec<_>>()
    .join("\n");
  (popup_width, height as u16, visible)
}

#[cfg(test)]
mod tests {
  use ratatui_kit::ratatui::{Terminal, backend::TestBackend};

  use super::*;

  fn sessions_text(count: usize) -> String {
    let mut text = (0..count)
      .map(|i| format!("  session-{i:03}"))
      .collect::<Vec<_>>()
      .join("\n");
    text.push_str("\n用法：/sessions <名称> 切换或新建");
    text
  }

  fn buffer_text(terminal: &Terminal<TestBackend>) -> String {
    terminal
      .backend()
      .buffer()
      .content()
      .iter()
      .map(|c| c.symbol())
      .collect()
  }

  #[test]
  fn sessions_layout_has_scrollbar_and_clamps_offset() {
    let text = sessions_text(60);
    let area = Rect::new(0, 0, 80, 12);
    let top = text_layout(&text, area, 0);
    let geo = top.scrollbar.expect("长会话列表应有滚动条");
    assert_eq!(usize::from(geo.track.height), top.viewport);
    assert!(top.max_scroll > 0);
    assert!(top.visible.contains("session-000"));
    assert!(!top.visible.contains("session-059"));

    let bottom = text_layout(&text, area, u16::MAX);
    assert_eq!(bottom.offset, bottom.max_scroll);
    assert!(bottom.visible.contains("session-059"));
    assert!(bottom.visible.contains("用法：/sessions"));
    assert_eq!(
      bottom.scrollbar.expect("scrollable").position,
      bottom.max_scroll
    );
  }

  #[test]
  fn short_overlay_has_no_scrollbar() {
    let layout = text_layout("已在会话 default。", Rect::new(0, 0, 80, 12), 5);
    assert!(layout.scrollbar.is_none());
    assert_eq!(layout.max_scroll, 0);
    assert_eq!(layout.offset, 0);
    assert_eq!(layout.visible, "已在会话 default。");
  }

  #[test]
  fn render_text_overlay_draws_scrollbar_track_and_thumb() {
    let text = sessions_text(60);
    let mut terminal =
      Terminal::new(TestBackend::new(80, 12)).expect("backend");
    terminal
      .draw(|frame| {
        render_text_overlay(frame, frame.area(), "提示", &text, 0, None)
      })
      .expect("draw");
    let initial = buffer_text(&terminal);
    assert!(initial.contains('█'), "应绘制滑块");
    assert!(initial.contains('│'), "应绘制轨道");
    assert!(initial.contains("session-000"));
    assert!(!initial.contains("session-059"));

    let layout = text_layout(&text, Rect::new(0, 0, 80, 12), 0);
    terminal
      .draw(|frame| {
        render_text_overlay(
          frame,
          frame.area(),
          "提示",
          &text,
          layout.max_scroll as u16,
          None,
        )
      })
      .expect("draw bottom");
    let bottom = buffer_text(&terminal);
    assert!(bottom.contains("session-059"), "滚到底应可见尾部会话");
    assert!(bottom.contains("/sessions"), "滚到底应可见用法提示");
  }
}
