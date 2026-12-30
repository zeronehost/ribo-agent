use super::*;

impl ReplayTimeline {
  /// 列出全部 run（按文件序）。`closed` 按 run_end 闭合标记判定。
  pub fn list_runs(&self) -> Vec<RunSummary> {
    let mut order: Vec<String> = Vec::new();
    let mut index: HashMap<String, RunSummary> = HashMap::new();
    for message in &self.messages {
      match index.get_mut(&message.run_id) {
        Some(summary) => {
          summary.last_line = message.line;
          summary.message_count += 1;
        }
        None => {
          order.push(message.run_id.clone());
          index.insert(
            message.run_id.clone(),
            RunSummary {
              run_id: message.run_id.clone(),
              first_line: message.line,
              last_line: message.line,
              message_count: 1,
              closed: false,
            },
          );
        }
      }
    }
    for landmark in &self.landmarks {
      if let Landmark::RunEnd { run_id, .. } = landmark
        && let Some(summary) = index.get_mut(run_id)
      {
        summary.closed = true;
      }
    }
    order
      .into_iter()
      .filter_map(|run_id| index.remove(&run_id))
      .collect()
  }

  /// 选定回放的消息集：`leaf` 有值时取该节点路径；缺省沿活跃叶
  /// （最后一条 message 记录）路径。旧会话（无 id）按文件序线性
  /// 回放整个文件，返回的布尔值即 legacy 标注。
  ///
  /// parent 解析与 `collect_replay` 同语义：`parent_id` null / 缺失
  /// = 线性尾部（文件序前一条），显式 id = 分支挂接；悬空父节点
  /// 回溯止于该处（按根处理）。
  pub fn select_messages(
    &self,
    leaf: Option<&str>,
  ) -> (Vec<&TimelineMessage>, bool) {
    if self.legacy {
      return (self.messages.iter().collect(), true);
    }
    let by_index: HashMap<&str, usize> = self
      .messages
      .iter()
      .enumerate()
      .map(|(index, message)| (message.id.as_str(), index))
      .collect();
    let start_index = match leaf {
      Some(id) => by_index.get(id).copied().unwrap_or(self.messages.len() - 1),
      // 未知名按活跃叶兜底（与回滚解析同规则）
      None => self.messages.len() - 1,
    };
    let mut path = Vec::new();
    let mut cursor = Some(start_index);
    while let Some(index) = cursor {
      let message = &self.messages[index];
      path.push(message);
      cursor = match &message.parent_id {
        Some(parent) => by_index.get(parent.as_str()).copied(),
        None => {
          if index > 0 {
            Some(index - 1)
          } else {
            None
          }
        }
      };
    }
    path.reverse();
    (path, false)
  }

  /// 按行序合并消息与界标（回放事件的遍历序）。
  pub(crate) fn merged_items<'a>(
    &'a self,
    selected: &'a [&'a TimelineMessage],
  ) -> Vec<TimelineItem<'a>> {
    let mut items: Vec<TimelineItem<'a>> = selected
      .iter()
      .map(|message| TimelineItem::Message(message))
      .collect();
    for landmark in &self.landmarks {
      items.push(TimelineItem::Landmark(landmark));
    }
    items.sort_by_key(|item| match item {
      TimelineItem::Message(message) => message.line,
      TimelineItem::Landmark(landmark) => landmark.line(),
    });
    items
  }
}

