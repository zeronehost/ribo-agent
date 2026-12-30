use super::*;

// 线格式载荷（只声明读取所需字段）

/// `response.output_item.added` / `response.output_item.done` 载荷。
#[derive(Debug, serde::Deserialize)]
pub(crate) struct OutputItemEvent {
  #[serde(default)]
  pub(crate) output_index: usize,
  #[serde(default)]
  pub(crate) item: WireItem,
}

/// 顶层 output item（`message` / `function_call` / `reasoning` 等）。
#[derive(Debug, Default, serde::Deserialize)]
pub(crate) struct WireItem {
  #[serde(rename = "type", default)]
  pub(crate) item_type: String,
  #[serde(default)]
  pub(crate) id: Option<String>,
  #[serde(default)]
  pub(crate) call_id: Option<String>,
  #[serde(default)]
  pub(crate) name: Option<String>,
  #[serde(default)]
  pub(crate) arguments: Option<String>,
}

/// 文本 / 推理增量载荷（`delta` 为字符串）。
#[derive(Debug, Default, serde::Deserialize)]
pub(crate) struct DeltaEvent {
  #[serde(default)]
  pub(crate) delta: String,
}

/// `response.function_call_arguments.delta` 载荷。
#[derive(Debug, Default, serde::Deserialize)]
pub(crate) struct ArgsDeltaEvent {
  #[serde(default)]
  pub(crate) output_index: usize,
  #[serde(default)]
  pub(crate) item_id: Option<String>,
  #[serde(default)]
  pub(crate) delta: String,
}

/// `response.completed` / `response.incomplete` / `response.failed` 载荷。
#[derive(Debug, Default, serde::Deserialize)]
pub(crate) struct ResponseEvent {
  #[serde(default)]
  pub(crate) response: WireResponse,
}

/// 终结事件中的 response 对象。
#[derive(Debug, Default, serde::Deserialize)]
pub(crate) struct WireResponse {
  #[serde(default)]
  pub(crate) id: Option<String>,
  #[serde(default)]
  pub(crate) model: Option<String>,
  #[serde(default)]
  pub(crate) usage: Option<serde_json::Value>,
  #[serde(default)]
  pub(crate) incomplete_details: Option<IncompleteDetails>,
  #[serde(default)]
  pub(crate) error: Option<serde_json::Value>,
}

/// 未完成原因。
#[derive(Debug, serde::Deserialize)]
pub(crate) struct IncompleteDetails {
  #[serde(default)]
  pub(crate) reason: Option<String>,
}

// 单个流的聚合状态

/// 一次工具调用的元信息（id / 函数名可能只出现在 item 帧，不在 delta 帧）。
#[derive(Debug, Clone)]
pub(crate) struct ItemMeta {
  pub(crate) call_id: String,
  pub(crate) name: String,
}

/// Responses 流的额外状态。
#[derive(Debug, Default)]
pub(crate) struct ResponsesState {
  /// `output_index` → 元信息（聚合器的线格式下标即 output_index）。
  pub(crate) items: HashMap<usize, ItemMeta>,
  /// `item_id` → 元信息（delta 帧只带 item_id 时用于回查）。
  pub(crate) items_by_id: HashMap<String, ItemMeta>,
  /// 已收到参数增量的 output_index（用于 `output_item.done` 去重）。
  pub(crate) args_started: HashSet<usize>,
  /// 是否出现过工具调用（决定 `response.completed` 的 finish_reason）。
  pub(crate) saw_tool: bool,
}

// 帧分派

/// 事件名解析：优先 SSE 的 `event:` 行，缺省回退 JSON 载荷的 `type`。
pub(crate) fn event_kind<'a>(
  frame: &'a SseFrame,
  value: &'a serde_json::Value,
) -> Option<&'a str> {
  frame
    .event
    .as_deref()
    .filter(|name| !name.is_empty())
    .or_else(|| value.get("type").and_then(serde_json::Value::as_str))
}

