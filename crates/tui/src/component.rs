//! ratatui-kit 组件外壳：应用生命周期、事件泵与输入分发由框架托管。
//!
//! `RiboApp` 是根组件，用 [`RunOptions::mouse`] 开启指针捕获，用
//! `use_event_handler` 接收键鼠与尺寸事件，用 `use_future` 驱动后台事件泵；
//! `AppCanvas` 把既有 `RootLayout` 的帧绘制接入 `ComponentDrawer`，并在对话区
//! 内区挂载 `DialogScrollbar`（框架的 `use_scrollbar` 负责悬停与拖拽）。
//! 业务状态与交互逻辑仍集中在 [`crate::app::App`]，由此与测试共用真值。

use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use ratatui_kit::ratatui::{
  layout::Rect,
  style::{Color, Modifier, Style},
  symbols::scrollbar::Set,
};
use ratatui_kit::{layout_style::LayoutStyle, prelude::*};
use tokio::sync::{Mutex, broadcast, mpsc};

use crate::app::{self, App};
use crate::input::keybindings;
use crate::input::{AppInput, to_app_input};

/// 组件与事件泵、输入 handler 共享的运行时句柄。
#[derive(Clone)]
pub struct AppRuntime {
  /// 应用状态机（含会话门面、折行缓存与视图布局）。
  pub app: Arc<Mutex<App>>,
  /// 输入 handler → 事件泵的通道。
  pub input_tx: mpsc::UnboundedSender<AppInput>,
  /// 事件泵独占的输入接收端（首次启动时取出）。
  pub input_rx: Arc<StdMutex<Option<mpsc::UnboundedReceiver<AppInput>>>>,
  /// 退出等待期的第二次 Ctrl-C 通知。
  pub ctrl_c_tx: mpsc::UnboundedSender<()>,
  /// 退出流程独占的第二次 Ctrl-C 接收端。
  pub ctrl_c_rx: Arc<StdMutex<Option<mpsc::UnboundedReceiver<()>>>>,
  /// 退出码（0 优雅 / 1 强退），供入口返回。
  pub exit_code: Arc<StdMutex<Option<i32>>>,
}

impl AppRuntime {
  /// 由已装配的 `App` 构造运行时，事件源留在 `App` 内由事件泵首次取出。
  pub fn new(app: App) -> Self {
    let (input_tx, input_rx) = mpsc::unbounded_channel();
    let (ctrl_c_tx, ctrl_c_rx) = mpsc::unbounded_channel();
    Self {
      app: Arc::new(Mutex::new(app)),
      input_tx,
      input_rx: Arc::new(StdMutex::new(Some(input_rx))),
      ctrl_c_tx,
      ctrl_c_rx: Arc::new(StdMutex::new(Some(ctrl_c_rx))),
      exit_code: Arc::new(StdMutex::new(None)),
    }
  }
}

/// `RiboApp` 组件属性（`element!` 需要 `Default`，运行时由入口注入）。
#[derive(Default, ratatui_kit::Props)]
pub struct RiboAppProps {
  pub runtime: Option<AppRuntime>,
}

/// `AppCanvas` 组件属性。
#[derive(Default, ratatui_kit::Props)]
pub struct AppCanvasProps {
  pub runtime: Option<AppRuntime>,
}

/// `DialogScrollbar` 组件属性（宽高约束使组件区域精确落在对话区 Block 内区）。
#[with_layout_style]
#[derive(Default, ratatui_kit::Props)]
pub struct DialogScrollbarProps {
  pub runtime: Option<AppRuntime>,
}

/// 把 `RootLayout` 的帧绘制桥接到 ratatui-kit 的组件树，并定位框架滚动条。
pub struct AppCanvas {
  runtime: AppRuntime,
}

impl Component for AppCanvas {
  type Props<'a> = AppCanvasProps;

  fn new(props: &Self::Props<'_>) -> Self {
    Self {
      runtime: props.runtime.clone().expect("runtime required"),
    }
  }

  fn update(
    &mut self,
    props: &mut Self::Props<'_>,
    _hooks: Hooks,
    updater: &mut ComponentUpdater,
  ) {
    self.runtime = props.runtime.clone().expect("runtime required");
    updater.set_transparent_layout(true);
    let mut child =
      element!(DialogScrollbar(runtime: Some(self.runtime.clone())));
    updater.update_children([&mut child], None);
  }

  /// 子组件落位由帧的真实 `drawer.area` 推导，不依赖
  /// `crossterm::terminal::size()` 的查询结果（后者在离屏渲染或启动瞬间
  /// 可能返回 0，导致滚动条组件整棵子树不挂载）。
  fn calc_children_areas(
    &self,
    children: &Components,
    _layout_style: &LayoutStyle,
    drawer: &mut ComponentDrawer<'_, '_>,
  ) -> Vec<Rect> {
    if children.iter().next().is_none() {
      return Vec::new();
    }
    let inner = self
      .runtime
      .app
      .try_lock()
      .ok()
      .map(|app| {
        crate::view::RootLayout::new()
          .dialog_inner_area(drawer.area, &app.state)
      })
      .unwrap_or(Rect::ZERO);
    vec![inner]
  }

