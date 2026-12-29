//! 子代理会话转录格式化：把落盘 Message 列表转成可内联进折叠面板的纯文本。
//!
//! 只做文本投影，不依赖终端宽度（折行交给 [`crate::collapse::CollapsePanel`]），
//! 不写会话、不改上下文统计。

use std::collections::HashSet;

use ra_core::message::{Content, Message, UserContent};

use crate::collapse::{file_lines_summary, is_file_lines_tool};
use crate::render_helpers::join_text;

/// 默认轨迹字节上限：防止单个超大子会话拖慢行数缓存与滚动条。
pub const MAX_TRANSCRIPT_BYTES: usize = 64 * 1024;

/// `call › <name> <arguments>` 中参数单行摘要的字符上限。
const MAX_ARGS_CHARS: usize = 120;

/// 格式化单条消息为对话区同前缀口径的文本块（不含消息间空行）。
///
/// 全量转录与实时增量共用此口径；空内容消息返回空串，由拼接方跳过。
pub fn format_transcript_message(message: &Message) -> String {
  let mut lines: Vec<String> = Vec::new();
  match message {
    Message::User(user) => {
      let body = match &user.content {
        UserContent::Text(text) => text.clone(),
        UserContent::Blocks(blocks) => join_text(blocks),
      };
      lines.push(format!("you › {body}"));
    }
    Message::Assistant(assistant) => {
      for block in &assistant.content {
        match block {
          Content::Thinking(thinking)
            if !thinking.content.trim().is_empty() =>
          {
            lines.push(format!("think › {}", thinking.content));
          }
          // 纯空白推理占位块不展示（等价于无 think）
          Content::Thinking(_) => {}
          // 空白正文不显示 assistant 卡片（工具调用轮常产出纯换行 Text 块）
          Content::Text(text) if !text.content.trim().is_empty() => {
            lines.push(format!("assistant › {}", text.content));
          }
          Content::Text(_) => {}
          Content::ToolCall(call) => {
            // 写入/替换类参数含文件正文：只保留路径，不把正文带入轨迹。
            let args = if matches!(call.name.as_str(), "write" | "edit") {
              call.arguments.get("path").map_or_else(
                || serde_json::json!({}),
                |path| serde_json::json!({"path": path}),
              )
            } else {
              call.arguments.clone()
            };
            let args = args.to_string().replace(['\r', '\n'], " ");
            let chars: String = args.chars().take(MAX_ARGS_CHARS).collect();
            let args = if args.chars().count() > MAX_ARGS_CHARS {
              format!("{chars}…")
            } else {
              chars
            };
            lines.push(if args.is_empty() {
              format!("call › {}", call.name)
            } else {
              format!("call › {} {args}", call.name)
            });
          }
          Content::Image(_) => lines.push("image › （图片内容）".into()),
        }
      }
      if let Some(err) = &assistant.error_message
        && !err.trim().is_empty()
      {
        lines.push(format!("error › {err}"));
      }
    }
    Message::ToolResult(result) => {
      let marker = if result.is_error { "✗" } else { "✓" };
      let text = join_text(&result.content);
      let display = if is_file_lines_tool(&result.tool_name) && !result.is_error
      {
        file_lines_summary(
          &result.tool_name,
          None,
          result.details.as_ref(),
          &text,
        )
        .unwrap_or_else(|| {
          match result.tool_name.as_str() {
            "read" => "读取结果已隐藏（无行数信息）",
            "write" => "写入结果已隐藏（无行数信息）",
            _ => "修改结果已隐藏（无行数信息）",
          }
          .to_string()
        })
      } else {
        text
      };
      lines.push(format!("tool {marker} {} › {}", result.tool_name, display));
    }
  }
  lines.join("\n")
}

/// 轨迹行前缀集合；带前缀的行开启一段新内容，其后续无前缀行是该段续行。
const SECTION_PREFIXES: &[&str] = &[
  "you › ",
  "think › ",
  "assistant › ",
  "call › ",
  "tool ✓ ",
  "tool ✗ ",
  "tool … ",
  "image › ",
  "error › ",
];

