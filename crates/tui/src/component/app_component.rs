use super::*;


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

  // 键鼠与尺寸事件：注册在 root 层（EventScope::Current），使审批 Modal
  // 的独占层能截断背景输入；滚动条轨道与 Moved 悬停交给框架 use_scrollbar，
  // 其余事件投入通道由事件泵串行处理（保留 async 命令语义）。
  let handler_runtime = runtime.clone();
  hooks.use_event_handler(
    EventScope::Current,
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

  // 审批弹框画在 AppCanvas 之上（后画者在上），Modal 自带遮罩与独占输入层
  element!(Fragment {
    AppCanvas(runtime: Some(runtime.clone()))
    ApprovalModal(runtime: Some(runtime.clone()))
  })
}
