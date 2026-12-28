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
use crate::approval;
#[cfg(test)]
use crate::event_reducer;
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
  }

  /// 绘制一帧：刷新行数缓存（按当前宽度）→ 布局渲染。
  ///
  /// 生产路径由 ratatui-kit `RootView` 桥接管（`kit.rs`）；本方法保留为
  /// 测试辅助——`batch_applies_then_draws_once` 验证「批处理 → 至多一次
  /// draw」契约与宽度等式。
  pub(crate) fn draw<B: ratatui::backend::Backend>(
    &mut self,
    terminal: &mut ratatui::Terminal<B>,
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

  /// 鼠标按下（委托 [`crate::mouse::on_down`]）。
  fn on_mouse_down(&mut self, column: u16, row: u16) {
    crate::mouse::on_down(&mut self.state, column, row);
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
  use ratatui::backend::TestBackend;
  use ratatui::layout::Rect;

  use super::*;
  use crate::state::ChatBubbleBody;
  use crate::state::ChatBubbleBody as Body;
  use crate::state::ScrollbarHover;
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

  // 场景：完整事件序列 → AppState 快照。
  // 预期：气泡 [User, Assistant(流式聚合), ToolResult]、工具条目 Done、
  // usage 累计、AgentEnd 复位 Idle。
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

  // 场景：状态快照事件映射到 AppState。
  // 预期：phase / progress 更新，TurnStart 重置进度，AgentEnd 清空阶段。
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

  // 场景：多事件同轮批处理 → 至多一次 draw。
  // 预期：手动应用一批事件后单次 draw 计数 +1（无逐事件重绘）。
  #[test]
  fn batch_applies_then_draws_once() {
    let (mut app, _dir) = test_app();
    let mut terminal =
      ratatui::Terminal::new(TestBackend::new(80, 24)).expect("test backend");

    app.apply_event(&AgentEvent::AgentStart);
    app.apply_event(&AgentEvent::TurnStart);
    app.apply_event(&AgentEvent::MessageStart {
      message: user_msg("hi"),
    });
    let draws_after_events = app.draws;
    app.draw(&mut terminal).expect("test backend draw");
    assert_eq!(app.draws, draws_after_events + 1, "一轮至多一次 draw");
  }

  // 场景：Lagged 丢弃本地基线（清流式指针 + 缓存）。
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

  // 场景：中文 / Emoji 经编辑器输入保持 char boundary 安全。
  // 预期：多字节字符逐个插入不 panic、文本完整、光标可继续输入。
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

  // 场景：在途回合拒绝第二次提交（对齐 CLI 串行回合）。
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

  // 场景：冷启动回放后 provider 已按当前转录写入估算三态
  // → 首次对话前侧栏即有数值；刷新时读回并同步窗口分母。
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
    // 窗口分母同步自装配期真值
    assert_eq!(app.state.status.context_window, 8192);
  }

  // 场景：请求结束后统计已写入会话，TUI 下一批事件处理时读回最新值。
  // 预期：真实 mock 回合结束后 current_tokens 为请求视图估算（>0），
  // 一次批处理 + 刷新即与 harness 读数一致，冷启动零值不再残留。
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

  // 场景：一个事件批次包含回合全程多类事件。
  // 预期：一次批处理全部应用（气泡齐全、AgentEnd 复位 Idle），统计只
  // 读回一次且为最新请求视图，无事件遗漏。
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
      ratatui::Terminal::new(TestBackend::new(100, 30)).expect("backend");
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
      ratatui::Terminal::new(TestBackend::new(50, 24)).expect("backend");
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
    // 路径经 store 的 hash 布局函数生成，与生产读取口径一致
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

  // 场景：装配警告浮层文本构建。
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

  // 场景：有警告时首帧自动弹出警告浮层（不覆盖已有浮层）。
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

  // 场景：ChatState::clear 清空气泡、流式指针与失效缓存。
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
      ratatui::Terminal::new(TestBackend::new(100, 24)).expect("backend");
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
      thinking: String::new(),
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
      ratatui::Terminal::new(TestBackend::new(100, 24)).expect("backend");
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
      thinking: String::new(),
      error: None,
    });
    app.state.scroll.follow_end = true;

    let mut terminal =
      ratatui::Terminal::new(TestBackend::new(100, 24)).expect("backend");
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
      ratatui::Terminal::new(TestBackend::new(100, 30)).expect("backend");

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

  // ===== 审批浮层 =====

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

  // 场景：挂起请求登记后浮层接管按键，y 送出批准决策。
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

  // 场景：s 键送出会话级即席授权批准（工具名取挂起请求）。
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

  // 场景：n 键拒绝；e 进改参编辑态（Esc 收起回浮层）；坏 JSON 保持
  // 挂起、好 JSON 送出 Edit 决策。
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

  // 场景：无挂起时审批命令提示（对齐 CLI），不触碰桥。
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

  // 场景：回合已收尾时到达的审批请求被丢弃（与 CLI 竞态语义一致）。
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

  // 场景：AgentEnd 收敛清挂起态（取消 / 超时路径浮层关闭）。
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

  // 场景：审批浮层渲染卡片（工具名、request_id、键位提示）；改参
  // 编辑态浮层收起。
  #[tokio::test]
  async fn approval_overlay_renders_card() {
    let (mut app, _dir) = test_app();
    set_running(&mut app);
    app.on_approval_request(sample_request("req-t7"));
    let mut terminal =
      ratatui::Terminal::new(TestBackend::new(100, 30)).expect("backend");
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
      ratatui::Terminal::new(TestBackend::new(80, 12)).expect("backend");

    let buffer_text = |terminal: &ratatui::Terminal<TestBackend>| -> String {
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

  // 场景：审批浮层翻页键生效、新请求重置偏移。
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

  // 场景：鼠标滚轮上/下滚动对话区；粘底态首次上滚从真实底部起算。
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

  // 场景：审批浮层挂起时滚轮作用于审批卡片，不动对话区。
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

  // 场景：点击/拖动滚动条定位对话区；松手后拖拽态清除且不再响应拖动。
  #[test]
  fn mouse_drag_scrollbar_seeks_dialog_viewport() {
    let (mut app, _dir) = test_app();
    app.state.chat.push(Body::User("行".repeat(600)));
    let width = app.state.dialog_width;
    app.state.dialog_area = ratatui::layout::Rect::new(0, 0, width + 3, 10);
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

  // 场景：点击非轨道区域与审批浮层挂起期间不启动滚动条拖拽。
  #[tokio::test]
  async fn mouse_drag_scrollbar_ignores_outside_and_approval() {
    let (mut app, _dir) = test_app();
    set_running(&mut app);
    app.state.chat.push(Body::User("行".repeat(600)));
    let width = app.state.dialog_width;
    app.state.dialog_area = ratatui::layout::Rect::new(0, 0, width + 3, 10);
    let geo = app.scrollbar_geometry().expect("scrollable");

    app.on_mouse_down(geo.track.x + 1, geo.track.y);
    assert!(app.state.scrollbar_drag.is_none());

    app.on_approval_request(sample_request("req-drag"));
    app.on_mouse_down(geo.track.x, geo.track.y + 2);
    assert!(app.state.scrollbar_drag.is_none());
    assert!(app.state.scroll.follow_end);
  }

  // 场景：鼠标悬停在滑块 / 轨道 / 外部时切换高亮档位，重复位置不触发重绘。
  #[test]
  fn mouse_hover_tracks_scrollbar_and_skips_redundant_draws() {
    let (mut app, _dir) = test_app();
    app.state.chat.push(Body::User("行".repeat(600)));
    let width = app.state.dialog_width;
    app.state.dialog_area = ratatui::layout::Rect::new(0, 0, width + 3, 10);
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

  // 场景：对话区鼠标拖选产生高亮文本，滚动后选区自动失效。
  #[test]
  fn mouse_drag_selects_dialog_text_and_invalidates_on_scroll() {
    let (mut app, _dir) = test_app();
    app.state.chat.push(Body::User("你好 world".into()));
    app.state.chat.push(Body::User("行".repeat(600)));
    let width = app.state.dialog_width;
    app.state.dialog_area = ratatui::layout::Rect::new(0, 0, width + 3, 10);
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

  // 场景：输入框鼠标拖选映射到 TextArea 选区。
  #[test]
  fn mouse_drag_selects_editor_text() {
    let (mut app, _dir) = test_app();
    input_view::set_editor_text(&app.state, "hello world");
    app.state.input_area = ratatui::layout::Rect::new(0, 20, 40, 3);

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

  // 场景：OSC 52 剪贴板序列对 UTF-8 正确做 base64 编码。
  #[test]
  fn osc52_encodes_utf8_payload() {
    assert_eq!(crate::mouse::base64_encode(b"Hi!"), "SGkh");
    assert_eq!(
      crate::mouse::osc52_sequence("Hi!"),
      "\x1b]52;c;SGkh\x07"
    );
  }

  // 场景：subagent 工具事件 → Collapse 折叠面板（task / outcome / session_key）。
  // 预期：默认折叠仅显示一行摘要；点击标题展开正文与轨迹入口，再点收起；
  // 标题点击不启动文本拖选。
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
    assert!(expanded.contains("子代理最终回复"));
    assert!(
      expanded.contains("session › test/sub/run_1/sub1（轨迹入口，待接入）")
    );

    app.on_mouse_down(2, start as u16 + 1);
    assert!(!app.state.expanded_collapses.contains(&id), "再点应收起");
    assert_eq!(
      render_helpers::refresh_line_cache(&mut app.state, width),
      collapsed_total
    );
    assert!(!join_lines(&app.state).contains("子代理最终回复"));
  }

  // 场景：普通工具结果不带折叠元数据；点击对话区照常启动文本选区。
  #[test]
  fn ordinary_tool_result_is_not_collapsible() {
    let (mut app, _dir) = test_app();
    let width = app.state.dialog_width.max(40);
    app.state.dialog_area = Rect::new(0, 0, width + 3, 10);
    app.state.chat.push(Body::ToolResult {
      call_id: Some("c1".into()),
      tool: "read".into(),
      text: "普通结果".into(),
      is_error: false,
      running: false,
      subagent: None,
    });
    let total = render_helpers::refresh_line_cache(&mut app.state, width);
    assert!(app.state.collapse_headers.is_empty());
    assert!(total > 0);
    app.on_mouse_down(2, 1);
    assert!(app.state.dialog_selection.is_some(), "普通气泡应可拖选");
  }

  // 场景：历史转录回放恢复 subagent 折叠元数据（含从 ToolCall 关联的 task）。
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
}
