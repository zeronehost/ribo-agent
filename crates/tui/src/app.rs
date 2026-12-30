//! TUI 应用门面（仅测试）与审批流 select 辅助。
//!
//! 生产入口在 `kit.rs`（ratatui-kit 运行时）；业务逻辑抽到
//! `event_reducer` / `command_dispatch` / `approval` / `session_history` /
//! `input_dispatch` 纯模块，由本门面单测直测。`AppState` 含
//! `Mutex<TextArea>`，满足 `Send + Sync + Unpin + 'static`，可挂入响应式
//! `State<AppState>`。

use tokio::sync::mpsc;

#[cfg(test)]
use crossterm::event::KeyEvent;
#[cfg(test)]
use ra_agent::events::AgentEvent;
#[cfg(test)]
use ra_cli::config::assemble::CliSession;

#[cfg(test)]
use tokio::sync::broadcast;

#[cfg(test)]
use self::live_subagent::SubagentStreamItem;
#[cfg(test)]
use crate::approval;
#[cfg(test)]
use crate::event_reducer;
#[cfg(test)]
use crate::input::AppInput;
#[cfg(test)]
use crate::render_helpers;
#[cfg(test)]
use crate::session_history;
#[cfg(test)]
use crate::state::{AppState, TurnState};
#[cfg(test)]
use crate::view::RootLayout;

/// 审批请求流的 select 辅助：未装配通道（`None`）时永不触发。
pub(crate) async fn approval_request(
  rx: &mut Option<mpsc::UnboundedReceiver<ra_tools::approval::ApprovalRequest>>,
) -> Option<ra_tools::approval::ApprovalRequest> {
  match rx {
    Some(rx) => rx.recv().await,
    None => std::future::pending().await,
  }
}

/// 子代理会话轨迹实时状态与只读加载（测试门面与 kit 运行时共用）。
pub(crate) mod live_subagent {
  // 子代理会话轨迹的实时状态、只读加载与事件流转发。

  use ra_agent::events::AgentEvent;
  use ra_core::error::RiboResult;
  use ra_core::message::Message;
  use tokio::sync::{broadcast, mpsc};

  use crate::input::AppInput;
  use crate::render_helpers;
  use crate::state::{AppState, ChatBubbleBody, TranscriptLoadState};
  use crate::transcript::{
    MAX_TRANSCRIPT_BYTES, format_subagent_transcript,
    format_transcript_message, truncate_transcript_lines,
  };

  /// 父会话宿主通知中「子会话 key 已确定」的帧类型名。
  pub const SUBAGENT_STARTED_NOTIFICATION: &str = "subagent_session_started";

  /// 子会话事件流项：`key` 为完整子会话键。
  #[derive(Debug)]
  pub struct SubagentStreamItem {
    /// 完整子会话键。
    pub key: String,
    /// 子会话事件或广播滞后信号。
    pub event: SubagentStreamEvent,
  }

  /// 子会话事件或广播滞后信号（滞后时回落到只读转录全量重同步）。
  #[derive(Debug)]
  pub enum SubagentStreamEvent {
    /// 子会话的 `AgentEvent`。
    Agent(Box<AgentEvent>),
    /// 广播滞后信号。
    Lagged,
  }

  /// 为子会话启动单订阅转发 task：只投递该子 key 的事件流给事件泵汇总。
  pub fn spawn_subagent_stream_listener(
    session: &ra_cli::config::assemble::CliSession,
    key: String,
    tx: mpsc::UnboundedSender<SubagentStreamItem>,
  ) {
    let mut rx = session.harness.subscribe_session(&key);
    tokio::spawn(async move {
      loop {
        match rx.recv().await {
          Ok(event) => {
            let terminal = event.is_terminal();
            let ok = tx
              .send(SubagentStreamItem {
                key: key.clone(),
                event: SubagentStreamEvent::Agent(Box::new(event)),
              })
              .is_ok();
            if !ok || terminal {
              break;
            }
          }
          Err(broadcast::error::RecvError::Lagged(_)) => {
            if tx
              .send(SubagentStreamItem {
                key: key.clone(),
                event: SubagentStreamEvent::Lagged,
              })
              .is_err()
            {
              break;
            }
          }
          Err(broadcast::error::RecvError::Closed) => break,
        }
      }
    });
  }

  /// 把子会话 key 写入父气泡并主动展开轨迹、粘底跟随。
  fn activate_live_subagent(
    state: &mut AppState,
    call_id: &str,
    key: &str,
  ) -> Option<u64> {
    if let Some(&id) = state.live_subagent_sessions.get(key) {
      return Some(id);
    }
    let bubble_id = state.chat.tool_bubble_index(call_id).and_then(|pos| {
      let bubble = state.chat.messages.get_mut(pos)?;
      let ChatBubbleBody::ToolResult {
        subagent: Some(meta),
        ..
      } = &mut bubble.body
      else {
        return None;
      };
      meta.session_key = Some(key.to_string());
      Some(bubble.id)
    })?;

    state.expanded_collapses.insert(bubble_id);
    state
      .subagent_transcripts
      .insert(key.to_string(), TranscriptLoadState::Ready(String::new()));
    state
      .live_subagent_sessions
      .insert(key.to_string(), bubble_id);
    state
      .live_subagent_blocks
      .insert(key.to_string(), Vec::new());
    state.scroll.follow_end = true;
    invalidate_collapse_cache(state, bubble_id, None);
    Some(bubble_id)
  }

  /// 父 `ToolExecutionStart` 插入气泡后消费暂存的实时子会话通知。
  pub(crate) fn consume_pending_subagent_start(
    state: &mut AppState,
    call_id: &str,
  ) {
    if let Some(key) = state.pending_subagent_starts.remove(call_id) {
      activate_live_subagent(state, call_id, &key);
    }
  }

  /// 收到 `subagent_session_started` 宿主通知：写入父气泡子会话 key 并
  /// 主动展开轨迹、粘底跟随；返回子会话 key 供事件泵启动单订阅转发。
  pub(crate) fn on_subagent_session_started(
    state: &mut AppState,
    frame: &serde_json::Value,
  ) -> Option<String> {
    if frame["kind"].as_str() != Some(SUBAGENT_STARTED_NOTIFICATION) {
      return None;
    }
    let key = frame["subagent_session_key"].as_str()?.to_string();
    let call_id = frame["tool_call_id"].as_str()?;
    let prefix = format!("{}/sub/", state.status.session_key);
    if !key.starts_with(&prefix)
      || !state.live_subagent_listeners.insert(key.clone())
    {
      return None;
    }
    if activate_live_subagent(state, call_id, &key).is_none() {
      state
        .pending_subagent_starts
        .insert(call_id.to_string(), key.clone());
    }
    Some(key)
  }

  /// 父工具结果已带子会话 key 时，标记该实时会话待终态校准并自动折叠。
  pub(crate) fn mark_live_finalize_if_present(
    state: &mut AppState,
    key: Option<&str>,
  ) {
    if let Some(key) = key
      && state.live_subagent_sessions.contains_key(key)
    {
      state.pending_finalize_subagents.insert(key.to_string());
    }
  }

  /// 处理子会话转发流：增量更新轨迹；`AgentEnd` 全量校准并自动折叠。
  pub(crate) fn apply_subagent_stream(
    state: &mut AppState,
    item: SubagentStreamItem,
  ) -> Option<String> {
    let bubble_id = *state.live_subagent_sessions.get(&item.key)?;
    match item.event {
      SubagentStreamEvent::Lagged => Some(item.key),
      SubagentStreamEvent::Agent(event) => {
        match *event {
          AgentEvent::MessageStart { message } => {
            let block = format_transcript_message(&message);
            if !block.is_empty()
              && let Some(blocks) =
                state.live_subagent_blocks.get_mut(&item.key)
            {
              blocks.push(block);
              refresh_live_transcript(state, &item.key, bubble_id);
            }
          }
          AgentEvent::MessageUpdate { partial } => {
            let block = format_transcript_message(&Message::Assistant(
              (*partial).clone(),
            ));
            replace_last_live_block(state, &item.key, bubble_id, block);
          }
          AgentEvent::MessageEnd { message } => {
            if let Message::Assistant(_) = &message {
              let block = format_transcript_message(&message);
              replace_last_live_block(state, &item.key, bubble_id, block);
            }
          }
          AgentEvent::AgentEnd { messages, .. } => {
            finish_live_subagent(state, &item.key, bubble_id, &messages);
          }
          _ => {}
        }
        None
      }
    }
  }

  /// 流式聚合快照替换最后一条 assistant 块（MessageStart 已插入该块）。
  fn replace_last_live_block(
    state: &mut AppState,
    key: &str,
    bubble_id: u64,
    block: String,
  ) {
    let Some(blocks) = state.live_subagent_blocks.get_mut(key) else {
      return;
    };
    if let Some(last) = blocks.last_mut() {
      *last = block;
    } else if !block.is_empty() {
      blocks.push(block);
    }
    refresh_live_transcript(state, key, bubble_id);
  }

  /// 把增量块列表拼接为展示文本并失效行数缓存。
  fn refresh_live_transcript(state: &mut AppState, key: &str, bubble_id: u64) {
    let text = state
      .live_subagent_blocks
      .get(key)
      .map(|blocks| truncate_transcript_lines(blocks, MAX_TRANSCRIPT_BYTES))
      .unwrap_or_default();
    state
      .subagent_transcripts
      .insert(key.to_string(), TranscriptLoadState::Ready(text));
    invalidate_collapse_cache(state, bubble_id, None);
  }

  /// 子代理结束：按最终转录全量校准，移除实时态并自动折叠面板。
  fn finish_live_subagent(
    state: &mut AppState,
    key: &str,
    bubble_id: u64,
    messages: &[Message],
  ) {
    let text = format_subagent_transcript(messages, MAX_TRANSCRIPT_BYTES);
    state
      .subagent_transcripts
      .insert(key.to_string(), TranscriptLoadState::Ready(text));
    state.live_subagent_sessions.remove(key);
    state.live_subagent_blocks.remove(key);
    state.live_subagent_listeners.remove(key);
    state.expanded_collapses.remove(&bubble_id);
    invalidate_collapse_cache(state, bubble_id, None);
  }

  /// 收下异步只读加载结果并内联缓存到折叠面板。
  pub(crate) fn apply_loaded_transcript(
    state: &mut AppState,
    bubble_id: u64,
    key: String,
    result: RiboResult<Vec<Message>>,
  ) {
    let entry = match result {
      Ok(messages) => TranscriptLoadState::Ready(format_subagent_transcript(
        &messages,
        MAX_TRANSCRIPT_BYTES,
      )),
      Err(err) => {
        tracing::warn!(%key, %err, "read subagent session transcript failed");
        TranscriptLoadState::Error(err.to_string())
      }
    };
    let start_row = state
      .collapse_headers
      .iter()
      .find(|(_, _, id)| *id == bubble_id)
      .map(|(start, _, _)| *start);
    state.subagent_transcripts.insert(key, entry);
    invalidate_collapse_cache(state, bubble_id, start_row);
  }

  /// 收下只读快照重同步结果并重置增量块列表，避免重复追加。
  pub(crate) fn apply_resync_result(
    state: &mut AppState,
    key: &str,
    result: RiboResult<Vec<Message>>,
  ) {
    let Some(&bubble_id) = state.live_subagent_sessions.get(key) else {
      return;
    };
    let entry = match result {
      Ok(messages) => {
        let blocks: Vec<String> = messages
          .iter()
          .map(format_transcript_message)
          .filter(|block| !block.is_empty())
          .collect();
        let text = truncate_transcript_lines(&blocks, MAX_TRANSCRIPT_BYTES);
        state.live_subagent_blocks.insert(key.to_string(), blocks);
        TranscriptLoadState::Ready(text)
      }
      Err(err) => {
        tracing::warn!(%key, %err, "resync subagent session failed");
        TranscriptLoadState::Error(err.to_string())
      }
    };
    state.subagent_transcripts.insert(key.to_string(), entry);
    invalidate_collapse_cache(state, bubble_id, None);
  }

  /// 收下终态只读校准结果并自动折叠。
  pub(crate) fn apply_finalize_result(
    state: &mut AppState,
    key: &str,
    result: RiboResult<Vec<Message>>,
  ) {
    let Some(&bubble_id) = state.live_subagent_sessions.get(key) else {
      return;
    };
    let text = match result {
      Ok(messages) => {
        format_subagent_transcript(&messages, MAX_TRANSCRIPT_BYTES)
      }
      Err(err) => {
        tracing::warn!(%key, %err, "finalize subagent session failed");
        format!("轨迹读取失败：{err}")
      }
    };
    state
      .subagent_transcripts
      .insert(key.to_string(), TranscriptLoadState::Ready(text));
    state.live_subagent_sessions.remove(key);
    state.live_subagent_blocks.remove(key);
    state.live_subagent_listeners.remove(key);
    state.expanded_collapses.remove(&bubble_id);
    invalidate_collapse_cache(state, bubble_id, None);
  }

  /// 折叠面板内容变化后失效该气泡行数缓存，并对非粘底视口做行偏移补偿。
  pub(crate) fn invalidate_collapse_cache(
    state: &mut AppState,
    bubble_id: u64,
    start_row: Option<usize>,
  ) {
    let width = state.dialog_width;
    let before = render_helpers::refresh_line_cache(state, width);
    let offset_before = usize::from(state.scroll.offset);
    let follow_end = state.scroll.follow_end;
    state.chat.invalidate_cache(bubble_id);
    let after = render_helpers::refresh_line_cache(state, width);
    if !follow_end
      && let Some(start) = start_row
      && start <= offset_before
    {
      let delta = after as i64 - before as i64;
      let max_offset =
        after.saturating_sub(crate::event_reducer::dialog_visible_rows(state));
      let updated = (offset_before as i64 + delta).clamp(0, max_offset as i64);
      state.scroll.offset = updated as u16;
    }
    state.dialog_selection = None;
  }

