//! 对话区视图：气泡渲染（自折行）+ Markdown 栅栏高亮 + 粘底滚动 + 滚动条
//!（渲染架构：按视口裁剪）。
//!
//! **渲染与滚动共用折行实际值**：所有文本经 [`hard_wrap`] 折成视觉行
//! 后交给 `Paragraph`（不再启用 WordWrapper），行数缓存 / 滚动偏移与
//! 实际渲染严格一致；同时按视口裁剪——只折可见气泡，渲染成本与
//! 会话总内容量解耦（内容再多也不卡、尾部始终可达）。
//! 右侧 1 列为滚动条轨道，与文本区分开；内容不足一屏时仅留白。
//! 轨道与滑块按悬停位置高亮；对话区文本支持鼠标拖动选中与复制。

use ratatui_kit::ratatui::Frame;
use ratatui_kit::ratatui::layout::{Constraint, Layout, Rect};
use ratatui_kit::ratatui::style::{Color, Modifier, Style};
use ratatui_kit::ratatui::text::{Line, Span};
use ratatui_kit::ratatui::widgets::{
  Block, Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState,
};

use super::View;
use crate::collapse::{CollapseSessionState, collapse_panel_for_bubble};
use crate::render_helpers::{
  bubble_line_count, ensure_closed_fence, hard_wrap, is_empty_assistant,
  split_markdown_fences,
};
use crate::state::{AppState, ChatBubbleBody, ScrollbarHover};

/// 滚动条几何与当前位置（单位统一为「行」，与渲染共用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScrollbarGeometry {
  /// 轨道屏幕区域（1 列宽，高度 = 可视行数）。
  pub track: Rect,
  /// 可滚动位置数（max_offset + 1）。
  pub content_length: usize,
  /// 可视行数。
  pub viewport_length: usize,
  /// 当前滚动偏移（已 clamp）。
  pub position: usize,
  /// 滑块起始行（相对轨道顶部）。
  pub thumb_start: usize,
  /// 滑块长度（行）。
  pub thumb_length: usize,
}

/// 四舍五入整除（与 ratatui `Scrollbar::part_lengths` 同规则）。
const fn rounding_divide(numerator: usize, denominator: usize) -> usize {
  (numerator + denominator / 2) / denominator
}

/// 由对话区区域、折行总行数与当前偏移计算滚动条几何；
/// 内容不足一屏时返回 `None`（与渲染端「不画轨道」一致）。
pub fn scrollbar_geometry(
  area: Rect,
  total: usize,
  position: usize,
) -> Option<ScrollbarGeometry> {
  let inner = Block::bordered().inner(area);
  let columns = Layout::horizontal([Constraint::Min(0), Constraint::Length(1)])
    .split(inner);
  let track = columns[1];
  let track_length = usize::from(track.height);
  if track_length == 0 || total <= track_length {
    return None;
  }
  let max_offset = total - track_length;
  let max_viewport_position = max_offset + track_length;
  let thumb_length =
    rounding_divide(track_length * track_length, max_viewport_position)
      .clamp(1, track_length);
  let thumb_start = rounding_divide(
    position.min(max_offset) * track_length,
    max_viewport_position,
  )
  .clamp(0, track_length - thumb_length);
  Some(ScrollbarGeometry {
    track,
    content_length: max_offset + 1,
    viewport_length: track_length,
    position: position.min(max_offset),
    thumb_start,
    thumb_length,
  })
}

/// 由目标滑块起始行反算滚动偏移（与 [`scrollbar_geometry`] 的量纲一致，
/// 全程用「行」，且首尾精确对应 0 与 max_offset）。
pub fn position_from_thumb_start(
  geo: &ScrollbarGeometry,
  thumb_start: usize,
) -> usize {
  let max_position = geo.content_length.saturating_sub(1);
  let travel = usize::from(geo.track.height).saturating_sub(geo.thumb_length);
  if travel == 0 {
    return max_position;
  }
  rounding_divide(thumb_start.min(travel) * max_position, travel)
    .min(max_position)
}

