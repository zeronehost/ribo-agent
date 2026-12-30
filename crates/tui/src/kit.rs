//! 基于 ratatui-kit 的声明式 TUI 运行时。
//!
//! 入口 `element!(RiboApp).fullscreen().await` 把 raw mode / 备用屏 /
//! 事件流 / 渲染循环交给框架；本模块只负责：
//! - `Runtime`：非响应式服务句柄（`CliSession` / 输入通道 / 退出超时），
//!   经 `ContextProvider` 注入组件树；
//! - `RiboApp` 根组件：`use_state` 持有 `State<AppState>`，
//!   `set_auto_quit_on_ctrl_c(false)` 保留二段式 Ctrl-C 退出，
//!   `use_future` 常驻任务订阅 `AgentEvent` / 审批 / spinner，
//!   `use_event_handler` 接管键盘事件并写入 `State` 唤醒重绘；
//! - `RootView` 手写 `Component` 桥：按既有 `RootLayout` 几何切分区域，
//!   复用折行实际值与各 `View::render`，保证行为零回归。

use std::sync::{Arc, Mutex};
use std::time::Duration;

use ra_cli::config::assemble::CliSession;
use ratatui_kit::prelude::*;
use tokio::sync::{broadcast, mpsc};

use crate::app::{approval_request, live_subagent};
use crate::approval;
use crate::event_reducer;
use crate::input::{AppInput, to_app_input};
use crate::input_dispatch;
use crate::lifecycle;
use crate::render_helpers;
use crate::session_history;
use crate::state::AppState;
use crate::view::RootLayout;

/// 一次性移交的运行时负载：会话服务 + 输入接收端 + 退出超时。
///
/// 由 `main.rs` 在 `element!` 之前构造，经 [`Runtime`] 的 `Mutex` 在
/// `use_future` 常驻任务中 `take` 一次，避免 `CliSession` 进入 `State<T>`
///（`CliSession` 含 `broadcast::Receiver` 等，不满足响应式状态约束）。
pub struct RuntimePayload {
  /// 会话门面（harness / skills / 事件订阅源 / 审批桥）。
  pub session: CliSession,
  /// 输入事件接收端（键盘 handler 经 `input_tx` 投喂）。
  pub input_rx: mpsc::UnboundedReceiver<AppInput>,
  /// Ctrl-C 退出超时。
  pub ctrl_c_timeout: Duration,
}

/// 非响应式服务句柄：经 `ContextProvider` 注入组件树。
pub struct Runtime {
  /// 一次性负载；`use_future` 常驻任务首帧 `take` 走。
  pub payload: Mutex<Option<RuntimePayload>>,
  /// 输入事件发送端（键盘 handler 克隆持有）。
  pub input_tx: mpsc::UnboundedSender<AppInput>,
  /// 初始状态树；`use_state` 首帧 `take` 走。
  pub initial_state: Mutex<Option<AppState>>,
}

impl Runtime {
  /// 构造运行时：创建输入通道，把初始状态与会话服务打包移交。
  pub fn new(session: CliSession, ctrl_c_timeout: Duration) -> Self {
    let (input_tx, input_rx) = mpsc::unbounded_channel();
    let state = AppState::new(
      session.mode,
      session.provider_id.clone(),
      session.model_name.clone(),
      session.warnings.clone(),
      session.default_key.clone(),
    );
    Self {
      payload: Mutex::new(Some(RuntimePayload {
        session,
        input_rx,
        ctrl_c_timeout,
      })),
      input_tx,
      initial_state: Mutex::new(Some(state)),
    }
  }
}