  /// 鼠标左键按下：命中折叠标题则切换展开态并返回需要异步加载的轨迹请求；
  /// 否则交给通用鼠标处理。
  pub(crate) fn on_mouse_down(
    state: &mut AppState,
    column: u16,
    row: u16,
  ) -> Option<AppInput> {
    if state.pending_approval.is_some() && !state.approval_editing {
      crate::mouse::on_down(state, column, row);
      return None;
    }
    if state.overlay_text.is_some() {
      crate::mouse::on_down(state, column, row);
      return None;
    }
    if let Some(geo) = crate::mouse::scrollbar_geometry(state) {
      let track = geo.track;
      if column == track.x
        && row >= track.y
        && row < track.y.saturating_add(track.height)
      {
        crate::mouse::on_down(state, column, row);
        return None;
      }
    }
    let text_area = crate::view::dialog::dialog_text_area(state.dialog_area);
    if !crate::app::rect_contains(text_area, column, row) {
      crate::mouse::on_down(state, column, row);
      return None;
    }
    let width = state.dialog_width;
    let total = render_helpers::refresh_line_cache(state, width);
    let visible = crate::event_reducer::dialog_visible_rows(state);
    let max_offset = total.saturating_sub(visible);
    let offset = if state.scroll.follow_end {
      max_offset
    } else {
      usize::from(state.scroll.offset).min(max_offset)
    };
    let point = (
      (column - text_area.x).min(text_area.width.saturating_sub(1)),
      (row - text_area.y).min(text_area.height.saturating_sub(1)),
    );
    let abs_row = offset + usize::from(point.1);
    let header_hit = state
      .collapse_headers
      .iter()
      .copied()
      .find(|(start, len, _)| abs_row >= *start && abs_row < *start + *len);
    let Some((start, _, id)) = header_hit else {
      crate::mouse::on_down(state, column, row);
      return None;
    };
    state.scrollbar_drag = None;
    state.dialog_selection = None;
    state.input_dragging = false;
    state
      .editor
      .lock()
      .expect("editor mutex poisoned")
      .cancel_selection();
    let load =
      if state.expanded_collapses.remove(&id) {
        None
      } else {
        state.expanded_collapses.insert(id);
        let key = state.chat.messages.iter().find(|b| b.id == id).and_then(
          |b| match &b.body {
            ChatBubbleBody::ToolResult {
              subagent: Some(meta),
              ..
            } => meta.session_key.clone(),
            _ => None,
          },
        );
        if let Some(key) = key
          && !matches!(
            state.subagent_transcripts.get(&key),
            Some(TranscriptLoadState::Ready(_) | TranscriptLoadState::Loading)
          )
        {
          state
            .subagent_transcripts
            .insert(key.clone(), TranscriptLoadState::Loading);
          Some(AppInput::LoadSubagentSession(id, key))
        } else {
          None
        }
      };
    invalidate_collapse_cache(state, id, Some(start));
    load
  }
}

/// 屏幕坐标是否落在区域内部（0-based 列/行）。
pub(crate) fn rect_contains(
  area: ratatui_kit::ratatui::layout::Rect,
  column: u16,
  row: u16,
) -> bool {
  column >= area.x
    && row >= area.y
    && column < area.x.saturating_add(area.width)
    && row < area.y.saturating_add(area.height)
}

/// TUI 应用门面（仅测试）：状态树 + 会话门面 + 视图根布局。
///
/// 生产路径已迁至 [`crate::kit`]（ratatui-kit 运行时）；业务逻辑在
/// `event_reducer` / `command_dispatch` / `approval` / `session_history` /
/// `input_dispatch` 纯模块，由本门面单测直测。
#[cfg(test)]
pub struct App {
  /// 集中式状态树（主循环独占）。
  pub state: AppState,
  /// 会话门面（harness / skills / 事件订阅源）。
  session: CliSession,
  /// 审批请求接收端（装配注入交互审批通道时非 `None`）。
  approval_rx:
    Option<mpsc::UnboundedReceiver<ra_tools::approval::ApprovalRequest>>,
  /// 视图根布局（无状态渲染）。
  layout: RootLayout,
  /// 绘制计数（测试观测：一轮至多一次 draw）。
  pub draws: usize,
}

/// 后台事件泵独占持有的事件源（测试门面用，避免跨 await 持状态锁）。
#[cfg(test)]
pub struct EventSources {
  /// 父会话事件流。
  pub events: broadcast::Receiver<AgentEvent>,
  /// 宿主子会话通知流。
  pub subagent_notifications: broadcast::Receiver<serde_json::Value>,
  /// 子会话事件流转发接收端。
  pub subagent_stream: mpsc::UnboundedReceiver<SubagentStreamItem>,
  /// 子会话事件流转发发送端（传给单订阅 listener task）。
  pub subagent_stream_tx: mpsc::UnboundedSender<SubagentStreamItem>,
}

#[cfg(test)]
impl App {
  /// 构造应用（测试门面；生产入口为 [`crate::kit::Runtime`]）。
  pub fn new(mut session: CliSession) -> Self {
    let state = AppState::new(
      session.mode,
      session.provider_id.clone(),
      session.model_name.clone(),
      session.warnings.clone(),
      session.default_key.clone(),
    );
    // 审批请求流：装配未注入审批通道时为 None（分支永不触发）
    let approval_rx = session.approval_rx.take();
    Self {
      state,
      session,
      approval_rx,
      layout: RootLayout::new(),
      draws: 0,
    }
  }

  /// 刷新状态行上下文三态（压缩前 / 已压缩 / 当前）。
  ///
  /// 数据源为会话内 `CompactionStats`——`HarnessContext::build` 每轮
  /// 维护，冷启动由 `SessionStatsEstimator` 回放后回填（total=转录估算 /
  /// compressed=0 / current=0），故首次对话前侧栏即有数值。
  /// 窗口分母取装配期 `CliSession.context_window`。
  async fn refresh_context_stats(&mut self) {
    session_history::refresh_context_stats(&mut self.state, &self.session)
      .await;
  }

  /// 应用一批事件并读回统计（委托 [`session_history::process_event_batch`]）。
  async fn process_event_batch(&mut self, first: AgentEvent) {
    session_history::process_event_batch(
      &mut self.state,
      &mut self.session,
      first,
    )
    .await;
  }

  /// 切换会话后重建对话区：清空当前气泡，从会话转录回放历史气泡。
  ///
  /// 冷启动或 `/sessions <name>` 切到有历史的会话时，Agent 侧虽会回放历史给模型，
  /// 但 UI 气泡队列不会自动填充——必须显式加载，否则对话区只显示
  /// 本轮输入，用户误以为「会话历史丢失」。
  async fn load_session_history(&mut self) {
    session_history::load_session_history(&mut self.state, &self.session).await;
    // 切会话后清理子代理实时轨迹相关状态，避免串会话残留
    self.state.collapse_headers.clear();
    self.state.subagent_transcripts.clear();
    self.state.live_subagent_sessions.clear();
    self.state.live_subagent_blocks.clear();
    self.state.pending_subagent_starts.clear();
    self.state.live_subagent_listeners.clear();
    self.state.pending_finalize_subagents.clear();
  }

  /// 绘制一帧：刷新行数缓存（按当前宽度）→ 布局渲染。
  ///
  /// 生产路径由 ratatui-kit `RootView` 桥接管（`kit.rs`）；本方法保留为
  /// 测试辅助——`batch_applies_then_draws_once` 验证「批处理 → 至多一次
  /// draw」契约与宽度等式。
  pub(crate) fn draw<B: ratatui_kit::ratatui::backend::Backend>(
    &mut self,
    terminal: &mut ratatui_kit::ratatui::Terminal<B>,
  ) -> anyhow::Result<()>
  where
    B::Error: Send + Sync + 'static,
  {
    let (terminal_width, terminal_height) = terminal
      .size()
      .map(|s| (s.width, s.height))
      .unwrap_or((crate::render_helpers::FALLBACK_WIDTH, 24));
    let width = crate::view::RootLayout::dialog_width(terminal_width);
    self.state.dialog_width = width;
    self.state.dialog_height = terminal_height;
    crate::render_helpers::refresh_line_cache(&mut self.state, width);
    let Self { state, layout, .. } = self;
    terminal.draw(|frame| {
      // 记录对话区与输入区真实区域供鼠标命中检测共用（避免布局公式漂移）
      state.dialog_area = layout.dialog_area(frame.area(), state);
      state.input_area = layout.input_area(frame.area(), state);
      state.overlay_area = frame.area();
      layout.render(frame, state);
    })?;
    self.draws += 1;
    Ok(())
  }

  /// 键盘分派（委托 [`crate::input_dispatch::handle_key`]）。
  async fn on_key(&mut self, key: KeyEvent) {
    crate::input_dispatch::handle_key(&mut self.state, &self.session, key)
      .await;
  }

  /// 滚动 N 行（委托纯函数 [`event_reducer::scroll_by`]）。
  fn scroll_by(&mut self, delta: i32) {
    event_reducer::scroll_by(&mut self.state, delta);
  }

  /// 翻页（委托纯函数 [`event_reducer::scroll_page`]）。
  fn scroll_page(&mut self, direction: i32) {
    event_reducer::scroll_page(&mut self.state, direction);
  }

  /// 鼠标滚轮（委托 [`crate::mouse::on_scroll`]）。
  fn on_mouse_scroll(&mut self, delta: i32) {
    crate::mouse::on_scroll(&mut self.state, delta);
  }

  /// 滚动条几何（委托 [`crate::mouse::scrollbar_geometry`]）。
  fn scrollbar_geometry(
    &mut self,
  ) -> Option<crate::view::dialog::ScrollbarGeometry> {
    crate::mouse::scrollbar_geometry(&mut self.state)
  }

  /// 鼠标移动（委托 [`crate::mouse::on_move`]）。
  fn on_mouse_move(&mut self, column: u16, row: u16) -> bool {
    crate::mouse::on_move(&mut self.state, column, row)
  }

  /// 鼠标按下：优先处理折叠标题点击，其余委托 [`crate::mouse::on_down`]。
  fn on_mouse_down(&mut self, column: u16, row: u16) -> Option<AppInput> {
    live_subagent::on_mouse_down(&mut self.state, column, row)
  }

  /// 鼠标拖动（委托 [`crate::mouse::on_drag`]）。
  fn on_mouse_drag(&mut self, column: u16, row: u16) {
    crate::mouse::on_drag(&mut self.state, column, row);
  }

  /// 鼠标松开（委托 [`crate::mouse::on_up`]）。
  fn on_mouse_up(&mut self) {
    crate::mouse::on_up(&mut self.state);
  }

  /// 广播 Lagged：丢弃本地基线（委托纯函数 [`event_reducer::on_lagged`]）。
  fn on_lagged(&mut self, skipped: u64) {
    event_reducer::on_lagged(&mut self.state, skipped);
  }

  /// 设置通用浮层文本（委托 [`event_reducer::set_overlay`]）。
  fn set_overlay(&mut self, text: impl Into<String>) {
    event_reducer::set_overlay(&mut self.state, text);
  }

  /// 收到审批请求（委托 [`approval::on_approval_request`]）。
  fn on_approval_request(&mut self, req: ra_tools::approval::ApprovalRequest) {
    approval::on_approval_request(&mut self.state, req);
  }

  /// `AgentEvent` → `AppState` 映射（委托纯函数 [`event_reducer::apply_event`]）。
  pub fn apply_event(&mut self, event: &AgentEvent) {
    event_reducer::apply_event(&mut self.state, event);
    // 测试门面补齐子代理实时轨迹钩子：通知先到则在 ToolExecutionStart
    // 插入气泡后激活；父工具结果带子会话 key 时标记待终态校准。
    match event {
      AgentEvent::ToolExecutionStart { tool_call_id, .. } => {
        live_subagent::consume_pending_subagent_start(
          &mut self.state,
          tool_call_id,
        );
      }
      AgentEvent::ToolExecutionEnd { tool_call_id, .. } => {
        self.mark_finalize_for_call(tool_call_id);
      }
      AgentEvent::MessageStart {
        message: ra_core::message::Message::ToolResult(result),
      } => {
        self.mark_finalize_for_call(&result.tool_call_id);
      }
      _ => {}
    }
  }

  /// 父 `ToolResult` 气泡已带子会话 key 时标记待终态校准。
  fn mark_finalize_for_call(&mut self, call_id: &str) {
    let key =
      self.state.chat.tool_bubble_index(call_id).and_then(|pos| {
        self.state.chat.messages.get(pos).and_then(|bubble| {
          match &bubble.body {
            crate::state::ChatBubbleBody::ToolResult {
              subagent: Some(meta),
              ..
            } => meta.session_key.clone(),
            _ => None,
          }
        })
      });
    live_subagent::mark_live_finalize_if_present(
      &mut self.state,
      key.as_deref(),
    );
  }

  /// 应用一批事件并读回统计（保留指定事件流用于排空整批）。
  async fn process_event_batch_from(
    &mut self,
    first: AgentEvent,
    events: &mut broadcast::Receiver<AgentEvent>,
  ) {
    self.apply_event_batch(first, events);
    self.refresh_context_stats().await;
    let keys = std::mem::take(&mut self.state.pending_finalize_subagents);
    for key in keys {
      self.finalize_live_subagent(&key).await;
    }
  }

  /// 同步应用首个事件并排空指定事件流中紧随的积压事件。
  pub(crate) fn apply_event_batch(
    &mut self,
    first: AgentEvent,
    events: &mut broadcast::Receiver<AgentEvent>,
  ) {
    self.apply_event(&first);
    while let Ok(next) = events.try_recv() {
      self.apply_event(&next);
    }
  }

  /// 启动阶段：回放会话历史、刷新上下文统计并展示装配警告浮层。
  pub(crate) async fn prepare_startup(&mut self) {
    self.load_session_history().await;
    self.refresh_context_stats().await;
    if let Some(text) =
      event_reducer::warnings_overlay_text(&self.state.status.warnings)
      && self.state.overlay_text.is_none()
    {
      self.set_overlay(text);
    }
  }

  /// 按终端宽度估算对话区宽度并刷新行数缓存（测试布局辅助）。
  fn prepare_frame(&mut self, terminal_width: u16, terminal_height: u16) {
    let width = crate::view::RootLayout::dialog_width(terminal_width);
    self.state.dialog_width = width;
    self.state.dialog_height = terminal_height;
    self.state.overlay_area = ratatui_kit::ratatui::layout::Rect::new(
      0,
      0,
      terminal_width,
      terminal_height,
    );
    render_helpers::refresh_line_cache(&mut self.state, width);
  }

