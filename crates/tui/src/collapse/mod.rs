//! 通用 Collapse 折叠面板：折叠态仅一行标题，展开态在其下渲染正文。
//!
//! `CollapsePanel` 与具体业务解耦：调用方提供标题前缀、摘要与展开区行，
//! 折行统一走 [`hard_wrap`]，因此渲染与 `bubble_line_count` 行数缓存、
//! 滚动偏移及文本选区与之保持一致。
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

mod panel_model;
#[allow(unused_imports)]
pub(crate) use panel_model::*;
#[allow(unused_imports)]
pub use panel_model::{
  CollapseBodyLine, CollapsePanel, CollapseSessionState, FILE_LINE_TOOLS,
  SESSION_ERROR_TAG, SESSION_LOADING_TAG, collapse_panel_for_bubble,
  collapse_session_state, file_lines_summary, is_file_lines_tool,
  tool_lines_seed,
};

mod subagent_panel;
pub(crate) use subagent_panel::*;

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