  fn draw(&mut self, drawer: &mut ComponentDrawer<'_, '_>) {
    // 事件泵 await 期间会短暂持有 App；同步绘制不阻塞等待，
    // 状态变更唤醒的下一帧会补上，避免冻结 UI 线程。
    if let Ok(mut app) = self.runtime.app.try_lock() {
      // 滚动条由子组件 DialogScrollbar 的 use_scrollbar 绘制
      app.draw_frame(drawer.frame, false);
    }
  }
}

/// 对话区滚动条组件：渲染与指针拖拽、悬停高亮全部由 `use_scrollbar` 接管。
pub struct DialogScrollbar {
  runtime: AppRuntime,
}

impl Component for DialogScrollbar {
  type Props<'a> = DialogScrollbarProps;

  fn new(props: &Self::Props<'_>) -> Self {
    Self {
      runtime: props.runtime.clone().expect("runtime required"),
    }
  }

  fn update(
    &mut self,
    props: &mut Self::Props<'_>,
    mut hooks: Hooks,
    updater: &mut ComponentUpdater,
  ) {
    self.runtime = props.runtime.clone().expect("runtime required");
    updater.set_layout_style(props.layout_style());
    updater.set_transparent_layout(true);

    // 手写 Component 的 hooks 默认无 context stack，use_scrollbar 内部的指针 hook
    // 需借它读取 SystemContext；在 &mut updater 之后升级 hooks 以避免借用冲突。
    let mut hooks = hooks.with_context_stack(updater.component_context_stack());
    let (content_length, viewport_length, position) = self
      .runtime
      .app
      .try_lock()
      .ok()
      .and_then(|mut app| app.scrollbar_metrics())
      .unwrap_or((0, 0, 0));
    let seek_runtime = self.runtime.clone();
    hooks.use_scrollbar(
      ScrollbarOptions {
        // 组件区域即对话区 Block 内区，轨道贴其右缘、无上下缩进
        placement: TrackPlacement::RightInward(0),
        content_length,
        viewport_length,
        position,
        scrollbar: ScrollbarStyle {
          style: Style::default(),
          thumb_style: Style::default()
            .fg(Color::Gray)
            .add_modifier(Modifier::BOLD),
          track_style: Style::default().fg(Color::DarkGray),
          hover_style: Style::default()
            .fg(Color::White)
            .add_modifier(Modifier::BOLD),
          drag_style: Style::default()
            .fg(Color::White)
            .add_modifier(Modifier::BOLD | Modifier::REVERSED),
          symbols: Some(Set {
            thumb: "█",
            track: "│",
            begin: "",
            end: "",
          }),
          arrows: false,
        },
      },
      move |target| {
        if let Ok(mut app) = seek_runtime.app.try_lock() {
          app.seek_scrollbar_position(target);
        }
      },
    );
  }

  fn draw(&mut self, _drawer: &mut ComponentDrawer<'_, '_>) {
    // use_scrollbar 在 post_component_draw 中绘制轨道与滑块
  }
}