/// 刷出当前缓存的 think 段：空白推理与全文重复的推理均丢弃，
/// 续行随段头一并保留/丢弃（避免多 think 正文重复出现）。
fn flush_think_section<'a>(
  buf: &mut Vec<&'a str>,
  out: &mut Vec<&'a str>,
  seen_thinks: &mut HashSet<String>,
) {
  if buf.is_empty() {
    return;
  }
  let body = buf.join("\n");
  if !body.trim().is_empty() && seen_thinks.insert(body) {
    out.append(buf);
  } else {
    buf.clear();
  }
}

/// 过滤单个轨迹块：跳过空白 `assistant ›` 段、去重全文相同的 `think ›` 段。
fn filter_transcript_block<'a>(
  block: &'a str,
  seen_thinks: &mut HashSet<String>,
) -> String {
  let mut out: Vec<&'a str> = Vec::new();
  let mut think_buf: Vec<&'a str> = Vec::new();
  let mut skip_assistant_body = false;
  for line in block.lines() {
    if let Some(prefix) = SECTION_PREFIXES
      .iter()
      .copied()
      .find(|p| line.starts_with(p))
    {
      flush_think_section(&mut think_buf, &mut out, seen_thinks);
      skip_assistant_body = false;
      if prefix == "assistant › " {
        if line[prefix.len()..].trim().is_empty() {
          skip_assistant_body = true;
          continue;
        }
      } else if prefix == "think › " {
        think_buf.push(line);
        continue;
      }
      out.push(line);
    } else if !think_buf.is_empty() {
      think_buf.push(line);
    } else if !skip_assistant_body && !line.trim().is_empty() {
      out.push(line);
    }
  }
  flush_think_section(&mut think_buf, &mut out, seen_thinks);
  out.join("\n")
}

/// 拼接消息块（块间空一行）并按字节上限截断。
///
/// 实时增量每帧把块列表拼成展示文本，与全量转录走同一上限、去重与截断提示。
pub fn truncate_transcript_lines(
  blocks: &[String],
  max_bytes: usize,
) -> String {
  const TRUNCATED: &str = "（轨迹过长，已截断）";
  let mut seen_thinks: HashSet<String> = HashSet::new();
  let mut out = String::new();
  for raw in blocks.iter().filter(|b| !b.is_empty()) {
    let block = filter_transcript_block(raw, &mut seen_thinks);
    if block.is_empty() {
      continue;
    }
    let sep = usize::from(!out.is_empty()) * 2;
    if out.len() + sep + block.len() > max_bytes {
      if out.len() + 1 + TRUNCATED.len() <= max_bytes {
        out.push('\n');
        out.push_str(TRUNCATED);
      }
      break;
    }
    if sep > 0 {
      out.push_str("\n\n");
    }
    out.push_str(&block);
  }
  out
}

/// 把子会话转录格式化为对话区同前缀口径的纯文本；消息间空一行。
///
/// 累计字节超过 `max_bytes` 时停止追加并附「（轨迹过长，已截断）」。
pub fn format_subagent_transcript(
  messages: &[Message],
  max_bytes: usize,
) -> String {
  let blocks: Vec<String> =
    messages.iter().map(format_transcript_message).collect();
  truncate_transcript_lines(&blocks, max_bytes)
}

#[cfg(test)]
mod tests {
  use ra_core::message::{
    AssistantMessage, ImageContent, StopReason, TextContent, ThinkingContent,
    ToolCall, ToolResultMessage, UserMessage,
  };

  use super::*;

  fn assistant(content: Vec<Content>) -> Message {
    let mut message = AssistantMessage::empty("mock", "mock-model", 0);
    message.content = content;
    message.stop_reason = StopReason::Stop;
    Message::Assistant(message)
  }

