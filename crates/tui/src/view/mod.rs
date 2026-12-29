//! 视图层：`View` trait（即时模式、无状态渲染）与五区根布局。
//!
//! 审批弹框已改由组件树的 `Modal` 基础弹层绘制（见 `crate::component::ApprovalModal`），
//! 本模块仅提供其卡片正文与几何/滚动窗口口径。
//!

pub mod dialog;
pub mod help_overlay;
pub mod input;
pub mod loading;
pub mod sidebar;

use ratatui_kit::ratatui::Frame;
use ratatui_kit::ratatui::layout::{Constraint, Rect};

use crate::state::AppState;

/// 组件视图：每帧由布局分配区域后调用，从 `AppState` 只读绘制
///（可变状态全部收敛在 AppState，组件不持有）。
///
/// 例外：`InputView` 经 `Mutex<TextArea>` 获取内部可变借用渲染。
pub trait View {
  /// 在指定区域绘制自身当前状态。
  fn render(&self, frame: &mut Frame, area: Rect, state: &AppState);
  /// 垂直切分约束（占比 / 固定高度）。
  fn constraints(&self) -> Constraint;
}

/// 根布局：左侧状态面板 + 右侧「对话 / loading / 输入」三区
///（工具调用已内联到对话气泡流；帮助浮层按全屏叠加，审批弹框由组件树 Modal 绘制）。
///
/// 窄终端（< 60 列）自动隐藏侧栏，退化为纯纵向布局——状态信息仍可
/// 由 `/status` 浮层查看。
pub struct RootLayout {
  /// 左侧状态面板。
  pub sidebar: sidebar::SidebarView,
  /// 对话区（含粘底滚动 + Markdown 高亮 + 内联工具调用气泡）。
  pub dialog: dialog::DialogView,
  /// 对话区底部固定 loading 行。
  pub loading: loading::LoadingView,
  /// 输入编辑器。
  pub input: input::InputView,
  /// 帮助浮层。
  pub help: help_overlay::HelpOverlayView,
}

impl RootLayout {
  /// 构造默认布局。
  pub fn new() -> Self {
    Self {
      sidebar: sidebar::SidebarView,
      dialog: dialog::DialogView,
      loading: loading::LoadingView,
      input: input::InputView,
      help: help_overlay::HelpOverlayView,
    }
  }

  /// 对话区**文本**有效宽度：终端宽减侧栏宽，再减 Block 边框 2 列与滚动条 1 列。
  ///
  /// 必须与 `DialogView` 中 `Paragraph` 的 `text_area.width` 一致——
  /// `bubble_line_count` 的行数缓存与 offset 均按此宽度计算，否则折行行数
  /// 与实际渲染不符 → 内容显示不全、滚动偏移错位。
  pub fn dialog_width(terminal_width: u16) -> u16 {
    let show_sidebar = Self::sidebar_visible(terminal_width);
    let sidebar_w = if show_sidebar {
      sidebar::SIDEBAR_WIDTH.min(terminal_width / 3).max(24)
    } else {
      0
    };
    terminal_width
      .saturating_sub(sidebar_w)
      .saturating_sub(2) // Block 左右边框
      .saturating_sub(1) // 滚动条轨道
      .max(4)
  }

  /// 侧栏是否显示（与 `dialog_width` 同一判定，供渲染复用）。
  pub fn sidebar_visible(terminal_width: u16) -> bool {
    terminal_width >= 60
  }

  /// 对话区屏幕区域（渲染与鼠标命中检测共用同一布局）。
  pub fn dialog_area(&self, area: Rect, state: &AppState) -> Rect {
    self.split_layout(area, state).1
  }

  /// 输入区屏幕区域（渲染与鼠标命中检测共用同一布局）。
  pub fn input_area(&self, area: Rect, state: &AppState) -> Rect {
    self.split_layout(area, state).3
  }