/// 处理单帧，返回解析去向。
pub(crate) fn dispatch_frame(
  frame: &SseFrame,
  aggregator: &mut StreamAggregator,
  producer: &mut Option<ProviderEventStreamProducer>,
  state: &mut ResponsesState,
) -> LineFlow {
  // 哨兵兼容：少数网关仍在流末尾发 [DONE]
  if frame.data.trim() == "[DONE]" {
    aggregator.mark_done_sentinel();
    aggregator.finalize(producer);
    return LineFlow::Terminated;
  }

  // 载荷解析：非法 JSON → INVALID_RESPONSE 终结
  let value = match serde_json::from_str::<serde_json::Value>(&frame.data) {
    Ok(value) => value,
    Err(err) => {
      tracing::warn!(
        data_len = frame.data.len(),
        error = %err,
        "malformed responses sse frame"
      );
      return parse_task::invalid_response(
        producer,
        aggregator,
        format!("malformed sse data frame: {err}"),
      );
    }
  };

  // 事件名转为自有 String：后续分派需要按值移走 `value`
  let Some(kind) = event_kind(frame, &value).map(str::to_string) else {
    return LineFlow::Continue; // 无名帧：无可用语义，忽略
  };

  match kind.as_str() {
    // 元信息：response.created 只并入快照（Start 已由任务开头推送）
    "response.created" => {
      if let Ok(ev) = serde_json::from_value::<ResponseEvent>(value) {
        aggregator.set_meta(ev.response.id, ev.response.model);
      }
    }

    "response.output_item.added" => {
      return output_item_added(value, aggregator, producer, state);
    }

    "response.output_item.done" => {
      return output_item_done(value, aggregator, producer, state);
    }

    // 文本增量
    "response.output_text.delta" => {
      let Ok(ev) = serde_json::from_value::<DeltaEvent>(value) else {
        return LineFlow::Continue;
      };
      if ev.delta.is_empty() {
        return LineFlow::Continue;
      }
      let Some(p) = producer.as_ref() else {
        return LineFlow::Terminated;
      };
      if !matches!(aggregator.text_delta(p, &ev.delta), LineFlow::Continue) {
        return LineFlow::ConsumerGone;
      }
    }

    // 推理摘要 / 推理正文增量
    "response.reasoning_summary_text.delta"
    | "response.reasoning_text.delta" => {
      let Ok(ev) = serde_json::from_value::<DeltaEvent>(value) else {
        return LineFlow::Continue;
      };
      if ev.delta.is_empty() {
        return LineFlow::Continue;
      }
      let Some(p) = producer.as_ref() else {
        return LineFlow::Terminated;
      };
      if !matches!(aggregator.reasoning_delta(p, &ev.delta), LineFlow::Continue)
      {
        return LineFlow::ConsumerGone;
      }
    }

    // 工具调用参数增量
    "response.function_call_arguments.delta" => {
      return args_delta(value, aggregator, producer, state);
    }

    // 工具调用参数收尾（部分网关只在此帧给全量参数）
    "response.function_call_arguments.done" => {
      return args_done(value, aggregator, producer, state);
    }

    // 正常终结：completed / incomplete
    "response.completed" | "response.incomplete" => {
      let ev = match serde_json::from_value::<ResponseEvent>(value) {
        Ok(ev) => ev,
        Err(err) => {
          tracing::warn!(error = %err, "cannot parse responses terminal event");
          return parse_task::invalid_response(
            producer,
            aggregator,
            format!("cannot parse responses terminal event: {err}"),
          );
        }
      };
      aggregator.set_meta(ev.response.id, ev.response.model);
      if let Some(usage) = &ev.response.usage {
        aggregator.set_usage(parse_usage(usage));
      }
      // 正常完成无显式 stop reason：有工具调用即 ToolUse，否则 Stop；
      // incomplete 的 max_output_tokens 映射为 Length。
      aggregator.set_finish_reason(match kind.as_str() {
        "response.incomplete" => {
          match ev.response.incomplete_details.and_then(|d| d.reason) {
            Some(reason) if reason == "max_output_tokens" => "length",
            Some(reason) => {
              return fail_incomplete(producer, aggregator, &reason);
            }
            None => "stop",
          }
        }
        _ if state.saw_tool => "tool_calls",
        _ => "stop",
      });
      aggregator.mark_done_sentinel();
      aggregator.finalize(producer);
      return LineFlow::Terminated;
    }

    // 错误终结：response.failed
    "response.failed" => {
      let err = serde_json::from_value::<ResponseEvent>(value)
        .ok()
        .and_then(|ev| ev.response.error)
        .unwrap_or_else(|| serde_json::json!({ "message": "response failed" }));
      let code = map_provider_error(&err);
      let text = err
        .get("message")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("response failed");
      let msg = aggregator.terminal_error(StopReason::Error, text);
      if let Some(p) = producer.take() {
        p.error(StopReason::Error, msg, code);
      }
      return LineFlow::Terminated;
    }

    // 错误终结：顶层 error 事件
    "error" => {
      let code = map_provider_error(&value);
      let text = value
        .get("message")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("provider reported an error");
      let msg = aggregator.terminal_error(StopReason::Error, text);
      if let Some(p) = producer.take() {
        p.error(StopReason::Error, msg, code);
      }
      return LineFlow::Terminated;
    }

    other => {
      // 其余事件（content_part.*、output_text.done 等）不改变聚合状态
      tracing::debug!(event = %other, "responses: ignoring event");
    }
  }

  LineFlow::Continue
}

