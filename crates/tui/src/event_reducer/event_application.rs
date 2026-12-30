use super::*;

/// `AgentEvent` → `AppState` 映射。
pub fn apply_event(state: &mut AppState, event: &AgentEvent) {
  match event {
    // 压缩痕迹进对话流（持久气泡，不显示摘要内容 / 截断条数）；
    // 失败回退同样留痕（黄色提示）。Compaction 与 AgentStart
    // 同批到达，瞬时状态在即时渲染下不可见，气泡是唯一可见载体。
    AgentEvent::Compaction { failed } => {
      state
        .chat
        .push(ChatBubbleBody::Compaction { failed: *failed });
    }
    AgentEvent::AgentStart | AgentEvent::TurnStart => {
      state.status.in_flight = true;
      state.turn_progress = TurnProgress::default();
    }
    AgentEvent::MessageStart { message } => match message {
      ra_core::message::Message::User(user) => {
        let text = match &user.content {
          ra_core::message::UserContent::Text(t) => t.clone(),
          ra_core::message::UserContent::Blocks(blocks) => blocks
            .iter()
            .filter_map(|b| match b {
              ra_core::message::Content::Text(t) => Some(t.content.clone()),
              _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        };
        state.chat.push(ChatBubbleBody::User(text));
      }
      ra_core::message::Message::Assistant(assistant) => {
        state.chat.streaming_thinking_id = None;
        let id = state.chat.push(ChatBubbleBody::Assistant {
          text: String::new(),
          error: None,
        });
        state.chat.streaming_id = Some(id);
        apply_partial(state, id, assistant);
      }
      ra_core::message::Message::ToolResult(result) => {
        // 回灌消息按源序到达。若 ToolExecutionStart/End 已按调用序
        // 插入并更新了同名气泡，则此处只更新、不重复插入（按 call_id
        // 关联）；无对应气泡才新建（兼容取消/脱敏回灌等边缘路径）。
        let text = render_helpers::join_text(&result.content);
        let lines_summary = take_lines_summary(
          &mut state.pending_tool_lines,
          &result.tool_name,
          &result.tool_call_id,
          result.details.as_ref(),
          &text,
        );
        let bubble_id = state
          .chat
          .tool_bubble_index(&result.tool_call_id)
          .and_then(|pos| {
            let bubble = state.chat.messages.get_mut(pos)?;
            let mut meta = None;
            if let ChatBubbleBody::ToolResult {
              text: slot,
              is_error,
              running,
              subagent,
              lines_summary: slot_summary,
              ..
            } = &mut bubble.body
            {
              *slot = text.clone();
              *is_error = result.is_error;
              *running = false;
              *slot_summary = lines_summary.clone();
              meta = subagent.take();
            }
            if let Some(mut meta) = meta {
              let (outcome, session_key) =
                subagent_details(result.details.as_ref());
              meta.outcome = outcome.or(meta.outcome);
              meta.session_key = session_key.or(meta.session_key);
              if let ChatBubbleBody::ToolResult { subagent, .. } =
                &mut bubble.body
              {
                *subagent = Some(meta);
              }
            }
            Some(bubble.id)
          });
        if let Some(id) = bubble_id {
          state.chat.invalidate_cache(id);
        } else {
          state.chat.push(ChatBubbleBody::ToolResult {
            call_id: Some(result.tool_call_id.clone()),
            tool: result.tool_name.clone(),
            text,
            is_error: result.is_error,
            running: false,
            subagent: subagent_meta(
              &result.tool_name,
              None,
              result.details.as_ref(),
            ),
            lines_summary,
          });
        }
      }
    },
    AgentEvent::MessageUpdate { partial } => {
      // 自持快照直写流式气泡（不碰 CLI render.rs 的 MessageBaseline）
      if let Some(id) = state.chat.streaming_id {
        apply_partial(state, id, partial);
      }
    }
    AgentEvent::MessageEnd { message } => {
      if let ra_core::message::Message::Assistant(assistant) = message {
        let id = state.chat.streaming_id.unwrap_or_else(|| {
          state.chat.push(ChatBubbleBody::Assistant {
            text: String::new(),
            error: None,
          })
        });
        // let-chains 合并双重判断
        if let Some(bubble) = state.chat.bubble_mut(id)
          && let ChatBubbleBody::Assistant { text, error } = &mut bubble.body
        {
          *text = render_helpers::join_text(&assistant.content);
          *error = assistant.error_message.clone();
        }
        // 终态消息可能与最后一个流式快照不同：必须失效行数缓存，
        // 否则新增行的高度按旧缓存算 → 末尾内容被截（回合结束丢失）
        state.chat.invalidate_cache(id);
        // 流式期间是否已建立推理气泡；避免与下方终态补建重复
        let had_streaming_thinking = state.chat.streaming_thinking_id.is_some();
        // 若整条消息只有 thinking（无 Text / ToolCall），此处兜底折叠
        finish_thinking_bubble(state);
        // 流式快照未携带 thinking、终态却出现时补建折叠气泡（默认折叠）
        if !had_streaming_thinking {
          let thinking = thinking_text(&assistant.content);
          if !thinking.is_empty() {
            let tid = state.chat.insert_before(
              id,
              ChatBubbleBody::Thinking {
                text: thinking,
                running: false,
              },
            );
            state.chat.invalidate_cache(tid);
          }
        }
        state.chat.streaming_thinking_id = None;
      }
      state.chat.streaming_id = None;
    }
    AgentEvent::ToolExecutionStart {
      tool_call_id,
      tool_name,
      args,
    } => {
      // 工具调用按发生序内联到对话：插入「执行中」气泡，
      // 后续 ToolExecutionEnd / 回灌消息按 call_id 更新同一气泡。
      let task = subagent_task_from_args(tool_name, args);
      if let Some(seed) = tool_lines_seed(tool_name, Some(args)) {
        state.pending_tool_lines.insert(tool_call_id.clone(), seed);
      }
      let _id = state.chat.push(ChatBubbleBody::ToolResult {
        call_id: Some(tool_call_id.clone()),
        tool: tool_name.clone(),
        text: "执行中…".into(),
        is_error: false,
        running: true,
        subagent: subagent_meta(tool_name, task, None),
        lines_summary: None,
      });
    }
    AgentEvent::ToolExecutionEnd {
      tool_call_id,
      tool_name,
      is_error,
      result,
    } => {
      // 按 call_id 找到 Start 插入的气泡，填入结果并标记完成。
      let contents: Vec<ra_core::message::Content> = result
        .content
        .iter()
        .cloned()
        .map(ra_core::message::Content::from)
        .collect();
      let text = render_helpers::join_text(&contents);
      let lines_summary = take_lines_summary(
        &mut state.pending_tool_lines,
        tool_name,
        tool_call_id,
        result.details.as_ref(),
        &text,
      );
      let bubble_id =
        state.chat.tool_bubble_index(tool_call_id).and_then(|pos| {
          let bubble = state.chat.messages.get_mut(pos)?;
          let mut meta = None;
          if let ChatBubbleBody::ToolResult {
            text: slot,
            is_error: slot_error,
            running,
            subagent,
            lines_summary: slot_summary,
            ..
          } = &mut bubble.body
          {
            *slot = text.clone();
            *slot_error = *is_error;
            *running = false;
            *slot_summary = lines_summary.clone();
            meta = subagent.take();
          }
          if let Some(mut meta) = meta {
            let (outcome, session_key) =
              subagent_details(result.details.as_ref());
            meta.outcome = outcome.or(meta.outcome);
            meta.session_key = session_key.or(meta.session_key);
            if let ChatBubbleBody::ToolResult { subagent, .. } =
              &mut bubble.body
            {
              *subagent = Some(meta);
            }
          }
          Some(bubble.id)
        });
      if let Some(id) = bubble_id {
        state.chat.invalidate_cache(id);
      }
    }
    // 部分结果通道预留（当前不发射）：无状态更新
    AgentEvent::ToolExecutionUpdate { .. } => {}
    AgentEvent::TurnEnd {
      message,
      tool_results,
    } => {
      if let ra_core::message::Message::Assistant(assistant) = &**message {
        accumulate_usage(state, &assistant.usage);
      }
      for result in tool_results {
        if let Some(usage) = &result.usage {
          accumulate_usage(state, usage);
        }
      }
    }
    AgentEvent::TurnStateChanged(snapshot) => {
      state.turn_phase = Some(snapshot.phase);
      state.turn_progress = snapshot.progress.clone();
    }
    AgentEvent::AgentEnd { .. } => {
      // 取消 / 中断等无 MessageEnd 路径的兜底：确保推理面板不滞留展开态
      finish_thinking_bubble(state);
      state.turn = TurnState::Idle;
      state.turn_phase = None;
      state.turn_progress = TurnProgress::default();
      state.status.in_flight = false;
      // 回合收敛即审批随之收敛（取消 / 超时已 fail-closed）：清挂起态，
      // 浮层关闭；迟到决策经 bridge 静默忽略
      state.pending_approval = None;
      state.approval_editing = false;
      if state.question_editing {
        state.question_editing = false;
        input_view::clear_editor(state);
      }
    }
  }
}

/// 流式快照直写流式气泡（Text 写 Assistant；Thinking 写独立折叠气泡）。
///
/// 推理块首次出现时建立 `Thinking` 气泡并加入 `expanded_collapses`（开始即
/// 展开跟随）；快照中出现首个非 Thinking 块即视为推理结束，自动折叠。
/// `streaming_thinking_id` 绑定到当前助手消息全生命周期：provider 的
/// `MessageUpdate` 是累计快照，后续每次更新都含先前的 Thinking 块，
/// 必须复用同一气泡写回，否则会为同一段推理插出多个重复 think 面板。
pub(crate) fn apply_partial(
  state: &mut AppState,
  id: u64,
  partial: &ra_core::message::AssistantMessage,
) {
  let text = render_helpers::join_text(&partial.content);
  let thinking = thinking_text(&partial.content);
  // 首个有内容的非 Thinking 块出现即表示推理结束（忽略空 Text 占位块）
  let thinking_finished = partial.content.iter().any(|b| match b {
    ra_core::message::Content::Thinking(_) => false,
    ra_core::message::Content::Text(t) => !t.content.is_empty(),
    ra_core::message::Content::ToolCall(_)
    | ra_core::message::Content::Image(_) => true,
  });

  if !thinking.is_empty() {
    let thinking_id = match state.chat.streaming_thinking_id {
      Some(tid) => tid,
      None => {
        let tid = state.chat.insert_before(
          id,
          ChatBubbleBody::Thinking {
            text: String::new(),
            running: true,
          },
        );
        state.chat.streaming_thinking_id = Some(tid);
        state.expanded_collapses.insert(tid);
        tid
      }
    };
    if let Some(bubble) = state.chat.bubble_mut(thinking_id)
      && let ChatBubbleBody::Thinking {
        text: slot,
        running,
      } = &mut bubble.body
    {
      *slot = thinking;
      if thinking_finished {
        *running = false;
      }
    }
    state.chat.invalidate_cache(thinking_id);
  }
  if thinking_finished {
    finish_thinking_bubble(state);
  }
  if let Some(bubble) = state.chat.bubble_mut(id)
    && let ChatBubbleBody::Assistant {
      text: bubble_text, ..
    } = &mut bubble.body
  {
    *bubble_text = text;
  }
  state.chat.invalidate_cache(id);
}

/// 推理结束：标记终态并自动折叠；不改动用户手动展开的已完成面板。
/// 终态若为空推理（纯空白占位），直接移除气泡，不留 think 行。
/// 不解绑 `streaming_thinking_id`：同一助手消息的后续累计快照仍写回该
/// 气泡；解绑仅发生在 `MessageStart` / `MessageEnd` / `on_lagged`。
pub(crate) fn finish_thinking_bubble(state: &mut AppState) {
  let Some(id) = state.chat.streaming_thinking_id else {
    return;
  };
  let empty =
    state
      .chat
      .bubble_mut(id)
      .is_some_and(|bubble| match &bubble.body {
        ChatBubbleBody::Thinking { text, .. } => text.trim().is_empty(),
        _ => false,
      });
  if empty {
    state.chat.remove(id);
  } else if let Some(bubble) = state.chat.bubble_mut(id)
    && let ChatBubbleBody::Thinking { running, .. } = &mut bubble.body
  {
    *running = false;
    state.chat.invalidate_cache(id);
  }
  state.expanded_collapses.remove(&id);
}

/// 累加真实 `Usage` 到状态行。
pub fn accumulate_usage(state: &mut AppState, usage: &ra_core::message::Usage) {
  state.status.total_input += usage.input.max(0) as u64;
  state.status.total_output += usage.output.max(0) as u64;
}

/// 按转录内助手消息的真实 usage 汇总 token 累计（冷启动 / 切会话回填）。
///
/// 与 `accumulate_usage` 同规则（`usage.input` / `usage.output`，负值按 0 计），
/// 但从历史转录整体重算而非逐事件累加——冷启动回放不产生 `TurnEnd` 事件，
/// 累计只靠事件时会恒为 0。
pub fn usage_totals(messages: &[ra_core::message::Message]) -> (u64, u64) {
  let mut input = 0u64;
  let mut output = 0u64;
  for message in messages {
    if let ra_core::message::Message::Assistant(assistant) = message {
      input += assistant.usage.input.max(0) as u64;
      output += assistant.usage.output.max(0) as u64;
    }
  }
  (input, output)
}
