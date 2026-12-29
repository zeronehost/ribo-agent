//! 通用 Collapse 折叠面板：折叠态仅一行标题，展开态在其下渲染正文。
//!
//! `CollapsePanel` 与具体业务解耦：调用方提供标题前缀、摘要与展开区行，
//! 折行统一走 [`hard_wrap`]，因此渲染与 `bubble_line_count` 行数缓存、
//! 滚动偏移及文本选区严格同口径。
//!
//! 工具结果（含 `subagent` 轨迹内联）与助手推理过程（`Thinking`）
//! 均通过 [`collapse_panel_for_bubble`] 接入；展开态可按 `session_key`
//! 内联展示子会话的只读轨迹。

use std::collections::HashMap;

use ratatui_kit::ratatui::style::{Color, Modifier, Style};
use ratatui_kit::ratatui::text::{Line, Span};

use crate::render_helpers::{ensure_closed_fence, hard_wrap};
use crate::state::{
  ChatBubble, ChatBubbleBody, ToolLinesSeed, TranscriptLoadState,
};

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

/// 文件读写工具名：展开态仅展示行数，不展示具体文件内容。
pub const FILE_LINE_TOOLS: &[&str] = &["read", "write", "edit"];

/// 是否为需要行数脱敏的文件读写工具。
pub fn is_file_lines_tool(tool: &str) -> bool {
  FILE_LINE_TOOLS.contains(&tool)
}

/// 从工具调用参数中提取行数种子；只保留计数，绝不保存文件内容。
pub fn tool_lines_seed(
  tool: &str,
  args: Option<&serde_json::Value>,
) -> Option<ToolLinesSeed> {
  match tool {
    "write" => args?
      .get("content")
      .and_then(serde_json::Value::as_str)
      .map(|content| ToolLinesSeed::Write(content.lines().count())),
    "edit" => {
      let old = args?.get("old").and_then(serde_json::Value::as_str)?;
      let new = args?.get("new").and_then(serde_json::Value::as_str)?;
      Some(ToolLinesSeed::Edit(changed_lines_between(old, new)))
    }
    _ => None,
  }
}

/// 从行数种子与结果元数据生成文件读写行数摘要；绝不返回文件内容。
///
/// - `read`：优先 `details.showing_lines` / `details.total_lines`，缺省时
///   从续读提示或结果文本行数兜底；
/// - `write`：取 `ToolLinesSeed::Write` 的写入行数；
/// - `edit`：取 `ToolLinesSeed::Edit` 的单次变更行数，乘以结果中的替换处数。
pub fn file_lines_summary(
  tool: &str,
  seed: Option<ToolLinesSeed>,
  details: Option<&serde_json::Value>,
  result_text: &str,
) -> Option<String> {
  match tool {
    "read" => read_lines_summary(details, result_text),
    "write" => match seed {
      Some(ToolLinesSeed::Write(lines)) => Some(format!("写入 {lines} 行")),
      _ => None,
    },
    "edit" => {
      let Some(ToolLinesSeed::Edit(per)) = seed else {
        return None;
      };
      let occurrences = parse_replaced_occurrences(result_text).unwrap_or(1);
      Some(format!("修改 {} 行（{occurrences} 处）", per * occurrences))
    }
    _ => None,
  }
}

fn read_lines_summary(
  details: Option<&serde_json::Value>,
  result_text: &str,
) -> Option<String> {
  if let Some((start, end, total)) = details.and_then(|d| {
    let window = d.get("showing_lines")?.as_array()?;
    let start = window.first()?.as_u64()? as usize;
    let end = window.get(1)?.as_u64()? as usize;
    let total = d.get("total_lines")?.as_u64()? as usize;
    Some((start, end, total))
  }) {
    let lines = end.saturating_sub(start) + 1;
    return Some(if start == 1 && end == total {
      format!("读取 {lines} 行（共 {total} 行）")
    } else {
      format!("读取 {lines} 行（共 {total} 行，第 {start}-{end} 行）")
    });
  }
  if let Some((start, end, total)) = parse_showing_hint(result_text) {
    let lines = end.saturating_sub(start) + 1;
    return Some(format!(
      "读取 {lines} 行（共 {total} 行，第 {start}-{end} 行）"
    ));
  }
  let cut = result_text
    .find("\n[Showing lines ")
    .unwrap_or(result_text.len());
  Some(format!("读取 {} 行", result_text[..cut].lines().count()))
}

