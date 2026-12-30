use super::*;

/// 启动横幅：模式 + 降级原因（模式显式化）。
pub(crate) fn banner(session: &CliSession) {
  let mode = match session.mode {
    ConfigMode::Real => "real",
    ConfigMode::Mock => "mock",
  };
  println!("ribo v0.0.1（{mode} 模式）");
  for warning in &session.warnings {
    println!("  - {warning}");
  }
  println!("输入 /help 查看命令。");
}

/// `/help` 命令清单（与 TUI 帮助浮层共用 `COMMANDS` 元数据表）。
pub(crate) fn print_help() {
  println!("命令：");
  for meta in crate::commands::COMMANDS {
    let alias = if meta.aliases.is_empty() {
      String::new()
    } else {
      format!("({})", meta.aliases.join(" "))
    };
    let args = if meta.args.is_empty() {
      String::new()
    } else {
      format!(" {} ", meta.args)
    };
    println!(
      "{:<16} {}",
      format!("{}{alias}{args}", meta.name),
      meta.description
    );
  }
  println!("其余输入作为消息发送给模型。");
}

/// 历史记录单行摘要：角色 + 首个文本块（`/history` 输出）。
pub(crate) fn summarize_message(message: &ra_core::message::Message) -> String {
  match message {
    ra_core::message::Message::User(user) => {
      let text = match &user.content {
        ra_core::message::UserContent::Text(text) => text.clone(),
        ra_core::message::UserContent::Blocks(blocks) => blocks
          .iter()
          .find_map(|b| match b {
            ra_core::message::Content::Text(t) => Some(t.content.clone()),
            _ => None,
          })
          .unwrap_or_default(),
      };
      format!("user: {text}")
    }
    ra_core::message::Message::Assistant(assistant) => {
      let text = assistant
        .content
        .iter()
        .find_map(|b| match b {
          ra_core::message::Content::Text(t) => Some(t.content.clone()),
          _ => None,
        })
        .unwrap_or_else(|| match assistant.stop_reason {
          ra_core::message::StopReason::Aborted => "（已中止）".to_string(),
          ra_core::message::StopReason::Error => "（失败）".to_string(),
          _ => "（无文本）".to_string(),
        });
      format!("assistant: {text}")
    }
    ra_core::message::Message::ToolResult(result) => {
      format!("tool_result: {}", result.tool_call_id)
    }
  }
}

/// 快照列表单行摘要：节点末消息截断 80 字符 + 打标时间。
pub(crate) fn snapshot_preview(message: &ra_core::message::Message) -> String {
  let summary = summarize_message(message);
  let mut truncated: String = summary.chars().take(80).collect();
  if summary.chars().count() > 80 {
    truncated.push('…');
  }
  let ts = match message {
    ra_core::message::Message::User(user) => user.timestamp,
    ra_core::message::Message::Assistant(assistant) => assistant.timestamp,
    ra_core::message::Message::ToolResult(result) => result.timestamp,
  };
  format!("{truncated}（ts={ts}）")
}

/// 标准输入行源（生产入口）。
pub struct StdinLineSource {
  pub(crate) lines: tokio::io::Lines<tokio::io::BufReader<tokio::io::Stdin>>,
}

impl StdinLineSource {
  /// 创建标准输入行源。
  pub fn new() -> Self {
    Self {
      lines: tokio::io::BufReader::new(tokio::io::stdin()).lines(),
    }
  }
}

impl Default for StdinLineSource {
  fn default() -> Self {
    Self::new()
  }
}

impl LineSource for StdinLineSource {
  async fn next_line(&mut self) -> Option<String> {
    // IO 错误（stdin 关闭等）按 EOF 处理：交互进程不因管道断裂 panic
    self.lines.next_line().await.ok().flatten()
  }
}

/// 人类参与提问的输入解析结果。
pub(crate) enum QuestionReply {
  /// 空输入，保持挂起。
  Empty,
  /// 选中自定义项，等待用户具体需求。
  ChooseCustom,
  /// 已生成回答回执。
  Answer(ra_tools::approval::ApprovalOutcome),
}

/// 将 REPL 输入行解析为回答回执：
/// 数字序号命中预设选项即选中；命中自定义项提示继续输入；
/// 其余非空文本一律作为自定义需求回灌模型。
pub(crate) fn parse_question_reply(
  line: &str,
  options: &[String],
) -> QuestionReply {
  use ra_tools::approval::{ApprovalOutcome, HumanAnswer, HumanQuestion};

  let trimmed = line.trim();
  if trimmed.is_empty() {
    return QuestionReply::Empty;
  }
  let is_index = !options.is_empty()
    && trimmed.len() <= 2
    && trimmed.chars().all(|ch| ch.is_ascii_digit());
  if is_index {
    let index = trimmed.parse::<usize>().unwrap_or(0);
    if let Some(option) = options.get(index.saturating_sub(1)) {
      if HumanQuestion::is_custom_option(option) {
        return QuestionReply::ChooseCustom;
      }
      return QuestionReply::Answer(ApprovalOutcome::Answer(
        HumanAnswer::chosen(option.clone()),
      ));
    }
  }
  QuestionReply::Answer(ApprovalOutcome::Answer(HumanAnswer::custom(trimmed)))
}
