//! `ribo replay` 的终端视图（52 号第 21 项）。
//!
//! 渲染与交互单步从装配解耦：输入经 `Iterator<Item = String>` 注入、
//! 输出经 `io::Write`，测试用假 stdin / 内存 buffer 驱动停点序列。
//! 键位最小化（设计 §单步交互）：回车推进、`t` 看全文、`q` 退出。

use std::io::Write;

use ra_harness::{ReplayEvent, truncate_chars};

/// 交互推进单位：停在工具调用边界（设计验收口径）。
///
/// 回放连续打印到下一个 `ToolExecutionEnd`（含）后暂停；回车推进到
/// 下一边界，`t` 显示当前边界完整内容，`q` 提前退出。`--no-pause`
/// 时不暂停、连续播放。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReplayExit {
  /// 播放到事件序列末尾。
  Completed,
  /// 用户 `q` 提前退出。
  Quit,
}

/// 单步选项。
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct StepOptions {
  /// `--no-pause`：连续播放，不等待输入。
  pub no_pause: bool,
}

/// 交互回放主循环。
///
/// `input` 是注入的输入行序列（终端为 stdin，测试为假输入）；
/// `out` 是输出目标（终端 stdout，测试为内存 buffer）。
pub(crate) fn step_through(
  events: &[ReplayEvent],
  options: &StepOptions,
  input: &mut dyn Iterator<Item = String>,
  out: &mut dyn Write,
) -> std::io::Result<ReplayExit> {
  for (index, event) in events.iter().enumerate() {
    match event {
      ReplayEvent::ToolEnd { .. } => {
        // 工具边界：渲染详情块（含配对的 ToolStart 参数）
        write_tool_boundary(events, index, out)?;
        if options.no_pause {
          continue;
        }
        match wait_for_advance(event, input, out)? {
          ReplayExit::Quit => return Ok(ReplayExit::Quit),
          ReplayExit::Completed => {}
        }
      }
      _ => writeln!(out, "{}", render_line(event))?,
    }
  }
  Ok(ReplayExit::Completed)
}

/// 在工具边界等待推进指令。`t` 重印全文，`q` 退出，其余输入重提示。
fn wait_for_advance(
  event: &ReplayEvent,
  input: &mut dyn Iterator<Item = String>,
  out: &mut dyn Write,
) -> std::io::Result<ReplayExit> {
  loop {
    writeln!(out, "── 回车继续 / t 全文 / q 退出 ──")?;
    let Some(line) = input.next() else {
      // 输入耗尽（EOF / 测试序列用完）：按完成处理，不挂死
      return Ok(ReplayExit::Completed);
    };
    match line.trim() {
      "" => return Ok(ReplayExit::Completed),
      "t" => {
        writeln!(out, "{}", render_full(event))?;
      }
      "q" => return Ok(ReplayExit::Quit),
      _ => continue,
    }
  }
}

/// 单行渲染（非边界事件）。
fn render_line(event: &ReplayEvent) -> String {
  match event {
    ReplayEvent::UserInput { text, .. } => {
      format!("[user] {}", truncate_chars(text, 120))
    }
    ReplayEvent::MessageEnd {
      model,
      text,
      tool_calls,
      ..
    } => {
      let mut line =
        format!("[assistant:{model}] {}", truncate_chars(text, 120));
      for call in tool_calls {
        line.push_str(&format!("\n    → {} ({})", call.tool, call.call_id));
      }
      line
    }
    ReplayEvent::ToolStart { tool, args, .. } => {
      format!("    ├─ start {tool} args={}", truncate_chars(args, 80))
    }
    ReplayEvent::ToolEnd { .. } => {
      // 边界走 write_tool_boundary，不经此路
      String::new()
    }
    ReplayEvent::Landmark {
      kind, approximate, ..
    } => {
      let mark = if *approximate { " (approximate)" } else { "" };
      let body = match kind {
        ra_harness::LandmarkView::Compaction {
          checkpoint,
          model,
          kept_count,
        } => format!(
          "compaction: checkpoint={checkpoint} model={model} kept={}{}",
          kept_count.map_or("—".to_string(), |count| count.to_string()),
          mark,
        ),
        ra_harness::LandmarkView::RunEnd { run_id } => {
          format!("run_end: {run_id}{mark}")
        }
        ra_harness::LandmarkView::Partial {
          run_id,
          message_count,
          ..
        } => {
          format!("partial: {run_id} ({message_count} msgs){mark}")
        }
      };
      format!("─── {body} ───")
    }
  }
}

/// 工具边界详情块：工具名、参数全文（来自配对的 ToolStart）、
/// 结果全文、错误标注。
fn write_tool_boundary(
  events: &[ReplayEvent],
  index: usize,
  out: &mut dyn Write,
) -> std::io::Result<()> {
  let ReplayEvent::ToolEnd {
    call_id,
    tool,
    summary,
    is_error,
    unpaired,
    ..
  } = &events[index]
  else {
    return Ok(());
  };
  let args = events[..index].iter().rev().find_map(|event| match event {
    ReplayEvent::ToolStart {
      call_id: start_id,
      args,
      ..
    } if start_id == call_id => Some(args.clone()),
    _ => None,
  });
  let status = if *is_error { " [ERROR]" } else { "" };
  let orphan = if *unpaired { " [unpaired]" } else { "" };
  writeln!(out, "  └─ end {tool} ({call_id}){status}{orphan}")?;
  if let Some(args) = args {
    writeln!(out, "      args: {args}")?;
  }
  writeln!(out, "      result: {summary}")?;
  Ok(())
}

