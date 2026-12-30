use super::*;

/// 把降级链摘要附加到最终错误上（区分 attempts / switched / degraded）。
///
/// 不改错误码，仅在 message 末尾追加摘要段，并保留原错误的全部
/// context，供上层继续分类与排障。`degraded: none (reason)` 仅在
/// 零候选（解析期落空）时追加。
pub(crate) fn with_chain_summary(
  err: RiboError,
  chain: &[String],
  reason: Option<DegradeReason>,
) -> RiboError {
  let mut message = err.message().to_string();
  if !chain.is_empty() {
    message.push_str("; fallback chain: ");
    message.push_str(&chain.join("; "));
  }
  if let Some(reason) = reason {
    message.push_str(&format!("; degraded: none ({})", reason.as_str()));
  }
  let mut rebuilt = pre_stream(err.code(), message);
  if let Some(ctx) = err.context() {
    for (k, v) in ctx.iter() {
      rebuilt = rebuilt.with_context(k, v.clone());
    }
  }
  rebuilt
}
