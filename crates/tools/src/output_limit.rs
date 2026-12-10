//! 工具输出进入模型上下文前的统一截断层。
//!
//! 内置 fs 工具各自有预览上限（见 `builtin/fs/constants.rs`），但插件工具与
//! 未来新增工具没有统一防线，单条超长输出能把上下文窗口撑爆。本模块提供
//! 所有工具结果共用的「行 + 字节」双限截断，切点保证落在 UTF-8 字符边界。

use std::collections::HashMap;

use crate::types::ToolOutput;

/// 截断方向：保留开头还是结尾。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TruncateStrategy {
  /// 保留开头，适合日志、列表这类摘要在前的输出。
  Head,
  /// 保留结尾，适合尾部含结论或错误栈的输出。
  Tail,
}

/// 单个工具文本输出的上限。两个维度都为 0 表示不截断（逃生舱口）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolOutputLimit {
  /// 单个文本块最多保留的行数，0 = 不按行限制。
  pub max_lines: usize,
  /// 单个文本块最多保留的字节数，0 = 不按字节限制。
  pub max_bytes: usize,
  /// 截断方向。
  pub strategy: TruncateStrategy,
}

impl Default for ToolOutputLimit {
  /// 默认与内置 fs 工具自身上限同量级：1000 行 / 256 KiB，保留开头。
  ///
  /// 统一层的定位是「防失控兜底」，不是收紧常规输出——默认值不应让现有
  /// 工具结果行为发生突变，只在插件等超长输出出现时才生效。
  fn default() -> Self {
    Self {
      max_lines: 1000,
      max_bytes: 256 * 1024,
      strategy: TruncateStrategy::Head,
    }
  }
}

/// 一次截断的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Truncated {
  /// 截断后的文本。
  pub text: String,
  /// 是否发生了截断。
  pub changed: bool,
}

/// 按行截断：Head 取前 N 行，Tail 取后 N 行。
///
/// 按 `'\n'` 计数；末尾换行不额外算一行。
fn truncate_lines(
  text: &str,
  max_lines: usize,
  strategy: TruncateStrategy,
) -> String {
  if max_lines == 0 {
    return text.to_string();
  }
  let total = text.bytes().filter(|&b| b == b'\n').count() + 1;
  if total <= max_lines {
    return text.to_string();
  }
  match strategy {
    TruncateStrategy::Head => {
      let mut kept = 0;
      let mut end = text.len();
      for (idx, ch) in text.char_indices() {
        if ch == '\n' {
          kept += 1;
          if kept == max_lines {
            end = idx + 1;
            break;
          }
        }
      }
      text[..end].to_string()
    }
    TruncateStrategy::Tail => {
      // boundaries 为每个换行后的起点；保留最后 max_lines 行时，起点是
      // 倒数第 max_lines+1 个边界（文本开头视为 0）。
      let mut boundaries: Vec<usize> = text
        .char_indices()
        .filter(|(_, ch)| *ch == '\n')
        .map(|(i, _)| i + 1)
        .collect();
      boundaries.push(text.len());
      let skip = boundaries.len().saturating_sub(max_lines + 1);
      let start = if skip == 0 { 0 } else { boundaries[skip - 1] };
      text[start..].to_string()
    }
  }
}

/// 按字节截断，切点落在 UTF-8 字符边界。
///
/// `max_bytes == 0` 表示不按字节限制。Head 从头取不超过上限的最长前缀，
/// Tail 从尾取不超过上限的最长后缀，两者都在字符边界结束。
fn truncate_bytes(
  text: &str,
  max_bytes: usize,
  strategy: TruncateStrategy,
) -> String {
  if max_bytes == 0 || text.len() <= max_bytes {
    return text.to_string();
  }
  match strategy {
    TruncateStrategy::Head => {
      // char_indices 返回每个字符起始字节；找最后一个 <= max_bytes 的边界。
      let mut end = 0;
      for (idx, _) in text.char_indices() {
        if idx <= max_bytes {
          end = idx;
        } else {
          break;
        }
      }
      // end 停在最后一个起点 <= max_bytes 的字符边界，切片必然合法。
      text[..end].to_string()
    }
    TruncateStrategy::Tail => {
      // 从尾向前找第一个使后缀长度 <= max_bytes 的字符边界。
      let mut start = text.len();
      for (idx, _) in text.char_indices().rev() {
        if text.len() - idx <= max_bytes {
          start = idx;
        } else {
          break;
        }
      }
      text[start..].to_string()
    }
  }
}

/// 对单个文本块执行双限截断，返回截断后文本与是否变化的标记。
///
/// 两个维度都触发时只追加一条汇总提示（先按行、再按字节），避免提示本身
/// 占用上下文。`max_lines` 与 `max_bytes` 都为 0 时原样返回。
pub fn truncate_text(
  text: &str,
  limit: &ToolOutputLimit,
  tool: &str,
) -> Truncated {
  if limit.max_lines == 0 && limit.max_bytes == 0 {
    return Truncated {
      text: text.to_string(),
      changed: false,
    };
  }
  let by_lines = truncate_lines(text, limit.max_lines, limit.strategy);
  let by_bytes = truncate_bytes(&by_lines, limit.max_bytes, limit.strategy);
  let changed = by_bytes.len() < text.len();
  if !changed {
    return Truncated {
      text: text.to_string(),
      changed: false,
    };
  }
  let marker = format!(
    "\n[... truncated: lines={}, bytes={}, tool={}]",
    limit.max_lines, limit.max_bytes, tool
  );
  Truncated {
    text: format!("{by_bytes}{marker}"),
    changed: true,
  }
}