/// 从选定的消息集重建回放事件序列。
///
/// `selected` 是叶路径（未按 run 过滤）的消息；`run` 有值时只保留该
/// run 的消息，界标归属规则：
/// - `run_end` / `partial` 自带 run_id，仅保留匹配该 run 的；
/// - `compaction` 不带 run_id，按消息区间近似归属并标注 `approximate`；
/// - 区间末尾延伸到该 run 的 `run_end` 行（闭合标记在末条消息之后）。
///
/// 工具配对键是 `tool_call_id`：并行批的结果完成序与源顺序解耦，
/// 按 id 配对才能还原正确对应。
pub fn build_events(
  timeline: &ReplayTimeline,
  selected: &[&TimelineMessage],
  run: Option<&str>,
) -> Vec<ReplayEvent> {
  let mut events = Vec::new();
  // 待配对的发起调用：call_id → 工具名
  let mut pending: Vec<(String, String)> = Vec::new();
  // 界标归属区间：无 run 过滤 = 全路径首末行；按 run 过滤 = 该 run
  // 自己的消息行区间（末尾延伸到该 run 的闭合标记行）
  let (first_line, last_line) = match run {
    Some(run) => {
      let run_lines: Vec<usize> = selected
        .iter()
        .filter(|message| message.run_id == run)
        .map(|message| message.line)
        .collect();
      let first = run_lines.first().copied().unwrap_or(0);
      let mut last = run_lines.last().copied().unwrap_or(0);
      for landmark in &timeline.landmarks {
        if let Landmark::RunEnd { line, run_id, .. } = landmark
          && run_id == run
        {
          last = last.max(*line);
        }
      }
      (first, last)
    }
    None => (
      selected.first().map(|m| m.line).unwrap_or(0),
      selected.last().map(|m| m.line).unwrap_or(0),
    ),
  };

  for item in timeline.merged_items(selected) {
    match item {
      TimelineItem::Landmark(landmark) => {
        // 界标归属过滤：
        // - 无 run 过滤 → 全部界标（会话级分隔线）；
        // - 带 run_id 的界标（run_end / partial）→ run 匹配才收；
        // - compaction 无 run_id → 位于区间内，或紧邻该 run 首条消息
        //   之前（压缩记录写在上一个 run_end 与本次请求之间，
        //   标注 approximate）。
        let include = match run {
          None => true,
          Some(_) => match landmark.owned_run_id() {
            Some(owned) => run == Some(owned),
            None => {
              let line = landmark.line();
              let in_span = line >= first_line && line <= last_line;
              let directly_precedes = line < first_line
                && !timeline
                  .messages
                  .iter()
                  .any(|m| m.line > line && m.line < first_line);
              in_span || directly_precedes
            }
          },
        };
        if !include {
          continue;
        }
        let approximate = matches!(landmark, Landmark::Compaction { .. });
        events.push(ReplayEvent::Landmark {
          ts: landmark.ts(),
          kind: landmark_view(landmark),
          approximate,
        });
      }
      TimelineItem::Message(message) => {
        // run 过滤：非该 run 的消息跳过（界标归属区间仍覆盖全路径）
        if run.is_some_and(|run| run != message.run_id) {
          continue;
        }
        match &message.message {
          Message::User(user) => {
            events.push(ReplayEvent::UserInput {
              ts: message.ts,
              text: user_content_text(&user.content),
            });
          }
          Message::Assistant(assistant) => {
            let mut tool_calls = Vec::new();
            for block in &assistant.content {
              if let Content::ToolCall(call) = block {
                tool_calls.push(ToolCallView {
                  call_id: call.id.clone(),
                  tool: call.name.clone(),
                  args: call.arguments.to_string(),
                });
                pending.push((call.id.clone(), call.name.clone()));
              }
            }
            events.push(ReplayEvent::MessageEnd {
              ts: message.ts,
              model: assistant
                .response_model
                .clone()
                .unwrap_or_else(|| assistant.model.clone()),
              text: content_text(&assistant.content),
              tool_calls: tool_calls.clone(),
            });
            // ToolExecutionStart：每个调用一条（参数全文）
            for call in &tool_calls {
              events.push(ReplayEvent::ToolStart {
                ts: message.ts,
                call_id: call.call_id.clone(),
                tool: call.tool.clone(),
                args: call.args.clone(),
              });
            }
          }
          Message::ToolResult(result) => {
            let unpaired = !pending
              .iter()
              .any(|(call_id, _)| call_id == &result.tool_call_id);
            let tool = pending
              .iter()
              .find(|(call_id, _)| call_id == &result.tool_call_id)
              .map(|(_, name)| name.clone())
              .unwrap_or_else(|| result.tool_name.clone());
            if !unpaired {
              pending.retain(|(call_id, _)| call_id != &result.tool_call_id);
            }
            events.push(ReplayEvent::ToolEnd {
              ts: message.ts,
              call_id: result.tool_call_id.clone(),
              tool,
              // 全文入事件（渲染层截断）；`t` 键看完整内容
              summary: content_text(&result.content),
              is_error: result.is_error,
              unpaired,
            });
          }
        }
      }
    }
  }
  events
}