  /// 当前对话区视口行数。
  fn dialog_visible_rows(&self) -> usize {
    event_reducer::dialog_visible_rows(&self.state)
  }

  /// 终端尺寸变化（测试门面仅记录日志）。
  fn on_resize(&mut self, width: u16, height: u16) {
    tracing::debug!(width = width, height = height, "terminal resized");
  }

  /// 输入事件分派（测试门面：与 kit 事件循环语义一致）。
  pub(crate) async fn handle_input(&mut self, input: AppInput) -> bool {
    match input {
      AppInput::Key(key) => {
        self.on_key(key).await;
        true
      }
      AppInput::MouseScroll(delta) => {
        self.on_mouse_scroll(delta);
        true
      }
      AppInput::MouseMove(column, row) => self.on_mouse_move(column, row),
      AppInput::MouseDown(column, row) => {
        if let Some(AppInput::LoadSubagentSession(id, key)) =
          self.on_mouse_down(column, row)
        {
          self.load_subagent_session(id, key).await;
        }
        true
      }
      AppInput::MouseDrag(column, row) => {
        self.on_mouse_drag(column, row);
        true
      }
      AppInput::MouseUp => {
        self.on_mouse_up();
        true
      }
      AppInput::Resize(width, height) => {
        self.on_resize(width, height);
        true
      }
      AppInput::LoadSubagentSession(id, key) => {
        self.load_subagent_session(id, key).await;
        true
      }
    }
  }

  /// 异步只读加载子会话轨迹并写回折叠面板缓存。
  async fn load_subagent_session(&mut self, bubble_id: u64, key: String) {
    let result = self.session.harness.read_session_messages(&key).await;
    live_subagent::apply_loaded_transcript(
      &mut self.state,
      bubble_id,
      key,
      result,
    );
  }

  /// 收到宿主子会话启动通知（委托 [`live_subagent`]）。
  pub(crate) fn on_subagent_session_started(
    &mut self,
    frame: &serde_json::Value,
  ) -> Option<String> {
    live_subagent::on_subagent_session_started(&mut self.state, frame)
  }

  /// 应用子会话转发事件（委托 [`live_subagent`]）。
  pub(crate) fn apply_subagent_stream(
    &mut self,
    item: SubagentStreamItem,
  ) -> Option<String> {
    live_subagent::apply_subagent_stream(&mut self.state, item)
  }

  /// 为子会话启动单订阅转发 task。
  pub(crate) fn spawn_subagent_stream_listener(
    &self,
    key: String,
    tx: mpsc::UnboundedSender<SubagentStreamItem>,
  ) {
    live_subagent::spawn_subagent_stream_listener(&self.session, key, tx);
  }

  /// 广播滞后时只读重同步子会话转录。
  pub(crate) async fn resync_subagent_session(&mut self, key: &str) {
    if !self.state.live_subagent_sessions.contains_key(key) {
      return;
    }
    let result = self.session.harness.read_session_messages(key).await;
    live_subagent::apply_resync_result(&mut self.state, key, result);
  }

  /// 父工具结束后只读校准子会话终态并自动折叠。
  pub(crate) async fn finalize_live_subagent(&mut self, key: &str) {
    if !self.state.live_subagent_sessions.contains_key(key) {
      return;
    }
    let result = self.session.harness.read_session_messages(key).await;
    live_subagent::apply_finalize_result(&mut self.state, key, result);
  }

  /// 取出后台事件泵独占持有的事件源（测试端到端事件循环用）。
  pub fn take_event_sources(&mut self) -> EventSources {
    let key = self.state.status.session_key.clone();
    let subagent_notifications =
      self.session.harness.subscribe_session_notifications(&key);
    let (_dead_tx, dead_rx) = broadcast::channel(1);
    let events = std::mem::replace(&mut self.session.events, dead_rx);
    let (subagent_stream_tx, subagent_stream) =
      mpsc::unbounded_channel::<SubagentStreamItem>();
    EventSources {
      events,
      subagent_notifications,
      subagent_stream,
      subagent_stream_tx,
    }
  }
}

#[cfg(test)]
mod tests {
  use std::sync::Arc;
  use std::time::Instant;

  use crossterm::event::{KeyCode, KeyModifiers};
  use ra_agent::turn_state::{TurnPhase, TurnProgress, TurnSnapshot};
  use ra_cli::config::assemble::assemble_with_steps;
  use ra_config::LoadOutcome;
  use ra_core::message::{
    AssistantMessage, Content, Message, StopReason, TextContent,
    ToolResultMessage, Usage, UserContent, UserMessage,
  };
  use ra_provider::adapters::mock::MockStep;
  use ratatui_kit::ratatui::backend::TestBackend;
  use ratatui_kit::ratatui::layout::Rect;

  use super::live_subagent::{
    SUBAGENT_STARTED_NOTIFICATION, SubagentStreamEvent,
  };
  use super::*;
  use crate::state::ChatBubbleBody;
  use crate::state::ChatBubbleBody as Body;
  use crate::state::ScrollbarHover;
  use crate::state::{SubagentMeta, TranscriptLoadState};
  use crate::turn as turn_ctl;
  use crate::view::dialog;
  use crate::view::input as input_view;

  /// 构造测试用 App（mock 模式 + 空脚本 + 隔离工作空间）。
  fn test_app() -> (App, tempfile::TempDir) {
    let (app, dir) = test_app_with_steps(Vec::new());
    (app, dir)
  }

  /// 构造测试用 App（mock 模式 + 注入脚本步骤 + 隔离工作空间）。
  fn test_app_with_steps(steps: Vec<MockStep>) -> (App, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("temp dir");
    let outcome = LoadOutcome::load(None, Some(dir.path()));
    let session = assemble_with_steps(&outcome, steps).expect("mock 装配成功");
    let (_tx, _rx) = mpsc::channel::<crate::input::AppInput>(64);
    drop(_tx);
    (App::new(session), dir)
  }

  /// 带 usage 的完成步骤（驱动真实请求视图写入 `current_tokens`）。
  fn usage_step(input: i64, output: i64) -> MockStep {
    MockStep::Complete(Arc::new(move |_| {
      let mut message = AssistantMessage::empty("mock", "mock-model", 0);
      message.content = vec![Content::Text(TextContent {
        content: "done".to_string(),
        signature: None,
      })];
      message.usage = Usage {
        input,
        output,
        ..Usage::default()
      };
      message.stop_reason = StopReason::Stop;
      (StopReason::Stop, message)
    }))
  }

  /// 用户消息。
  fn user_msg(text: &str) -> Message {
    Message::User(UserMessage {
      visibility: None,
      content: UserContent::Text(text.to_string()),
      timestamp: 0,
    })
  }

  /// 带文本的助手消息。
  fn assistant_msg(text: &str) -> Message {
    let mut message = AssistantMessage::empty("mock", "mock-model", 0);
    message.content = vec![Content::Text(TextContent {
      content: text.to_string(),
      signature: None,
    })];
    message.stop_reason = StopReason::Stop;
    Message::Assistant(message)
  }

  /// 带 usage 的助手消息。
  fn assistant_with_usage(text: &str, input: i64, output: i64) -> Message {
    let mut message = AssistantMessage::empty("mock", "mock-model", 0);
    message.content = vec![Content::Text(TextContent {
      content: text.to_string(),
      signature: None,
    })];
    message.usage = Usage {
      input,
      output,
      ..Usage::default()
    };
    message.stop_reason = StopReason::Stop;
    Message::Assistant(message)
  }

  fn tool_result_msg(name: &str, is_error: bool) -> Message {
    Message::ToolResult(ToolResultMessage {
      visibility: None,
      tool_call_id: "c1".to_string(),
      tool_name: name.to_string(),
      is_error,
      timestamp: 0,
      content: vec![Content::Text(TextContent {
        content: "done".to_string(),
        signature: None,
      })],
      details: None,
      usage: None,
      added_tool_names: Vec::new(),
    })
  }

  #[test]
  fn events_build_app_state() {
    let (mut app, _dir) = test_app();

    let mut partial = AssistantMessage::empty("mock", "mock-model", 0);
    partial.content = vec![Content::Text(TextContent {
      content: "hel".to_string(),
      signature: None,
    })];

    app.apply_event(&AgentEvent::AgentStart);
    app.apply_event(&AgentEvent::TurnStart);
    app.apply_event(&AgentEvent::MessageStart {
      message: user_msg("hi"),
    });
    app.apply_event(&AgentEvent::MessageStart {
      message: assistant_msg(""),
    });
    app.apply_event(&AgentEvent::MessageUpdate {
      partial: Arc::new(partial),
    });
    app.apply_event(&AgentEvent::MessageEnd {
      message: assistant_msg("hello"),
    });
    app.apply_event(&AgentEvent::ToolExecutionStart {
      tool_call_id: "c1".into(),
      tool_name: "echo".into(),
      args: serde_json::json!({}),
    });
    app.apply_event(&AgentEvent::ToolExecutionEnd {
      tool_call_id: "c1".into(),
      tool_name: "echo".into(),
      result: Arc::new(ra_tools::types::ToolExecutionResult::default()),
      is_error: false,
    });
    app.apply_event(&AgentEvent::MessageStart {
      message: tool_result_msg("echo", false),
    });
    app.apply_event(&AgentEvent::MessageEnd {
      message: tool_result_msg("echo", false),
    });
    app.apply_event(&AgentEvent::TurnEnd {
      message: Box::new(assistant_with_usage("hello", 10, 5)),
      tool_results: Vec::new(),
    });
    app.apply_event(&AgentEvent::AgentEnd {
      messages: Vec::new(),
      outcome: ra_agent::types::LoopOutcome::Completed,
    });

    // 气泡快照：User → Assistant(聚合文本) → ToolResult
    // 工具调用内联到对话：Start 插入、End 更新、回灌去重（仍 3 个气泡）
    assert_eq!(app.state.chat.messages.len(), 3);
    assert!(matches!(
      app.state.chat.messages[0].body,
      Body::User(ref t) if t == "hi"
    ));
    assert!(matches!(
      app.state.chat.messages[1].body,
      Body::Assistant { ref text, error: None, .. } if text == "hello"
    ));
    assert!(matches!(
      app.state.chat.messages[2].body,
      Body::ToolResult {
        ref tool,
        ref call_id,
        running: false,
        is_error: false,
        ref text,
        ..
      } if tool == "echo" && call_id.as_deref() == Some("c1") && text == "done"
    ));
    // usage 累计（工具结果 usage 也计入）
    assert_eq!(app.state.status.total_input, 10);
    assert_eq!(app.state.status.total_output, 5);
    // AgentEnd 复位
    assert!(matches!(app.state.turn, TurnState::Idle));
    assert!(!app.state.status.in_flight);
  }

  #[test]
  fn turn_state_events_drive_status_line() {
    let (mut app, _dir) = test_app();
    let now = Instant::now();
    app.apply_event(&AgentEvent::AgentStart);
    app.apply_event(&AgentEvent::TurnStateChanged(TurnSnapshot {
      turn: 1,
      phase: TurnPhase::ExecutingTools,
      last_phase: Some(TurnPhase::GatheringToolCalls),
      progress: TurnProgress {
        tool_calls_total: 2,
        tool_calls_completed: 1,
        tool_calls_failed: 1,
        events_processed: 0,
      },
      started_at: now,
      phase_started_at: now,
    }));
    assert_eq!(app.state.turn_phase, Some(TurnPhase::ExecutingTools));
    assert_eq!(app.state.turn_progress.tool_calls_total, 2);
    assert_eq!(app.state.turn_progress.tool_calls_failed, 1);

    app.apply_event(&AgentEvent::TurnStart);
    assert_eq!(app.state.turn_progress, TurnProgress::default());

    app.apply_event(&AgentEvent::AgentEnd {
      messages: Vec::new(),
      outcome: ra_agent::types::LoopOutcome::Completed,
    });
    assert_eq!(app.state.turn_phase, None);
    assert!(!app.state.status.in_flight);
  }

  #[test]
  fn batch_applies_then_draws_once() {
    let (mut app, _dir) = test_app();
    let mut terminal =
      ratatui_kit::ratatui::Terminal::new(TestBackend::new(80, 24))
        .expect("test backend");

    app.apply_event(&AgentEvent::AgentStart);
    app.apply_event(&AgentEvent::TurnStart);
    app.apply_event(&AgentEvent::MessageStart {
      message: user_msg("hi"),
    });
    let draws_after_events = app.draws;
    app.draw(&mut terminal).expect("test backend draw");
    assert_eq!(app.draws, draws_after_events + 1, "一轮至多一次 draw");
  }

  #[test]
  fn lagged_drops_streaming_baseline() {
    let (mut app, _dir) = test_app();
    app.apply_event(&AgentEvent::MessageStart {
      message: assistant_msg(""),
    });
    let streaming_id = app.state.chat.streaming_id;
    assert!(streaming_id.is_some());

    app.on_lagged(3);
    assert!(app.state.chat.streaming_id.is_none(), "基线应丢弃");
    assert!(app.state.scroll.line_cache.is_empty());
    // 重同步提示气泡已追加
    let last = app.state.chat.messages.last().expect("提示气泡");
    assert!(
      matches!(last.body, Body::Assistant { ref text, .. } if text.contains("已跳过"))
    );
  }