/// 对话区文本区域（Block 内去掉右侧滚动条 1 列），鼠标选区命中检测共用。
pub fn dialog_text_area(area: Rect) -> Rect {
  let inner = Block::bordered().inner(area);
  Layout::horizontal([Constraint::Min(0), Constraint::Length(1)]).split(inner)
    [0]
}

/// 当前视口的可视行（折行、裁剪并应用文本选区高亮）；渲染与复制共用。
///
/// 返回 `(折行总行数, 当前偏移, 可视行)`。
pub fn visible_lines(
  state: &AppState,
  width: u16,
  visible: usize,
) -> (usize, usize, Vec<Line<'static>>) {
  let mut total = 0usize;
  let counts: Vec<usize> = state
    .chat
    .messages
    .iter()
    .map(|bubble| {
      let count =
        state
          .scroll
          .cached_lines(bubble.id, width)
          .unwrap_or_else(|| {
            let expanded = state.expanded_collapses.contains(&bubble.id);
            let session = state.collapse_session_state(bubble);
            bubble_line_count(bubble, width, expanded, session)
          });
      total += count;
      count
    })
    .collect();

  let max_offset = total.saturating_sub(visible);
  let offset = if state.scroll.follow_end {
    max_offset
  } else {
    usize::from(state.scroll.offset).min(max_offset)
  };

  let mut skip = offset;
  let mut lines: Vec<Line<'static>> = Vec::with_capacity(visible);
  'outer: for (bubble, &count) in state.chat.messages.iter().zip(&counts) {
    if skip >= count {
      skip -= count;
      continue; // 整气泡在视口上方
    }
    let expanded = state.expanded_collapses.contains(&bubble.id);
    let session = state.collapse_session_state(bubble);
    let mut rows = DialogView::bubble_lines(bubble, width, expanded, session);
    rows.push(Line::from("")); // 气泡间分隔空行（计入行数缓存）
    for line in rows {
      if skip > 0 {
        skip -= 1;
        continue;
      }
      lines.push(line);
      if lines.len() >= visible {
        break 'outer;
      }
    }
  }

  if let Some(range) = state
    .dialog_selection
    .and_then(|sel| sel.range(width, total, offset))
  {
    for (row, line) in lines.iter_mut().enumerate() {
      *line = highlight_line(std::mem::take(line), row, range);
    }
  }
  (total, offset, lines)
}

/// 按选区显示列切分 Span 并加反色高亮（CJK 宽字符按显示宽度判定）。
fn highlight_line(
  line: Line<'static>,
  row: usize,
  (r1, c1, r2, c2): (usize, usize, usize, usize),
) -> Line<'static> {
  if row < r1 || row > r2 {
    return line;
  }
  let (lo, hi) = if row == r1 { (c1, c2) } else { (0, c2) };
  let selected_style = Style::default().fg(Color::Black).bg(Color::White);
  let mut out: Vec<Span<'static>> = Vec::new();
  let mut col = 0usize;
  for span in line.spans {
    let style = span.style;
    let mut piece = String::new();
    let mut piece_selected = false;
    for ch in span.content.chars() {
      let w = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
      let selected = col < hi && col + w > lo;
      if !piece.is_empty() && selected != piece_selected {
        let s = if piece_selected {
          selected_style
        } else {
          style
        };
        out.push(Span::styled(std::mem::take(&mut piece), s));
      }
      piece_selected = selected;
      piece.push(ch);
      col += w;
    }
    if !piece.is_empty() {
      let s = if piece_selected {
        selected_style
      } else {
        style
      };
      out.push(Span::styled(piece, s));
    }
  }
  Line::from(out)
}

