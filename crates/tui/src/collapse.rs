//! 通用 Collapse 折叠面板：折叠态仅一行标题，展开态在其下渲染正文。
//!
//! `CollapsePanel` 与具体业务解耦：调用方提供标题前缀、摘要与展开区行，
//! 折行统一走 [`hard_wrap`]，因此渲染与 `bubble_line_count` 行数缓存、
//! 滚动偏移及文本选区严格同口径。
//!
//! 首版仅 `subagent` 工具结果接入（见 [`collapse_panel_for_bubble`]）；
//! 展开态可按 `session_key` 内联展示子会话的只读轨迹。

use std::collections::HashMap;

use ratatui_kit::ratatui::style::{Color, Modifier, Style};
use ratatui_kit::ratatui::text::{Line, Span};

use crate::render_helpers::hard_wrap;
use crate::state::{ChatBubble, ChatBubbleBody, TranscriptLoadState};

/// 加载中 / 读取失败提示行的可选标签（供标签化视觉行推导）。
pub const SESSION_LOADING_TAG: &str = "session_loading";
pub const SESSION_ERROR_TAG: &str = "session_error";

/// 折叠面板展开区的一行（整行同色，折行口径与标题一致）。
#[derive(Clone, Debug)]
pub struct CollapseBodyLine {
  pub text: String,
  pub style: Style,
  /// 可选命中标签；窄屏折行时标签覆盖全部衍生视觉行。
  pub tag: Option<&'static str>,
}

impl CollapseBodyLine {
  pub fn new(text: impl Into<String>, style: Style) -> Self {
    Self {
      text: text.into(),
      style,
      tag: None,
    }
  }

  pub fn with_tag(
    text: impl Into<String>,
    style: Style,
    tag: &'static str,
  ) -> Self {
    Self {
      text: text.into(),
      style,
      tag: Some(tag),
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
    self.lines_with_tags(width).0
  }

  /// 与 [`Self::lines`] 同源产出视觉行及标签行区间 `(起始下标, 行数, tag)`。
  ///
  /// 行数缓存、渲染与点击命中均取自此函数，窄屏折行不产生偏移漂移。
  pub fn lines_with_tags(
    &self,
    width: u16,
  ) -> (Vec<Line<'static>>, Vec<(usize, usize, &'static str)>) {
    let w = usize::from(width);
    let mut out = Vec::new();
    let mut tags = Vec::new();
    let title_style = Style::default()
      .fg(self.title_color)
      .add_modifier(Modifier::BOLD);
    for row in hard_wrap(&self.header_text(), w) {
      out.push(Line::from(Span::styled(row, title_style)));
    }
    if self.expanded {
      for item in &self.body {
        let start = out.len();
        for logical in item.text.split('\n') {
          for row in hard_wrap(logical, w) {
            out.push(Line::from(Span::styled(row, item.style)));
          }
        }
        if let Some(tag) = item.tag
          && out.len() > start
        {
          tags.push((start, out.len() - start, tag));
        }
      }
    }
    (out, tags)
  }
}

/// 与单个折叠气泡关联的子会话轨迹上下文（渲染与估算共用）。
#[derive(Clone, Copy, Debug, Default)]
pub struct CollapseSessionState<'a> {
  /// 已加载并正在面板内显示的只读轨迹文本。
  pub transcript: Option<&'a str>,
  /// 按 `session_key` 查得的加载状态（键不存在为 `None`）。
  pub load_state: Option<&'a TranscriptLoadState>,
}

/// 从 `AppState` 的字段构造单个气泡的轨迹上下文（可与命中表重建拆分借用）。
/// 轨迹不再单独折叠：展开态只要有缓存就展示，不再按气泡 id 判断是否显示。
pub fn collapse_session_state<'a>(
  bubble: &ChatBubble,
  expanded: bool,
  transcripts: &'a HashMap<String, TranscriptLoadState>,
) -> CollapseSessionState<'a> {
  let ChatBubbleBody::ToolResult {
    subagent: Some(meta),
    ..
  } = &bubble.body
  else {
    return CollapseSessionState::default();
  };
  if !expanded {
    return CollapseSessionState::default();
  }
  let Some(key) = meta.session_key.as_deref() else {
    return CollapseSessionState::default();
  };
  let load_state = transcripts.get(key);
  let transcript = match load_state {
    Some(TranscriptLoadState::Ready(text)) => Some(text.as_str()),
    _ => None,
  };
  CollapseSessionState {
    transcript,
    load_state,
  }
}