/// 根组件：状态树 + 事件驱动 + 键盘输入层 + 布局子树。
#[component]
pub fn RiboApp(mut hooks: Hooks) -> impl Into<AnyElement<'static>> {
  let runtime = hooks.use_context::<Arc<Runtime>>();
  let runtime = (*runtime).clone();

  // 关闭框架默认 Ctrl+C 直接退出，交给应用层二段式优雅退出流程
  //（在途 stop → 等待落盘 / 超时 → 二次 Ctrl-C 强退）。
  hooks
    .use_context_mut::<SystemContext>()
    .set_auto_quit_on_ctrl_c(false);

  let state = hooks.use_state(|| {
    runtime
      .initial_state
      .lock()
      .expect("runtime initial_state poisoned")
      .take()
      .expect("initial state taken once")
  });
  let mut exit = hooks.use_exit();

  // 键盘 / 尺寸事件：投喂给常驻异步任务统一串行处理（避免重入与借用冲突）。
  let input_tx = runtime.input_tx.clone();
  hooks.use_event_handler(
    EventScope::Global,
    EventPriority::High,
    move |event| {
      if let Some(input) = to_app_input(event) {
        // 每次按键都会命中：保持 debug，避免 info 级别刷屏
        tracing::debug!("global key handler fired");
        let _ = input_tx.send(input);
        EventResult::Consumed
      } else {
        EventResult::Ignored
      }
    },
  );

  // 常驻异步任务：取代旧 `App::run` 的四源 select，事件写入 State 唤醒渲染。
  hooks.use_future(async move {
    let payload = runtime
      .payload
      .lock()
      .expect("runtime payload poisoned")
      .take()
      .expect("runtime payload taken once");
    run_event_loop(payload, state).await;
    exit();
  });

  element!(ContextProvider(value: Some(Context::owned(state))) {
    RootView(state: state)
  })
}