/// 从可视行按选区提取纯文本（单位同为显示列/行）。
pub fn selection_text(
  lines: &[Line<'static>],
  (r1, c1, r2, c2): (usize, usize, usize, usize),
) -> String {
  let mut out = String::new();
  for row in r1..=r2.min(r1 + lines.len().saturating_sub(1)) {
    let Some(line) = lines.get(row - r1) else {
      break;
    };
    let lo = if row == r1 { c1 } else { 0 };
    let hi = if row == r2 { c2 } else { usize::MAX };
    let mut col = 0usize;
    for span in &line.spans {
      for ch in span.content.chars() {
        let w = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if col < hi && col + w > lo {
          out.push(ch);
        }
        col += w;
      }
    }
    if row < r2 {
      out.push('\n');
    }
  }
  out
}

/// 对话区视图（`Constraint::Min(0)` 占据剩余空间）。
pub struct DialogView;

impl DialogView {
  /// 单气泡 → **已折行**的视觉行序列（Markdown 栅栏高亮 + 角色前缀着色）。
  ///
  /// 行数（+1 分隔空行）与 [`bubble_line_count`] 严格一致——两者共用
  /// [`hard_wrap`] 与栅栏规则。
  fn bubble_lines(
    bubble: &crate::state::ChatBubble,
    width: u16,
    expanded: bool,
    session: CollapseSessionState<'_>,
  ) -> Vec<Line<'static>> {
    if is_empty_assistant(bubble) {
      return Vec::new();
    }
    // Collapse 折叠面板（Thinking / ToolResult）与 bubble_line_count
    // 共用份视觉行数
    if let Some(panel) = collapse_panel_for_bubble(bubble, expanded, session) {
      return panel.lines(width);
    }
    let w = usize::from(width);
    let mut lines: Vec<Line<'static>> = Vec::new();
    match &bubble.body {
      ChatBubbleBody::User(text) => {
        push_prefix(&mut lines, "you › ", Color::Cyan, w);
        push_text(&mut lines, text, Style::default(), w);
      }
      ChatBubbleBody::Assistant { text, error } => {
        push_prefix(&mut lines, "assistant › ", Color::Green, w);
        let (rendered, _) = ensure_closed_fence(text);
        push_markdown(&mut lines, &rendered, w);
        if let Some(err) = error {
          push_prefix(&mut lines, "error › ", Color::Red, w);
          push_text(&mut lines, err, Style::default().fg(Color::Red), w);
        }
      }
      ChatBubbleBody::Thinking { .. } | ChatBubbleBody::ToolResult { .. } => {
        unreachable!("collapse panels handled above")
      }
      // 压缩痕迹——持久系统行，不显示摘要内容 / 截断条数；
      // 失败回退用黄色（降级告警）与成功暗色区分
      ChatBubbleBody::Compaction { failed } => {
        let (text, color) = if *failed {
          (ChatBubbleBody::COMPACTION_FAILED_TEXT, Color::Yellow)
        } else {
          (ChatBubbleBody::COMPACTION_TEXT, Color::DarkGray)
        };
        push_prefix(&mut lines, ChatBubbleBody::COMPACTION_PREFIX, color, w);
        push_text(&mut lines, text, Style::default().fg(color), w);
      }
    }
    lines
  }
}

/// 前缀行（折行后着色加粗）。
fn push_prefix(
  lines: &mut Vec<Line<'static>>,
  prefix: &str,
  color: Color,
  w: usize,
) {
  for row in hard_wrap(prefix, w) {
    lines.push(Line::from(Span::styled(
      row,
      Style::default().fg(color).add_modifier(Modifier::BOLD),
    )));
  }
}

/// 普通文本：逐逻辑行折行，统一着色。
fn push_text(
  lines: &mut Vec<Line<'static>>,
  text: &str,
  style: Style,
  w: usize,
) {
  for logical in text.split('\n') {
    for row in hard_wrap(logical, w) {
      lines.push(Line::from(Span::styled(row, style)));
    }
  }
}

/// Markdown 渲染：代码栅栏体着黄色、语言标记着暗色，
/// 全部经折行。与估算端 `markdown_row_count` 规则严格对应。
fn push_markdown(lines: &mut Vec<Line<'static>>, text: &str, w: usize) {
  let (rendered, _) = ensure_closed_fence(text);
  for (lang, body, is_code) in split_markdown_fences(&rendered) {
    if is_code {
      for row in hard_wrap(&format!("```{lang}"), w) {
        lines.push(prefix_span(row, Color::DarkGray));
      }
      for logical in body.trim_end_matches('\n').split('\n') {
        for row in hard_wrap(logical, w) {
          lines.push(Line::from(Span::styled(
            row,
            Style::default().fg(Color::Yellow),
          )));
        }
      }
      for row in hard_wrap("```", w) {
        lines.push(prefix_span(row, Color::DarkGray));
      }
    } else {
      push_text(
        lines,
        body.trim_end_matches('\n').trim_start_matches('\n'),
        Style::default(),
        w,
      );
    }
  }
}

