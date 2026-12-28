//! 子代理会话转录格式化：把落盘 Message 列表转成可内联进折叠面板的纯文本。
//!
//! 只做文本投影，不依赖终端宽度（折行交给 [`crate::collapse::CollapsePanel`]），
//! 不写会话、不改上下文统计。

use ra_core::message::{Content, Message, UserContent};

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
          Content::Thinking(thinking) => {
            lines.push(format!("think › {}", thinking.content));
          }
          Content::Text(text) => {
            lines.push(format!("assistant › {}", text.content));
          }
          Content::ToolCall(call) => {
            let args = call.arguments.to_string().replace(['\r', '\n'], " ");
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
    }
    Message::ToolResult(result) => {
      let marker = if result.is_error { "✗" } else { "✓" };
      lines.push(format!(
        "tool {marker} {} › {}",
        result.tool_name,
        join_text(&result.content)
      ));
    }
  }
  lines.join("\n")
}

/// 拼接消息块（块间空一行）并按字节上限截断。
///
/// 实时增量每帧把块列表拼成展示文本，与全量转录走同一上限与截断提示。
pub fn truncate_transcript_lines(
  blocks: &[String],
  max_bytes: usize,
) -> String {
  const TRUNCATED: &str = "（轨迹过长，已截断）";
  let mut out = String::new();
  for block in blocks.iter().filter(|b| !b.is_empty()) {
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
    out.push_str(block);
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
    assert!(text.contains("tool ✓ read › 文件内容"));
    assert!(text.contains("tool ✗ write › 权限不足"));
    assert!(!text.contains("base64-data"));
    assert!(text.contains("\n\n"));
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
}