/// `response.output_item.added`：工具调用 item 登记 id / 函数名并开块。
pub(crate) fn output_item_added(
  value: serde_json::Value,
  aggregator: &mut StreamAggregator,
  producer: &mut Option<ProviderEventStreamProducer>,
  state: &mut ResponsesState,
) -> LineFlow {
  let ev = match serde_json::from_value::<OutputItemEvent>(value) {
    Ok(ev) => ev,
    Err(err) => {
      return parse_task::invalid_response(
        producer,
        aggregator,
        format!("cannot parse output_item event: {err}"),
      );
    }
  };
  if ev.item.item_type != "function_call" {
    tracing::debug!(
      item_type = %ev.item.item_type,
      "responses: non tool-call output item"
    );
    return LineFlow::Continue;
  }

  let Some(p) = producer.as_ref() else {
    return LineFlow::Terminated;
  };
  // 回灌工具结果时需要的是 call_id（item.id 是 Responses 内部 item 标识）
  let call_id = ev
    .item
    .call_id
    .clone()
    .or_else(|| ev.item.id.clone())
    .unwrap_or_default();
  let name = ev.item.name.clone().unwrap_or_default();
  let meta = ItemMeta {
    call_id: call_id.clone(),
    name: name.clone(),
  };
  state.items.insert(ev.output_index, meta.clone());
  if let Some(item_id) = &ev.item.id {
    state.items_by_id.insert(item_id.clone(), meta);
  }
  state.saw_tool = true;

  // 参数增量先于 added 帧到达的网关：块已存在，不得重复拼接 id / name
  let (id_fragment, name_fragment) =
    if aggregator.has_tool_block(ev.output_index) {
      (None, None)
    } else {
      (Some(call_id.as_str()), Some(name.as_str()))
    };
  if !matches!(
    aggregator.tool_delta(p, ev.output_index, id_fragment, name_fragment, None),
    LineFlow::Continue
  ) {
    return LineFlow::ConsumerGone;
  }

  // 少数网关在 added 帧就带完整 arguments
  if let Some(args) = ev.item.arguments.filter(|args| !args.is_empty()) {
    if !matches!(
      aggregator.tool_delta(p, ev.output_index, None, None, Some(&args)),
      LineFlow::Continue
    ) {
      return LineFlow::ConsumerGone;
    }
    state.args_started.insert(ev.output_index);
  }
  LineFlow::Continue
}

/// `response.output_item.done`：仅在从未收到参数增量时补喂完整参数。
pub(crate) fn output_item_done(
  value: serde_json::Value,
  aggregator: &mut StreamAggregator,
  producer: &mut Option<ProviderEventStreamProducer>,
  state: &mut ResponsesState,
) -> LineFlow {
  let Ok(ev) = serde_json::from_value::<OutputItemEvent>(value) else {
    return LineFlow::Continue;
  };
  if ev.item.item_type != "function_call"
    || state.args_started.contains(&ev.output_index)
  {
    return LineFlow::Continue;
  }
  let Some(args) = ev.item.arguments.filter(|args| !args.is_empty()) else {
    return LineFlow::Continue;
  };
  let Some(p) = producer.as_ref() else {
    return LineFlow::Terminated;
  };
  // 块已由 earlier 帧登记时不得重复传入 id / name（聚合器按片段拼接）
  let (call_id, name) = if aggregator.has_tool_block(ev.output_index) {
    (None, None)
  } else {
    state
      .items
      .get(&ev.output_index)
      .map_or((None, None), |meta| {
        (Some(meta.call_id.clone()), Some(meta.name.clone()))
      })
  };
  state.args_started.insert(ev.output_index);
  state.saw_tool = true;
  if !matches!(
    aggregator.tool_delta(
      p,
      ev.output_index,
      call_id.as_deref(),
      name.as_deref(),
      Some(&args)
    ),
    LineFlow::Continue
  ) {
    return LineFlow::ConsumerGone;
  }
  LineFlow::Continue
}