/// 栅栏标记行（暗色）。
fn prefix_span(row: String, color: Color) -> Line<'static> {
  Line::from(Span::styled(
    row,
    Style::default().fg(color).add_modifier(Modifier::BOLD),
  ))
}

impl DialogView {
  /// 绘制对话区（可选由框架 `use_scrollbar` 组件接管滚动条绘制）。
  pub fn render_with_scrollbar(
    &self,
    frame: &mut Frame,
    area: Rect,
    state: &AppState,
    draw_scrollbar: bool,
  ) {
    // 对话区最右侧 1 列给滚动条，文本宽 = area.width - Block 边框 2 - 滚动条 1
    //（与 App::draw 的 RootLayout::dialog_width 规则一致）
    let block = Block::bordered().title("对话");
    let inner = block.inner(area);
    let columns =
      Layout::horizontal([Constraint::Min(0), Constraint::Length(1)])
        .split(inner);
    let width = columns[0].width.max(4);
    let visible = usize::from(inner.height.max(1));

    // 1) 可见行裁剪与文本选区高亮（与复制路径共用 visible_lines）
    let (total, offset, lines) = visible_lines(state, width, visible);

    // 2) 已折好、已裁剪：Paragraph 无 wrap 无 scroll，所见即实际行数
    frame.render_widget(Paragraph::new(lines), columns[0]);
    frame.render_widget(block, area);

    // 3) 滚动条：几何与鼠标命中共用 scrollbar_geometry
    if draw_scrollbar && let Some(geo) = scrollbar_geometry(area, total, offset)
    {
      render_scrollbar(frame, &geo, state.scrollbar_hover);
    }
  }
}

/// 绘制垂直滚动条：对话区与浮层共用同一轨道/滑块样式与悬停高亮。
pub fn render_scrollbar(
  frame: &mut Frame,
  geo: &ScrollbarGeometry,
  hover: Option<ScrollbarHover>,
) {
  let mut sb_state =
    ScrollbarState::new(geo.content_length).position(geo.position);
  let (thumb_color, track_color) = match hover {
    Some(ScrollbarHover::Thumb) => (Color::White, Color::Gray),
    Some(ScrollbarHover::Track) => (Color::Gray, Color::Gray),
    None => (Color::Gray, Color::DarkGray),
  };
  let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
    .begin_symbol(None)
    .end_symbol(None)
    .thumb_symbol("█")
    .track_symbol(Some("│"))
    .thumb_style(
      Style::default()
        .fg(thumb_color)
        .add_modifier(Modifier::BOLD),
    )
    .track_style(Style::default().fg(track_color));
  frame.render_stateful_widget(scrollbar, geo.track, &mut sb_state);
}

impl View for DialogView {
  fn render(&self, frame: &mut Frame, area: Rect, state: &AppState) {
    self.render_with_scrollbar(frame, area, state, true);
  }