/// 按工具名查询上限：精确匹配优先，未命中用默认。
pub fn limit_for<'a>(
  tool: &str,
  default: &'a ToolOutputLimit,
  per_tool: &'a HashMap<String, ToolOutputLimit>,
) -> &'a ToolOutputLimit {
  per_tool.get(tool).unwrap_or(default)
}

/// 对一个工具输出的文本块列表执行截断，图片块不动，签名从原文继承。
pub fn truncate_outputs(
  outputs: &mut [ToolOutput],
  limit: &ToolOutputLimit,
  tool: &str,
) {
  for output in outputs.iter_mut() {
    if let ToolOutput::Text(text) = output {
      let truncated = truncate_text(&text.content, limit, tool);
      if truncated.changed {
        text.content = truncated.text;
      }
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn limit(
    lines: usize,
    bytes: usize,
    strategy: TruncateStrategy,
  ) -> ToolOutputLimit {
    ToolOutputLimit {
      max_lines: lines,
      max_bytes: bytes,
      strategy,
    }
  }

  #[test]
  fn head_truncates_to_first_n_lines() {
    let text = "l1\nl2\nl3\nl4\n";
    let out = truncate_text(text, &limit(2, 0, TruncateStrategy::Head), "t");
    assert!(out.text.starts_with("l1\nl2\n"));
    assert!(out.text.contains("[... truncated:"));
    assert!(out.changed);
  }

  #[test]
  fn tail_truncates_to_last_n_lines() {
    let text = "l1\nl2\nl3\nl4\n";
    let out = truncate_text(text, &limit(2, 0, TruncateStrategy::Tail), "t");
    assert!(out.text.starts_with("l3\nl4\n"));
    assert!(out.changed);
  }

  #[test]
  fn utf8_boundary_never_panics() {
    // 中文（3 字节）+ emoji（4 字节）混合，字节上限落在字符中间。
    let text = "中文测试😀abcdefgh".repeat(50);
    let out = truncate_text(&text, &limit(0, 37, TruncateStrategy::Head), "t");
    assert!(out.changed);
    // 截断后的正文（去掉提示行）必须是合法 UTF-8，无替换字符。
    let body = out.text.split("\n[... truncated:").next().unwrap();
    assert!(!body.contains('\u{FFFD}'));
    assert!(String::from_utf8(body.as_bytes().to_vec()).is_ok());
    // Tail 方向同样安全。
    let tail = truncate_text(&text, &limit(0, 37, TruncateStrategy::Tail), "t");
    let body = tail.text.split("\n[... truncated:").next().unwrap();
    assert!(!body.contains('\u{FFFD}'));
  }

  #[test]
  fn single_long_line_is_partially_kept() {
    let text = "x".repeat(200);
    let out =
      truncate_text(&text, &limit(1000, 64, TruncateStrategy::Head), "t");
    let body = out.text.split("\n[... truncated:").next().unwrap();
    assert_eq!(body.len(), 64);
    assert!(out.changed);
  }

  #[test]
  fn both_limits_first_hit_wins() {
    let text = "a\nb\nc\nd\ne\n".repeat(10);
    let out = truncate_text(&text, &limit(2, 8, TruncateStrategy::Head), "t");
    // 只追加一条提示。
    assert_eq!(out.text.matches("[... truncated:").count(), 1);
  }

  #[test]
  fn zero_limits_pass_through() {
    let text = "anything\nwith lines";
    let out = truncate_text(text, &limit(0, 0, TruncateStrategy::Head), "t");
    assert_eq!(out.text, text);
    assert!(!out.changed);
  }

  #[test]
  fn image_output_untouched() {
    use ra_core::message::ImageContent;
    let image = ToolOutput::Image(ImageContent {
      data: "AAAA".to_string(),
      mime_type: "image/png".to_string(),
    });
    let mut outputs = vec![image];
    truncate_outputs(&mut outputs, &limit(1, 2, TruncateStrategy::Head), "t");
    match &outputs[0] {
      ToolOutput::Image(img) => assert_eq!(img.data, "AAAA"),
      _ => panic!("image must stay image"),
    }
  }

  #[test]
  fn per_tool_override_wins_over_default() {
    let default = limit(100, 1000, TruncateStrategy::Head);
    let mut per_tool = HashMap::new();
    per_tool.insert(
      "verbose".to_string(),
      limit(10, 100, TruncateStrategy::Tail),
    );
    assert_eq!(limit_for("verbose", &default, &per_tool).max_lines, 10);
    assert_eq!(limit_for("other", &default, &per_tool).max_lines, 100);
  }
}