  /// 动态布局切分：返回 (侧栏, 对话区, loading, 输入区)，侧栏隐藏时为 None。
  ///
  /// 输入区高度按**折行后的视觉行数**动态（封顶 MAX_INPUT_ROWS）：
  /// 与 InputView 渲染共用 wrapped_lines 口径。宽度取输入区实际内宽
  /// （列宽 - 侧栏 - 边框左右各 1），保证行数估算与折行渲染不漂移。
  fn split_layout(
    &self,
    area: Rect,
    state: &AppState,
  ) -> (Option<Rect>, Rect, Rect, Rect) {
    let show_sidebar = Self::sidebar_visible(area.width);
    let sidebar_w = if show_sidebar {
      sidebar::SIDEBAR_WIDTH.min(area.width / 3).max(24)
    } else {
      0
    };
    let input_width = area.width.saturating_sub(sidebar_w).saturating_sub(2);
    let editor_rows = input::visual_rows(state, input_width) as u16;
    let input_rows = (editor_rows + 1).min(input::MAX_INPUT_ROWS as u16) + 2;
    let columns = ratatui_kit::ratatui::layout::Layout::horizontal([
      Constraint::Length(sidebar_w),
      Constraint::Min(0),
    ])
    .split(area);
    let rows = ratatui_kit::ratatui::layout::Layout::vertical([
      self.dialog.constraints(),
      self.loading.constraints(),
      Constraint::Length(input_rows),
    ])
    .split(columns[1]);
    (
      show_sidebar.then_some(columns[0]),
      rows[0],
      rows[1],
      rows[2],
    )
  }

  /// 兼容测试门面的渲染入口（绘制滚动条）。
  pub fn render(&self, frame: &mut Frame, state: &AppState) {
    self.render_with_scrollbar(frame, state, true);
  }

  /// 渲染一帧（动态约束 → 布局切分 → 逐区绘制 → 浮层叠加）。
  ///
  /// 输入区高度按编辑器行数动态（封顶 [`input::MAX_INPUT_ROWS`]）——
  /// `View::constraints` 签名不含状态，动态约束由根布局就地计算。
  /// 逐区绘制一帧；`draw_scrollbar = false` 时把滚动条交给框架组件。
  pub fn render_with_scrollbar(
    &self,
    frame: &mut Frame,
    state: &AppState,
    draw_scrollbar: bool,
  ) {
    // 窄屏（< 60 列）隐藏侧栏：状态信息仍可由 /status 浮层查看
    let area = frame.area();
    let (sidebar_area, dialog_area, loading_area, input_area) =
      self.split_layout(area, state);
    if let Some(area) = sidebar_area {
      self.sidebar.render(frame, area, state);
    }
    self.dialog.render_with_scrollbar(
      frame,
      dialog_area,
      state,
      draw_scrollbar,
    );
    self.loading.render(frame, loading_area, state);
    self.input.render(frame, input_area, state);
    if state.help_open {
      self.help.render(frame, area, state);
    }
    if let Some(text) = &state.overlay_text {
      render_text_overlay(frame, area, "提示", text, state.overlay_scroll);
    }
    // 审批 / 提问弹框置顶绘制：与通用浮层同一行窗口口径，模态接管期间
    // 按键由 `approval::handle_approval_key` 独占。
    if let Some(req) = &state.pending_approval
      && (req.question.is_some() || !state.approval_editing)
    {
      let editor_text = if state.question_editing {
        crate::view::input::editor_text(state)
      } else {
        String::new()
      };
      let (width, height, visible) = interaction_card_layout(
        req,
        area.width,
        area.height,
        state.overlay_scroll,
        state.question_editing,
        &editor_text,
      );
      let title = if req.question.is_some() {
        "人工参与"
      } else {
        "待审批"
      };
      render_card_popup(frame, area, title, width, height, &visible);
    }
  }
}

/// 按已计算好的几何绘制居中弹窗（Clear 清底 + 边框 + 预折行正文）。
fn render_card_popup(
  frame: &mut Frame,
  area: Rect,
  title: &str,
  width: u16,
  height: u16,
  visible: &str,
) {
  use ratatui_kit::ratatui::widgets::{Block, Clear, Paragraph};
  let width = width.min(area.width);
  let height = height.min(area.height);
  let x = area.x + area.width.saturating_sub(width) / 2;
  let y = area.y + area.height.saturating_sub(height) / 2;
  let popup = Rect::new(x, y, width, height);
  frame.render_widget(Clear, popup);
  let block = Block::bordered().title(title);
  let inner = block.inner(popup);
  frame.render_widget(block, popup);
  frame.render_widget(Paragraph::new(visible), inner);
}