  fn tool_result(name: &str, text: &str, is_error: bool) -> Message {
    Message::ToolResult(ToolResultMessage {
      tool_call_id: "c1".into(),
      tool_name: name.into(),
      is_error,
      timestamp: 0,
      content: vec![Content::Text(TextContent {
        content: text.into(),
        signature: None,
      })],
      details: None,
      usage: None,
      added_tool_names: vec![],
      visibility: None,
    })
  }

  #[test]
  fn format_subagent_transcript_covers_all_content_blocks() {
    let messages = vec![
      Message::User(UserMessage {
        content: UserContent::Text("子任务输入".into()),
        timestamp: 0,
        visibility: None,
      }),
      assistant(vec![
        Content::Thinking(ThinkingContent {
          content: "先看看目录".into(),
          signature: None,
          redacted: false,
        }),
        Content::Text(TextContent {
          content: "开始执行".into(),
          signature: None,
        }),
        Content::ToolCall(ToolCall {
          id: "tc1".into(),
          name: "read".into(),
          arguments: serde_json::json!({"path": "src/main.rs", "limit": 10}),
          signature: None,
          namespace: None,
        }),
        Content::Image(ImageContent {
          data: "base64-data".into(),
          mime_type: "image/png".into(),
        }),
      ]),
      tool_result("read", "文件内容", false),
      tool_result("write", "权限不足", true),
    ];
    let text = format_subagent_transcript(&messages, MAX_TRANSCRIPT_BYTES);
    assert!(text.contains("you › 子任务输入"));
    assert!(text.contains("think › 先看看目录"));
    assert!(text.contains("assistant › 开始执行"));
    assert!(
      text.contains("call › read {\"limit\":10,\"path\":\"src/main.rs\"}")
    );
    assert!(text.contains("image › （图片内容）"));
    assert!(text.contains("tool ✓ read › 读取 1 行"));
    assert!(text.contains("tool ✗ write › 权限不足"));
    assert!(!text.contains("文件内容"), "文件工具结果不得显示正文");
    assert!(!text.contains("base64-data"));
    assert!(text.contains("\n\n"));
  }

  // 场景：子代理轨迹含纯空白推理占位块（如 "\n"）。
  // 预期：不输出空的 `think ›` 行，等价无 think。
  #[test]
  fn blank_thinking_placeholder_is_skipped_in_transcript() {
    let text = format_subagent_transcript(
      std::slice::from_ref(&assistant(vec![
        Content::Thinking(ThinkingContent {
          content: "\n".into(),
          signature: None,
          redacted: false,
        }),
        Content::Text(TextContent {
          content: "结论".into(),
          signature: None,
        }),
      ])),
      MAX_TRANSCRIPT_BYTES,
    );
    assert!(!text.contains("think ›"));
    assert!(text.contains("assistant › 结论"));
  }

  // 场景：子代理轨迹内的文件读写工具调用与结果含文件正文。
  // 预期：参数只保留 path，结果只显示行数或隐藏文案，不泄露正文。
  #[test]
  fn file_tools_in_transcript_never_leak_content() {
    let secret = "SECRET_FILE_BODY";
    let call = assistant(vec![Content::ToolCall(ToolCall {
      id: "tc2".into(),
      name: "write".into(),
      arguments: serde_json::json!({"path": "secret.txt", "content": secret}),
      signature: None,
      namespace: None,
    })]);
    let read = tool_result("read", secret, false);
    let write = tool_result(
      "write",
      &format!("Wrote {} bytes to secret.txt", secret.len()),
      false,
    );
    let edit =
      tool_result("edit", "Replaced 2 occurrence(s) in secret.txt", false);
    let text = format_subagent_transcript(
      &[call, read, write, edit],
      MAX_TRANSCRIPT_BYTES,
    );
    assert!(text.contains("call › write {\"path\":\"secret.txt\"}"));
    assert!(text.contains("tool ✓ read › 读取 1 行"));
    assert!(text.contains("tool ✓ write › 写入结果已隐藏（无行数信息）"));
    assert!(text.contains("tool ✓ edit › 修改结果已隐藏（无行数信息）"));
    assert!(!text.contains(secret));
  }