/// 解析 read 续读提示 `[Showing lines X-Y of Z. Use offset=... to continue.]`。
fn parse_showing_hint(text: &str) -> Option<(usize, usize, usize)> {
  const MARKER: &str = "[Showing lines ";
  let rest = text.get(text.find(MARKER)? + MARKER.len()..)?;
  let (range, tail) = rest.split_once(" of ")?;
  let (start, end) = range.split_once('-')?;
  let total = tail.split('.').next()?;
  Some((start.parse().ok()?, end.parse().ok()?, total.parse().ok()?))
}

/// 行级差异：去掉共同前后缀后，按替换区间较大一侧计单次替换的变更行数。
fn changed_lines_between(old: &str, new: &str) -> usize {
  let old_lines: Vec<&str> = old.lines().collect();
  let new_lines: Vec<&str> = new.lines().collect();
  let prefix = old_lines
    .iter()
    .zip(&new_lines)
    .take_while(|(left, right)| left == right)
    .count();
  let suffix = old_lines[prefix..]
    .iter()
    .rev()
    .zip(new_lines[prefix..].iter().rev())
    .take_while(|(left, right)| left == right)
    .count();
  let old_mid = old_lines.len() - prefix - suffix;
  let new_mid = new_lines.len() - prefix - suffix;
  old_mid.max(new_mid)
}

/// 解析 edit 结果 `Replaced N occurrence(s) in ...`。
fn parse_replaced_occurrences(text: &str) -> Option<usize> {
  const MARKER: &str = "Replaced ";
  let rest = text.get(text.find(MARKER)? + MARKER.len()..)?;
  let count = rest.split_once(" occurrence")?.0;
  count.parse().ok()
}