  fn constraints(&self) -> Constraint {
    Constraint::Min(0)
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::state::ChatBubble;

  /// 行数估算必须与渲染行数严格一致（否则滚动偏移错位、内容截断）。
  /// 覆盖：纯文本 / 代码块（闭合 / 未闭合）/ thinking / 工具结果。
  #[test]
  fn line_count_matches_rendered_lines() {
    const W: u16 = 60;
    let cases = vec![
      ChatBubbleBody::User("plain text".into()),
      ChatBubbleBody::User("汉".repeat(80)),
      ChatBubbleBody::Assistant {
        text: "前置\n```rust\nfn main() {}\n```\n后置".into(),
        error: None,
      },
      // 未闭合栅栏：ensure_closed_fence 补一行
      ChatBubbleBody::Assistant {
        text: "```rust\nfn main() {".into(),
        error: None,
      },
      ChatBubbleBody::Assistant {
        text: "answer".into(),
        error: Some("boom".into()),
      },
      // 推理折叠面板（运行中 / 已完成，含未闭合栅栏）
      ChatBubbleBody::Thinking {
        text: "thinking...\n```rust\nlet x = 1;".into(),
        running: true,
      },
      ChatBubbleBody::Thinking {
        text: "汉".repeat(80),
        running: false,
      },
      ChatBubbleBody::ToolResult {
        call_id: Some("c1".into()),
        tool: "read".into(),
        text: "file content".into(),
        is_error: false,
        running: false,
        subagent: None,
        lines_summary: None,
      },
      // 执行中的工具气泡
      ChatBubbleBody::ToolResult {
        call_id: Some("c2".into()),
        tool: "write".into(),
        text: "执行中…".into(),
        is_error: false,
        running: true,
        subagent: None,
        lines_summary: None,
      },
      // 带状态的计划步骤列表
      ChatBubbleBody::ToolResult {
        call_id: Some("c3".into()),
        tool: "plan".into(),
        text: "## 目标\n\n整理目录\n\n## 步骤\n\n1. [done] 列出文件\n2. [in_progress] 归类移动\n3. [error] 校验结果\n4. [pending] 汇总报告\n".into(),
        is_error: false,
        running: false,
        subagent: None,
        lines_summary: None,
      },
      // 空白正文且无错误：完全不占行
      ChatBubbleBody::Assistant {
        text: "\n ".into(),
        error: None,
      },
    ];
    for (i, body) in cases.into_iter().enumerate() {
      let bubble = ChatBubble { id: i as u64, body };
      // 渲染行数 = bubble_lines（自折行后的视觉行）+ 分隔空行；
      // 与 bubble_line_count 共用 hard_wrap，折叠/展开两态必须严格相等
      for expanded in [false, true] {
        let rows = DialogView::bubble_lines(
          &bubble,
          W,
          expanded,
          CollapseSessionState::default(),
        );
        let rendered = if rows.is_empty() { 0 } else { rows.len() + 1 };
        let estimated = bubble_line_count(
          &bubble,
          W,
          expanded,
          CollapseSessionState::default(),
        );
        assert_eq!(
          estimated, rendered,
          "case {i} expanded={expanded}: line count mismatch: estimated={estimated} rendered={rendered}"
        );
      }
    }
  }

  /// 对话区滚动条：仅内容超一屏时出现，滑块位置随滚动偏移移动且贴底。
  #[test]
  fn scrollbar_tracks_viewport_offset() {
    use ratatui_kit::ratatui::backend::TestBackend;

    let mut state = AppState::new(
      ra_config::ConfigMode::Mock,
      "p".into(),
      "m".into(),
      Vec::new(),
      "s1".into(),
    );
    let mut terminal =
      ratatui_kit::ratatui::Terminal::new(TestBackend::new(40, 10))
        .expect("backend");
    let sb_x = 38; // 右边框内侧一列
    let cell = |terminal: &ratatui_kit::ratatui::Terminal<TestBackend>,
                y: u16|
     -> String {
      terminal
        .backend()
        .buffer()
        .cell((sb_x, y))
        .expect("cell in buffer")
        .symbol()
        .to_string()
    };

    // 内容不足一屏：滚动条列留白，不显示轨道或滑块
    state.chat.push(ChatBubbleBody::User("hi".into()));
    terminal
      .draw(|frame| DialogView.render(frame, frame.area(), &state))
      .expect("draw short");
    for y in 1..9 {
      assert_eq!(cell(&terminal, y), " ", "short content must not draw bar");
    }

    // 超一屏：粘底态滑块位于轨道下部
    for _ in 0..3 {
      state.chat.push(ChatBubbleBody::User("行".repeat(200)));
    }
    terminal
      .draw(|frame| DialogView.render(frame, frame.area(), &state))
      .expect("draw long");
    let thumbs =
      |terminal: &ratatui_kit::ratatui::Terminal<TestBackend>| -> Vec<u16> {
        (1..9).filter(|&y| cell(terminal, y) == "█").collect()
      };
    let bottom = thumbs(&terminal);
    assert!(!bottom.is_empty(), "bottom thumb missing");
    assert!(
      *bottom.first().expect("thumb") >= 4,
      "follow_end thumb should sit low: {bottom:?}"
    );
    assert!(bottom.contains(&8), "follow_end thumb should reach bottom");
    assert!(
      (1..9).any(|y| cell(&terminal, y) == "│"),
      "track segment missing"
    );

    // 上滚到顶：滑块移到轨道上部
    state.scroll.follow_end = false;
    state.scroll.offset = 0;
    terminal
      .draw(|frame| DialogView.render(frame, frame.area(), &state))
      .expect("draw top");
    let top = thumbs(&terminal);
    assert!(!top.is_empty(), "top thumb missing");
    assert!(
      *top.last().expect("thumb") <= 3,
      "top thumb should sit high: {top:?}"
    );
  }

  /// 滚动条几何与指针反算：单位统一为行，首尾精确对应 0 与 max_offset。
  #[test]
  fn scrollbar_geometry_and_seek_are_consistent() {
    let area = Rect::new(0, 0, 40, 10);
    assert!(scrollbar_geometry(area, 8, 0).is_none(), "short content");

    let top = scrollbar_geometry(area, 100, 0).expect("scrollable");
    assert_eq!(top.track, Rect::new(38, 1, 1, 8));
    assert_eq!(top.content_length, 93);
    assert_eq!(top.viewport_length, 8);
    assert_eq!(top.thumb_start, 0);
    assert_eq!(position_from_thumb_start(&top, 0), 0);

    let bottom = scrollbar_geometry(area, 100, 92).expect("bottom");
    assert_eq!(
      bottom.thumb_start + bottom.thumb_length,
      8,
      "bottom thumb must reach track end"
    );
    assert_eq!(position_from_thumb_start(&bottom, bottom.thumb_start), 92);
  }

  /// 悬停高亮：滑块与轨道的悬停样式与默认样式不同。
  #[test]
  fn scrollbar_hover_changes_colors() {
    use ratatui_kit::ratatui::backend::TestBackend;

    let mut state = AppState::new(
      ra_config::ConfigMode::Mock,
      "p".into(),
      "m".into(),
      Vec::new(),
      "s1".into(),
    );
    for _ in 0..3 {
      state.chat.push(ChatBubbleBody::User("行".repeat(200)));
    }
    let mut terminal =
      ratatui_kit::ratatui::Terminal::new(TestBackend::new(40, 10))
        .expect("backend");

    let colors =
      |terminal: &ratatui_kit::ratatui::Terminal<TestBackend>| -> Vec<Color> {
        (1..9)
          .map(|y| terminal.backend().buffer().cell((38, y)).expect("cell").fg)
          .collect()
      };
    let draw = |terminal: &mut ratatui_kit::ratatui::Terminal<TestBackend>,
                state: &AppState| {
      terminal
        .draw(|frame| DialogView.render(frame, frame.area(), state))
        .expect("draw");
    };

    draw(&mut terminal, &state);
    let default = colors(&terminal);
    assert!(default.contains(&Color::Gray));
    assert!(default.contains(&Color::DarkGray));

    state.scrollbar_hover = Some(ScrollbarHover::Thumb);
    draw(&mut terminal, &state);
    assert!(colors(&terminal).contains(&Color::White), "thumb highlight");

    state.scrollbar_hover = Some(ScrollbarHover::Track);
    draw(&mut terminal, &state);
    assert!(
      !colors(&terminal).contains(&Color::DarkGray),
      "track highlight"
    );
  }

  /// 选区高亮与文本提取按显示列切分，CJK 与 ASCII 混排不漂移。
  #[test]
  fn selection_highlight_and_text_use_display_columns() {
    let lines = vec![Line::from("你好ab"), Line::from("cd ef")];
    assert_eq!(
      selection_text(&lines, (0, 4, 1, 2)),
      "ab\ncd",
      "起点列 4 跳过「你好」，止列 2 取到第 1 行前两个字符"
    );
    let highlighted = highlight_line(lines[0].clone(), 0, (0, 0, 0, 3));
    assert_eq!(highlighted.spans.len(), 2, "应在显示列 4 处切分 Span");
    assert_eq!(highlighted.spans[0].content, "你好");
    assert_eq!(highlighted.spans[0].style.bg, Some(Color::White));
    assert_eq!(highlighted.spans[1].content, "ab");
    assert_eq!(highlighted.spans[1].style.bg, None);
  }
}
