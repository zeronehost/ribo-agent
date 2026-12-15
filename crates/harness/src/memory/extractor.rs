//! 规则提取器：只认显式偏好 / 事实句式，宁缺毋滥。

use async_trait::async_trait;
use ra_core::{
  error::RiboResult,
  message::{Content, Message, UserContent},
};

use super::{
  MemoryExtractor, MemoryKind, MemoryRecord, memory_ordinal, memory_record_id,
};

/// 单条消息文本超过该长度不提取，避免长代码 / 长文档稀释记忆。
const MAX_EXTRACT_CHARS: usize = 200;

/// 默认的规则提取器：只从用户消息提取显式句式。
#[derive(Debug, Default, Clone, Copy)]
pub struct RuleExtractor;

/// 提取用户消息中的纯文本（`Content::Text` 或文本块拼接）。
/// 提取器与注入路径共用。
pub(crate) fn user_text(message: &Message) -> Option<String> {
  let Message::User(user) = message else {
    return None;
  };
  match &user.content {
    UserContent::Text(text) => Some(text.clone()),
    UserContent::Blocks(blocks) => {
      let text: String = blocks
        .iter()
        .filter_map(|block| match block {
          Content::Text(content) => Some(content.content.as_str()),
          _ => None,
        })
        .collect::<Vec<_>>()
        .join(" ");
      if text.is_empty() { None } else { Some(text) }
    }
  }
}

/// 命中规则 → (类型, 标签)。顺序敏感：先匹配否定再匹配肯定。
fn match_rule(text: &str) -> Option<(MemoryKind, &'static [&'static str])> {
  let trimmed = text.trim();
  if trimmed.chars().count() < 2 || trimmed.chars().count() > MAX_EXTRACT_CHARS
  {
    return None;
  }
  if trimmed.starts_with("我不喜欢") || trimmed.starts_with("我讨厌") {
    return Some((MemoryKind::Semantic, &["偏好", "不喜欢"]));
  }
  if trimmed.starts_with("我喜欢")
    || trimmed.starts_with("我爱")
    || trimmed.starts_with("我偏好")
  {
    return Some((MemoryKind::Semantic, &["偏好", "喜欢"]));
  }
  if trimmed.starts_with("请记住")
    || trimmed.starts_with("记住")
    || trimmed.starts_with("记得")
  {
    return Some((MemoryKind::Semantic, &["记住"]));
  }
  if trimmed.starts_with("我的名字是")
    || trimmed.starts_with("我是")
    || trimmed.starts_with("我叫")
  {
    return Some((MemoryKind::Episodic, &["身份"]));
  }
  None
}

#[async_trait]
impl MemoryExtractor for RuleExtractor {
  /// 按 `messages` 切片顺序遍历，每条消息至多产出一条记录；
  /// `created_at` 填 0 占位，由投影器按 `ordinal / 1000` 回填。
  async fn extract(
    &self,
    session_key: &str,
    run_id: &str,
    messages: &[Message],
  ) -> RiboResult<Vec<MemoryRecord>> {
    let mut records = Vec::new();
    for (message_index, message) in messages.iter().enumerate() {
      let Some(text) = user_text(message) else {
        continue;
      };
      let Some((kind, tags)) = match_rule(&text) else {
        continue;
      };
      let ordinal = memory_ordinal(message_index, 0)?;
      records.push(MemoryRecord {
        id: memory_record_id(session_key, run_id, ordinal),
        ordinal,
        kind,
        session_key: session_key.to_string(),
        content: text.trim().to_string(),
        tags: tags.iter().map(|tag| (*tag).to_string()).collect(),
        source_run_id: run_id.to_string(),
        created_at: 0,
        importance: 0.6,
      });
    }
    Ok(records)
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use ra_agent::traits::user_text_message;
  use ra_core::message::{AssistantMessage, UserMessage};

  async fn extract_text(text: &str) -> RiboResult<Vec<MemoryRecord>> {
    let message = user_text_message(text);
    RuleExtractor
      .extract("s1", "r1", std::slice::from_ref(&message))
      .await
  }

  #[tokio::test]
  async fn matches_explicit_preference_and_identity() {
    let records = extract_text("  我喜欢喝咖啡  ").await.expect("extract");
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].content, "我喜欢喝咖啡");
    assert_eq!(records[0].kind, MemoryKind::Semantic);
    assert_eq!(records[0].tags, vec!["偏好", "喜欢"]);
    assert_eq!(records[0].created_at, 0);
    assert_eq!(records[0].importance, 0.6);

    let records = extract_text("我的名字是小明").await.expect("extract");
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].kind, MemoryKind::Episodic);
  }

  #[tokio::test]
  async fn negation_and_plain_text() {
    let records = extract_text("我不喜欢香菜").await.expect("extract");
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].tags, vec!["偏好", "不喜欢"]);

    let records = extract_text("今天天气不错").await.expect("extract");
    assert!(records.is_empty());
  }

  #[tokio::test]
  async fn ignores_assistant_and_long_text() {
    let assistant =
      Message::Assistant(AssistantMessage::empty("mock", "mock-model", 0));
    let records = RuleExtractor
      .extract("s1", "r1", std::slice::from_ref(&assistant))
      .await
      .expect("extract");
    assert!(records.is_empty());

    let long = format!("我喜欢{}", "很长的代码".repeat(60));
    let records = extract_text(&long).await.expect("extract");
    assert!(records.is_empty());
  }

  #[tokio::test]
  async fn ordinal_follows_message_slice_order() {
    let messages = vec![
      user_text_message("无关内容"),
      user_text_message("我喜欢茶"),
      user_text_message("我叫阿明"),
    ];
    let records = RuleExtractor
      .extract("sess-a", "r-1", &messages)
      .await
      .expect("extract");
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].ordinal, 1000);
    assert_eq!(records[1].ordinal, 2000);
    assert_eq!(records[0].id, memory_record_id("sess-a", "r-1", 1000));
  }

  #[test]
  fn blocks_content_is_joined() {
    let message = Message::User(UserMessage {
      visibility: None,
      content: UserContent::Blocks(vec![Content::Text(
        ra_core::message::TextContent {
          content: "记住带伞".to_string(),
          signature: None,
        },
      )]),
      timestamp: 0,
    });
    assert_eq!(user_text(&message).as_deref(), Some("记住带伞"));
  }
}