/// 常驻事件循环：冷启动加载 → 四源 select → 写入 `State` 唤醒重绘。
async fn run_event_loop(payload: RuntimePayload, state: State<AppState>) {
  let RuntimePayload {
    mut session,
    mut input_rx,
    ctrl_c_timeout,
  } = payload;
  state.write().ctrl_c_timeout = ctrl_c_timeout;
  tracing::info!("event loop start");
  let mut subagent_notifications = session
    .harness
    .subscribe_session_notifications(&state.read().status.session_key);
  let (subagent_stream_tx, mut subagent_stream) =
    mpsc::unbounded_channel::<live_subagent::SubagentStreamItem>();

  // 冷启动即有转录（磁盘回放）：先加载历史气泡 + ctx 占比再绘制首帧。
  // 两个异步加载（session_messages / session_compaction_stats 内部均为
  // provider.get_or_create）必须**不持 State 锁**执行——持有 state.write()
  // 守卫跨 await 会令渲染循环与输入分发全程阻塞在锁上（PTY E2E 冷启动
  // 挂死复盘），故先无锁取数、再一次性写回。
  let session_key = state.read().status.session_key.clone();
  tracing::info!(%session_key, "cold start: loading session history");
  let messages = match session_history::fetch_session_history(
    &session,
    &session_key,
  )
  .await
  {
    Ok(messages) => Some(messages),
    Err(err) => {
      tracing::warn!(%session_key, %err, "load session history failed");
      None
    }
  };
  tracing::info!(%session_key, "cold start: session history fetched");
  let compaction =
    session_history::fetch_compaction_stats(&session, &session_key).await;
  tracing::info!(%session_key, "cold start: compaction stats fetched");

  // 取数完成后一次性写回：历史气泡 + ctx 三态 + 装配期警告自动弹出
  //（不覆盖已有浮层，如历史加载失败提示）
  {
    let mut guard = state.write();
    match &messages {
      Some(messages) => {
        session_history::apply_session_history(
          &mut guard,
          &session_key,
          messages,
        );
      }
      None => {
        event_reducer::set_overlay(&mut guard, "会话历史加载失败，显示为空")
      }
    }
    session_history::apply_context_stats(&mut guard, &session, compaction);
    if let Some(text) =
      event_reducer::warnings_overlay_text(&guard.status.warnings)
      && guard.overlay_text.is_none()
    {
      event_reducer::set_overlay(&mut guard, text);
    }
  }

  // loading 动画时钟：100ms/帧；仅在途时递增帧号并唤醒重绘
  let mut ticker = tokio::time::interval(std::time::Duration::from_millis(100));
  ticker.tick().await; // 消费首次立即触发，避免开局空转

  loop {
    tokio::select! {
      _ = ticker.tick() => {
        let mut guard = state.write();
        if guard.status.in_flight {
          guard.spinner_tick = guard.spinner_tick.wrapping_add(1);
        }
        // 空闲帧不唤醒：write_no_update 已在 guard 内，这里靠条件跳过通知
        // （idle 时不写字段，State 的 is_changed 不变，不会触发重绘）
      }
      input = input_rx.recv() => {
        match input {
          None => {
            tracing::info!("input channel closed, exiting event loop");
            break; // 输入通道关闭（终端退出）
          }
          Some(AppInput::Key(key)) => {
            // 每次按键都会命中：保持 debug，避免 info 级别刷屏
            tracing::debug!(?key, "app key received");
            // 同步分支短守卫处理；异步命令（/sessions /stop）在无锁窗口
            // 执行 IO——持守卫跨 await 会堵死渲染循环的同步锁（Real 模式
            // 输入冻结事故根因，2026-12-27 复盘）
            input_dispatch::dispatch_key(&state, &session, key).await;
          }
          Some(AppInput::MouseScroll(delta)) => {
            crate::mouse::on_scroll(&mut state.write(), delta);
          }
          Some(AppInput::MouseMove(col, row)) => {
            crate::mouse::on_move(&mut state.write(), col, row);
          }
          Some(AppInput::MouseDown(column, row)) => {
            let load = {
              let mut guard = state.write();
              live_subagent::on_mouse_down(&mut guard, column, row)
            };
            if let Some(AppInput::LoadSubagentSession(bubble_id, key)) = load
            {
              let result = session.harness.read_session_messages(&key).await;
              live_subagent::apply_loaded_transcript(
                &mut state.write(),
                bubble_id,
                key,
                result,
              );
            }
          }
          Some(AppInput::MouseDrag(col, row)) => {
            crate::mouse::on_drag(&mut state.write(), col, row);
          }
          Some(AppInput::MouseUp) => {
            crate::mouse::on_up(&mut state.write());
          }
          Some(AppInput::Resize(w, h)) => {
            tracing::debug!(width = w, height = h, "terminal resized");
          }
          Some(AppInput::LoadSubagentSession(bubble_id, key)) => {
            let result = session.harness.read_session_messages(&key).await;
            live_subagent::apply_loaded_transcript(
              &mut state.write(),
              bubble_id,
              key,
              result,
            );
          }
        }
      }
      event = session.events.recv() => {
        match event {
          Ok(first) => {
            // 事件批应用为纯同步（短守卫）；统计读回的 await 不持锁
            //（同上：持守卫跨 await 会冻结渲染循环）
            let pending_finalize: Vec<String> = {
              let mut guard = state.write();
              apply_event_with_subagent(&mut guard, &first);
              while let Ok(next) = session.events.try_recv() {
                apply_event_with_subagent(&mut guard, &next);
              }
              guard.pending_finalize_subagents.drain().collect()
            };
            for key in pending_finalize {
              let result = session.harness.read_session_messages(&key).await;
              live_subagent::apply_finalize_result(
                &mut state.write(),
                &key,
                result,
              );
            }
            let key = state.read().status.session_key.clone();
            let compaction =
              session_history::fetch_compaction_stats(&session, &key).await;
            let mut guard = state.write();
            session_history::apply_context_stats(&mut guard, &session, compaction);
          }
          Err(broadcast::error::RecvError::Lagged(n)) => {
            event_reducer::on_lagged(&mut state.write(), n);
          }
          Err(broadcast::error::RecvError::Closed) => {
            tracing::info!("event channel closed, exiting event loop");
            break;
          }
        }
      }
      req = approval_request(&mut session.approval_rx) => {
        if let Some(req) = req {
          // on_approval_request 总是改变浮层状态，需唤醒重绘
          approval::on_approval_request(&mut state.write(), req);
        }
      }
      frame = subagent_notifications.recv() => {
        if let Ok(frame) = frame {
          let key = {
            let mut guard = state.write();
            live_subagent::on_subagent_session_started(&mut guard, &frame)
          };
          if let Some(key) = key {
            live_subagent::spawn_subagent_stream_listener(
              &session,
              key.clone(),
              subagent_stream_tx.clone(),
            );
            let result = session.harness.read_session_messages(&key).await;
            live_subagent::apply_resync_result(
              &mut state.write(),
              &key,
              result,
            );
          }
        }
      }
      item = subagent_stream.recv() => {
        if let Some(item) = item {
          let resync = {
            let mut guard = state.write();
            live_subagent::apply_subagent_stream(&mut guard, item)
          };
          if let Some(key) = resync {
            let result = session.harness.read_session_messages(&key).await;
            live_subagent::apply_resync_result(
              &mut state.write(),
              &key,
              result,
            );
          }
        }
      }
    }
    if state.read().exiting {
      tracing::info!("exiting flag set, leaving event loop");
      break;
    }
  }

  exit_flow(&state, &mut session, &mut input_rx).await;
}

