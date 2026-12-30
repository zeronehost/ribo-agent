use super::*;

/// 加载中 / 读取失败提示行的可选标签（供标签化视觉行推导）。
pub const SESSION_LOADING_TAG: &str = "session_loading";
pub const SESSION_ERROR_TAG: &str = "session_error";

/// 折叠面板展开区的一行（整行同色，折行规则与标题一致）。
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

pub(crate) fn read_lines_summary(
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
pub(crate) fn parse_showing_hint(text: &str) -> Option<(usize, usize, usize)> {
  const MARKER: &str = "[Showing lines ";
  let rest = text.get(text.find(MARKER)? + MARKER.len()..)?;
  let (range, tail) = rest.split_once(" of ")?;
  let (start, end) = range.split_once('-')?;
  let total = tail.split('.').next()?;
  Some((start.parse().ok()?, end.parse().ok()?, total.parse().ok()?))
}

/// 行级差异：去掉共同前后缀后，按替换区间较大一侧计单次替换的变更行数。
pub(crate) fn changed_lines_between(old: &str, new: &str) -> usize {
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
pub(crate) fn parse_replaced_occurrences(text: &str) -> Option<usize> {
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
/// 均调用本函数，共享同一份视觉行数。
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
pub(crate) fn plan_panel(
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
pub(crate) fn thinking_panel(
  expanded: bool,
  text: &str,
  running: bool,
) -> CollapsePanel {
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
