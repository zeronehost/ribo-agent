//! Provider 兼容开关。
//!
//! 给「号称 OpenAI 兼容」的内网网关提供 per-provider 的小差异配置：
//! 不改代码、只改配置即可关闭网关不认的字段。四项开关：
//!
//! - [`CompatConfig::supports_usage_in_streaming`]：流式 usage 尾帧；
//! - [`CompatConfig::max_tokens_field`]：输出上限字段名；
//! - [`CompatConfig::supports_strict_mode`]：结构化输出 strict 语义；
//! - [`CompatConfig::prompt_cache`]：请求侧 prompt caching（当前仅
//!   Anthropic adapter 消费：system content block 附 `cache_control`）。
//!
//! 默认值全部等于未引入本模块前的行为：不声明 compat 的配置零变化。
//! 不做网关探测自动推断——内网环境探测请求本身可能被拒，显式声明更可靠。

/// 输出上限字段的线格式选择。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MaxTokensField {
  /// 各 adapter 维持现字段名与位置（chat = `max_tokens`，
  /// responses = `max_output_tokens`，anthropic = `max_tokens` 必填）。
  #[default]
  Auto,
  /// 显式下发 `max_tokens`。
  MaxTokens,
  /// 显式下发 `max_completion_tokens`。
  MaxCompletionTokens,
  /// 显式下发 `max_output_tokens`。
  MaxOutputTokens,
  /// 不下发输出上限（anthropic 必填字段不适用，装配期校验拒绝）。
  None,
}

impl MaxTokensField {
  /// 从配置字符串解析；大小写不敏感，`""` 等价 `auto`。
  ///
  /// 未认识的名字返回 `None`（调用方映射为配置错误，不静默忽略）。
  pub fn parse(raw: &str) -> Option<Self> {
    match raw.trim().to_ascii_lowercase().as_str() {
      "" | "auto" => Some(Self::Auto),
      "max_tokens" => Some(Self::MaxTokens),
      "max_completion_tokens" => Some(Self::MaxCompletionTokens),
      "max_output_tokens" => Some(Self::MaxOutputTokens),
      "none" => Some(Self::None),
      _ => None,
    }
  }

  /// 字段名（`None` 变体无字段名，返回 `"none"` 仅供展示）。
  pub fn as_str(&self) -> &'static str {
    match self {
      Self::Auto => "auto",
      Self::MaxTokens => "max_tokens",
      Self::MaxCompletionTokens => "max_completion_tokens",
      Self::MaxOutputTokens => "max_output_tokens",
      Self::None => "none",
    }
  }
}

/// per-provider 兼容开关集合。
///
/// `Default` 即未引入兼容开关前的现行为；adapter 构造时传入，
/// 请求体构造据此决定字段的下发与否与字段名。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompatConfig {
  /// 流式请求是否下发 `stream_options.include_usage`。
  /// `false` 时不下发；usage 缺失由 SSE 解析的既有兜底取 0，不判错。
  /// 只对 openai-chat 有意义（responses / anthropic 流式 usage 机制不同）。
  pub supports_usage_in_streaming: bool,
  /// 输出上限字段名选择（per-adapter 语义见各 adapter 文档）。
  pub max_tokens_field: MaxTokensField,
  /// 结构化输出是否下发 strict 语义。`false` 时格式约束仍下发
  ///（schema 照常），strict 键省略，靠 `structured_call` 本地校验兜底。
  pub supports_strict_mode: bool,
  /// 请求侧 prompt caching 开关。`true` 时 Anthropic adapter 在 system
  /// content block 的 text block 上附 `cache_control`（ephemeral，5 分钟
  /// 档）；OpenAI 系 adapter 无对应能力，静默跳过（debug 日志）。请求级
  /// `StreamOptions.cache_control` 显式设置时优先于本开关。
  pub prompt_cache: bool,
}

impl Default for CompatConfig {
  fn default() -> Self {
    Self {
      supports_usage_in_streaming: true,
      max_tokens_field: MaxTokensField::Auto,
      supports_strict_mode: true,
      prompt_cache: false,
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  /// 场景：默认值等于现行为（防漂移的核心断言）。
  #[test]
  fn defaults_preserve_current_behavior() {
    let compat = CompatConfig::default();
    assert!(compat.supports_usage_in_streaming);
    assert_eq!(compat.max_tokens_field, MaxTokensField::Auto);
    assert!(compat.supports_strict_mode);
    assert!(!compat.prompt_cache, "缓存开关默认关闭（零行为变化基线）");
  }

  /// 场景：配置字符串解析（含空串等价 auto 与大小写不敏感）。
  #[test]
  fn parse_covers_all_names_and_rejects_unknown() {
    for (raw, expected) in [
      ("", MaxTokensField::Auto),
      ("auto", MaxTokensField::Auto),
      ("MAX_TOKENS", MaxTokensField::MaxTokens),
      ("max_completion_tokens", MaxTokensField::MaxCompletionTokens),
      ("max_output_tokens", MaxTokensField::MaxOutputTokens),
      ("none", MaxTokensField::None),
    ] {
      assert_eq!(
        MaxTokensField::parse(raw),
        Some(expected),
        "parse({raw}) 应为 {expected:?}"
      );
    }
    assert_eq!(MaxTokensField::parse("bogus"), None);
    assert_eq!(
      MaxTokensField::parse("max_tokens "),
      Some(MaxTokensField::MaxTokens)
    );
  }
}