/// `t` 键的全文渲染（不截断）。
fn render_full(event: &ReplayEvent) -> String {
  match event {
    ReplayEvent::ToolEnd {
      call_id,
      tool,
      summary,
      ..
    } => format!("full tool result {tool} ({call_id}):\n{summary}"),
    ReplayEvent::MessageEnd { model, text, .. } => {
      format!("full assistant [{model}]:\n{text}")
    }
    ReplayEvent::UserInput { text, .. } => {
      format!("full user input:\n{text}")
    }
    ReplayEvent::ToolStart { tool, args, .. } => {
      format!("full tool args {tool}:\n{args}")
    }
    ReplayEvent::Landmark { .. } => render_line(event),
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use ra_harness::{LandmarkView, ToolCallView};

  fn user_input(text: &str) -> ReplayEvent {
    ReplayEvent::UserInput {
      ts: 0,
      text: text.to_string(),
    }
  }

  fn message_end(calls: &[(&str, &str)]) -> ReplayEvent {
    ReplayEvent::MessageEnd {
      ts: 0,
      model: "mock-model".to_string(),
      text: "answer".to_string(),
      tool_calls: calls
        .iter()
        .map(|(call_id, tool)| ToolCallView {
          call_id: (*call_id).to_string(),
          tool: (*tool).to_string(),
          args: r#"{"p":1}"#.to_string(),
        })
        .collect(),
    }
  }

  fn tool_start(call_id: &str, tool: &str) -> ReplayEvent {
    ReplayEvent::ToolStart {
      ts: 0,
      call_id: call_id.to_string(),
      tool: tool.to_string(),
      args: r#"{"p":1}"#.to_string(),
    }
  }

  fn tool_end(call_id: &str, tool: &str) -> ReplayEvent {
    ReplayEvent::ToolEnd {
      ts: 0,
      call_id: call_id.to_string(),
      tool: tool.to_string(),
      summary: "result text".to_string(),
      is_error: false,
      unpaired: false,
    }
  }

  /// 场景：交互单步停在工具调用边界——停点序列与边界数一致（设计 TP-5）。
  #[test]
  fn replay_stops_at_tool_boundary() {
    let events = vec![
      user_input("q1"),
      message_end(&[("c1", "echo")]),
      tool_start("c1", "echo"),
      tool_end("c1", "echo"),
      user_input("q2"),
      tool_end("c2", "echo"),
    ];
    let mut out: Vec<u8> = Vec::new();
    // 两个边界：两次回车 + 结束
    let mut input = ["", ""]
      .iter()
      .map(|s| s.to_string())
      .collect::<Vec<_>>()
      .into_iter();
    let exit =
      step_through(&events, &StepOptions::default(), &mut input, &mut out)
        .unwrap();
    assert_eq!(exit, ReplayExit::Completed);
    let text = String::from_utf8(out).unwrap();
    assert_eq!(
      text.matches("── 回车继续 / t 全文 / q 退出 ──").count(),
      2,
      "恰好停在两个工具边界"
    );
    assert!(text.contains("└─ end echo (c1)"));
    assert!(text.contains("args: {\"p\":1}"), "边界详情带配对的参数全文");
  }

  /// `q` 提前退出；`t` 输出全文；`--no-pause` 不等输入。
  #[test]
  fn replay_quit_full_and_no_pause() {
    let events =
      vec![user_input("q1"), tool_end("c1", "echo"), user_input("q2")];
    // q：第一个边界就退出，后续事件不播放
    let mut out: Vec<u8> = Vec::new();
    let exit = step_through(
      &events,
      &StepOptions::default(),
      &mut ["q".to_string()].into_iter(),
      &mut out,
    )
    .unwrap();
    assert_eq!(exit, ReplayExit::Quit);
    let text = String::from_utf8(out).unwrap();
    assert!(!text.contains("q2"), "退出后不再播放");

    // t：边界全文重印
    let mut out: Vec<u8> = Vec::new();
    let exit = step_through(
      &events,
      &StepOptions::default(),
      &mut ["t".to_string(), "".to_string()].into_iter(),
      &mut out,
    )
    .unwrap();
    assert_eq!(exit, ReplayExit::Completed);
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("full tool result echo"), "t 键输出全文");

    // no_pause：无输入也直接播完
    let mut out: Vec<u8> = Vec::new();
    let exit = step_through(
      &events,
      &StepOptions { no_pause: true },
      &mut std::iter::empty(),
      &mut out,
    )
    .unwrap();
    assert_eq!(exit, ReplayExit::Completed);
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("q2"), "连续播放含全部事件");
  }

  /// 界标单行渲染：approximate 标注与 compaction 字段。
  #[test]
  fn landmark_line_renders_approximate_mark() {
    let event = ReplayEvent::Landmark {
      ts: 0,
      kind: LandmarkView::Compaction {
        checkpoint: "7".to_string(),
        model: "m".to_string(),
        kept_count: Some(3),
      },
      approximate: true,
    };
    assert_eq!(
      render_line(&event),
      "─── compaction: checkpoint=7 model=m kept=3 (approximate) ───"
    );
  }
}