/// 审批卡片正文（委托纯函数 [`crate::event_reducer::approval_card`]）。
fn approval_card(req: &ra_tools::approval::ApprovalRequest) -> String {
  crate::event_reducer::approval_card(req)
}

/// 人类参与提问卡片正文：问题 + 选项（强制含自定义项）或自由输入提示。
///
/// `question_editing` 为真时在卡片内展示当前编辑文本与光标，保证整个
/// 提问与自定义输入都在同一个 Modal 中完成。
pub(crate) fn question_card(
  question: &ra_tools::approval::HumanQuestion,
  question_editing: bool,
  editor_text: &str,
) -> String {
  let mut text = format!("❓ 需要你的决定\n问题：{}\n", question.question);
  let options = question.display_options();
  if !options.is_empty() {
    text.push_str("\n候选选项：\n");
    for (index, option) in options.iter().enumerate() {
      text.push_str(&format!("  {}. {option}\n", index + 1));
    }
    let count = options.len();
    let keys = if count > 9 {
      "[1-9] / [0] 选择（0 = 第 10 项）"
    } else {
      "[1-9] 选择"
    };
    if question_editing {
      text.push_str(&format!(
        "\n自定义输入：{editor_text}▌\n\n[Enter] 提交  [Esc] 返回选项"
      ));
    } else {
      text.push_str(&format!(
        "\n{keys}  [c] 自定义输入\n（↑↓ / PgUp / PgDn 滚动；挂起期间回合等待）"
      ));
    }
  } else {
    text.push_str(&format!(
      "\n请输入你的回答：\n{editor_text}▌\n\n[Enter] 提交回答（挂起期间回合等待）"
    ));
  }
  text
}

/// 交互弹窗卡片正文：风险审批与人类参与提问共用入口。
pub(crate) fn interaction_card(
  req: &ra_tools::approval::ApprovalRequest,
  question_editing: bool,
  editor_text: &str,
) -> String {
  match &req.question {
    Some(question) => question_card(question, question_editing, editor_text),
    None => approval_card(req),
  }
}

