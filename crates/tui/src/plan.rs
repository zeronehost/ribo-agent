//! 计划工具结果的列表解析与状态配色。
//!
//! `plan` 工具把带状态的 JSON 步骤渲染为固定 Markdown（目标 + 带
//! `[pending|in_progress|done|error]` 标记的编号步骤），本模块负责把它
//! 解析为可供 Collapse 折叠面板逐行着色展示的列表快照。

use ra_agent::planning::{
  PLAN_MARKER_GOAL, PLAN_MARKER_STEPS, PlanStep, PlanStepStatus,
};
use ratatui_kit::ratatui::style::{Color, Style};

/// 一份计划快照：目标与有序步骤（每次 `plan` 调用各自独立一份）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanSnapshot {
  pub goal: String,
  pub steps: Vec<PlanStep>,
}

/// 解析 `plan` 工具结果文本；不符合既定标记则返回 `None`。
///
/// 兼容旧转录中的无状态编号步骤（按 `pending` 处理）。
pub fn parse_plan_markdown(text: &str) -> Option<PlanSnapshot> {
  let (_, after_goal) = text.split_once(PLAN_MARKER_GOAL)?;
  let (goal, steps_section) = after_goal.split_once(PLAN_MARKER_STEPS)?;
  let goal = goal.trim().to_string();
  let steps = steps_section
    .lines()
    .filter_map(|line| {
      let title = numbered_title(line)?;
      let (status, title) = parse_status_tag(title);
      let title = title.trim();
      (!title.is_empty()).then(|| PlanStep::new(title, status))
    })
    .collect::<Vec<_>>();
  if steps.is_empty() {
    return None;
  }
  Some(PlanSnapshot { goal, steps })
}

/// 去掉 `N. ` 编号前缀；非编号行返回 `None`。
fn numbered_title(line: &str) -> Option<&str> {
  let line = line.trim_start();
  let digits = line.bytes().take_while(u8::is_ascii_digit).count();
  if digits == 0 {
    return None;
  }
  line[digits..].strip_prefix(". ")
}

/// 剥离 `[status] ` 前缀；未知或缺省标记一律按 `pending` 处理。
fn parse_status_tag(text: &str) -> (PlanStepStatus, &str) {
  if let Some(rest) = text.strip_prefix('[')
    && let Some((tag, title)) = rest.split_once("] ")
  {
    return (
      PlanStepStatus::parse(tag).unwrap_or_default(),
      title.trim_start(),
    );
  }
  (PlanStepStatus::Pending, text)
}

/// 状态中文标签（与配色一起构成双重区分）。
pub fn status_label(status: PlanStepStatus) -> &'static str {
  match status {
    PlanStepStatus::Pending => "未开始",
    PlanStepStatus::InProgress => "进行中",
    PlanStepStatus::Done => "已完成",
    PlanStepStatus::Error => "错误",
  }
}

/// 状态配色：未开始默认色、已完成绿色、错误红色、进行中蓝色。
pub fn status_color(status: PlanStepStatus) -> Option<Color> {
  match status {
    PlanStepStatus::Pending => None,
    PlanStepStatus::InProgress => Some(Color::Blue),
    PlanStepStatus::Done => Some(Color::Green),
    PlanStepStatus::Error => Some(Color::Red),
  }
}

/// 单个步骤行的整行样式（与 `CollapsePanel::lines_with_tags` 折行同规则）。
pub fn step_style(status: PlanStepStatus) -> Style {
  match status_color(status) {
    Some(color) => Style::default().fg(color),
    None => Style::default(),
  }
}

/// 单个步骤的列表展示行。
pub fn format_step_line(index: usize, step: &PlanStep) -> String {
  format!("  {index}. [{}] {}", status_label(step.status), step.title)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn parses_statused_plan_markdown() {
    let text = "## 目标\n\n整理目录\n\n## 步骤\n\n\
      1. [done] 列出文件\n\
      2. [in_progress] 归类移动\n\
      3. [error] 校验结果\n\
      4. [pending] 汇总报告\n";
    let plan = parse_plan_markdown(text).expect("应解析出计划快照");
    assert_eq!(plan.goal, "整理目录");
    assert_eq!(
      plan.steps,
      vec![
        PlanStep::new("列出文件", PlanStepStatus::Done),
        PlanStep::new("归类移动", PlanStepStatus::InProgress),
        PlanStep::new("校验结果", PlanStepStatus::Error),
        PlanStep::new("汇总报告", PlanStepStatus::Pending),
      ]
    );
    assert_eq!(format_step_line(2, &plan.steps[2]), "  2. [错误] 校验结果");
    assert_eq!(step_style(PlanStepStatus::Pending), Style::default());
    assert_eq!(step_style(PlanStepStatus::Done).fg, Some(Color::Green));
    assert_eq!(step_style(PlanStepStatus::Error).fg, Some(Color::Red));
    assert_eq!(step_style(PlanStepStatus::InProgress).fg, Some(Color::Blue));
  }

  #[test]
  fn legacy_plan_markdown_defaults_to_pending() {
    let text = "## 目标\n\n旧计划\n\n## 步骤\n\n1. 列出文件\n2. 归类移动\n";
    let plan = parse_plan_markdown(text).expect("旧格式应兼容");
    assert_eq!(plan.goal, "旧计划");
    assert_eq!(plan.steps.len(), 2);
    assert_eq!(plan.steps[0].status, PlanStepStatus::Pending);
    assert_eq!(plan.steps[1].title, "归类移动");
  }

  #[test]
  fn rejects_non_plan_text() {
    assert!(parse_plan_markdown("result › ok").is_none());
    assert!(parse_plan_markdown("## 目标\n\n空\n\n## 步骤\n\n").is_none());
  }
}