  #[test]
  fn format_subagent_transcript_truncates_args_and_total_bytes() {
    let long_args = "x".repeat(300);
    let call = assistant(vec![Content::ToolCall(ToolCall {
      id: "tc1".into(),
      name: "shell".into(),
      arguments: serde_json::json!({"cmd": long_args}),
      signature: None,
      namespace: None,
    })]);
    let text = format_subagent_transcript(
      std::slice::from_ref(&call),
      MAX_TRANSCRIPT_BYTES,
    );
    assert!(text.starts_with("call › shell "));
    assert!(text.contains('…'));
    assert!(!text.contains("xxx…xxx"));

    let small = format_subagent_transcript(&[call], 40);
    assert!(small.contains("（轨迹过长，已截断）"));
    assert!(small.len() <= 40);
  }

  // 场景：子代理多轮工具调用反复携带同一段推理，且正文为纯空白占位。
  // 预期：相同 think 全文只保留一次，空白正文不出现 assistant 卡片行。
  #[test]
  fn duplicate_thinking_and_blank_assistant_are_skipped_in_transcript() {
    let think = || {
      Content::Thinking(ThinkingContent {
        content: "先读目录\n再定位入口".into(),
        signature: None,
        redacted: false,
      })
    };
    let blank_text = || {
      Content::Text(TextContent {
        content: "\n ".into(),
        signature: None,
      })
    };
    let call = |id: &str| {
      Content::ToolCall(ToolCall {
        id: id.into(),
        name: "ls".into(),
        arguments: serde_json::json!({"path": "."}),
        signature: None,
        namespace: None,
      })
    };
    let mut final_assistant = AssistantMessage::empty("mock", "mock-model", 0);
    final_assistant.content = vec![
      Content::Thinking(ThinkingContent {
        content: "另一段推理".into(),
        signature: None,
        redacted: false,
      }),
      Content::Text(TextContent {
        content: "结论".into(),
        signature: None,
      }),
    ];
    final_assistant.error_message = Some("尾部告警".into());
    let final_msg = Message::Assistant(final_assistant);
    let messages = vec![
      assistant(vec![think(), blank_text(), call("c1")]),
      tool_result("ls", "src/", false),
      assistant(vec![think(), blank_text(), call("c2")]),
      tool_result("ls", "crates/", false),
      final_msg,
    ];
    let text = format_subagent_transcript(&messages, MAX_TRANSCRIPT_BYTES);
    assert_eq!(text.matches("think › 先读目录").count(), 1);
    assert_eq!(text.matches("再定位入口").count(), 1, "推理续行一并去重");
    assert!(text.contains("think › 另一段推理"));
    assert_eq!(text.matches("assistant ›").count(), 1);
    assert!(text.contains("assistant › 结论"));
    assert!(text.contains("error › 尾部告警"));
  }

  // 场景：实时增量块与全量转录走同一去重口径。
  #[test]
  fn live_incremental_blocks_dedupe_thinking_like_full_transcript() {
    let msg = assistant(vec![
      Content::Thinking(ThinkingContent {
        content: "同一段推理".into(),
        signature: None,
        redacted: false,
      }),
      Content::Text(TextContent {
        content: " ".into(),
        signature: None,
      }),
    ]);
    let blocks = vec![
      format_transcript_message(&msg),
      format_transcript_message(&tool_result("ls", "src/", false)),
      format_transcript_message(&msg),
    ];
    let live = truncate_transcript_lines(&blocks, MAX_TRANSCRIPT_BYTES);
    let full = format_subagent_transcript(
      &[msg.clone(), tool_result("ls", "src/", false), msg],
      MAX_TRANSCRIPT_BYTES,
    );
    assert_eq!(live, full);
    assert_eq!(live.matches("think › 同一段推理").count(), 1);
    assert!(!live.contains("assistant ›"));
  }
}