/// 交互弹窗几何与可见正文窗口，供 `Modal` 基础弹层与测试共用。
///
/// 弹窗宽度封顶 72 列，高度 = 预折行内容行数 + 上下边框并封顶终端高度；
/// 按 `scroll` 取可视窗口，与 `App::on_key` / `on_mouse_scroll` 的偏移口径一致。
pub(crate) fn interaction_card_layout(
  req: &ra_tools::approval::ApprovalRequest,
  terminal_width: u16,
  terminal_height: u16,
  scroll: u16,
  question_editing: bool,
  editor_text: &str,
) -> (u16, u16, String) {
  card_layout(
    &interaction_card(req, question_editing, editor_text),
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
  let popup_width = terminal_width.min(72);
  let inner_width = usize::from(popup_width.saturating_sub(2).max(1));
  let rows = crate::render_helpers::wrapped_text_rows(card, inner_width);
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

impl Default for RootLayout {
  fn default() -> Self {
    Self::new()
  }
}

/// 通用浮层渲染：`Clear` 清底 + 边框块展示文本行（`/sessions` / 审批卡片）。
///
/// 文本先按浮层内宽**预折行**（与高度估算共用 `wrapped_text_rows`），
/// 再按 `scroll` 偏移取可视窗口——不再启用 Paragraph 的 `Wrap`：
/// 长内容（如参数 JSON 或改参建议）超出终端高度时可上下滚动查看，
/// 行数与偏移口径严格一致，不会裁掉尾部。
pub fn render_text_overlay(
  frame: &mut Frame,
  area: Rect,
  title: &str,
  text: &str,
  scroll: u16,
) {
  use ratatui_kit::ratatui::widgets::{Clear, Paragraph};
  let block = ratatui_kit::ratatui::widgets::Block::bordered().title(title);
  let popup_width = area.width.min(72);
  let inner_width = usize::from(popup_width.saturating_sub(2).max(1));
  let rows = crate::render_helpers::wrapped_text_rows(text, inner_width);
  // 高度 = 内容行数 + 上下边框，封顶到终端高度
  let max_inner = usize::from(area.height.saturating_sub(2));
  let height = (rows.len().min(max_inner) + 2).min(usize::from(area.height));
  let inner_height = height.saturating_sub(2);
  let max_scroll = rows.len().saturating_sub(inner_height);
  let offset = usize::from(scroll).min(max_scroll);
  let visible: Vec<String> = rows
    .iter()
    .skip(offset)
    .take(inner_height)
    .cloned()
    .collect();
  let popup = ratatui_kit::ratatui::layout::Layout::vertical([
    Constraint::Fill(1),
    Constraint::Length(height as u16),
    Constraint::Fill(1),
  ])
  .split(area);
  let popup_area = ratatui_kit::ratatui::layout::Layout::horizontal([
    Constraint::Fill(1),
    Constraint::Length(popup_width),
    Constraint::Fill(1),
  ])
  .split(popup[1])[1];
  frame.render_widget(Clear, popup_area);
  frame
    .render_widget(Paragraph::new(visible.join("\n")).block(block), popup_area);
}

#[cfg(test)]
mod tests {
  use super::*;

  fn sample_request(args_display: &str) -> ra_tools::approval::ApprovalRequest {
    ra_tools::approval::ApprovalRequest {
      request_id: "req-geom".into(),
      session_key: "default".into(),
      run_id: None,
      tool: "fs.write".into(),
      call_id: "c1".into(),
      args_display: args_display.into(),
      suggested_edit: None,
      reason: "需要人工确认".into(),
      question: None,
    }
  }

  fn layout(
    req: &ra_tools::approval::ApprovalRequest,
    w: u16,
    h: u16,
    scroll: u16,
  ) -> (u16, u16, String) {
    interaction_card_layout(req, w, h, scroll, false, "")
  }

  #[test]
  fn approval_card_layout_clamps_width_height_and_scroll() {
    let long = (1..=40)
      .map(|i| format!("PARAM-LINE-{i:02}"))
      .collect::<Vec<_>>()
      .join("\n");
    let req = sample_request(&long);

    let (width, height, visible) = layout(&req, 100, 12, 0);
    assert_eq!(width, 72, "弹窗宽度封顶 72");
    assert_eq!(height, 12, "弹窗高度封顶终端高度");
    assert!(visible.contains("req-geom"), "首屏应含卡片头部");
    assert!(!visible.contains("PARAM-LINE-39"), "尾部应在首屏之外");
    assert!(visible.lines().count() <= usize::from(height - 2));

    // 越界滚动 clamp 到底部，尾部可见
    let (_, _, tail) = layout(&req, 100, 12, u16::MAX);
    assert!(tail.contains("PARAM-LINE-39"));

    // 窄屏按终端宽度收缩，高度封顶终端高度
    let (narrow_w, narrow_h, _) = layout(&req, 10, 6, 0);
    assert_eq!(narrow_w, 10);
    assert_eq!(narrow_h, 6);
  }

  #[test]
  fn question_card_always_shows_custom_entry_and_editing_text() {
    let q = ra_tools::approval::HumanQuestion {
      question: "选哪种实现？".into(),
      options: vec!["方案 A".into(), "自定义".into(), "方案 B".into()],
    };
    let card = question_card(&q, false, "");
    assert!(card.contains("问题：选哪种实现？"));
    assert!(card.contains("1. 方案 A"));
    assert!(card.contains("2. 方案 B"));
    assert!(
      card.contains(&format!("3. {}", ra_tools::approval::CUSTOM_OPTION))
    );
    assert!(!card.contains("自定义\n"), "模型自带自定义项应去重");

    let editing = question_card(&q, true, "保留旧接口");
    assert!(editing.contains("自定义输入：保留旧接口▌"));
    assert!(editing.contains("[Enter] 提交"));

    let free = question_card(
      &ra_tools::approval::HumanQuestion {
        question: "偏好？".into(),
        options: vec![],
      },
      true,
      "",
    );
    assert!(free.contains("请输入你的回答：\n▌"));
  }
}