  #[test]
  fn editor_handles_cjk_and_emoji() {
    let (app, _dir) = test_app();
    for ch in ["你", "好", "🌍"] {
      app
        .state
        .editor
        .lock()
        .expect("editor mutex poisoned")
        .input(ratatui_textarea::Input::from(
          crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char(ch.chars().next().expect("单字符")),
            crossterm::event::KeyModifiers::NONE,
          ),
        ));
    }
    let text = input_view::editor_text(&app.state);
    assert_eq!(text, "你好🌍");
    // 光标仍在合法位置：继续输入不 panic 且文本追加
    app
      .state
      .editor
      .lock()
      .expect("editor mutex poisoned")
      .input(ratatui_textarea::Input::from(
        crossterm::event::KeyEvent::new(
          crossterm::event::KeyCode::Char('!'),
          crossterm::event::KeyModifiers::NONE,
        ),
      ));
    assert_eq!(input_view::editor_text(&app.state), "你好🌍!");
  }

  #[tokio::test]
  async fn submit_rejected_while_turn_running() {
    let (mut app, _dir) = test_app();
    // 构造在途状态（假句柄：立即完成的空任务）
    let handle = ra_cli::config::assemble::TurnHandle {
      task: tokio::spawn(async {}),
      done: mpsc::channel(1).1,
    };
    app.state.turn = TurnState::Running {
      key: "default".into(),
      handle,
    };

    input_view::set_editor_text(&app.state, "second");
    let submitted = turn_ctl::submit(&mut app.state, &app.session);
    assert!(!submitted, "在途回合应拒绝提交");
    // 输入未被清空（拒绝保留原文）
    assert_eq!(input_view::editor_text(&app.state), "second");
  }

  #[tokio::test]
  async fn refresh_context_stats_reads_session_stats() {
    let (mut app, _dir) = test_app();
    assert_eq!(app.session.context_window, 8192); // mock 模型窗口
    // 初始状态为 None（尚未从会话读取）
    assert_eq!(app.state.status.compaction, None);

    // 冷启动回放 → 会话内已有估算三态（空转录 → total=0、compressed=0、
    // current=0：本次进程尚未发起请求，窗口未被占用）
    app.refresh_context_stats().await;
    let stats = app
      .state
      .status
      .compaction
      .expect("cold start must carry estimated stats");
    assert_eq!(stats.total_tokens, 0);
    assert_eq!(stats.compressed_tokens, 0);
    assert_eq!(stats.current_tokens, 0);
    // 窗口分母同步自装配期实际值
    assert_eq!(app.state.status.context_window, 8192);
  }

  #[tokio::test]
  async fn stats_update_visible_in_next_event_batch() {
    let (mut app, _dir) = test_app_with_steps(vec![usage_step(120, 30)]);
    let key = app.state.status.session_key.clone();
    // 冷启动：尚无请求视图，current_tokens 为 0
    app.refresh_context_stats().await;
    assert_eq!(
      app
        .state
        .status
        .compaction
        .expect("冷启动统计")
        .current_tokens,
      0
    );

    // 真实 mock 回合：统计在事件之外按请求视图独立更新
    app
      .session
      .harness
      .prompt(&key, "hi")
      .await
      .expect("mock 回合成功");
    let truth = app
      .session
      .harness
      .session_compaction_stats(&key)
      .await
      .expect("回合后统计存在");
    assert!(truth.current_tokens > 0, "请求视图应已写入");

    // 下一批事件处理（一批只刷一次）：读回即为最新统计
    let first = app.session.events.recv().await.expect("事件流开启");
    app.process_event_batch(first).await;
    assert_eq!(app.state.status.compaction, Some(truth));
  }

  #[tokio::test]
  async fn event_batch_applies_all_and_refreshes_stats_once() {
    let (mut app, _dir) = test_app_with_steps(vec![usage_step(120, 30)]);
    let key = app.state.status.session_key.clone();
    app
      .session
      .harness
      .prompt(&key, "hi")
      .await
      .expect("mock 回合成功");

    // 一批：取首个事件后整批排空并刷新一次
    let first = app.session.events.recv().await.expect("事件流开启");
    app.process_event_batch(first).await;

    // 事件无遗漏：气泡为 User + Assistant，回合复位 Idle
    assert_eq!(app.state.chat.messages.len(), 2);
    assert!(matches!(app.state.turn, TurnState::Idle));
    // 统计一次刷新即为最新请求视图
    let truth = app
      .session
      .harness
      .session_compaction_stats(&key)
      .await
      .expect("回合后统计存在");
    assert_eq!(app.state.status.compaction, Some(truth));
    assert!(truth.current_tokens > 0);
  }

  // 场景（新布局）：侧栏渲染 provider/model/token，对话底部 loading
  // 在途时显示动画、空闲显示「就绪」；窄屏侧栏隐藏。
  #[test]
  fn layout_renders_sidebar_and_loading() {
    let (mut app, _dir) = test_app();
    app.state.status.provider = "openai".into();
    app.state.status.model = "gpt-test".into();
    app.state.status.total_input = 123;
    app.state.status.total_output = 45;
    let mut terminal =
      ratatui_kit::ratatui::Terminal::new(TestBackend::new(100, 30))
        .expect("backend");
    app.draw(&mut terminal).expect("draw");
    let buf = terminal.backend().buffer();
    let text: String = buf.content().iter().map(|c| c.symbol()).collect();
    // CJK 在 buffer 中按全角展开（"状态" → "状 态"）
    assert!(
      text.contains("状 态"),
      "sidebar title missing, got: {text:?}"
    );
    assert!(text.contains("openai"), "provider missing");
    assert!(text.contains("gpt-test"), "model missing");
    assert!(text.contains("123"), "input token missing");
    assert!(text.contains("就 绪"), "idle loading missing");

    // 在途：loading 区显示动画字符
    app.state.status.in_flight = true;
    app.state.spinner_tick = 1;
    app.draw(&mut terminal).expect("draw in flight");
    let text: String = terminal
      .backend()
      .buffer()
      .content()
      .iter()
      .map(|c| c.symbol())
      .collect();
    assert!(text.contains("处 理 中"), "in-flight loading missing");

    // 窄屏：侧栏隐藏，不显示 provider 文本
    let mut narrow =
      ratatui_kit::ratatui::Terminal::new(TestBackend::new(50, 24))
        .expect("backend");
    app.draw(&mut narrow).expect("narrow draw");
    let text: String = narrow
      .backend()
      .buffer()
      .content()
      .iter()
      .map(|c| c.symbol())
      .collect();
    assert!(
      !text.contains("openai"),
      "sidebar should hide on narrow screen"
    );
  }

  // 场景（布局回归）：行数缓存与滚动上限必须用对话区宽度（终端宽 - 侧栏），
  // 否则窄对话区折行被低估 → 内容显示不全 + 滚动无法触底。
  #[test]
  fn scroll_uses_dialog_width_not_terminal_width() {
    // 100 列时侧栏压缩到 1/3，对话文本区再减 Block 边框 2 列与滚动条 1 列
    assert_eq!(crate::view::RootLayout::dialog_width(100), 64);
    assert_eq!(
      crate::view::RootLayout::dialog_width(50),
      47 // 窄屏无侧栏，仍减边框 2 与滚动条 1
    );
    let (mut app, _dir) = test_app();
    // 构造长文本气泡，模拟 draw 写入正确宽度的缓存
    app.state.chat.push(Body::User("行".repeat(200)));
    let width = app.state.dialog_width;
    let total = render_helpers::refresh_line_cache(&mut app.state, width);
    assert!(total > 2, "long text must wrap into multiple lines");
    // 上滚后 follow_end 解除、offset 可设置（不再被错误宽度锁死）
    app.scroll_by(-1);
    assert!(!app.state.scroll.follow_end);
    app.scroll_by(1000); // 下滚超量 → clamp 触底恢复跟随
    assert!(app.state.scroll.follow_end);
  }

  // 场景（会话切换回归）：写入历史后切换会话键，重建对话区应显示
  // 历史气泡（而非只显示本轮输入）；空会话则清空气泡。
  #[tokio::test]
  async fn load_session_history_rebuilds_bubbles() {
    let (mut app, dir) = test_app();
    // 在会话目录预写一条历史（test key），模拟磁盘回放；
    // 路径经 store 的 hash 布局函数生成，与生产读取规则一致
    let sessions = dir.path().join(".ribo/sessions");
    let path = ra_harness::JsonlSessionStore::new(&sessions)
      .session_file_path("test")
      .expect("session path");
    std::fs::create_dir_all(path.parent().expect("session dir"))
      .expect("mkdir sessions");
    std::fs::write(
      path,
      "{\"v\":1,\"type\":\"meta\",\"key\":\"test\",\"created_at\":0}\n\
       {\"v\":1,\"type\":\"message\",\"ts\":0,\"message\":{\"role\":\"user\",\"content\":\"历史消息A\",\"timestamp\":0}}\n",
    )
    .expect("write jsonl");
    // 切到 test 会话并重建对话区
    app.state.status.session_key = "test".into();
    app.state.chat.push(Body::User("sentinel".into()));
    app.load_session_history().await;
    assert_eq!(app.state.chat.messages.len(), 1, "历史气泡应重建");
    assert!(
      matches!(&app.state.chat.messages[0].body, Body::User(t) if t == "历史消息A"),
      "历史内容应正确映射"
    );
  }

  #[test]
  fn warnings_overlay_text_builds_list_or_none() {
    assert_eq!(event_reducer::warnings_overlay_text(&[]), None);
    let text =
      event_reducer::warnings_overlay_text(
        &["auth.toml should be 0600".into()],
      )
      .expect("非空警告应返回文本");
    assert!(text.contains("装配警告 1 条"));
    assert!(text.contains("auth.toml should be 0600"));
    assert!(text.contains("Esc 关闭"));
  }

  #[test]
  fn startup_auto_shows_warnings_overlay() {
    let (mut app, _dir) = test_app();
    // test_app 走真实装配、warnings 可能为非空：先清空，测「无警告不弹」
    app.state.status.warnings.clear();
    assert!(app.state.overlay_text.is_none());
    // run 启动段的等效逻辑：无已有浮层才弹出
    if let Some(text) =
      event_reducer::warnings_overlay_text(&app.state.status.warnings)
      && app.state.overlay_text.is_none()
    {
      app.set_overlay(text);
    }
    assert!(app.state.overlay_text.is_none(), "无警告不应弹出");
    // 注入警告后再走一遍 → 弹出且含详情
    app.state.status.warnings = vec!["auth.toml should be 0600".into()];
    if let Some(text) =
      event_reducer::warnings_overlay_text(&app.state.status.warnings)
      && app.state.overlay_text.is_none()
    {
      app.set_overlay(text);
    }
    let text = app.state.overlay_text.expect("警告浮层应弹出");
    assert!(text.contains("装配警告 1 条"));
    assert!(text.contains("auth.toml should be 0600"));
  }

  #[test]
  fn chat_clear_resets_streaming_and_invalidated() {
    let mut state = AppState::new(
      ra_config::ConfigMode::Mock,
      "mock".into(),
      "m".into(),
      Vec::new(),
      "d".into(),
    );
    let id = state.chat.push(Body::User("x".into()));
    state.chat.streaming_id = Some(id);
    state.chat.invalidate_cache(id);
    state.chat.clear();
    assert!(state.chat.messages.is_empty());
    assert_eq!(state.chat.streaming_id, None);
  }

  // 决定性验证（滚不到底回归）：多气泡 + 粘底时，最后一条气泡文本
  // 必须出现在缓冲区——行数估算若漏算分隔空行/栅栏行，offset 偏小，
  // 底部内容会被截断（历史会话气泡多时尤其明显）。
  #[test]
  fn follow_end_shows_last_bubble_in_buffer() {
    let (mut app, _dir) = test_app();
    const N: usize = 30;
    for i in 0..N {
      app
        .state
        .chat
        .push(Body::User(format!("MARKER-{i:02}-END")));
    }
    app.state.scroll.follow_end = true;
    let mut terminal =
      ratatui_kit::ratatui::Terminal::new(TestBackend::new(100, 24))
        .expect("backend");
    app.draw(&mut terminal).expect("draw");
    let text: String = terminal
      .backend()
      .buffer()
      .content()
      .iter()
      .map(|c| c.symbol())
      .collect();
    assert!(
      text.contains(&format!("MARKER-{:02}-END", N - 1)),
      "last bubble must be visible when following end; got tail: {}",
      &text[text.len().saturating_sub(400)..]
    );
  }

  // 场景（回合结束内容丢失回归）：用户上滚后发起新回合，submit 应恢复
  // 粘底；MessageEnd 的终态文本必须失效行数缓存并重绘，末条可见。
  #[tokio::test]
  async fn new_turn_restores_follow_end_and_final_text() {
    let (mut app, _dir) = test_app();
    for i in 0..15 {
      app.state.chat.push(Body::User(format!("OLD-{i:02}")));
    }
    // 用户上滚查看历史 → follow_end=false
    app.scroll_by(-1);
    assert!(!app.state.scroll.follow_end);

    // 提交新回合 → 恢复粘底（需编辑器有文本）
    crate::view::input::set_editor_text(&app.state, "new question");
    assert!(crate::turn::submit(&mut app.state, &app.session));
    assert!(
      app.state.scroll.follow_end,
      "submit must restore follow_end"
    );

    // 模拟 assistant 流式快照 + 终态补充内容
    let id = app.state.chat.push(Body::Assistant {
      text: "partial".into(),
      error: None,
    });
    app.state.chat.streaming_id = Some(id);
    let final_msg = assistant_msg("final-answer-with-extra-content");
    app.apply_event(&AgentEvent::MessageEnd { message: final_msg });
    assert!(app.state.scroll.follow_end);
    assert!(
      matches!(&app.state.chat.bubble_mut(id).unwrap().body,
        Body::Assistant { text, .. } if text == "final-answer-with-extra-content"),
      "final text must overwrite partial"
    );

    let mut terminal =
      ratatui_kit::ratatui::Terminal::new(TestBackend::new(100, 24))
        .expect("backend");
    app.draw(&mut terminal).expect("draw");
    let text: String = terminal
      .backend()
      .buffer()
      .content()
      .iter()
      .map(|c| c.symbol())
      .collect();
    assert!(
      text.contains("final-answer-with-extra-content"),
      "final answer must be visible after turn end"
    );
  }

  // 决定性验证（窗口化渲染 + sticky_bottom）：大内容（200 气泡 + 超长
  // 文本气泡）时 follow_end 锁底显示末条、首条不可见（窗口生效）；
  // 上滚可到中部、滚回触底恢复跟随。
  #[test]
  fn huge_content_windowed_render_reaches_tail() {
    let (mut app, _dir) = test_app();
    for i in 0..200 {
      app.state.chat.push(Body::User(format!("HEAD-{i:03}")));
    }
    // 超长单气泡（约 200 视觉行）：开头 TAIL-SENTINEL、结尾 END-MARKER
    app.state.chat.push(Body::Assistant {
      text: "TAIL-SENTINEL\n".to_string()
        + &"超长内容行。".repeat(300)
        + "\nEND-MARKER",
      error: None,
    });
    app.state.scroll.follow_end = true;

    let mut terminal =
      ratatui_kit::ratatui::Terminal::new(TestBackend::new(100, 24))
        .expect("backend");
    app.draw(&mut terminal).expect("draw");
    let text: String = terminal
      .backend()
      .buffer()
      .content()
      .iter()
      .map(|c| c.symbol())
      .collect();
    assert!(
      text.contains("END-MARKER"),
      "sticky bottom must show tail of huge content"
    );
    assert!(
      !text.contains("HEAD-000"),
      "windowed render must clip head (only visible window folded)"
    );

    // 上滚到中部：能读到早期内容；下滚到底：恢复跟随
    app.scroll_page(-1000); // 大幅上滚
    assert!(!app.state.scroll.follow_end);
    app.draw(&mut terminal).expect("draw mid");
    let text: String = terminal
      .backend()
      .buffer()
      .content()
      .iter()
      .map(|c| c.symbol())
      .collect();
    assert!(
      text.contains("HEAD-0"),
      "scrolling up must reveal early bubbles"
    );
    app.scroll_by(100_000); // 滚到底 → 恢复跟随
    assert!(app.state.scroll.follow_end);
    app.draw(&mut terminal).expect("draw tail again");
    let text: String = terminal
      .backend()
      .buffer()
      .content()
      .iter()
      .map(|c| c.symbol())
      .collect();
    assert!(
      text.contains("END-MARKER"),
      "scroll to bottom must show tail again"
    );
  }

  /// Compaction 事件在对话流插入持久系统气泡（不显示摘要内容），
  /// AgentStart 不影响气泡（痕迹保留），回合继续走常规在途文案。
  #[test]
  fn compaction_bubble_persists_in_dialog_flow() {
    let (mut app, _dir) = test_app();
    let mut terminal =
      ratatui_kit::ratatui::Terminal::new(TestBackend::new(100, 30))
        .expect("backend");

    app.apply_event(&AgentEvent::Compaction { failed: false });
    // 气泡已入流且类型正确（文案由 dialog 渲染；事件无摘要内容字段）
    assert_eq!(app.state.chat.messages.len(), 1);
    assert!(matches!(
      &app.state.chat.messages[0].body,
      ChatBubbleBody::Compaction { failed: false }
    ));

    // AgentStart 不清除痕迹气泡；回合在途正常置位
    app.apply_event(&AgentEvent::AgentStart);
    assert_eq!(app.state.chat.messages.len(), 1);
    assert!(app.state.status.in_flight);

    app
      .draw(&mut terminal)
      .expect("draw with compaction bubble");
    let text: String = terminal
      .backend()
      .buffer()
      .content()
      .iter()
      .map(|c| c.symbol())
      .collect();
    // CJK 在 buffer 中按全角展开（"已压缩" → "已 压 缩"）
    assert!(
      text.contains("已 压 缩"),
      "compaction bubble missing: {text:?}"
    );
    assert!(!text.contains("SECRET-SUMMARY"));

    // 失败回退也留痕：断言黄色失败气泡文案可见
    app.apply_event(&AgentEvent::Compaction { failed: true });
    assert_eq!(app.state.chat.messages.len(), 2);
    assert!(matches!(
      &app.state.chat.messages[1].body,
      ChatBubbleBody::Compaction { failed: true }
    ));
    app.draw(&mut terminal).expect("draw with failed bubble");
    let text: String = terminal
      .backend()
      .buffer()
      .content()
      .iter()
      .map(|c| c.symbol())
      .collect();
    assert!(
      text.contains("压 缩 失 败"),
      "failed bubble missing: {text:?}"
    );
  }

  // 场景（冷启动回填）：历史助手消息的真实 usage 计入 Token 累计——
  // 冷启动不产生 `TurnEnd` 事件，此前累计恒为 0。
  #[test]
  fn usage_totals_sums_assistant_usage_from_transcript() {
    let mut first =
      ra_core::message::AssistantMessage::empty("mock", "mock-model", 0);
    first.usage.input = 100;
    first.usage.output = 20;
    let mut second =
      ra_core::message::AssistantMessage::empty("mock", "mock-model", 0);
    second.usage.input = 50;
    second.usage.output = 5;

    let messages = vec![
      user_msg("hi"),
      ra_core::message::Message::Assistant(first),
      ra_core::message::Message::Assistant(second),
    ];

    let (input, output) = event_reducer::usage_totals(&messages);
    assert_eq!(input, 150);
    assert_eq!(output, 25);

    // 无助手消息（空转录）→ 累计为 0
    let (input, output) = event_reducer::usage_totals(&[user_msg("hi")]);
    assert_eq!((input, output), (0, 0));
  }

  use ra_tools::approval::{ApprovalChannel, ApprovalOutcome, GrantSpecKind};

  /// 构造待审批请求样本。
  fn sample_request(request_id: &str) -> ra_tools::approval::ApprovalRequest {
    ra_tools::approval::ApprovalRequest {
      request_id: request_id.to_string(),
      session_key: "default".to_string(),
      run_id: None,
      tool: "fs.write".to_string(),
      call_id: "c1".to_string(),
      args_display: "{\"path\": \"/etc/hosts\"}".to_string(),
      suggested_edit: None,
      reason: "系统目录写入需人工确认".to_string(),
      question: None,
    }
  }

  /// 构造带审批通道的测试 App：桥 + 请求接收端接入 mock 装配产物。
  fn test_app_with_approval()
  -> (App, tempfile::TempDir, Arc<dyn ApprovalChannel>) {
    let dir = tempfile::tempdir().expect("temp dir");
    let outcome = LoadOutcome::load(None, Some(dir.path()));
    let mut session =
      assemble_with_steps(&outcome, Vec::new()).expect("mock 装配成功");
    let (bridge, rx) = ra_cli::approval::ApprovalBridge::new();
    session.approval_bridge = bridge.clone();
    session.approval_rx = Some(rx);
    let (_tx, _key_rx) = mpsc::channel::<crate::input::AppInput>(64);
    drop(_tx);
    let channel: Arc<dyn ApprovalChannel> = Arc::new(bridge);
    (App::new(session), dir, channel)
  }

  /// 置于在途回合状态（假句柄：立即完成的空任务）。
  fn set_running(app: &mut App) {
    let handle = ra_cli::config::assemble::TurnHandle {
      task: tokio::spawn(async {}),
      done: mpsc::channel(1).1,
    };
    app.state.turn = TurnState::Running {
      key: "default".into(),
      handle,
    };
  }

  /// 经桥发起一条审批请求并等待 App 侧收到（注册先于转发，try_recv
  /// Ok 即桥内 pending 表已就绪）。返回请求任务的回执句柄。
  async fn deliver_request(
    app: &mut App,
    channel: &Arc<dyn ApprovalChannel>,
    request_id: &str,
  ) -> tokio::task::JoinHandle<Option<ApprovalOutcome>> {
    let channel = Arc::clone(channel);
    let request_id = request_id.to_string();
    let handle = tokio::spawn(async move {
      channel.request(sample_request(&request_id)).await
    });
    let rx = app.approval_rx.as_mut().expect("交互装配应携带审批请求流");
    let req = loop {
      match rx.try_recv() {
        Ok(req) => break req,
        Err(mpsc::error::TryRecvError::Empty) => {
          tokio::task::yield_now().await;
        }
        Err(err) => panic!("审批请求流异常关闭: {err}"),
      }
    };
    app.on_approval_request(req);
    handle
  }

  #[tokio::test]
  async fn approve_key_sends_decision_to_bridge() {
    let (mut app, _dir, channel) = test_app_with_approval();
    set_running(&mut app);
    let handle = deliver_request(&mut app, &channel, "req-t1").await;
    assert!(app.state.pending_approval.is_some());

    app
      .on_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE))
      .await;
    assert!(app.state.pending_approval.is_none(), "决策送达后挂起态复位");
    assert!(
      app
        .state
        .overlay_text
        .as_deref()
        .unwrap_or_default()
        .contains("决策已送达")
    );
    assert!(
      matches!(
        handle.await.expect("no panic"),
        Some(ApprovalOutcome::Approve { grant: None })
      ),
      "桥端应收到批准回执"
    );
  }

  #[tokio::test]
  async fn approve_session_key_grants_session_spec() {
    let (mut app, _dir, channel) = test_app_with_approval();
    set_running(&mut app);
    let handle = deliver_request(&mut app, &channel, "req-t2").await;

    app
      .on_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE))
      .await;
    let outcome = handle.await.expect("no panic");
    assert!(
      matches!(
        outcome,
        Some(ApprovalOutcome::Approve { grant: Some(spec) })
          if matches!(spec.kind, GrantSpecKind::Session) && spec.tool == "fs.write"
      ),
      "应生成 session scope 授权指令"
    );
  }

  #[tokio::test]
  async fn deny_key_and_edit_flow_send_outcomes() {
    let (mut app, _dir, channel) = test_app_with_approval();
    set_running(&mut app);

    // n 键拒绝（无备注）
    let handle = deliver_request(&mut app, &channel, "req-t3").await;
    app
      .on_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE))
      .await;
    assert!(
      matches!(
        handle.await.expect("no panic"),
        Some(ApprovalOutcome::Deny { note: None })
      ),
      "n 键应送出拒绝"
    );

    // e 进改参编辑态：编辑器预填命令、浮层收起
    let handle = deliver_request(&mut app, &channel, "req-t4").await;
    app
      .on_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE))
      .await;
    assert!(app.state.approval_editing);
    assert!(
      input_view::editor_text(&app.state).starts_with("/approve-edit "),
      "编辑器应预填改参命令"
    );
    // Esc 收起编辑回浮层（请求仍挂起）
    app
      .on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
      .await;
    assert!(!app.state.approval_editing);
    assert!(app.state.pending_approval.is_some());

    // 再次进入编辑态：坏 JSON → 保持挂起
    app
      .on_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE))
      .await;
    input_view::set_editor_text(&app.state, "/approve-edit not-json");
    app
      .on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
      .await;
    assert!(app.state.pending_approval.is_some(), "坏 JSON 应保持挂起");

    // 好 JSON → Edit 决策送达
    input_view::set_editor_text(
      &app.state,
      "/approve-edit {\"path\":\"/tmp/x\"}",
    );
    app
      .on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
      .await;
    assert!(app.state.pending_approval.is_none());
    assert!(
      matches!(
        handle.await.expect("no panic"),
        Some(ApprovalOutcome::Edit { ref args, .. })
          if args["path"] == "/tmp/x"
      ),
      "应送出改参批准"
    );
  }

  #[tokio::test]
  async fn approve_commands_without_pending_show_hint() {
    let (mut app, _dir, _channel) = test_app_with_approval();
    input_view::set_editor_text(&app.state, "/approve");
    app
      .on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
      .await;
    assert!(
      app
        .state
        .overlay_text
        .as_deref()
        .unwrap_or_default()
        .contains("当前没有待审批请求")
    );
  }

  #[tokio::test]
  async fn late_request_after_turn_end_is_dropped() {
    let (mut app, _dir) = test_app();
    // turn 保持 Idle（回合已收尾）
    app.on_approval_request(sample_request("req-t5"));
    assert!(app.state.pending_approval.is_none(), "迟到请求应丢弃");
    assert!(
      app
        .state
        .overlay_text
        .as_deref()
        .unwrap_or_default()
        .contains("已丢弃")
    );
  }

  #[tokio::test]
  async fn agent_end_clears_pending() {
    let (mut app, _dir) = test_app();
    set_running(&mut app);
    app.on_approval_request(sample_request("req-t6"));
    assert!(app.state.pending_approval.is_some());
    app.apply_event(&AgentEvent::AgentEnd {
      messages: Vec::new(),
      outcome: ra_agent::types::LoopOutcome::Completed,
    });
    assert!(app.state.pending_approval.is_none());
    assert!(!app.state.approval_editing);
  }

  #[tokio::test]
  async fn approval_overlay_renders_card() {
    let (mut app, _dir) = test_app();
    set_running(&mut app);
    app.on_approval_request(sample_request("req-t7"));
    let mut terminal =
      ratatui_kit::ratatui::Terminal::new(TestBackend::new(100, 30))
        .expect("backend");
    app.draw(&mut terminal).expect("draw");
    let text: String = terminal
      .backend()
      .buffer()
      .content()
      .iter()
      .map(|c| c.symbol())
      .collect();
    assert!(text.contains("fs.write"), "工具名缺失: {text:?}");
    assert!(text.contains("req-t7"), "request_id 缺失");
    assert!(text.contains("[y]"), "键位提示缺失");

    // 改参编辑态：浮层收起（卡片不出现在缓冲区）
    app.state.approval_editing = true;
    app.draw(&mut terminal).expect("draw editing");
    let text: String = terminal
      .backend()
      .buffer()
      .content()
      .iter()
      .map(|c| c.symbol())
      .collect();
    assert!(!text.contains("[y]"), "编辑态不应渲染审批卡片");
  }

  // 场景（长审批卡片滚动回归）：参数展示远超终端高度时，首屏显示
  // 卡片头部，滚动键能翻到尾部——此前浮层 Paragraph 无滚动且滚动键
  // 被模态分支吞掉，尾部内容不可见。
  #[tokio::test]
  async fn approval_overlay_scrolls_long_card() {
    let (mut app, _dir) = test_app();
    set_running(&mut app);
    let mut req = sample_request("req-scroll");
    req.args_display = (1..=40)
      .map(|i| format!("PARAM-LINE-{i:02}"))
      .collect::<Vec<_>>()
      .join("\n");
    app.on_approval_request(req);
    let mut terminal =
      ratatui_kit::ratatui::Terminal::new(TestBackend::new(80, 12))
        .expect("backend");

    let buffer_text =
      |terminal: &ratatui_kit::ratatui::Terminal<TestBackend>| -> String {
        terminal
          .backend()
          .buffer()
          .content()
          .iter()
          .map(|c| c.symbol())
          .collect()
      };

    app.draw(&mut terminal).expect("draw");
    let initial = buffer_text(&terminal);
    assert!(initial.contains("req-scroll"), "首屏应含卡片头部");
    assert!(!initial.contains("PARAM-LINE-39"), "尾部应在首屏之外");

    // 下滚至底：卡片尾部可见，且挂起态未被滚动键误判为决策
    for _ in 0..60 {
      app
        .on_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE))
        .await;
    }
    app.draw(&mut terminal).expect("draw after scroll");
    assert!(
      buffer_text(&terminal).contains("PARAM-LINE-39"),
      "滚动后尾部应可见"
    );
    assert!(app.state.pending_approval.is_some(), "滚动不应提交审批决策");

    // 上滚回顶：头部重新可见，越界上滚不 panic
    for _ in 0..60 {
      app
        .on_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE))
        .await;
    }
    app.draw(&mut terminal).expect("draw after scroll up");
    assert!(
      buffer_text(&terminal).contains("req-scroll"),
      "回到顶部后头部应可见"
    );
  }

  #[tokio::test]
  async fn approval_overlay_page_keys_and_reset() {
    let (mut app, _dir) = test_app();
    set_running(&mut app);
    app.on_approval_request(sample_request("req-page"));

    app
      .on_key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE))
      .await;
    assert_eq!(app.state.overlay_scroll, 10, "PgDn 应下翻 10 行");
    app
      .on_key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE))
      .await;
    assert_eq!(
      app.state.overlay_scroll, 0,
      "PgUp 应上翻 10 行并 clamp 到 0"
    );

    app.state.overlay_scroll = 99;
    app.on_approval_request(sample_request("req-next"));
    assert_eq!(app.state.overlay_scroll, 0, "新审批请求应重置滚动偏移");
  }

  #[test]
  fn mouse_scroll_moves_dialog_viewport() {
    let (mut app, _dir) = test_app();
    app.state.chat.push(Body::User("行".repeat(600)));
    app.state.dialog_height = 10;
    let width = app.state.dialog_width;
    let total = render_helpers::refresh_line_cache(&mut app.state, width);
    let visible = 10usize.saturating_sub(2).max(1);
    let max_offset = total.saturating_sub(visible) as u16;
    assert!(max_offset > 2);

    // 粘底态上滚一行：从 max_offset 退一行，不直接跳到顶部
    app.on_mouse_scroll(-1);
    assert!(!app.state.scroll.follow_end);
    assert_eq!(app.state.scroll.offset, max_offset - 1);

    // 下滚触底恢复跟随
    app.on_mouse_scroll(1);
    assert!(app.state.scroll.follow_end);
    assert_eq!(app.state.scroll.offset, max_offset);
  }

  #[tokio::test]
  async fn mouse_scroll_in_approval_overlay_scrolls_card() {
    let (mut app, _dir) = test_app();
    set_running(&mut app);
    app.state.chat.push(Body::User("行".repeat(600)));
    app.state.dialog_height = 10;
    let width = app.state.dialog_width;
    let _ = render_helpers::refresh_line_cache(&mut app.state, width);
    app.on_approval_request(sample_request("req-wheel"));
    let dialog_offset = app.state.scroll.offset;
    app.on_mouse_scroll(1);
    assert_eq!(app.state.overlay_scroll, 1);
    assert_eq!(app.state.scroll.offset, dialog_offset);
  }

  #[tokio::test]
  async fn sessions_overlay_scrolls_and_draws_scrollbar() {
    let (mut app, _dir) = test_app();
    app.state.chat.push(Body::User("行".repeat(600)));
    let dialog_offset = app.state.scroll.offset;
    let text = (0..60)
      .map(|i| format!("  session-{i:03}"))
      .collect::<Vec<_>>()
      .join("\n")
      + "\n用法：/sessions <名称> 切换或新建";
    app.set_overlay(text.clone());
    app.state.overlay_area = Rect::new(0, 0, 80, 12);
    let max =
      crate::view::overlay::text_layout(&text, app.state.overlay_area, 0)
        .max_scroll;
    assert!(max > 0);

    // 键盘只滚浮层，不带动背后对话区
    app
      .on_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE))
      .await;
    assert_eq!(app.state.overlay_scroll, 1);
    assert_eq!(app.state.scroll.offset, dialog_offset);
    app
      .on_key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE))
      .await;
    assert_eq!(app.state.overlay_scroll, 11);
    app
      .on_key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE))
      .await;
    assert_eq!(app.state.overlay_scroll, 1);

    // 滚轮滚浮层并 clamp 到首尾
    app.on_mouse_scroll(1000);
    assert_eq!(usize::from(app.state.overlay_scroll), max);
    app.on_mouse_scroll(-1000);
    assert_eq!(app.state.overlay_scroll, 0);

    let mut terminal =
      ratatui_kit::ratatui::Terminal::new(TestBackend::new(80, 12))
        .expect("backend");
    let buffer_text =
      |terminal: &ratatui_kit::ratatui::Terminal<TestBackend>| -> String {
        terminal
          .backend()
          .buffer()
          .content()
          .iter()
          .map(|c| c.symbol())
          .collect()
      };
    app.draw(&mut terminal).expect("draw");
    let initial = buffer_text(&terminal);
    assert!(initial.contains('█'), "应显示浮层滚动条滑块");
    assert!(initial.contains("session-000"));
    assert!(!initial.contains("session-059"));

    app.state.overlay_scroll = max as u16;
    app.draw(&mut terminal).expect("draw bottom");
    let bottom = buffer_text(&terminal);
    assert!(bottom.contains("session-059"), "滚到底应可见尾部会话");
    assert!(bottom.contains("/sessions"), "滚到底应可见用法提示");

    // Esc 收起浮层并复位滚动偏移
    app
      .on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
      .await;
    assert!(app.state.overlay_text.is_none());
    assert_eq!(app.state.overlay_scroll, 0);
  }

  #[tokio::test]
  async fn sessions_command_with_many_sessions_shows_scrollable_overlay() {
    let (mut app, dir) = test_app();
    let sessions = dir.path().join(".ribo/sessions");
    for i in 0..30 {
      let key = format!("sess-{i:03}");
      let path = ra_harness::JsonlSessionStore::new(&sessions)
        .session_file_path(&key)
        .expect("session path");
      std::fs::create_dir_all(path.parent().expect("session dir"))
        .expect("mkdir sessions");
      std::fs::write(
        &path,
        format!(
          "{{\"v\":1,\"type\":\"meta\",\"key\":\"{key}\",\"created_at\":0}}\n"
        ),
      )
      .expect("write jsonl");
    }
    input_view::set_editor_text(&app.state, "/sessions");
    app
      .on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
      .await;
    let text = app.state.overlay_text.clone().expect("sessions overlay");
    assert!(text.contains("sess-000"));
    assert!(text.contains("sess-029"));
    app.state.overlay_area = Rect::new(0, 0, 80, 12);
    let geo = crate::view::overlay::overlay_scrollbar_geometry(&app.state)
      .expect("多会话应显示滚动条");
    assert!(geo.content_length > geo.viewport_length);
    app.on_mouse_scroll(1000);
    assert!(usize::from(app.state.overlay_scroll) > 0);
  }

  #[test]
  fn overlay_scrollbar_drag_seeks_sessions_overlay() {
    let (mut app, _dir) = test_app();
    let text = (0..60)
      .map(|i| format!("  session-{i:03}"))
      .collect::<Vec<_>>()
      .join("\n");
    app.set_overlay(text);
    app.state.overlay_area = Rect::new(0, 0, 80, 12);
    let geo = crate::view::overlay::overlay_scrollbar_geometry(&app.state)
      .expect("scrollable");
    let last_row = geo.track.y + geo.track.height - 1;
    app.on_mouse_down(geo.track.x, last_row);
    assert!(app.state.scrollbar_drag.is_some_and(|d| d.on_overlay));
    assert_eq!(
      usize::from(app.state.overlay_scroll),
      geo.content_length - 1,
      "拖到轨道底部应到达末行"
    );
    app.on_mouse_up();
    assert!(app.state.scrollbar_drag.is_none());
  }

  #[test]
  fn mouse_drag_scrollbar_seeks_dialog_viewport() {
    let (mut app, _dir) = test_app();
    app.state.chat.push(Body::User("行".repeat(600)));
    let width = app.state.dialog_width;
    app.state.dialog_area =
      ratatui_kit::ratatui::layout::Rect::new(0, 0, width + 3, 10);
    let geo = app.scrollbar_geometry().expect("scrollable");
    let max_offset = geo.content_length - 1;
    let track_x = geo.track.x;
    let top = geo.track.y;
    let bottom = top + geo.track.height - 1;

    assert!(app.state.scroll.follow_end);
    // 点击轨道顶部（粘底时滑块在下方，不命中滑块）：跳到顶部并脱离跟随
    app.on_mouse_down(track_x, top);
    assert!(app.state.scrollbar_drag.is_some());
    assert!(!app.state.scroll.follow_end);
    assert_eq!(app.state.scroll.offset, 0);

    // 抓住滑块拖到轨道底部，水平移出轨道列仍保持拖拽：触底恢复跟随
    app.on_mouse_drag(track_x + 5, bottom);
    assert!(app.state.scroll.follow_end);
    assert_eq!(app.state.scroll.offset, max_offset as u16);

    // 松开后再拖动不生效
    app.on_mouse_up();
    assert!(app.state.scrollbar_drag.is_none());
    app.state.scroll.follow_end = false;
    app.state.scroll.offset = 0;
    app.on_mouse_drag(track_x, top);
    assert_eq!(app.state.scroll.offset, 0);
  }

  #[tokio::test]
  async fn mouse_drag_scrollbar_ignores_outside_and_approval() {
    let (mut app, _dir) = test_app();
    set_running(&mut app);
    app.state.chat.push(Body::User("行".repeat(600)));
    let width = app.state.dialog_width;
    app.state.dialog_area =
      ratatui_kit::ratatui::layout::Rect::new(0, 0, width + 3, 10);
    let geo = app.scrollbar_geometry().expect("scrollable");

    app.on_mouse_down(geo.track.x + 1, geo.track.y);
    assert!(app.state.scrollbar_drag.is_none());

    app.on_approval_request(sample_request("req-drag"));
    app.on_mouse_down(geo.track.x, geo.track.y + 2);
    assert!(app.state.scrollbar_drag.is_none());
    assert!(app.state.scroll.follow_end);
  }

  #[test]
  fn mouse_hover_tracks_scrollbar_and_skips_redundant_draws() {
    let (mut app, _dir) = test_app();
    app.state.chat.push(Body::User("行".repeat(600)));
    let width = app.state.dialog_width;
    app.state.dialog_area =
      ratatui_kit::ratatui::layout::Rect::new(0, 0, width + 3, 10);
    let geo = app.scrollbar_geometry().expect("scrollable");
    let thumb_row = geo.track.y + geo.thumb_start as u16;

    assert!(app.on_mouse_move(geo.track.x, thumb_row));
    assert_eq!(app.state.scrollbar_hover, Some(ScrollbarHover::Thumb));
    assert!(!app.on_mouse_move(geo.track.x, thumb_row));

    let track_row = if geo.thumb_start > 0 {
      geo.track.y
    } else {
      geo.track.y + geo.track.height - 1
    };
    assert!(app.on_mouse_move(geo.track.x, track_row));
    assert_eq!(app.state.scrollbar_hover, Some(ScrollbarHover::Track));
    assert!(app.on_mouse_move(0, 0));
    assert_eq!(app.state.scrollbar_hover, None);
  }

  #[test]
  fn mouse_drag_selects_dialog_text_and_invalidates_on_scroll() {
    let (mut app, _dir) = test_app();
    app.state.chat.push(Body::User("你好 world".into()));
    app.state.chat.push(Body::User("行".repeat(600)));
    let width = app.state.dialog_width;
    app.state.dialog_area =
      ratatui_kit::ratatui::layout::Rect::new(0, 0, width + 3, 10);
    app.state.scroll.follow_end = false;
    app.state.scroll.offset = 0;

    app.on_mouse_down(2, 1);
    app.on_mouse_drag(10, 2);
    app.on_mouse_up();
    let sel = app.state.dialog_selection.expect("dialog selection");
    assert!(!sel.dragging);
    assert_eq!(sel.start, (1, 0));
    assert_eq!(sel.end, (9, 1));
    let range = sel.range(width, sel.total, sel.offset).expect("range");
    let (_, _, lines) = dialog::visible_lines(&app.state, width, 8);
    assert!(dialog::selection_text(&lines, range).contains("你好"));

    app.scroll_by(1);
    let scrolled_offset = usize::from(app.state.scroll.offset);
    assert!(sel.range(width, sel.total, scrolled_offset).is_none());
  }

  #[test]
  fn mouse_drag_selects_editor_text() {
    let (mut app, _dir) = test_app();
    input_view::set_editor_text(&app.state, "hello world");
    app.state.input_area =
      ratatui_kit::ratatui::layout::Rect::new(0, 20, 40, 3);

    app.on_mouse_down(1, 21);
    app.on_mouse_drag(7, 21);
    app.on_mouse_up();
    assert!(!app.state.input_dragging);
    assert_eq!(
      app
        .state
        .editor
        .lock()
        .expect("editor mutex poisoned")
        .selection_range(),
      Some(((0, 0), (0, 6)))
    );
  }

  #[test]
  fn osc52_encodes_utf8_payload() {
    assert_eq!(crate::mouse::base64_encode(b"Hi!"), "SGkh");
    assert_eq!(crate::mouse::osc52_sequence("Hi!"), "\x1b]52;c;SGkh\x07");
  }

  #[test]
  fn subagent_events_drive_collapse_toggle() {
    let (mut app, _dir) = test_app();
    let width = app.state.dialog_width.max(40);
    app.state.dialog_area = Rect::new(0, 0, width + 3, 12);
    app.state.scroll.follow_end = false;
    app.state.scroll.offset = 0;

    app.apply_event(&AgentEvent::ToolExecutionStart {
      tool_call_id: "sub1".into(),
      tool_name: "subagent".into(),
      args: serde_json::json!({"task": "查询项目结构"}),
    });
    let result = ra_tools::types::ToolExecutionResult {
      content: vec![ra_tools::types::ToolOutput::Text(TextContent {
        content: "子代理最终回复".into(),
        signature: None,
      })],
      details: Some(serde_json::json!({
        "outcome": "completed",
        "subagent_session_key": "test/sub/run_1/sub1",
      })),
      ..Default::default()
    };
    app.apply_event(&AgentEvent::ToolExecutionEnd {
      tool_call_id: "sub1".into(),
      tool_name: "subagent".into(),
      result: Arc::new(result),
      is_error: false,
    });

    let id = app.state.chat.messages[0].id;
    assert!(matches!(
      &app.state.chat.messages[0].body,
      Body::ToolResult { subagent: Some(meta), .. }
        if meta.task.as_deref() == Some("查询项目结构")
          && meta.outcome.as_deref() == Some("completed")
          && meta.session_key.as_deref() == Some("test/sub/run_1/sub1")
    ));
    assert!(!app.state.expanded_collapses.contains(&id), "默认折叠");

    let collapsed_total =
      render_helpers::refresh_line_cache(&mut app.state, width);
    let (start, header_len, _) = app
      .state
      .collapse_headers
      .iter()
      .copied()
      .find(|(_, _, bubble_id)| *bubble_id == id)
      .expect("collapse header");
    assert_eq!(header_len, 1);
    let join_lines = |state: &AppState| {
      let (_, _, lines) = dialog::visible_lines(state, width, 10);
      lines
        .iter()
        .flat_map(|line| line.spans.iter())
        .map(|span| span.content.as_ref())
        .collect::<Vec<_>>()
        .join("")
    };
    let header = join_lines(&app.state);
    assert!(header.contains("▸ tool ✓ subagent › completed · 查询项目结构"));
    assert!(!header.contains("子代理最终回复"), "折叠态不展示正文");

    // 点击标题（dialog_area.y + 1 为 Block 内区首行）
    app.on_mouse_down(2, start as u16 + 1);
    assert!(app.state.expanded_collapses.contains(&id), "点击标题应展开");
    assert!(app.state.dialog_selection.is_none(), "标题点击不启动拖选");
    let expanded_total =
      render_helpers::refresh_line_cache(&mut app.state, width);
    assert!(expanded_total > collapsed_total, "展开后行数应增加");
    let expanded = join_lines(&app.state);
    assert!(expanded.contains("task › 查询项目结构"));
    assert!(expanded.contains("result › 子代理最终回复"));
    assert!(expanded.contains("outcome › completed"));
    assert!(!expanded.contains("session ›"));

    app.on_mouse_down(2, start as u16 + 1);
    assert!(!app.state.expanded_collapses.contains(&id), "再点应收起");
    assert_eq!(
      render_helpers::refresh_line_cache(&mut app.state, width),
      collapsed_total
    );
    assert!(!join_lines(&app.state).contains("子代理最终回复"));
  }

  #[test]
  fn ordinary_tool_result_collapses_by_default() {
    let (mut app, _dir) = test_app();
    let width = app.state.dialog_width.max(40);
    app.state.dialog_area = Rect::new(0, 0, width + 3, 10);
    let id = app.state.chat.push(Body::ToolResult {
      call_id: Some("c1".into()),
      tool: "echo".into(),
      text: "普通结果".into(),
      is_error: false,
      running: false,
      subagent: None,
      lines_summary: None,
    });
    let collapsed_total =
      render_helpers::refresh_line_cache(&mut app.state, width);
    assert_eq!(app.state.collapse_headers.len(), 1);
    assert!(!app.state.expanded_collapses.contains(&id), "默认折叠");
    let join_lines = |state: &AppState| {
      let (_, _, lines) = dialog::visible_lines(state, width, 10);
      lines
        .iter()
        .flat_map(|line| line.spans.iter())
        .map(|span| span.content.as_ref())
        .collect::<Vec<_>>()
        .join("")
    };
    let collapsed = join_lines(&app.state);
    assert!(collapsed.contains("▸ tool ✓ echo › 已完成"));
    assert!(!collapsed.contains("普通结果"), "折叠态不显示调用结果");

    app.on_mouse_down(2, 1);
    assert!(app.state.expanded_collapses.contains(&id), "点击标题应展开");
    assert!(app.state.dialog_selection.is_none(), "标题命中不启动拖选");
    let expanded_total =
      render_helpers::refresh_line_cache(&mut app.state, width);
    assert!(expanded_total > collapsed_total, "展开后行数应增加");
    assert!(join_lines(&app.state).contains("result › 普通结果"));
  }

  #[tokio::test]
  async fn subagent_history_replay_restores_collapse_meta() {
    let (mut app, dir) = test_app();
    let sessions = dir.path().join(".ribo/sessions");
    let path = ra_harness::JsonlSessionStore::new(&sessions)
      .session_file_path("test")
      .expect("session path");
    std::fs::create_dir_all(path.parent().expect("session dir"))
      .expect("mkdir sessions");
    let message_line = |msg: &ra_core::message::Message| {
      format!(
        "{{\"v\":1,\"type\":\"message\",\"ts\":0,\"message\":{}}}\n",
        serde_json::to_string(msg).expect("serialize message")
      )
    };
    let mut assistant_message =
      AssistantMessage::empty("mock", "mock-model", 0);
    assistant_message.content = vec![ra_core::message::Content::ToolCall(
      ra_core::message::ToolCall {
        id: "sub1".into(),
        name: "subagent".into(),
        arguments: serde_json::json!({"task": "回放任务"}),
        signature: None,
        namespace: None,
      },
    )];
    assistant_message.stop_reason = StopReason::ToolUse;
    let assistant = Message::Assistant(assistant_message);
    let tool_result = Message::ToolResult(ToolResultMessage {
      tool_call_id: "sub1".into(),
      tool_name: "subagent".into(),
      is_error: false,
      timestamp: 0,
      content: vec![ra_core::message::Content::Text(TextContent {
        content: "回放回复".into(),
        signature: None,
      })],
      details: Some(serde_json::json!({
        "outcome": "completed",
        "subagent_session_key": "test/sub/run_1/sub1",
      })),
      usage: None,
      added_tool_names: Vec::new(),
      visibility: None,
    });
    let mut jsonl = String::from(
      "{\"v\":1,\"type\":\"meta\",\"key\":\"test\",\"created_at\":0}\n",
    );
    jsonl.push_str(&message_line(&assistant));
    jsonl.push_str(&message_line(&tool_result));
    std::fs::write(path, jsonl).expect("write jsonl");

    app.state.status.session_key = "test".into();
    app.load_session_history().await;
    assert_eq!(app.state.chat.messages.len(), 2);
    assert!(matches!(
      &app.state.chat.messages[1].body,
      Body::ToolResult { subagent: Some(meta), text, .. }
        if text == "回放回复"
          && meta.task.as_deref() == Some("回放任务")
          && meta.outcome.as_deref() == Some("completed")
          && meta.session_key.as_deref() == Some("test/sub/run_1/sub1")
    ));
  }

  /// 构造带子代理折叠气泡的 App，并把子会话转录写入隔离存储。
  async fn app_with_subagent_bubble(
    key: Option<&str>,
    write_transcript: bool,
  ) -> (App, tempfile::TempDir, u64) {
    let (mut app, dir) = test_app();
    if write_transcript {
      let sessions = dir.path().join(".ribo/sessions");
      ra_harness::JsonlSessionStore::new(&sessions)
        .append(
          key.expect("transcript key"),
          "run_1",
          &[user_msg("子任务输入"), assistant_msg("轨迹回复")],
        )
        .await
        .expect("write subagent transcript");
    }
    let id = app.state.chat.push(Body::ToolResult {
      call_id: Some("c1".into()),
      tool: "subagent".into(),
      text: "子代理最终回复".into(),
      is_error: false,
      running: false,
      subagent: Some(SubagentMeta {
        task: Some("查询项目结构".into()),
        outcome: Some("completed".into()),
        session_key: key.map(str::to_string),
      }),
      lines_summary: None,
    });
    app.state.dialog_area = Rect::new(0, 0, 100, 30);
    app.prepare_frame(100, 30);
    (app, dir, id)
  }

  fn dialog_visible_text(app: &App, width: u16) -> String {
    let (_, _, lines) = dialog::visible_lines(&app.state, width, 200);
    lines
      .iter()
      .flat_map(|line| line.spans.iter())
      .map(|span| span.content.as_ref())
      .collect::<Vec<_>>()
      .join("")
  }

  #[tokio::test]
  async fn subagent_session_transcript_inlines_in_collapse_panel() {
    let key = "test/sub/run_1/c1";
    let (mut app, _dir, id) = app_with_subagent_bubble(Some(key), true).await;
    let width = app.state.dialog_width;
    let collapsed_total =
      render_helpers::refresh_line_cache(&mut app.state, width);
    assert_eq!(
      collapsed_total,
      dialog::visible_lines(&app.state, width, 200).2.len()
    );

    let (header_start, header_len, _) = *app
      .state
      .collapse_headers
      .iter()
      .find(|(_, _, bid)| *bid == id)
      .expect("collapse header");
    assert_eq!(header_len, 1);
    assert!(
      matches!(
        app.on_mouse_down(2, header_start as u16 + 1),
        Some(AppInput::LoadSubagentSession(bid, ref k)) if bid == id && k == key
      ),
      "展开时自动触发只读加载"
    );
    assert!(app.state.expanded_collapses.contains(&id));
    assert!(app.state.dialog_selection.is_none());
    assert!(matches!(
      app.state.subagent_transcripts.get(key),
      Some(TranscriptLoadState::Loading)
    ));
    let loading_total =
      render_helpers::refresh_line_cache(&mut app.state, width);
    assert_eq!(
      loading_total,
      dialog::visible_lines(&app.state, width, 200).2.len()
    );
    assert!(
      dialog_visible_text(&app, width).contains("加载子会话轨迹…"),
      "加载中提示内联显示"
    );

    app.load_subagent_session(id, key.to_string()).await;
    assert!(matches!(
      app.state.subagent_transcripts.get(key),
      Some(TranscriptLoadState::Ready(_))
    ));
    let transcript_total =
      render_helpers::refresh_line_cache(&mut app.state, width);
    assert!(transcript_total > loading_total);
    assert_eq!(
      transcript_total,
      dialog::visible_lines(&app.state, width, 200).2.len()
    );
    let text = dialog_visible_text(&app, width);
    assert!(text.contains("task › 查询项目结构"));
    assert!(text.contains("you › 子任务输入"));
    assert!(text.contains("assistant › 轨迹回复"));
    assert!(text.contains("result › 子代理最终回复"));
    assert!(text.contains("outcome › completed"));
    assert!(!text.contains("session ›"));
    assert!(
      text.find("task ›").unwrap() < text.find("you › 子任务输入").unwrap()
    );
    assert!(
      text.find("assistant › 轨迹回复").unwrap()
        < text.find("result ›").unwrap()
    );
    assert!(text.find("result ›").unwrap() < text.find("outcome ›").unwrap());

    // 再次点击面板标题整体收起，缓存保留；再展开直接显示轨迹，无需二次展开轨迹
    assert!(app.on_mouse_down(2, header_start as u16 + 1).is_none());
    assert!(!app.state.expanded_collapses.contains(&id));
    assert!(app.state.subagent_transcripts.contains_key(key));
    assert_eq!(
      render_helpers::refresh_line_cache(&mut app.state, width),
      collapsed_total
    );
    assert!(!dialog_visible_text(&app, width).contains("you › 子任务输入"));
    assert!(app.on_mouse_down(2, header_start as u16 + 1).is_none());
    assert!(app.state.expanded_collapses.contains(&id));
    assert_eq!(
      render_helpers::refresh_line_cache(&mut app.state, width),
      transcript_total
    );
    assert!(
      dialog_visible_text(&app, width).contains("assistant › 轨迹回复"),
      "缓存命中后轨迹直接展示"
    );
  }

  #[tokio::test]
  async fn subagent_session_error_dedup_and_history_clear() {
    let key = "test/sub/run_1/missing";
    let (mut app, _dir, id) = app_with_subagent_bubble(Some(key), false).await;
    let width = app.state.dialog_width;
    let (header_start, _, _) = app
      .state
      .collapse_headers
      .iter()
      .find(|(_, _, bid)| *bid == id)
      .copied()
      .expect("collapse header");
    app
      .handle_input(AppInput::MouseDown(2, header_start as u16 + 1))
      .await;
    assert!(
      app.state.expanded_collapses.contains(&id),
      "header click should expand"
    );
    assert!(matches!(
      app.state.subagent_transcripts.get(key),
      Some(TranscriptLoadState::Error(_))
    ));
    assert!(app.state.overlay_text.is_none(), "错误内联显示，不弹浮层");
    let text = dialog_visible_text(&app, width);
    assert!(text.contains("task › 查询项目结构"));
    assert!(text.contains("轨迹读取失败："));
    assert!(!text.contains("session ›"));
    assert_eq!(
      render_helpers::refresh_line_cache(&mut app.state, width),
      dialog::visible_lines(&app.state, width, 200).2.len()
    );

    // Loading 去重：Loading 中收起再展开不发起新加载
    app
      .state
      .subagent_transcripts
      .insert(key.into(), TranscriptLoadState::Loading);
    assert!(app.on_mouse_down(2, header_start as u16 + 1).is_none());
    assert!(
      app.on_mouse_down(2, header_start as u16 + 1).is_none(),
      "Loading 中重复展开不重复发起"
    );

    // 切会话重载历史：缓存与展开态一并清空
    app.load_session_history().await;
    assert!(app.state.subagent_transcripts.is_empty());
    assert!(app.state.collapse_headers.is_empty());
    assert!(app.state.expanded_collapses.is_empty());
  }

  #[tokio::test]
  async fn collapse_inline_narrow_screen_and_scroll_compensation() {
    let key = "test/sub/run_1/narrow";
    let (mut app, _dir, _) = app_with_subagent_bubble(Some(key), true).await;
    // 先放 8 条填充消息，再放子代理气泡，使折叠标题落在会话末尾
    app.state.chat.clear();
    app.state.scroll.clear_cache();
    app.state.expanded_collapses.clear();
    for n in 0..8 {
      app.state.chat.push(Body::User(format!("填充消息{n}")));
    }
    let id = app.state.chat.push(Body::ToolResult {
      call_id: Some("c1".into()),
      tool: "subagent".into(),
      text: "子代理最终回复".into(),
      is_error: false,
      running: false,
      subagent: Some(SubagentMeta {
        task: Some("查询项目结构".into()),
        outcome: Some("completed".into()),
        session_key: Some(key.into()),
      }),
      lines_summary: None,
    });
    // 构造窄屏与极小视口（visible = height - 2 = 2 行）
    app.state.dialog_area = Rect::new(0, 0, 60, 4);
    app.prepare_frame(60, 4);
    let width = app.state.dialog_width;
    assert!(width < 40, "窄屏下折叠面板应折行");
    let total = render_helpers::refresh_line_cache(&mut app.state, width);
    let (header_start, header_len, _) = *app
      .state
      .collapse_headers
      .iter()
      .find(|(_, _, bid)| *bid == id)
      .expect("collapse header");
    assert!(header_len >= 1, "窄屏标题可折多行");
    let max_offset = total.saturating_sub(app.dialog_visible_rows());
    assert!(
      header_start <= max_offset && max_offset < header_start + header_len,
      "标题行应处于视口顶部附近"
    );
    app.state.scroll.follow_end = false;
    app.state.scroll.offset = max_offset as u16;

    // 点击顶部标题行展开，视口顶部应保持同一标题行
    app.handle_input(AppInput::MouseDown(2, 1)).await;
    assert!(app.state.expanded_collapses.contains(&id));
    let expanded_total =
      render_helpers::refresh_line_cache(&mut app.state, width);
    assert_eq!(
      expanded_total,
      dialog::visible_lines(&app.state, width, expanded_total)
        .2
        .len(),
      "窄屏展开后行数缓存与真实渲染一致"
    );
    assert_eq!(
      usize::from(app.state.scroll.offset),
      max_offset + expanded_total - total,
      "非粘底视口应随展开行数补偿"
    );
    let expanded_text = dialog_visible_text(&app, width);
    assert!(expanded_text.contains("task › 查询项目结构"));
    assert!(!expanded_text.contains("session ›"));
  }

  /// 构造已绑定当前会话键、可渲染的测试 App。
  fn live_app() -> (App, tempfile::TempDir) {
    let (mut app, dir) = test_app();
    app.state.status.session_key = "test".into();
    app.state.dialog_area = Rect::new(0, 0, 100, 30);
    app.prepare_frame(100, 30);
    (app, dir)
  }

  fn subagent_start_frame(key: &str, call_id: &str) -> serde_json::Value {
    serde_json::json!({
      "kind": SUBAGENT_STARTED_NOTIFICATION,
      "subagent_session_key": key,
      "tool_call_id": call_id,
    })
  }

  fn subagent_tool_start() -> AgentEvent {
    AgentEvent::ToolExecutionStart {
      tool_call_id: "c1".into(),
      tool_name: "subagent".into(),
      args: serde_json::json!({"task": "实时子任务"}),
    }
  }

  fn stream_item(key: &str, event: AgentEvent) -> SubagentStreamItem {
    SubagentStreamItem {
      key: key.to_string(),
      event: SubagentStreamEvent::Agent(Box::new(event)),
    }
  }

  #[tokio::test]
  async fn subagent_live_stream_auto_expands_follows_and_collapses_on_end() {
    let (mut app, _dir) = live_app();
    let key = "test/sub/run_1/c1";
    app.apply_event(&subagent_tool_start());
    let id = app.state.chat.messages[0].id;

    assert_eq!(
      app
        .on_subagent_session_started(&subagent_start_frame(key, "c1"))
        .as_deref(),
      Some(key)
    );
    assert!(app.state.expanded_collapses.contains(&id));
    assert!(app.state.scroll.follow_end);
    assert_eq!(app.state.live_subagent_sessions.get(key), Some(&id));
    assert!(matches!(
      &app.state.chat.messages[0].body,
      Body::ToolResult { subagent: Some(meta), .. }
        if meta.session_key.as_deref() == Some(key)
    ));
    // 重复通知不重复启动 listener
    assert_eq!(
      app.on_subagent_session_started(&subagent_start_frame(key, "c1")),
      None
    );

    // 用户中途上滚脱离粘底后，后续轨迹更新不强制拉回
    app.state.scroll.follow_end = false;
    app.state.scroll.offset = 0;
    app.apply_subagent_stream(stream_item(
      key,
      AgentEvent::MessageStart {
        message: user_msg("实时输入"),
      },
    ));
    app.apply_subagent_stream(stream_item(
      key,
      AgentEvent::MessageStart {
        message: assistant_msg("草稿"),
      },
    ));
    let partial = match assistant_msg("终稿") {
      Message::Assistant(assistant) => Arc::new(assistant),
      other => panic!("期望助手消息，实际 {other:?}"),
    };
    app.apply_subagent_stream(stream_item(
      key,
      AgentEvent::MessageUpdate { partial },
    ));
    assert!(!app.state.scroll.follow_end, "用户上滚后应尊重脱离粘底");
    let text = match app.state.subagent_transcripts.get(key) {
      Some(TranscriptLoadState::Ready(text)) => text.clone(),
      other => panic!("应为 Ready，实际 {other:?}"),
    };
    assert!(text.contains("you › 实时输入"));
    assert!(text.contains("assistant › 终稿"));
    assert!(!text.contains("草稿"), "MessageUpdate 应替换末块而非追加");
    let width = app.state.dialog_width;
    assert_eq!(
      render_helpers::refresh_line_cache(&mut app.state, width),
      dialog::visible_lines(&app.state, width, 200).2.len()
    );

    // AgentEnd 全量校准并自动折叠，缓存保留终态文本
    assert_eq!(
      app.apply_subagent_stream(stream_item(
        key,
        AgentEvent::AgentEnd {
          messages: vec![user_msg("实时输入"), assistant_msg("终稿")],
          outcome: ra_agent::types::LoopOutcome::Completed,
        },
      )),
      None
    );
    assert!(!app.state.expanded_collapses.contains(&id));
    assert!(!app.state.live_subagent_sessions.contains_key(key));
    assert!(matches!(app.state.subagent_transcripts.get(key),
        Some(TranscriptLoadState::Ready(text)) if text.contains("assistant › 终稿")));
    assert_eq!(
      render_helpers::refresh_line_cache(&mut app.state, width),
      dialog::visible_lines(&app.state, width, 200).2.len()
    );
  }

  #[tokio::test]
  async fn subagent_live_notification_before_tool_start_activates_on_start() {
    let (mut app, _dir) = live_app();
    let key = "test/sub/run_1/c1";
    assert_eq!(
      app.on_subagent_session_started(&subagent_start_frame(key, "c1")),
      Some(key.to_string())
    );
    assert!(app.state.pending_subagent_starts.contains_key("c1"));
    assert!(app.state.live_subagent_sessions.is_empty());

    app.apply_event(&subagent_tool_start());
    let id = app.state.chat.messages[0].id;
    assert!(!app.state.pending_subagent_starts.contains_key("c1"));
    assert_eq!(app.state.live_subagent_sessions.get(key), Some(&id));
    assert!(app.state.expanded_collapses.contains(&id));
  }

  #[tokio::test]
  async fn subagent_live_lagged_resync_and_session_switch_clear() {
    let (mut app, dir) = live_app();
    let key = "test/sub/run_1/c1";
    app.apply_event(&subagent_tool_start());
    assert_eq!(
      app.on_subagent_session_started(&subagent_start_frame(key, "c1")),
      Some(key.to_string())
    );
    let lagged = SubagentStreamItem {
      key: key.to_string(),
      event: SubagentStreamEvent::Lagged,
    };
    assert_eq!(app.apply_subagent_stream(lagged), Some(key.to_string()));

    let sessions = dir.path().join(".ribo/sessions");
    ra_harness::JsonlSessionStore::new(&sessions)
      .append(
        key,
        "run_1",
        &[user_msg("磁盘输入"), assistant_msg("磁盘回复")],
      )
      .await
      .expect("write subagent transcript");
    app.resync_subagent_session(key).await;
    assert!(matches!(app.state.subagent_transcripts.get(key),
        Some(TranscriptLoadState::Ready(text)) if text.contains("assistant › 磁盘回复")));

    app.state.status.session_key = "other".into();
    app.load_session_history().await;
    assert!(app.state.live_subagent_sessions.is_empty());
    assert!(app.state.live_subagent_listeners.is_empty());
    assert!(app.state.live_subagent_blocks.is_empty());
    assert!(app.state.pending_subagent_starts.is_empty());
    assert!(app.state.subagent_transcripts.is_empty());
  }

  #[tokio::test]
  async fn subagent_live_end_to_end_auto_expands_and_collapses() {
    let parent_step = MockStep::Complete(Arc::new(|_| {
      let mut message = AssistantMessage::empty("mock", "mock-model", 0);
      message.content = vec![Content::ToolCall(ra_core::message::ToolCall {
        id: "call_live".into(),
        name: "subagent".into(),
        arguments: serde_json::json!({"task": "实时端到端子任务"}),
        signature: None,
        namespace: None,
      })];
      (StopReason::ToolUse, message)
    }));
    let child_step = MockStep::Complete(Arc::new(|_| {
      let mut message = AssistantMessage::empty("mock", "mock-model", 0);
      message.content = vec![Content::Text(TextContent {
        content: "子代理实时结论".into(),
        signature: None,
      })];
      (StopReason::Stop, message)
    }));
    let final_step = MockStep::Complete(Arc::new(|_| {
      let mut message = AssistantMessage::empty("mock", "mock-model", 0);
      message.content = vec![Content::Text(TextContent {
        content: "父最终结论".into(),
        signature: None,
      })];
      (StopReason::Stop, message)
    }));
    let (mut app, _dir) =
      test_app_with_steps(vec![parent_step, child_step, final_step]);
    app.prepare_startup().await;
    app.state.dialog_area = Rect::new(0, 0, 100, 30);
    app.prepare_frame(100, 30);
    let mut sources = app.take_event_sources();
    input_view::set_editor_text(&app.state, "启动子代理");
    assert!(turn_ctl::submit(&mut app.state, &app.session));

    let mut saw_expanded = false;
    let mut saw_child_text = false;
    let deadline =
      tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
      tokio::select! {
        event = sources.events.recv() => {
          match event {
            Ok(first) => app
              .process_event_batch_from(first, &mut sources.events)
              .await,
            Err(_) => break,
          }
        }
        frame = sources.subagent_notifications.recv() => {
          if let Ok(frame) = frame
            && let Some(key) = app.on_subagent_session_started(&frame)
          {
            app.spawn_subagent_stream_listener(
              key.clone(),
              sources.subagent_stream_tx.clone(),
            );
            app.resync_subagent_session(&key).await;
          }
        }
        item = sources.subagent_stream.recv() => {
          if let Some(item) = item {
            let resync = app.apply_subagent_stream(item);
            if let Some(key) = resync {
              app.resync_subagent_session(&key).await;
            }
          }
        }
        // 周期唤醒以检查 deadline 与退出条件，避免静默时 select 永久挂起
        _ = tokio::time::sleep(std::time::Duration::from_millis(20)) => {}
      }
      if !app.state.expanded_collapses.is_empty() {
        saw_expanded = true;
      }
      if app.state.subagent_transcripts.values().any(|state| {
        matches!(state, TranscriptLoadState::Ready(text) if text.contains("子代理实时结论"))
      }) {
        saw_child_text = true;
      }
      if !app.state.status.in_flight
        && app.state.live_subagent_sessions.is_empty()
        && saw_expanded
        && saw_child_text
      {
        break;
      }
    }
    assert!(saw_expanded, "子代理运行期间折叠面板应自动展开");
    assert!(saw_child_text, "应实时收到子代理轨迹文本");
    assert!(
      app.state.live_subagent_sessions.is_empty(),
      "子代理结束后实时态应清空"
    );
    assert!(
      app.state.expanded_collapses.is_empty(),
      "子代理结束后应自动折叠"
    );
    assert!(
      app.state.subagent_transcripts.values().any(|state| {
        matches!(state, TranscriptLoadState::Ready(text)
          if text.contains("assistant › 子代理实时结论"))
      }),
      "折叠后子代理终态轨迹仍应缓存"
    );
  }

  #[tokio::test]
  async fn subagent_live_parent_tool_end_finalizes_without_child_events() {
    let (mut app, dir) = live_app();
    let key = "test/sub/run_1/c1";
    let sessions = dir.path().join(".ribo/sessions");
    ra_harness::JsonlSessionStore::new(&sessions)
      .append(
        key,
        "run_1",
        &[user_msg("子任务输入"), assistant_msg("兜底结论")],
      )
      .await
      .expect("write subagent transcript");

    app.apply_event(&subagent_tool_start());
    let id = app.state.chat.messages[0].id;
    app.on_subagent_session_started(&subagent_start_frame(key, "c1"));
    assert!(app.state.expanded_collapses.contains(&id));

    app.apply_event(&AgentEvent::ToolExecutionEnd {
      tool_call_id: "c1".into(),
      tool_name: "subagent".into(),
      result: Arc::new(ra_tools::types::ToolExecutionResult {
        content: vec![ra_tools::types::ToolOutput::Text(TextContent {
          content: "兜底结论".into(),
          signature: None,
        })],
        details: Some(serde_json::json!({
          "outcome": "completed",
          "subagent_session_key": key,
        })),
        ..Default::default()
      }),
      is_error: false,
    });
    let keys = std::mem::take(&mut app.state.pending_finalize_subagents);
    assert!(keys.contains(key));
    for pending in keys {
      app.finalize_live_subagent(&pending).await;
    }
    assert!(!app.state.expanded_collapses.contains(&id));
    assert!(app.state.live_subagent_sessions.is_empty());
    assert!(matches!(app.state.subagent_transcripts.get(key),
        Some(TranscriptLoadState::Ready(text)) if text.contains("assistant › 兜底结论")));
  }
}