/// 界标 → 视图投影。
pub(crate) fn landmark_view(landmark: &Landmark) -> LandmarkView {
  match landmark {
    Landmark::Compaction {
      checkpoint,
      model,
      kept_message_ids,
      ..
    } => LandmarkView::Compaction {
      checkpoint: checkpoint.clone(),
      model: model.clone(),
      kept_count: kept_message_ids.as_ref().map(std::vec::Vec::len),
    },
    Landmark::RunEnd { run_id, .. } => LandmarkView::RunEnd {
      run_id: run_id.clone(),
    },
    Landmark::Partial {
      run_id,
      message_count,
      ..
    } => LandmarkView::Partial {
      run_id: run_id.clone(),
      message_count: *message_count,
    },
  }
}

/// 压缩前后对比视图。
///
/// 原始视图 = 界标之前的全部 message 记录（当时的完整历史）；
/// 压缩视图 = 摘要文本 + 保留的近期消息（当时实际送入模型的序列）。
/// `kept_message_ids` 有值时按记录精确重建；无该字段（旧记录）按
/// 「界标之后的消息」近似重建并标注——重建精度与压缩配置耦合，
/// 用户此后改过 `[compression]` 时近似视图可能偏离历史真实。
#[derive(Debug, Clone, PartialEq)]
pub struct CompactionDiff {
  /// 摘要文本。
  pub summary: String,
  /// 摘要模型。
  pub model: String,
  /// 保留的近期消息（原始视图的子序列）。
  pub kept: Vec<Message>,
  /// 重建是否精确（记录带 `kept_message_ids`）。
  pub exact: bool,
  /// 被移出的消息条数（原始视图 − 保留集）。
  pub removed: usize,
}

impl ReplayTimeline {
  /// 计算选定消息集所覆盖范围内最后一次压缩的对比视图。
  ///
  /// 范围内没有 compaction 界标时尝试尾部兜底：压缩记录写在选定
  /// 范围之后且其后没有任何消息记录（即下一次请求装配时刚写入、
  /// 尚无 run 消费），它就是当前选定集的尾部压缩。都没有 → `None`。
  pub fn compaction_diff(
    &self,
    selected: &[&TimelineMessage],
  ) -> Option<CompactionDiff> {
    let last_line = selected.last()?.line;
    let in_range = self.landmarks.iter().rev().find(|landmark| {
      matches!(landmark, Landmark::Compaction { .. })
        && landmark.line() <= last_line
    });
    let tail = in_range.or_else(|| {
      let after = self.landmarks.iter().rev().find(|landmark| {
        matches!(landmark, Landmark::Compaction { .. })
          && landmark.line() > last_line
      })?;
      let line = after.line();
      if self.messages.iter().any(|message| message.line > line) {
        return None;
      }
      Some(after)
    });
    let Landmark::Compaction {
      line,
      model,
      summary,
      kept_message_ids,
      ..
    } = tail?
    else {
      return None;
    };

    let before = self
      .messages
      .iter()
      .filter(|message| message.line < *line)
      .count();
    let kept = match kept_message_ids {
      Some(ids) => {
        // 精确重建：按记录里的 id 取消息（保持文件序）
        self
          .messages
          .iter()
          .filter(|message| ids.contains(&message.id))
          .map(|message| message.message.clone())
          .collect::<Vec<_>>()
      }
      None => {
        // 近似重建：界标之后、选定范围之内的消息
        selected
          .iter()
          .filter(|message| message.line > *line)
          .map(|message| message.message.clone())
          .collect::<Vec<_>>()
      }
    };
    let kept_len = kept_message_ids
      .as_ref()
      .map_or(kept.len(), std::vec::Vec::len);
    Some(CompactionDiff {
      summary: summary.clone(),
      model: model.clone(),
      kept,
      exact: kept_message_ids.is_some(),
      removed: before.saturating_sub(kept_len),
    })
  }
}

/// 用户消息文本：纯文本形态直接取；块形态取全部文本块。
pub(crate) fn user_content_text(content: &UserContent) -> String {
  match content {
    UserContent::Text(text) => text.clone(),
    UserContent::Blocks(blocks) => content_text(blocks),
  }
}

/// 取内容块的文本（助手文本 / 工具结果摘要共用）。
pub(crate) fn content_text(content: &[Content]) -> String {
  content
    .iter()
    .filter_map(|block| match block {
      Content::Text(text) => Some(text.content.as_str()),
      _ => None,
    })
    .collect::<Vec<_>>()
    .join("\n")
}

/// 按字符截断（超长加省略号标注）；渲染层用，事件本体存全文。
pub fn truncate_chars(text: &str, max: usize) -> String {
  if text.chars().count() <= max {
    return text.to_string();
  }
  let mut out: String = text.chars().take(max).collect();
  out.push('…');
  out
}