/// 应用单条事件并补齐子代理实时轨迹钩子。
fn apply_event_with_subagent(
  state: &mut AppState,
  event: &ra_agent::events::AgentEvent,
) {
  event_reducer::apply_event(state, event);
  match event {
    ra_agent::events::AgentEvent::ToolExecutionStart {
      tool_call_id, ..
    } => {
      live_subagent::consume_pending_subagent_start(state, tool_call_id);
    }
    ra_agent::events::AgentEvent::ToolExecutionEnd { tool_call_id, .. } => {
      mark_finalize_for_call(state, tool_call_id);
    }
    ra_agent::events::AgentEvent::MessageStart {
      message: ra_core::message::Message::ToolResult(result),
    } => {
      mark_finalize_for_call(state, &result.tool_call_id);
    }
    _ => {}
  }
}

/// 父 `ToolResult` 气泡已带子会话 key 时标记待终态校准。
fn mark_finalize_for_call(state: &mut AppState, call_id: &str) {
  let key = state.chat.tool_bubble_index(call_id).and_then(|pos| {
    state
      .chat
      .messages
      .get(pos)
      .and_then(|bubble| match &bubble.body {
        crate::state::ChatBubbleBody::ToolResult {
          subagent: Some(meta),
          ..
        } => meta.session_key.clone(),
        _ => None,
      })
  });
  live_subagent::mark_live_finalize_if_present(state, key.as_deref());
}

/// 退出流程（四步；与旧 `App::exit_flow` 同源语义）。
///
/// 以 [`lifecycle::finish_exit`]（`process::exit`）结束进程，正常不返回。
async fn exit_flow(
  state: &State<AppState>,
  session: &mut CliSession,
  input_rx: &mut mpsc::UnboundedReceiver<AppInput>,
) {
  session.shutdown_event_dispatcher().await;
  tracing::info!("exit flow: dispatcher shut down");
  // 在途回合：整体取走句柄（`State` 守卫不可跨 `.await`，且 `JoinHandle`
  // 非 `Clone`），再 stop + 等待落盘 / 超时 / 二次 Ctrl-C
  if let Some((key, mut handle)) = state.write().take_running_turn() {
    tracing::info!(%key, "exit flow: in-flight turn found, stopping");
    let _ = session.harness.stop(&key).await;
    let timeout = tokio::time::sleep(state.read().ctrl_c_timeout);
    tokio::pin!(timeout); // Sleep 非 Unpin：select! 需显式 pin
    let mut force_ready = false;
    loop {
      tokio::select! {
        // (a) 在途任务自然结束 → 优雅退出（落盘已完成）
        _ = &mut handle.task => {
          tracing::info!("exit flow: in-flight turn finished, graceful exit");
          lifecycle::finish_exit(0)
        }
        // (b) 超时（仅首次武装）→ 进入「再按一次即强退」子状态
        _ = &mut timeout, if !force_ready => force_ready = true,
        // (c) 第二次 Ctrl-C → 显式恢复终端后强退（退出码 1）
        input = input_rx.recv() => {
          // let-chains 合并双重判断
          if let Some(AppInput::Key(k)) = input
            && crate::input::keybindings::is_ctrl_c(&k)
          {
            tracing::info!("exit flow: second ctrl-c, force exit");
            lifecycle::finish_exit(1);
          }
          // 其他键忽略，回到本 select! 继续等待
        }
      }
    }
  }
  // Idle：无在途回合，直接优雅退出
  tracing::info!("exit flow: idle, graceful exit");
  lifecycle::finish_exit(0);
}

/// 视图根组件：手写 `Component` 桥，复用 `RootLayout` 几何与折行实际值。
///
/// 每帧绘制前用 `drawer.area.width` 同步 `dialog_width` 并刷新行数缓存
///（与旧 `App::draw` 同一宽度等式，保证尾部渲染与 CJK 光标不错位）。
struct RootView {
  state: State<AppState>,
  layout: RootLayout,
}

#[derive(Default, Props)]
struct RootViewProps {
  state: Option<State<AppState>>,
}

