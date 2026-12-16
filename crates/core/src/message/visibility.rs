//! 消息的上下文可见性模型。

/// 一条消息在对话上下文中的可见范围。
///
/// 本类型只表达「是否进入发给模型的上下文」，不改变消息在会话转录、
/// UI 历史与回放中的呈现：标记为 [`UiOnly`](Self::UiOnly) 的消息仍会
/// 持久化、可在 UI 查看，但上下文装配阶段会将其过滤，不占用 token
/// 预算、不参与压缩摘要。
///
/// 可见性以 `Option<MessageVisibility>` 承载：`None` 表示缺省的「对模型
/// 可见」，序列化时省略该字段，故旧会话记录与旧版请求体无需迁移。
///
/// # Examples
///
/// ```
/// use ra_core::message::MessageVisibility;
///
/// let visibility = MessageVisibility::UiOnly;
/// assert_eq!(serde_json::to_string(&visibility).unwrap(), "\"uiOnly\"");
/// ```
#[derive(
  Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "camelCase")]
pub enum MessageVisibility {
  /// 仅 UI 可见，不进入发给模型的上下文。
  UiOnly,
}