/// 对话区适配：推理过程与工具结果气泡 → 通用折叠面板。
///
/// 推理过程（`Thinking`）开始时展开跟随、完成时自动折叠；工具调用默认
/// 折叠、仅显示工具名与状态，点击展开后显示调用结果。文件读写工具
/// （`read` / `write` / `edit`）展开后仅显示行数摘要，不显示文件内容。
/// 渲染端 `DialogView::bubble_lines` 与估算端 `bubble_line_count`
/// 均调用本函数，共享同一份视觉行真值。
pub fn collapse_panel_for_bubble(
  bubble: &ChatBubble,
  expanded: bool,
  session: CollapseSessionState<'_>,
) -> Option<CollapsePanel> {
  if let ChatBubbleBody::Thinking { text, running } = &bubble.body {
    return Some(thinking_panel(expanded, text, *running));
  }
  let ChatBubbleBody::ToolResult {
    tool,
    text,
    is_error,
    running,
    subagent,
    lines_summary,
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
  if let Some(meta) = subagent {
    return Some(subagent_panel(
      expanded, tool, text, *is_error, *running, color, marker, meta, session,
    ));
  }
  let status = if *is_error {
    "失败"
  } else if *running {
    "运行中"
  } else {
    "已完成"
  };
  // `plan` 工具展开态用彩色列表展示目标与带状态步骤；失败时仍展示错误描述
  if !*is_error
    && tool == ra_agent::planning::PLAN_TOOL_NAME
    && let Some(plan) = crate::plan::parse_plan_markdown(text)
  {
    return Some(plan_panel(expanded, color, marker, status, &plan));
  }
  let body_style = if *is_error {
    Style::default().fg(Color::Red)
  } else {
    Style::default()
  };
  // 文件读写工具只展示行数摘要；失败时展示错误描述（不含文件内容）
  let result_line = if is_file_lines_tool(tool) && !*is_error {
    lines_summary.clone().unwrap_or_else(|| {
      match tool.as_str() {
        "read" => "读取结果已隐藏（无行数信息）",
        "write" => "写入结果已隐藏（无行数信息）",
        _ => "修改结果已隐藏（无行数信息）",
      }
      .to_string()
    })
  } else {
    text.clone()
  };
  Some(CollapsePanel {
    expanded,
    title_prefix: format!("tool {marker} {tool} › "),
    title_color: color,
    summary: status.to_string(),
    body: vec![CollapseBodyLine::new(
      format!("result › {result_line}"),
      body_style,
    )],
  })
}

/// 计划步骤折叠面板：折叠态仅工具名与状态，展开态为目标 + 彩色步骤列表。
fn plan_panel(
  expanded: bool,
  color: Color,
  marker: &str,
  status: &str,
  plan: &crate::plan::PlanSnapshot,
) -> CollapsePanel {
  let mut body = Vec::new();
  if !plan.goal.is_empty() {
    body.push(CollapseBodyLine::new(
      format!("goal › {}", plan.goal),
      Style::default().fg(Color::DarkGray),
    ));
  }
  for (index, step) in plan.steps.iter().enumerate() {
    body.push(CollapseBodyLine::new(
      crate::plan::format_step_line(index + 1, step),
      crate::plan::step_style(step.status),
    ));
  }
  CollapsePanel {
    expanded,
    title_prefix: format!(
      "tool {marker} {} › ",
      ra_agent::planning::PLAN_TOOL_NAME
    ),
    title_color: color,
    summary: status.to_string(),
    body,
  }
}

/// 推理过程折叠面板：标题仅显示 `think ›` 与状态，展开后展示推理正文。
fn thinking_panel(expanded: bool, text: &str, running: bool) -> CollapsePanel {
  let (title_color, summary) = if running {
    (Color::Cyan, "思考中…")
  } else {
    (Color::DarkGray, "已完成")
  };
  let (rendered, _) = ensure_closed_fence(text);
  let body_text = if rendered.trim().is_empty() {
    if running {
      "思考中…"
    } else {
      "（无推理内容）"
    }
    .to_string()
  } else {
    rendered
  };
  CollapsePanel {
    expanded,
    title_prefix: "think › ".into(),
    title_color,
    summary: summary.into(),
    body: vec![CollapseBodyLine::new(
      body_text,
      Style::default().fg(Color::DarkGray),
    )],
  }
}

#[allow(clippy::too_many_arguments)]
fn subagent_panel(
  expanded: bool,
  tool: &str,
  text: &str,
  is_error: bool,
  running: bool,
  color: Color,
  marker: &str,
  meta: &crate::state::SubagentMeta,
  session: CollapseSessionState<'_>,
) -> CollapsePanel {
  let status = meta.outcome.as_deref().unwrap_or(if running {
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
    if is_error {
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

  CollapsePanel {
    expanded,
    title_prefix: format!("tool {marker} {tool} › "),
    title_color: color,
    summary,
    body,
  }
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
        lines_summary: None,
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

  fn flat_text(panel: &CollapsePanel, width: u16) -> String {
    panel
      .lines(width)
      .iter()
      .flat_map(|row| row.spans.iter())
      .map(|span| span.content.as_ref())
      .collect::<Vec<_>>()
      .join("")
  }

  fn ordinary_bubble(
    tool: &str,
    text: &str,
    lines_summary: Option<String>,
  ) -> ChatBubble {
    ChatBubble {
      id: 9,
      body: ChatBubbleBody::ToolResult {
        call_id: Some("c2".into()),
        tool: tool.into(),
        text: text.into(),
        is_error: false,
        running: false,
        subagent: None,
        lines_summary,
      },
    }
  }

  // 场景：read 走 details / 续读提示 / 行数兜底，write/edit 走参数行数种子。
  // 预期：只产出计数文案，任何路径都不返回文件内容。
  #[test]
  fn tool_lines_seed_and_summary_cover_read_write_edit() {
    let details =
      serde_json::json!({ "total_lines": 450, "showing_lines": [1, 120] });
    assert_eq!(
      file_lines_summary("read", None, Some(&details), "SECRET CONTENT"),
      Some("读取 120 行（共 450 行，第 1-120 行）".into())
    );
    let full =
      serde_json::json!({ "total_lines": 20, "showing_lines": [1, 20] });
    assert_eq!(
      file_lines_summary("read", None, Some(&full), "SECRET CONTENT"),
      Some("读取 20 行（共 20 行）".into())
    );
    assert_eq!(
      file_lines_summary(
        "read",
        None,
        None,
        "line1\nline2\n\n[Showing lines 1-2 of 99. Use offset=3 to continue.]"
      ),
      Some("读取 2 行（共 99 行，第 1-2 行）".into())
    );
    assert_eq!(
      file_lines_summary("read", None, None, "line1\nline2\n"),
      Some("读取 2 行".into())
    );

    let write_args =
      serde_json::json!({ "path": "a.txt", "content": "l1\nl2\nl3\n" });
    let seed = tool_lines_seed("write", Some(&write_args)).expect("write seed");
    assert_eq!(seed, ToolLinesSeed::Write(3));
    assert_eq!(
      file_lines_summary("write", Some(seed), None, "Wrote 9 bytes to a.txt"),
      Some("写入 3 行".into())
    );

    let edit_args = serde_json::json!({
      "path": "a.txt",
      "old": "head\na\nb\ntail",
      "new": "head\nx\ny\nz\ntail"
    });
    let seed = tool_lines_seed("edit", Some(&edit_args)).expect("edit seed");
    assert_eq!(seed, ToolLinesSeed::Edit(3));
    assert_eq!(
      file_lines_summary(
        "edit",
        Some(seed),
        None,
        "Replaced 2 occurrence(s) in a.txt"
      ),
      Some("修改 6 行（2 处）".into())
    );
  }

  // 场景：文件读写工具展开态只显示读取/写入/修改行数，绝不显示文件内容。
  // 预期：折叠态仅工具名与状态；运行/错误态不泄露正文。
  #[test]
  fn file_tools_hide_content_and_show_line_counts() {
    let secret = "SECRET_TOKEN=abc123\nPRIVATE_KEY=xyz";
    let read = ordinary_bubble(
      "read",
      secret,
      Some("读取 2 行（共 450 行，第 1-2 行）".into()),
    );
    let collapsed =
      collapse_panel_for_bubble(&read, false, CollapseSessionState::default())
        .expect("panel");
    assert_eq!(flat_text(&collapsed, 80), "▸ tool ✓ read › 已完成");
    let expanded =
      collapse_panel_for_bubble(&read, true, CollapseSessionState::default())
        .expect("panel");
    let text = flat_text(&expanded, 80);
    assert!(text.contains("result › 读取 2 行（共 450 行，第 1-2 行）"));
    assert!(!text.contains("SECRET_TOKEN"), "不得显示文件内容");

    let write = ordinary_bubble("write", secret, Some("写入 2 行".into()));
    let write_text = flat_text(
      &collapse_panel_for_bubble(&write, true, CollapseSessionState::default())
        .expect("panel"),
      80,
    );
    assert!(write_text.contains("result › 写入 2 行"));
    assert!(!write_text.contains("SECRET_TOKEN"));

    let edit =
      ordinary_bubble("edit", secret, Some("修改 3 行（1 处）".into()));
    let edit_text = flat_text(
      &collapse_panel_for_bubble(&edit, true, CollapseSessionState::default())
        .expect("panel"),
      80,
    );
    assert!(edit_text.contains("result › 修改 3 行（1 处）"));
    assert!(!edit_text.contains("SECRET_TOKEN"));

    // 无行数信息时兜底文案依然不泄露文件内容
    let fallback = ordinary_bubble("read", secret, None);
    let fallback_text = flat_text(
      &collapse_panel_for_bubble(
        &fallback,
        true,
        CollapseSessionState::default(),
      )
      .expect("panel"),
      80,
    );
    assert!(fallback_text.contains("读取结果已隐藏"));
    assert!(!fallback_text.contains("SECRET_TOKEN"));

    // 失败态展示错误描述（错误文本本身不含文件内容）
    let failed = ChatBubble {
      id: 10,
      body: ChatBubbleBody::ToolResult {
        call_id: Some("c3".into()),
        tool: "read".into(),
        text: "file not found: ghost.txt".into(),
        is_error: true,
        running: false,
        subagent: None,
        lines_summary: None,
      },
    };
    let failed_text = flat_text(
      &collapse_panel_for_bubble(
        &failed,
        true,
        CollapseSessionState::default(),
      )
      .expect("panel"),
      80,
    );
    assert!(failed_text.contains("▾ tool ✗ read › 失败"));
    assert!(failed_text.contains("result › file not found: ghost.txt"));
  }

  // 场景：普通非文件工具折叠态只显示工具名与状态，展开态显示调用结果。
  #[test]
  fn ordinary_tool_panel_shows_result_only_when_expanded() {
    let bubble = ordinary_bubble("echo", "hello world", None);
    let collapsed = collapse_panel_for_bubble(
      &bubble,
      false,
      CollapseSessionState::default(),
    )
    .expect("panel");
    assert_eq!(flat_text(&collapsed, 80), "▸ tool ✓ echo › 已完成");
    let expanded =
      collapse_panel_for_bubble(&bubble, true, CollapseSessionState::default())
        .expect("panel");
    assert_eq!(
      flat_text(&expanded, 80),
      "▾ tool ✓ echo › 已完成result › hello world"
    );
  }

  // 场景：推理面板运行中展开跟随、完成自动折叠；折叠态仅标题不泄露正文，
  // 展开态未闭合栅栏补闭合，标题命中行数与视觉行数同源。
  #[test]
  fn thinking_panel_expands_while_running_and_hides_body_when_done() {
    let running = ChatBubble {
      id: 11,
      body: ChatBubbleBody::Thinking {
        text: "先分析\n```rust\nlet x = 1;".into(),
        running: true,
      },
    };
    let collapsed = collapse_panel_for_bubble(
      &running,
      false,
      CollapseSessionState::default(),
    )
    .expect("panel");
    assert_eq!(flat_text(&collapsed, 80), "▸ think › 思考中…");
    assert_eq!(collapsed.header_line_count(80), collapsed.lines(80).len());

    let expanded = collapse_panel_for_bubble(
      &running,
      true,
      CollapseSessionState::default(),
    )
    .expect("panel");
    let rows = expanded.lines(80);
    assert_eq!(rows.len(), expanded.header_line_count(80) + 4);
    let text = flat_text(&expanded, 80);
    assert!(text.starts_with("▾ think › 思考中…"));
    assert!(text.contains("先分析"));
    assert!(text.contains("let x = 1;"));
    assert!(text.contains("```"));

    let done = ChatBubble {
      id: 12,
      body: ChatBubbleBody::Thinking {
        text: "推理内容".into(),
        running: false,
      },
    };
    let collapsed =
      collapse_panel_for_bubble(&done, false, CollapseSessionState::default())
        .expect("panel");
    assert_eq!(flat_text(&collapsed, 80), "▸ think › 已完成");
    let expanded =
      collapse_panel_for_bubble(&done, true, CollapseSessionState::default())
        .expect("panel");
    assert_eq!(flat_text(&expanded, 80), "▾ think › 已完成推理内容");
  }

  // 场景：plan 工具折叠态仅工具名与状态；展开态按状态着色显示列表，
  // 未开始默认色、已完成绿色、错误红色、进行中蓝色；窄屏折行口径一致。
  #[test]
  fn plan_panel_renders_colored_step_list() {
    use ra_agent::planning::{PlanStep, PlanStepStatus};

    let text = "## 目标\n\n整理目录\n\n## 步骤\n\n\
      1. [done] 列出文件\n\
      2. [in_progress] 归类移动\n\
      3. [error] 校验结果\n\
      4. [pending] 汇总报告\n";
    let bubble = ChatBubble {
      id: 13,
      body: ChatBubbleBody::ToolResult {
        call_id: Some("c4".into()),
        tool: "plan".into(),
        text: text.into(),
        is_error: false,
        running: false,
        subagent: None,
        lines_summary: None,
      },
    };
    let collapsed = collapse_panel_for_bubble(
      &bubble,
      false,
      CollapseSessionState::default(),
    )
    .expect("panel");
    assert_eq!(flat_text(&collapsed, 80), "▸ tool ✓ plan › 已完成");
    assert_eq!(collapsed.header_line_count(80), collapsed.lines(80).len());
    assert_eq!(
      crate::render_helpers::bubble_line_count(
        &bubble,
        80,
        false,
        CollapseSessionState::default()
      ),
      collapsed.lines(80).len() + 1
    );

    let expanded =
      collapse_panel_for_bubble(&bubble, true, CollapseSessionState::default())
        .expect("panel");
    let rows = expanded.lines(80);
    assert_eq!(rows.len(), 6);
    assert_eq!(expanded.header_line_count(80), 1);
    assert_eq!(
      crate::render_helpers::bubble_line_count(
        &bubble,
        80,
        true,
        CollapseSessionState::default()
      ),
      rows.len() + 1
    );
    assert_eq!(rows[0].spans[0].content, "▾ tool ✓ plan › 已完成");
    assert_eq!(rows[1].spans[0].content, "goal › 整理目录");
    let expected = [
      ("  1. [已完成] 列出文件", Color::Green),
      ("  2. [进行中] 归类移动", Color::Blue),
      ("  3. [错误] 校验结果", Color::Red),
      ("  4. [未开始] 汇总报告", Color::Reset),
    ];
    for (row, (content, fg)) in rows[2..].iter().zip(expected) {
      assert_eq!(row.spans[0].content, content);
      assert_eq!(row.spans[0].style.fg.unwrap_or(Color::Reset), fg);
    }
    // 窄屏折行后每行仍保留对应状态色
    let narrow = expanded.lines(20);
    assert!(narrow.len() > rows.len());
    let green = narrow
      .iter()
      .find(|row| row.spans[0].content.contains("[已完成]"))
      .expect("窄屏应保留绿色步骤行");
    assert_eq!(green.spans[0].style.fg, Some(Color::Green));
    assert!(
      crate::plan::step_style(PlanStepStatus::Pending) == Style::default()
    );
    assert_eq!(
      crate::plan::format_step_line(
        1,
        &PlanStep::new("列出文件", PlanStepStatus::Done)
      ),
      "  1. [已完成] 列出文件"
    );
  }
}