impl Component for RootView {
  type Props<'a> = RootViewProps;

  fn new(props: &Self::Props<'_>) -> Self {
    Self {
      state: props.state.expect("RootView state"),
      layout: RootLayout::new(),
    }
  }

  fn update(
    &mut self,
    props: &mut Self::Props<'_>,
    _hooks: Hooks,
    _updater: &mut ComponentUpdater,
  ) {
    if let Some(state) = props.state.take() {
      self.state = state;
    }
  }

  fn draw(&mut self, drawer: &mut ComponentDrawer<'_, '_>) {
    let area = drawer.frame.area();
    let width = RootLayout::dialog_width(area.width);
    {
      let mut guard = self.state.write_no_update();
      guard.dialog_width = width;
      guard.dialog_height = area.height;
      render_helpers::refresh_line_cache(&mut guard, width);
      // 记录对话区与输入区真实区域供鼠标命中检测共用（避免布局公式漂移）
      let dialog_area = self.layout.dialog_area(area, &guard);
      let input_area = self.layout.input_area(area, &guard);
      guard.dialog_area = dialog_area;
      guard.input_area = input_area;
      guard.overlay_area = area;
    }
    let guard = self.state.read();
    self.layout.render(drawer.frame, &guard);
  }
}

#[cfg(test)]
mod kit_tests {
  //! 离屏渲染契约测试：`test-util::render_frame` 驱动 `RootView`，
  //! 断言布局等式、折行尾部可见性与浮层叠加——P3 验收规则。

  use super::*;
  use crate::state::ChatBubbleBody;
  use ratatui_kit::test_util::render_frame;

  /// 测试宿主 props：一次性移交初始状态（`AppState` 非 `Clone`，
  /// `update` 中 `take` 走）。
  #[derive(Default, ratatui_kit::Props)]
  struct TestHostProps {
    app_state: Option<AppState>,
  }

  /// 测试宿主组件（手写）：`use_state` 持有 `State<AppState>` 挂载
  /// `RootView`（`State` 只能经 hook 造出，离屏测试借它桥接）。
  struct TestHost {
    _marker: (),
  }

  impl Component for TestHost {
    type Props<'a> = TestHostProps;

    fn new(_props: &Self::Props<'_>) -> Self {
      Self { _marker: () }
    }

    fn update(
      &mut self,
      props: &mut Self::Props<'_>,
      mut hooks: Hooks,
      updater: &mut ComponentUpdater,
    ) {
      let mut hooks =
        hooks.with_context_stack(updater.component_context_stack());
      let state = hooks.use_state(|| {
        props.app_state.take().unwrap_or_else(sample_default_state)
      });
      let mut element = element!(RootView(state: state)).into_any();
      updater.set_transparent_layout(true);
      updater.update_children([&mut element], None);
    }
  }

  fn sample_default_state() -> AppState {
    AppState::new(
      ra_config::ConfigMode::Mock,
      "test-provider".into(),
      "test-model".into(),
      vec![],
      "test-key".into(),
    )
  }

  fn render(app_state: AppState, width: u16, height: u16) -> String {
    let buf = render_frame(
      element!(TestHost(app_state: Some(app_state))).into_any(),
      width,
      height,
    );
    // 收集整屏符号：CJK 双宽 cell 的第二列在 TestBackend 中是空格，
    // 统一剔除后再断言（ASCII 关键字如 test-provider 不含空格，不受影响）
    let mut text = String::new();
    for y in 0..buf.area.height {
      for x in 0..buf.area.width {
        let symbol = buf[(x, y)].symbol();
        if symbol != " " {
          text.push_str(symbol);
        }
      }
    }
    text
  }

  fn sample_state(text: &str) -> AppState {
    let mut state = sample_default_state();
    state.chat.push(ChatBubbleBody::Assistant {
      text: text.into(),
      error: None,
    });
    state
  }

  /// 布局等式：`RootLayout::dialog_width` 必须等于 DialogView 实际文本宽
  ///（area.width - Block 边框 2）——折行实际值与滚动规则的锚点。
  #[test]
  fn dialog_width_matches_dialog_view_inner_width() {
    for w in [60u16, 80, 100, 120, 200] {
      let sidebar = if RootLayout::sidebar_visible(w) {
        crate::view::sidebar::SIDEBAR_WIDTH.min(w / 3).max(24)
      } else {
        0
      };
      let dialog_area_w = w - sidebar;
      assert_eq!(
        RootLayout::dialog_width(w),
        dialog_area_w.saturating_sub(3).max(4),
        "width {w}: dialog_width 与 DialogView 文本区宽度不一致"
      );
    }
  }

