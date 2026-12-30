//! 会话历史与统计读回：冷启动 / 切会话回放、上下文三态刷新、事件批处理。
//!
//! 全部接受 `&mut AppState` + `&CliSession`，供既有 `App` 门面与
//! ratatui-kit 运行时共用，保证批内事件应用与统计读回规则逐字节一致。

use std::collections::HashMap;

use ra_agent::events::AgentEvent;
use ra_cli::config::assemble::CliSession;

use crate::collapse::{file_lines_summary, tool_lines_seed};
use crate::event_reducer;
use crate::render_helpers;
use crate::state::{AppState, ChatBubbleBody, ToolLinesSeed};

/// 异步读取压缩三态统计（不触碰 UI 状态，语义同上）。
pub async fn fetch_compaction_stats(
  session: &CliSession,
  key: &str,
) -> Option<ra_agent::session::CompactionStats> {
  session.harness.session_compaction_stats(key).await
}

/// 写入状态行上下文三态（**纯同步**）。
pub fn apply_context_stats(
  state: &mut AppState,
  session: &CliSession,
  compaction: Option<ra_agent::session::CompactionStats>,
) {
  state.status.compaction = compaction;
  state.status.context_window = session.context_window;
}

/// 刷新状态行上下文三态（压缩前 / 已压缩 / 当前）。
///
/// 数据源为会话内 `CompactionStats`——`HarnessContext::build` 每轮
/// 维护，冷启动由 `SessionStatsEstimator` 回放后回填（total=转录估算 /
/// compressed=0 / current=0），故首次对话前侧栏即有数值。
/// 窗口分母取装配期 `CliSession.context_window`。
#[cfg_attr(not(test), allow(dead_code))] // App 门面 / 测试专用入口（kit 事件循环不再经过）
pub async fn refresh_context_stats(state: &mut AppState, session: &CliSession) {
  let key = state.status.session_key.clone();
  let compaction = fetch_compaction_stats(session, &key).await;
  apply_context_stats(state, session, compaction);
}

/// 应用一批事件并读回统计：批内已排队的全部事件一次应用，统计每批
/// 只读回一次（统计在上下文装配与每次请求前写入，批后读回即最新值）。
#[cfg_attr(not(test), allow(dead_code))] // App 门面 / 测试专用入口（kit 事件循环不再经过）
pub async fn process_event_batch(
  state: &mut AppState,
  session: &mut CliSession,
  first: AgentEvent,
) {
  event_reducer::apply_event(state, &first);
  while let Ok(next) = session.events.try_recv() {
    event_reducer::apply_event(state, &next);
  }
  refresh_context_stats(state, session).await;
}

/// 异步读取会话完整转录（冷启动会触发一次回放，但不产生磁盘写入）。
///
/// 只做网络/磁盘 IO，**不触碰 UI 状态**——供不持 `State` 锁的调用方
/// （kit 冷启动块）在 await 期间不阻塞渲染循环与输入分发。
pub async fn fetch_session_history(
  session: &CliSession,
  key: &str,
) -> ra_core::error::RiboResult<Vec<ra_core::message::Message>> {
  session.harness.session_messages(key).await
}

/// 将转录回放为历史气泡并回填 usage（**纯同步**写状态）。
///
/// 调用方须保证此时未持其他 `AppState` 相关锁（kit State 守卫本身除外）。
pub fn apply_session_history(
  state: &mut AppState,
  key: &str,
  messages: &[ra_core::message::Message],
) {
  state.chat.clear();
  state.scroll.clear_cache();
  state.expanded_collapses.clear();
  state.pending_tool_lines.clear();
  tracing::info!(%key, messages = messages.len(), "session history loaded");
  // 转录中 task 与文件读写行数种子只存在于对应的 assistant ToolCall
  // 参数里，按 call_id 关联到后续 ToolResult，历史回放同样脱敏展示。
  let mut subagent_tasks: HashMap<String, String> = HashMap::new();
  let mut tool_lines: HashMap<String, ToolLinesSeed> = HashMap::new();
  for message in messages {
    let bubble = match message {
      ra_core::message::Message::User(user) => {
        let text = match &user.content {
          ra_core::message::UserContent::Text(t) => t.clone(),
          ra_core::message::UserContent::Blocks(blocks) => {
            render_helpers::join_text(blocks)
          }
        };
        ChatBubbleBody::User(text)
      }
      ra_core::message::Message::Assistant(assistant) => {
        for block in &assistant.content {
          if let ra_core::message::Content::ToolCall(call) = block {
            if let Some(task) = event_reducer::subagent_task_from_args(
              &call.name,
              &call.arguments,
            ) {
              subagent_tasks.insert(call.id.clone(), task);
            }
            if let Some(seed) =
              tool_lines_seed(&call.name, Some(&call.arguments))
            {
              tool_lines.insert(call.id.clone(), seed);
            }
          }
        }
        let text = render_helpers::join_text(&assistant.content);
        // 历史回放：推理过程独立成折叠气泡，默认折叠（不进 expanded_collapses）
        let thinking = event_reducer::thinking_text(&assistant.content);
        if !thinking.is_empty() {
          state.chat.push(ChatBubbleBody::Thinking {
            text: thinking,
            running: false,
          });
        }
        ChatBubbleBody::Assistant {
          text,
          error: assistant.error_message.clone(),
        }
      }
      ra_core::message::Message::ToolResult(result) => {
        let task = subagent_tasks.remove(&result.tool_call_id);
        let text = render_helpers::join_text(&result.content);
        let seed = tool_lines.remove(&result.tool_call_id);
        let lines_summary = file_lines_summary(
          &result.tool_name,
          seed,
          result.details.as_ref(),
          &text,
        );
        ChatBubbleBody::ToolResult {
          call_id: Some(result.tool_call_id.clone()),
          tool: result.tool_name.clone(),
          text,
          is_error: result.is_error,
          running: false, // 历史回放均为终态
          subagent: event_reducer::subagent_meta(
            &result.tool_name,
            task,
            result.details.as_ref(),
          ),
          lines_summary,
        }
      }
    };
    state.chat.push(bubble);
  }
  // 历史 usage 回填：冷启动 / 切会话后按转录内助手消息的真实 usage 重新
  // 累计（此前仅靠 `TurnEnd` 事件累加，冷启动恒为 0）。
  let (input, output) = event_reducer::usage_totals(messages);
  state.status.total_input = input;
  state.status.total_output = output;
  tracing::debug!(
    session_key = %key,
    total_input = input,
    total_output = output,
    "session history usage backfilled"
  );
  // 回到粘底（历史加载后展示最新一轮）
  state.scroll.follow_end = true;
  state.scroll.offset = 0;
}

/// 切换会话后重建对话区：清空当前气泡，从会话转录回放历史气泡。
///
/// 冷启动或 `/sessions <name>` 切到有历史的会话时，Agent 侧虽会回放历史给模型，
/// 但 UI 气泡队列不会自动填充——必须显式加载，否则对话区只显示
/// 本轮输入，用户误以为「会话历史丢失」。
#[cfg_attr(not(test), allow(dead_code))] // App 门面 / 测试专用入口（kit 事件循环不再经过）
pub async fn load_session_history(state: &mut AppState, session: &CliSession) {
  let key = state.status.session_key.clone();
  let messages = match fetch_session_history(session, &key).await {
    Ok(messages) => messages,
    Err(err) => {
      tracing::warn!(%key, %err, "load session history failed");
      event_reducer::set_overlay(state, "会话历史加载失败，显示为空");
      return;
    }
  };
  apply_session_history(state, &key, &messages);
}
