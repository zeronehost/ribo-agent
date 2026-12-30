use super::*;

/// `response.function_call_arguments.delta`：参数片段累积。
pub(crate) fn args_delta(
  value: serde_json::Value,
  aggregator: &mut StreamAggregator,
  producer: &mut Option<ProviderEventStreamProducer>,
  state: &mut ResponsesState,
) -> LineFlow {
  let Ok(ev) = serde_json::from_value::<ArgsDeltaEvent>(value) else {
    return LineFlow::Continue;
  };
  if ev.delta.is_empty() {
    return LineFlow::Continue;
  }
  let Some(p) = producer.as_ref() else {
    return LineFlow::Terminated;
  };
  // 元信息优先按 item_id 回查（delta 帧通常不带 name / call_id）
  let meta = ev
    .item_id
    .as_ref()
    .and_then(|id| state.items_by_id.get(id))
    .or_else(|| state.items.get(&ev.output_index))
    .cloned();
  // 块已登记（output_item.added 已开块）时只续累积参数，
  // 否则补传入元信息以完成登记。
  let (call_id, name) = if aggregator.has_tool_block(ev.output_index) {
    (None, None)
  } else {
    meta.map_or((None, None), |meta| (Some(meta.call_id), Some(meta.name)))
  };
  state.args_started.insert(ev.output_index);
  state.saw_tool = true;
  if !matches!(
    aggregator.tool_delta(
      p,
      ev.output_index,
      call_id.as_deref(),
      name.as_deref(),
      Some(&ev.delta)
    ),
    LineFlow::Continue
  ) {
    return LineFlow::ConsumerGone;
  }
  LineFlow::Continue
}

/// `response.function_call_arguments.done`：与 item.done 同语义的收尾兜底。
pub(crate) fn args_done(
  value: serde_json::Value,
  aggregator: &mut StreamAggregator,
  producer: &mut Option<ProviderEventStreamProducer>,
  state: &mut ResponsesState,
) -> LineFlow {
  let Ok(ev) = serde_json::from_value::<ArgsDeltaEvent>(value) else {
    return LineFlow::Continue;
  };
  output_item_done(
    serde_json::json!({
      "output_index": ev.output_index,
      "item": {
        "type": "function_call",
        "arguments": ev.delta,
      },
    }),
    aggregator,
    producer,
    state,
  )
}

/// `response.incomplete` 的非长度原因（如 content_filter）终结为错误。
pub(crate) fn fail_incomplete(
  producer: &mut Option<ProviderEventStreamProducer>,
  aggregator: &StreamAggregator,
  reason: &str,
) -> LineFlow {
  tracing::warn!(reason = %reason, "responses stream incomplete");
  let message = aggregator.terminal_error(
    StopReason::Error,
    format!("response incomplete: {reason}"),
  );
  // content_filter → 内容安全码；其余按未分类错误
  let code = if reason == "content_filter" {
    Some(crate::error::CONTENT_FILTERED)
  } else {
    None
  };
  if let Some(p) = producer.take() {
    p.error(StopReason::Error, message, code);
  }
  LineFlow::Terminated
}

// 用量解析

/// Responses `usage` → 统一 [`Usage`]。
///
/// `input_tokens` 含缓存命中部分，而 [`Usage::input`] 语义为「未命中缓存的
/// 纯输入」，故做减去并 `max(0)` 防御规则漂移。
pub(crate) fn parse_usage(value: &serde_json::Value) -> Usage {
  let input_total = value
    .get("input_tokens")
    .and_then(serde_json::Value::as_i64)
    .unwrap_or(0);
  let output = value
    .get("output_tokens")
    .and_then(serde_json::Value::as_i64)
    .unwrap_or(0);
  let cache_read = value
    .get("input_tokens_details")
    .and_then(|details| details.get("cached_tokens"))
    .and_then(serde_json::Value::as_i64)
    .unwrap_or(0);
  let reasoning = value
    .get("output_tokens_details")
    .and_then(|details| details.get("reasoning_tokens"))
    .and_then(serde_json::Value::as_i64);
  let input = (input_total - cache_read).max(0);

  Usage {
    input,
    output,
    cache_read,
    cache_write: 0,
    cache_write_1h: None,
    reasoning,
    total_tokens: input + output + cache_read,
    cost: Default::default(),
  }
}

// 解析任务

/// Responses 流的 SSE 解析任务（适配器建流成功后调用）。
///
/// 生产者义务（`Start` 先行、每条路径恰好终结一次、`push` 失败即停止）
/// 全部落在共享骨架 [`parse_task::spawn_sse_task`]；方言私有状态
/// [`ResponsesState`] 由闭包捕获，随任务结束释放。
pub(crate) fn spawn_parse_task(
  response: reqwest::Response,
  producer: ProviderEventStreamProducer,
  cancel: CancelToken,
  provider: ProviderId,
  model: ModelId,
) {
  let mut state = ResponsesState::default();
  parse_task::spawn_sse_task(
    response,
    producer,
    cancel,
    provider,
    model,
    move |frame, aggregator, producer| {
      dispatch_frame(frame, aggregator, producer, &mut state)
    },
  );
}
