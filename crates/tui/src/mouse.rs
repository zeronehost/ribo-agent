//! 鼠标交互：滚轮滚动、滚动条拖拽与悬停、对话区/输入框文本选区以及
//! OSC 52 剪贴板复制。

use ratatui_kit::ratatui::layout::Rect;
use ratatui_textarea::CursorMove;

use crate::event_reducer;
use crate::render_helpers;
use crate::state::{AppState, DialogSelection, ScrollbarDrag, ScrollbarHover};
use crate::view::dialog::{self, ScrollbarGeometry};
use crate::view::input as input_view;

/// 屏幕坐标是否落在区域内部（0-based 列/行）。
fn rect_contains(area: Rect, column: u16, row: u16) -> bool {
  column >= area.x
    && row >= area.y
    && column < area.x.saturating_add(area.width)
    && row < area.y.saturating_add(area.height)
}

/// 输入区文本区域（TextArea Block 内区）。
fn input_text_area(area: Rect) -> Rect {
  Rect::new(
    area.x.saturating_add(1),
    area.y.saturating_add(1),
    area.width.saturating_sub(2),
    area.height.saturating_sub(2),
  )
}

/// 标准 base64 编码（OSC 52 剪贴板载荷编码）。
pub(crate) fn base64_encode(input: &[u8]) -> String {
  const TABLE: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
  let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
  for chunk in input.chunks(3) {
    let b0 = u32::from(chunk[0]);
    let b1 = u32::from(chunk.get(1).copied().unwrap_or(0));
    let b2 = u32::from(chunk.get(2).copied().unwrap_or(0));
    let n = (b0 << 16) | (b1 << 8) | b2;
    out.push(char::from(TABLE[((n >> 18) & 63) as usize]));
    out.push(char::from(TABLE[((n >> 12) & 63) as usize]));
    out.push(if chunk.len() > 1 {
      char::from(TABLE[((n >> 6) & 63) as usize])
    } else {
      '='
    });
    out.push(if chunk.len() > 2 {
      char::from(TABLE[(n & 63) as usize])
    } else {
      '='
    });
  }
  out
}

/// OSC 52 剪贴板写入序列（支持该协议的终端生效）。
pub(crate) fn osc52_sequence(text: &str) -> String {
  format!("\x1b]52;c;{}\x07", base64_encode(text.as_bytes()))
}

/// 通过 OSC 52 把文本写入终端剪贴板。
fn copy_to_clipboard(text: &str) {
  use std::io::Write;
  let mut out = std::io::stdout();
  if write!(out, "{}", osc52_sequence(text)).is_ok() {
    let _ = out.flush();
  }
}

/// 鼠标滚轮：审批卡片 / 通用浮层挂起时滚浮层，其余滚对话区。
pub fn on_scroll(state: &mut AppState, delta: i32) {
  if state.pending_approval.is_some() && !state.approval_editing {
    let steps = delta.unsigned_abs() as u16;
    if delta < 0 {
      state.overlay_scroll = state.overlay_scroll.saturating_sub(steps);
    } else {
      state.overlay_scroll = state.overlay_scroll.saturating_add(steps);
    }
    return;
  }
  if state.overlay_text.is_some() {
    crate::view::overlay::scroll_overlay(state, delta);
    return;
  }
  event_reducer::scroll_by(state, delta);
}

/// 滚动条几何：从对话区真实区域与当前折行缓存计算，与渲染共用。
pub fn scrollbar_geometry(state: &mut AppState) -> Option<ScrollbarGeometry> {
  let width = state.dialog_width;
  let total = render_helpers::refresh_line_cache(state, width);
  let visible = event_reducer::dialog_visible_rows(state);
  let max_offset = total.saturating_sub(visible);
  let position = if state.scroll.follow_end {
    max_offset
  } else {
    usize::from(state.scroll.offset).min(max_offset)
  };
  let area = if state.dialog_area.height > 0 {
    state.dialog_area
  } else {
    // 未绘制的测试夹具：用终端高构造同形对话区
    Rect::new(0, 0, width.saturating_add(3), state.dialog_height)
  };
  dialog::scrollbar_geometry(area, total, position)
}

/// 鼠标移动：仅在悬停档位变化时返回 `true`（触发重绘）。
pub fn on_move(state: &mut AppState, column: u16, row: u16) -> bool {
  let hover = hover_at(state, column, row);
  if hover == state.scrollbar_hover {
    return false;
  }
  state.scrollbar_hover = hover;
  true
}

/// 指针是否悬停在滚动条轨道 / 滑块上（通用浮层优先于对话区）。
fn hover_at(
  state: &mut AppState,
  column: u16,
  row: u16,
) -> Option<ScrollbarHover> {
  if state.pending_approval.is_some() && !state.approval_editing {
    return None;
  }
  let geo = if state.overlay_text.is_some() {
    crate::view::overlay::overlay_scrollbar_geometry(state)?
  } else {
    scrollbar_geometry(state)?
  };
  let track = geo.track;
  if column != track.x
    || row < track.y
    || row >= track.y.saturating_add(track.height)
  {
    return None;
  }
  let pointer = usize::from(row - track.y);
  if (geo.thumb_start..geo.thumb_start + geo.thumb_length).contains(&pointer) {
    Some(ScrollbarHover::Thumb)
  } else {
    Some(ScrollbarHover::Track)
  }
}

