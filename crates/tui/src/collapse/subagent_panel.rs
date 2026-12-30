use super::*;

#[allow(clippy::too_many_arguments)]
pub(crate) fn subagent_panel(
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