/// 对话区适配：带 `subagent` 元数据的工具结果气泡 → 通用折叠面板。
///
/// 渲染端 `DialogView::bubble_lines` 与估算端 `bubble_line_count` 均调用本函数，
/// 共享同一份视觉行真值。普通工具结果返回 `None`（维持原逐行展示）。
pub fn collapse_panel_for_bubble(
  bubble: &ChatBubble,
  expanded: bool,
  session: CollapseSessionState<'_>,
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

  // 展开区顺序：标题（task ›）→ 子agent会话内容 → result › → outcome。
  // 轨迹不单独折叠：展开即展示已缓存内容，不展示 session key。
  let mut body = Vec::new();
  let title_text = meta.task.as_deref().unwrap_or("子代理");
  body.push(CollapseBodyLine::new(
    format!("task › {title_text}"),
    Style::default().fg(Color::DarkGray),
  ));
  // 子agent会话内容：与面板共用折行、行数缓存与文本选区
  if let Some(transcript) = session.transcript {
    body.push(CollapseBodyLine::new(
      transcript,
      Style::default().fg(Color::DarkGray),
    ));
  } else {
    match session.load_state {
      Some(TranscriptLoadState::Loading) => {
        body.push(CollapseBodyLine::with_tag(
          "加载子会话轨迹…",
          Style::default().fg(Color::DarkGray),
          SESSION_LOADING_TAG,
        ))
      }
      Some(TranscriptLoadState::Error(message)) => {
        body.push(CollapseBodyLine::with_tag(
          format!("轨迹读取失败：{message}"),
          Style::default().fg(Color::Red),
          SESSION_ERROR_TAG,
        ));
      }
      _ => {}
    }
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

  fn meta() -> SubagentMeta {
    SubagentMeta {
      task: Some("查询项目结构".into()),
      outcome: Some("completed".into()),
      session_key: Some("default/sub/run_1/c1".into()),
    }
  }

  // 场景：折叠态仅标题一行；展开态按 标题(task) / result / outcome 顺序，不含 session 行。
  // 预期：两态行数与 lines().len() 严格一致，折叠态不泄露正文。
  #[test]
  fn collapse_panel_lines_and_header_count_agree() {
    let bubble = subagent_bubble(meta());
    let collapsed = collapse_panel_for_bubble(
      &bubble,
      false,
      CollapseSessionState::default(),
    )
    .expect("panel");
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

    let expanded =
      collapse_panel_for_bubble(&bubble, true, CollapseSessionState::default())
        .expect("panel");
    let rows = expanded.lines(80);
    assert_eq!(rows.len(), expanded.header_line_count(80) + 3);
    let row_text = |row: &Line<'static>| {
      row
        .spans
        .iter()
        .map(|s| s.content.as_ref())
        .collect::<String>()
    };
    assert!(rows[0].spans[0].content.starts_with('▾'));
    assert_eq!(row_text(&rows[1]), "task › 查询项目结构");
    assert_eq!(row_text(&rows[2]), "result › 子代理最终回复");
    assert_eq!(row_text(&rows[3]), "outcome › completed");
    assert!(!rows.iter().any(|r| row_text(r).contains("session ›")));
  }

  // 场景：窄屏标题折行时，标题命中行数与视觉行数仍一致。
  #[test]
  fn header_line_count_follows_wrap() {
    let bubble = subagent_bubble(SubagentMeta {
      task: Some("这是一个很长的子代理任务描述用来测试窄屏折行".into()),
      outcome: Some("completed".into()),
      session_key: None,
    });
    let panel = collapse_panel_for_bubble(
      &bubble,
      false,
      CollapseSessionState::default(),
    )
    .expect("panel");
    assert_eq!(panel.header_line_count(24), panel.lines(24).len());
    assert!(panel.header_line_count(24) > 1);
  }

  // 场景：轨迹正文内联后，窄屏折行与标签区间同源，顺序为标题 → 轨迹 → result → outcome。
  #[test]
  fn lines_with_tags_cover_wrapped_session_and_transcript() {
    let bubble = subagent_bubble(meta());
    let transcripts = HashMap::from([(
      "default/sub/run_1/c1".into(),
      TranscriptLoadState::Ready("you › 子任务\n\nassistant › 回复".into()),
    )]);
    let session = collapse_session_state(&bubble, true, &transcripts);
    let panel =
      collapse_panel_for_bubble(&bubble, true, session).expect("panel");
    let (rows, tags) = panel.lines_with_tags(24);
    assert_eq!(rows.len(), panel.lines(24).len());
    assert!(tags.is_empty(), "Ready 态无加载/失败标签");
    let flat = rows
      .iter()
      .flat_map(|r| r.spans.iter())
      .map(|s| s.content.as_ref())
      .collect::<Vec<_>>()
      .join("");
    assert!(flat.contains("you › 子任务"));
    assert!(flat.contains("assistant › 回复"));
    assert!(!flat.contains("session ›"));
    let pos = |needle: &str| flat.find(needle).expect("content should exist");
    assert!(pos("task ›") < pos("you › 子任务"));
    assert!(pos("assistant › 回复") < pos("result ›"));
    assert!(pos("result ›") < pos("outcome ›"));

    // Loading / Error 提示行同样带标签并按相同位置输出
    for (state, expected_tag, expected_text) in [
      (
        TranscriptLoadState::Loading,
        SESSION_LOADING_TAG,
        "加载子会话轨迹…",
      ),
      (
        TranscriptLoadState::Error("boom".into()),
        SESSION_ERROR_TAG,
        "轨迹读取失败：boom",
      ),
    ] {
      let transcripts = HashMap::from([("default/sub/run_1/c1".into(), state)]);
      let session = collapse_session_state(&bubble, true, &transcripts);
      let panel =
        collapse_panel_for_bubble(&bubble, true, session).expect("panel");
      let (rows, tags) = panel.lines_with_tags(24);
      assert_eq!(tags.len(), 1);
      assert_eq!(tags[0].2, expected_tag);
      let tagged = rows[tags[0].0..tags[0].0 + tags[0].1]
        .iter()
        .flat_map(|r| r.spans.iter())
        .map(|s| s.content.as_ref())
        .collect::<String>();
      assert!(tagged.contains(expected_text));
    }
  }
}