  /// 折行尾部可见性：长内容 + follow_end 时最后逻辑行必须整行出现在
  /// 屏上（旧行为回归防线：行数缓存漂移会截掉尾部）。
  #[test]
  fn long_assistant_tail_line_visible_with_follow_end() {
    let text = format!("{}{}", "内容测试".repeat(30), "\nZZEND_MARK");
    let rendered = render(sample_state(&text), 80, 24);
    assert!(
      rendered.contains("ZZEND_MARK"),
      "follow_end 下最后逻辑行应可见，渲染结果：{rendered:?}"
    );
  }

  /// 侧栏显隐：>=60 列显示（provider 名出现在屏上），<60 列隐藏。
  #[test]
  fn sidebar_visibility_follows_width_threshold() {
    let wide = render(sample_state("hello"), 80, 24);
    assert!(wide.contains("test-provider"), "80 列应显示侧栏 provider");
    let narrow = render(sample_state("hello"), 50, 24);
    assert!(!narrow.contains("test-provider"), "50 列应隐藏侧栏");
  }

  /// 提示浮层叠加：`overlay_text` 打开时内容出现在屏上。
  #[test]
  fn overlay_text_renders_on_top() {
    let mut state = sample_state("hello");
    state.overlay_text = Some("浮层提示信息XYZ".into());
    let rendered = render(state, 80, 24);
    assert!(
      rendered.contains("浮层提示信息XYZ"),
      "提示浮层应叠加渲染，实际：{rendered:?}"
    );
  }

  /// 极小尺寸不 panic（4x4：侧栏隐藏、内宽下限 4 生效）。
  #[test]
  fn tiny_size_renders_without_panic() {
    let rendered = render(sample_state("hi"), 4, 4);
    let _ = rendered; // 只验证不 panic
  }
}

#[cfg(test)]
mod cold_start_probe_tests {
  //! 临时诊断：复刻 e2e 环境（tempdir root + mock + 默认配置）的冷启动块，
  //! 各步骤限时 5s，定位永不返回的 await。

  use std::time::Duration;

  use ra_cli::config::assemble::{AssembleOptions, assemble_with_options};
  use ra_config::LoadOutcome;

  fn assemble_mock(
    temp: &std::path::Path,
  ) -> ra_cli::config::assemble::CliSession {
    let outcome = LoadOutcome::load_with_global(None, Some(temp), None);
    assert_eq!(
      outcome.mode,
      ra_config::ConfigMode::Mock,
      "默认配置应为 mock"
    );
    let mut session = assemble_with_options(
      &outcome,
      Vec::new(),
      AssembleOptions {
        allow_duplicate_plugin_id: false,
        interactive_approval: true,
        http_approval: false,
      },
    )
    .expect("assemble");
    session.spawn_event_dispatcher();
    session
  }

  #[tokio::test(flavor = "multi_thread")]
  async fn probe_session_messages_in_mock_tempdir() {
    let dir = tempfile::tempdir().expect("temp");
    let session = assemble_mock(dir.path());
    let key = "default".to_string();
    let res = tokio::time::timeout(Duration::from_secs(5), async {
      session.harness.session_messages(&key).await
    })
    .await;
    match res {
      Ok(Ok(msgs)) => println!("session_messages ok: {} msgs", msgs.len()),
      Ok(Err(e)) => println!("session_messages err: {e}"),
      Err(_) => panic!("session_messages HUNG (>5s)"),
    }
  }

  #[tokio::test(flavor = "multi_thread")]
  async fn probe_compaction_stats_in_mock_tempdir() {
    let dir = tempfile::tempdir().expect("temp");
    let session = assemble_mock(dir.path());
    let key = "default".to_string();
    let res = tokio::time::timeout(Duration::from_secs(5), async {
      session.harness.session_compaction_stats(&key).await
    })
    .await;
    match res {
      Ok(stats) => println!("compaction_stats ok: {stats:?}"),
      Err(_) => panic!("session_compaction_stats HUNG (>5s)"),
    }
  }
}