/// 指针命中滚动条轨道时，返回相对滑块顶部的抓取偏移（空白处中心吸附）。
fn scrollbar_grab_offset(
  geo: &ScrollbarGeometry,
  column: u16,
  row: u16,
) -> Option<usize> {
  let track = geo.track;
  if column != track.x
    || row < track.y
    || row >= track.y.saturating_add(track.height)
  {
    return None;
  }
  let pointer = usize::from(row - track.y);
  Some(
    if (geo.thumb_start..geo.thumb_start + geo.thumb_length).contains(&pointer)
    {
      pointer - geo.thumb_start
    } else {
      geo.thumb_length / 2
    },
  )
}

/// 鼠标左键按下：滚动条优先，其次对话区 / 输入框文本选区起点；
/// 同时清除上一段选区。
pub fn on_down(state: &mut AppState, column: u16, row: u16) {
  state.scrollbar_drag = None;
  state.dialog_selection = None;
  state.input_dragging = false;
  state
    .editor
    .lock()
    .expect("editor mutex poisoned")
    .cancel_selection();
  if state.pending_approval.is_some() && !state.approval_editing {
    return;
  }
  // 通用浮层打开时只处理浮层滚动条，不穿透到背后对话区
  if state.overlay_text.is_some() {
    if let Some(geo) = crate::view::overlay::overlay_scrollbar_geometry(state)
      && let Some(grab_offset) = scrollbar_grab_offset(&geo, column, row)
    {
      state.scrollbar_drag = Some(ScrollbarDrag {
        grab_offset,
        on_overlay: true,
      });
      seek_scrollbar(
        state,
        &geo,
        usize::from(row - geo.track.y),
        grab_offset,
        true,
      );
    }
    return;
  }
  // 1) 滚动条：点击滑块保留抓取点，点轨道空白处滑块中心吸附指针
  if let Some(geo) = scrollbar_geometry(state)
    && let Some(grab_offset) = scrollbar_grab_offset(&geo, column, row)
  {
    state.scrollbar_drag = Some(ScrollbarDrag {
      grab_offset,
      on_overlay: false,
    });
    tracing::debug!(
      row = row,
      grab_offset = grab_offset,
      "scrollbar drag started"
    );
    seek_scrollbar(
      state,
      &geo,
      usize::from(row - geo.track.y),
      grab_offset,
      false,
    );
    return;
  }
  // 2) 对话区文本：记录视口坐标 + 内容上下文，滚动或内容变化即失效
  let text_area = dialog::dialog_text_area(state.dialog_area);
  if rect_contains(text_area, column, row) {
    let width = state.dialog_width;
    let total = render_helpers::refresh_line_cache(state, width);
    let visible = event_reducer::dialog_visible_rows(state);
    let max_offset = total.saturating_sub(visible);
    let offset = if state.scroll.follow_end {
      max_offset
    } else {
      usize::from(state.scroll.offset).min(max_offset)
    };
    let point = (
      (column - text_area.x).min(text_area.width.saturating_sub(1)),
      (row - text_area.y).min(text_area.height.saturating_sub(1)),
    );
    // 2a) Collapse 折叠面板标题：点击切换展开态，不启动文本拖选。
    // collapse_headers 由 refresh_line_cache 按当前宽度与展开态同步重建。
    let abs_row = offset + usize::from(point.1);
    let collapse_id = state
      .collapse_headers
      .iter()
      .copied()
      .find(|(start, len, _)| abs_row >= *start && abs_row < *start + *len)
      .map(|(_, _, id)| id);
    if let Some(id) = collapse_id {
      if !state.expanded_collapses.remove(&id) {
        state.expanded_collapses.insert(id);
      }
      state.chat.invalidate_cache(id);
      return;
    }
    state.dialog_selection = Some(DialogSelection {
      start: point,
      end: point,
      dragging: true,
      width,
      total,
      offset,
    });
    return;
  }
  // 3) 输入框文本：点击定位光标并启动 TextArea 选区
  let input_text = input_text_area(state.input_area);
  if rect_contains(input_text, column, row) {
    seek_editor_selection(state, column, row, true);
    state.input_dragging = true;
  }
}