/// 应用根组件：托管事件循环、状态唤醒与退出收尾。
#[component]
pub fn RiboApp(
  props: &RiboAppProps,
  mut hooks: Hooks,
) -> impl Into<AnyElement<'static>> {
  // 关闭框架默认 Ctrl+C 立即退出，交 App 做 stop / 等待落盘 / 二次确认
  hooks
    .use_context_mut::<SystemContext>()
    .set_auto_quit_on_ctrl_c(false);
  // 注册悬停追踪：框架据此惰性开启 any-motion(1003h)，滚动条悬停才收得到 Moved
  let _hover = hooks.use_hover();

  let runtime = props.runtime.clone().expect("runtime required");
  let mut wake = hooks.use_state(|| 0u64);
  let mut exit_code = hooks.use_state(|| None::<i32>);
  let mut exit = hooks.use_exit();

  // 键鼠与尺寸事件：滚动条轨道与 Moved 悬停交给框架 use_scrollbar，
  // 其余事件投入通道由事件泵串行处理（保留 async 命令语义）。
  let handler_runtime = runtime.clone();
  hooks.use_event_handler(
    EventScope::Global,
    EventPriority::High,
    move |event| {
      let Some(input) = to_app_input(event) else {
        return EventResult::Ignored;
      };
      if matches!(
        input,
        AppInput::MouseMove(_, _)
          | AppInput::MouseDown(_, _)
          | AppInput::MouseDrag(_, _)
          | AppInput::MouseUp
      ) {
        // 滚动条命中与悬停反馈由 DialogScrollbar 的指针 handler 接管；
        // 轨道内的 Down/Drag/Up 直接放行，交由框架捕获并回调 on_seek。
        if let Ok(mut app) = handler_runtime.app.try_lock()
          && let Some(geo) = app.scrollbar_geometry()
        {
          let hit = match input {
            AppInput::MouseMove(col, row)
            | AppInput::MouseDown(col, row)
            | AppInput::MouseDrag(col, row) => {
              col == geo.track.x
                && row >= geo.track.y
                && row < geo.track.y.saturating_add(geo.track.height)
            }
            _ => false,
          };
          if hit {
            return EventResult::Ignored;
          }
        }
        if let AppInput::MouseMove(col, row) = input {
          let Ok(mut app) = handler_runtime.app.try_lock() else {
            return EventResult::Ignored;
          };
          return if app.on_mouse_move(col, row) {
            EventResult::Consumed
          } else {
            EventResult::Ignored
          };
        }
      }
      // 退出等待期：第二次 Ctrl-C 走通知通道触发强退
      if matches!(&input, AppInput::Key(k) if keybindings::is_ctrl_c(k))
        && handler_runtime
          .app
          .try_lock()
          .is_ok_and(|app| app.state.exiting)
      {
        let _ = handler_runtime.ctrl_c_tx.send(());
        return EventResult::Consumed;
      }
      let _ = handler_runtime.input_tx.send(input);
      EventResult::Consumed
    },
  );

  // 后台事件泵：冷启动准备 + 六源 select + 退出流程，状态变更后唤醒重绘。
  let pump_runtime = runtime.clone();
  hooks.use_future(async move {
    let sources = pump_runtime.app.lock().await.take_event_sources();
    let mut input_rx = pump_runtime
      .input_rx
      .lock()
      .expect("input rx mutex poisoned")
      .take()
      .expect("input receiver taken once");
    let mut ctrl_c_rx = pump_runtime
      .ctrl_c_rx
      .lock()
      .expect("ctrl-c rx mutex poisoned")
      .take()
      .expect("ctrl-c receiver taken once");

    pump_runtime.app.lock().await.prepare_startup().await;
    wake += 1;

    let mut sources = sources;
    let mut notifications_open = true;
    let mut subagent_stream_open = true;
    let mut ticker = tokio::time::interval(Duration::from_millis(100));
    ticker.tick().await; // 消费首次立即触发，避免开局空转
    loop {
      if pump_runtime.app.lock().await.state.exiting {
        let code = pump_runtime
          .app
          .lock()
          .await
          .exit_flow(&mut ctrl_c_rx)
          .await;
        *pump_runtime
          .exit_code
          .lock()
          .expect("exit code mutex poisoned") = Some(code);
        exit_code.set(Some(code));
        wake += 1;
        return;
      }
      tokio::select! {
        _ = ticker.tick() => {
          let mut app = pump_runtime.app.lock().await;
          // `/sessions` 切换后重订阅新父会话的子代理启动通知
          if app.state.status.session_key != sources.notification_key {
            sources.notification_key = app.state.status.session_key.clone();
            sources.subagent_notifications = app
              .subscribe_subagent_notifications(&sources.notification_key);
            notifications_open = true;
          }
          if app.state.status.in_flight {
            app.state.spinner_tick = app.state.spinner_tick.wrapping_add(1);
            wake += 1;
          }
        }
        input = input_rx.recv() => {
          if let Some(input) = input {
            let mut app = pump_runtime.app.lock().await;
            if app.handle_input(input).await {
              wake += 1;
            }
          }
        }
        event = sources.events.recv() => {
          match event {
            Ok(first) => {
              let mut app = pump_runtime.app.lock().await;
              app.process_event_batch(first, &mut sources.events).await;
              wake += 1;
            }
            Err(broadcast::error::RecvError::Lagged(n)) => {
              pump_runtime.app.lock().await.on_lagged(n);
              wake += 1;
            }
            Err(broadcast::error::RecvError::Closed) => {
              pump_runtime.app.lock().await.state.exiting = true;
              wake += 1;
            }
          }
        }
        req = app::approval_request(&mut sources.approval_rx) => {
          if let Some(req) = req {
            pump_runtime.app.lock().await.on_approval_request(req);
            wake += 1;
          }
        }
        frame = sources.subagent_notifications.recv(), if notifications_open => {
          match frame {
            Ok(frame) => {
              let mut app = pump_runtime.app.lock().await;
              if let Some(key) = app.on_subagent_session_started(&frame) {
                app.spawn_subagent_stream_listener(
                  key.clone(),
                  sources.subagent_stream_tx.clone(),
                );
                // 订阅建立后立即只读快照，避免快速子代理漏掉建订阅前的事件
                app.resync_subagent_session(&key).await;
              }
              wake += 1;
            }
            Err(broadcast::error::RecvError::Lagged(_)) => {
              wake += 1;
            }
            Err(broadcast::error::RecvError::Closed) => {
              notifications_open = false;
            }
          }
        }
        item = sources.subagent_stream.recv(), if subagent_stream_open => {
          if let Some(item) = item {
            let mut app = pump_runtime.app.lock().await;
            let resync_key = app.apply_subagent_stream(item);
            if let Some(key) = resync_key {
              app.resync_subagent_session(&key).await;
            }
            wake += 1;
          } else {
            subagent_stream_open = false;
          }
        }
      }
    }
  });

  if exit_code.get().is_some() {
    exit();
  }

  element!(AppCanvas(runtime: Some(runtime.clone())))
}
