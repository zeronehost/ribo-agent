//! 通用 Collapse 折叠面板：折叠态仅一行标题，展开态在其下渲染正文。
//!
//! `CollapsePanel` 与具体业务解耦：调用方提供标题前缀、摘要与展开区行，
//! 折行统一走 [`hard_wrap`]，因此渲染与 `bubble_line_count` 行数缓存、
//! 滚动偏移及文本选区严格同口径。
//!
//! 首版仅 `subagent` 工具结果接入（见 [`collapse_panel_for_bubble`]）；
//! 展开区保留 `session_key` 轨迹入口，后续可据此读取子会话完整轨迹。

use ratatui_kit::ratatui::style::{Color, Modifier, Style};
use ratatui_kit::ratatui::text::{Line, Span};

use crate::render_helpers::hard_wrap;
use crate::state::{ChatBubble, ChatBubbleBody};

/// 折叠面板展开区的一行（整行同色，折行口径与标题一致）。
#[derive(Clone, Debug)]
pub struct CollapseBodyLine {
  pub text: String,
  pub style: Style,
}

impl CollapseBodyLine {
  pub fn new(text: impl Into<String>, style: Style) -> Self {
    Self {
      text: text.into(),
      style,
    }
  }
}

/// 通用折叠面板。
#[derive(Clone, Debug)]
pub struct CollapsePanel {
  /// `true` 展开，`false` 折叠（仅标题行）。
  pub expanded: bool,
  /// 标题前缀（含工具标记，例如 `tool ✓ subagent › `）。
  pub title_prefix: String,
  /// 标题颜色（与工具结果状态一致）。
  pub title_color: Color,
  /// 标题摘要（折叠态一眼可见）。
  pub summary: String,
  /// 展开区正文。
  pub body: Vec<CollapseBodyLine>,
}

impl CollapsePanel {
  /// 标题行纯文本（`▾` 展开 / `▸` 折叠）。
  pub fn header_text(&self) -> String {
    format!(
      "{}{}{}",
      if self.expanded { "▾ " } else { "▸ " },
      self.title_prefix,
      self.summary
    )
  }

  /// 标题行在当前宽度下的视觉行数（命中检测用，窄屏折行也覆盖）。
  pub fn header_line_count(&self, width: u16) -> usize {
    hard_wrap(&self.header_text(), usize::from(width)).len()
  }

  /// 面板在当前宽度下的完整视觉行（标题 + 展开时正文）。
  pub fn lines(&self, width: u16) -> Vec<Line<'static>> {
    let w = usize::from(width);
    let mut out = Vec::new();
    let title_style = Style::default()
      .fg(self.title_color)
      .add_modifier(Modifier::BOLD);
    for row in hard_wrap(&self.header_text(), w) {
      out.push(Line::from(Span::styled(row, title_style)));
    }
    if self.expanded {
      for item in &self.body {
        for logical in item.text.split('\n') {
          for row in hard_wrap(logical, w) {
            out.push(Line::from(Span::styled(row, item.style)));
          }
        }
      }
    }
    out
  }
}