/// 鼠标按住拖动：滚动条、对话区选区、输入框选区三者互斥。
pub fn on_drag(state: &mut AppState, column: u16, row: u16) {
  if state.pending_approval.is_some() && !state.approval_editing {
    state.scrollbar_drag = None;
    state.input_dragging = false;
    if let Some(mut sel) = state.dialog_selection {
      sel.dragging = false;
      state.dialog_selection = Some(sel);
    }
    return;
  }
  if let Some(drag) = state.scrollbar_drag {
    let geo = if drag.on_overlay {
      crate::view::overlay::overlay_scrollbar_geometry(state)
    } else {
      scrollbar_geometry(state)
    };
    let Some(geo) = geo else {
      state.scrollbar_drag = None;
      return;
    };
    let pointer = usize::from(row.saturating_sub(geo.track.y));
    seek_scrollbar(state, &geo, pointer, drag.grab_offset, drag.on_overlay);
    return;
  }
  if state.overlay_text.is_some() {
    return;
  }
  if let Some(mut sel) = state.dialog_selection {
    if sel.dragging {
      let text_area = dialog::dialog_text_area(state.dialog_area);
      let col = column.clamp(
        text_area.x,
        text_area
          .x
          .saturating_add(text_area.width.saturating_sub(1)),
      );
      let r = row.clamp(
        text_area.y,
        text_area
          .y
          .saturating_add(text_area.height.saturating_sub(1)),
      );
      sel.end = (col - text_area.x, r - text_area.y);
      state.dialog_selection = Some(sel);
    }
    return;
  }
  if state.input_dragging {
    seek_editor_selection(state, column, row, false);
  }
}

/// 鼠标左键松开：结束拖拽，保留选区供 Alt+C 复制。
pub fn on_up(state: &mut AppState) {
  state.scrollbar_drag = None;
  state.input_dragging = false;
  if let Some(mut sel) = state.dialog_selection {
    sel.dragging = false;
    state.dialog_selection = Some(sel);
  }
}

/// 把鼠标坐标映射到输入框 TextArea 的 (逻辑行, 字符列)，
/// `start` 时先定位光标再开启选区，拖动时直接扩展选区。
fn seek_editor_selection(
  state: &mut AppState,
  column: u16,
  row: u16,
  start: bool,
) {
  let input_text = input_text_area(state.input_area);
  let vrow = row.saturating_sub(input_text.y);
  let vcol = column.saturating_sub(input_text.x);
  let width = input_text.width.max(4);
  let lines = state
    .editor
    .lock()
    .expect("editor mutex poisoned")
    .lines()
    .to_vec();
  let (erow, ecol) =
    input_view::map_visual_to_cursor(&lines, vrow, vcol, width);
  let mut editor = state.editor.lock().expect("editor mutex poisoned");
  editor.move_cursor(CursorMove::Jump(erow, ecol));
  if start {
    editor.start_selection();
  }
}

/// 复制当前鼠标选区（对话区优先，其次输入框）到终端剪贴板。
pub fn copy_selection(state: &mut AppState) {
  let width = state.dialog_width;
  let total = render_helpers::refresh_line_cache(state, width);
  let visible = event_reducer::dialog_visible_rows(state);
  let max_offset = total.saturating_sub(visible);
  let offset = if state.scroll.follow_end {
    max_offset
  } else {
    usize::from(state.scroll.offset).min(max_offset)
  };
  let dialog_text = state
    .dialog_selection
    .and_then(|sel| sel.range(width, total, offset))
    .map(|range| {
      let (_, _, lines) = dialog::visible_lines(state, width, visible);
      dialog::selection_text(&lines, range)
    })
    .filter(|s| !s.is_empty());
  let text = if let Some(text) = dialog_text {
    text
  } else {
    let editor = state.editor.lock().expect("editor mutex poisoned");
    let Some(((r1, c1), (r2, c2))) = editor.selection_range() else {
      return;
    };
    let lines = editor.lines();
    let mut out = String::new();
    for row in r1..=r2 {
      let Some(line) = lines.get(row) else {
        break;
      };
      let lo = if row == r1 { c1 } else { 0 };
      let hi = if row == r2 { c2 } else { line.chars().count() };
      out.extend(line.chars().skip(lo).take(hi.saturating_sub(lo)));
      if row < r2 {
        out.push('\n');
      }
    }
    out
  };
  if !text.is_empty() {
    tracing::debug!(chars = text.chars().count(), "selection copied");
    copy_to_clipboard(&text);
  }
}

/// 将指针所在轨道行换算为滚动偏移；对话区触底时恢复粘底跟随。
fn seek_scrollbar(
  state: &mut AppState,
  geo: &ScrollbarGeometry,
  pointer: usize,
  grab_offset: usize,
  on_overlay: bool,
) {
  let desired_thumb_start = pointer.saturating_sub(grab_offset);
  let position = dialog::position_from_thumb_start(geo, desired_thumb_start);
  let max_offset = geo.content_length.saturating_sub(1);
  let offset = position.min(max_offset) as u16;
  if on_overlay {
    state.overlay_scroll = offset;
  } else {
    let scroll = &mut state.scroll;
    scroll.follow_end = position >= max_offset;
    scroll.offset = offset;
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn osc52_encodes_utf8_payload() {
    assert_eq!(base64_encode(b"Hi!"), "SGkh");
    assert_eq!(osc52_sequence("Hi!"), "\x1b]52;c;SGkh\x07");
  }
}