/// 对话区适配：带 `subagent` 元数据的工具结果气泡 → 通用折叠面板。
///
/// 渲染端 `DialogView::bubble_lines` 与估算端 `bubble_line_count` 均调用本函数，
/// 共享同一份视觉行真值。普通工具结果返回 `None`（维持原逐行展示）。
pub fn collapse_panel_for_bubble(
  bubble: &ChatBubble,
  expanded: bool,
) -> Option<CollapsePanel> {
  let ChatBubbleBody::ToolResult {
    tool,
    text,
    is_error,
    running,
    subagent: Some(meta),
    ..
  } = &bubble.body
  else {
    return None;
  };
  let (color, marker) = if *is_error {
    (Color::Red, "✗")
  } else if *running {
    (Color::Cyan, "…")
  } else {
    (Color::Yellow, "✓")
  };
  let status = meta.outcome.as_deref().unwrap_or(if *running {
    "运行中"
  } else {
    "已完成"
  });
  let task_hint = meta
    .task
    .as_deref()
    .map(|t| t.lines().next().unwrap_or("").trim())
    .filter(|t| !t.is_empty())
    .map(|t| {
      let chars: String = t.chars().take(36).collect();
      if t.chars().count() > 36 {
        format!("{chars}…")
      } else {
        chars
      }
    })
    .unwrap_or_else(|| "子代理".to_string());
  let summary = format!("{status} · {task_hint}");

  let mut body = Vec::new();
  if let Some(task) = &meta.task {
    body.push(CollapseBodyLine::new(
      format!("task › {task}"),
      Style::default().fg(Color::DarkGray),
    ));
  }
  body.push(CollapseBodyLine::new(
    format!("result › {text}"),
    if *is_error {
      Style::default().fg(Color::Red)
    } else {
      Style::default()
    },
  ));
  if let Some(outcome) = &meta.outcome {
    body.push(CollapseBodyLine::new(
      format!("outcome › {outcome}"),
      Style::default().fg(Color::DarkGray),
    ));
  }
  // 预留 session_key 轨迹入口：后续接选项 3 的完整子会话轨迹读取
  body.push(CollapseBodyLine::new(
    format!(
      "session › {}（轨迹入口，待接入）",
      meta.session_key.as_deref().unwrap_or("—")
    ),
    Style::default().fg(Color::DarkGray),
  ));

  Some(CollapsePanel {
    expanded,
    title_prefix: format!("tool {marker} {tool} › "),
    title_color: color,
    summary,
    body,
  })
}

#[cfg(test)]
mod tests {
  use crate::state::{ChatBubbleBody, SubagentMeta};

  use super::*;

  fn subagent_bubble(meta: SubagentMeta) -> ChatBubble {
    ChatBubble {
      id: 7,
      body: ChatBubbleBody::ToolResult {
        call_id: Some("c1".into()),
        tool: "subagent".into(),
        text: "子代理最终回复".into(),
        is_error: false,
        running: false,
        subagent: Some(meta),
      },
    }
  }

  // 场景：折叠态仅标题一行；展开态含 task/result/outcome/session_key。
  // 预期：两态行数与 lines().len() 严格一致，折叠态不泄露正文。
  #[test]
  fn collapse_panel_lines_and_header_count_agree() {
    let bubble = subagent_bubble(SubagentMeta {
      task: Some("查询项目结构".into()),
      outcome: Some("completed".into()),
      session_key: Some("default/sub/run_1/c1".into()),
    });
    let collapsed = collapse_panel_for_bubble(&bubble, false).expect("panel");
    assert_eq!(collapsed.lines(80).len(), 1);
    assert_eq!(collapsed.header_line_count(80), 1);
    let header = collapsed.lines(80)[0]
      .spans
      .iter()
      .map(|s| s.content.as_ref())
      .collect::<String>();
    assert!(header.starts_with("▸ tool ✓ subagent › "));
    assert!(header.contains("completed · 查询项目结构"));
    assert!(!header.contains("子代理最终回复"));

    let expanded = collapse_panel_for_bubble(&bubble, true).expect("panel");
    let rows = expanded.lines(80);
    assert_eq!(rows.len(), expanded.header_line_count(80) + 4);
    let text = rows
      .iter()
      .flat_map(|r| r.spans.iter())
      .map(|s| s.content.as_ref())
      .collect::<Vec<_>>()
      .join("");
    assert!(text.contains("task › 查询项目结构"));
    assert!(text.contains("result › 子代理最终回复"));
    assert!(text.contains("outcome › completed"));
    assert!(
      text.contains("session › default/sub/run_1/c1（轨迹入口，待接入）")
    );
    assert!(rows[0].spans[0].content.starts_with('▾'));
  }

  // 场景：窄屏标题折行时，标题命中行数与视觉行数仍一致。
  #[test]
  fn header_line_count_follows_wrap() {
    let bubble = subagent_bubble(SubagentMeta {
      task: Some("这是一个很长的子代理任务描述用来测试窄屏折行".into()),
      outcome: Some("completed".into()),
      session_key: None,
    });
    let panel = collapse_panel_for_bubble(&bubble, false).expect("panel");
    assert_eq!(panel.header_line_count(24), panel.lines(24).len());
    assert!(panel.header_line_count(24) > 1);
  }
}
