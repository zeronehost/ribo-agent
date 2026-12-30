use super::*;

/// 协议通道写入端：把一行 JSON 交给独占 writer 串行输出。
#[derive(Clone)]
pub(crate) struct Output {
  pub(crate) tx: mpsc::UnboundedSender<String>,
}

impl Output {
  /// 写出一个 JSON 对象作为一行 NDJSON。
  pub(crate) fn line(&self, value: Value) {
    let _ = self.tx.send(value.to_string());
  }

  /// 写出一条事件：JSON 化后附加关联 id（rpc 模式用，其余模式 id 为空）。
  pub(crate) fn event(&self, event: &AgentEvent, id: &str) {
    let mut value = ra_agent::events_json::event_to_json(event);
    if !id.is_empty()
      && let Value::Object(map) = &mut value
    {
      map.insert("id".to_string(), json!(id));
    }
    self.line(value);
  }
}

/// 启动独占 stdout 的 writer 任务，返回写入端与任务句柄。
pub(crate) fn spawn_writer() -> (Output, JoinHandle<()>) {
  let (tx, mut rx) = mpsc::unbounded_channel::<String>();
  let handle = tokio::spawn(async move {
    let mut out: Stdout = stdout();
    while let Some(line) = rx.recv().await {
      if out.write_all(line.as_bytes()).await.is_err() {
        break;
      }
      if out.write_all(b"\n").await.is_err() {
        break;
      }
      if out.flush().await.is_err() {
        break;
      }
    }
  });
  (Output { tx }, handle)
}

/// 取最后一条助手消息的文本块，以换行拼接；没有文本块时返回空串。
pub(crate) fn final_text(messages: &[Message]) -> String {
  messages
    .iter()
    .rev()
    .find_map(|message| match message {
      Message::Assistant(assistant) => {
        let parts: Vec<&str> = assistant
          .content
          .iter()
          .filter_map(|block| match block {
            Content::Text(text) => Some(text.content.as_str()),
            _ => None,
          })
          .collect();
        (!parts.is_empty()).then(|| parts.join("\n"))
      }
      _ => None,
    })
    .unwrap_or_default()
}

/// `print` 模式：跑一次完整回合，返回最终助手文本；错误摘要由调用方写 stderr。
pub async fn run_print(
  session: &CliSession,
  key: &str,
  prompt: &str,
) -> Result<String, RiboError> {
  let messages = session.harness.prompt(key, prompt).await?;
  Ok(final_text(&messages))
}

/// `json` 模式：跑一次完整回合，逐行输出事件 NDJSON，末行附 `run_end` 摘要。
///
/// 返回 `Ok(true)` 表示运行成功；`Ok(false)` 表示运行期错误（摘要已写 stdout）。
/// Harness 层装配失败等前置错误仍以 `Err` 返回，由调用方决定退出码。
pub async fn run_json(
  session: &CliSession,
  key: &str,
  prompt: &str,
) -> Result<bool, RiboError> {
  let (out, writer) = spawn_writer();
  let harness = Arc::clone(&session.harness);
  let run_key = key.to_string();
  let run_prompt = prompt.to_string();
  // 订阅必须在 prompt 之前建立：会话通道首次订阅时才创建，晚于 prompt 会漏事件。
  let mut rx = session.harness.subscribe_session(key);
  let run =
    tokio::spawn(async move { harness.prompt(&run_key, &run_prompt).await });

  let mut terminal = false;
  while !terminal {
    match rx.recv().await {
      Ok(event) => {
        terminal = event.is_terminal();
        out.event(&event, "");
      }
      Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
      Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
    }
  }
  // 终态帧落定后再排空缓冲区，避免末段事件被 run_end 抢先。
  while let Ok(event) = rx.try_recv() {
    out.event(&event, "");
  }

  let result = match run.await {
    Ok(Ok(_)) => (true, Value::Null),
    Ok(Err(err)) => (false, json!(err.code())),
    Err(_) => (false, json!("rpc.task_failed")),
  };
  out.line(json!({
    "type": "run_end",
    "ok": result.0,
    "session": key,
    "code": result.1,
  }));
  drop(out);
  let _ = writer.await;
  Ok(result.0)
}

/// 一条 rpc 请求：字段按设计固定，未知 `type` 由主循环回 `rpc.unknown_command`。
#[derive(Debug, Deserialize)]
pub(crate) struct RpcRequest {
  #[serde(rename = "type")]
  pub(crate) kind: String,
  pub(crate) id: Option<String>,
  pub(crate) session: Option<String>,
  pub(crate) text: Option<String>,
  pub(crate) parent_id: Option<String>,
  pub(crate) provider: Option<String>,
  pub(crate) model: Option<String>,
  // approve 命令字段：`request_id` 关联挂起审批，
  // `action` 取 approve / deny / edit / answer；edit 时 `args` 为改后参数，
  // answer 时 `selected` 为预设选项、`answer` 为自定义 / 自由输入正文
  #[serde(default)]
  pub(crate) request_id: Option<String>,
  #[serde(default)]
  pub(crate) action: Option<String>,
  #[serde(default)]
  pub(crate) args: Option<Value>,
  #[serde(default)]
  pub(crate) note: Option<String>,
  #[serde(default)]
  pub(crate) selected: Option<String>,
  #[serde(default)]
  pub(crate) answer: Option<String>,
}

/// 解析一行请求；坏 JSON 或字段类型不符返回 `Err(rpc.bad_request)`。
pub(crate) fn parse_request(line: &str) -> Result<RpcRequest, RiboError> {
  serde_json::from_str(line)
    .map_err(|_| RiboError::new("rpc", "rpc.bad_request", "malformed request"))
}

/// 主循环持有的运行中控制柄：不含任务句柄，仅供 abort / status 读取。
pub(crate) struct ActiveRun {
  pub(crate) id: String,
  pub(crate) session: String,
  pub(crate) cancelled: Arc<AtomicBool>,
}

/// 事件泵：把会话事件逐行写到协议通道，遇到终态或通道关闭停止。
pub(crate) fn spawn_event_pump(
  mut rx: tokio::sync::broadcast::Receiver<AgentEvent>,
  out: Output,
  id: String,
) -> JoinHandle<()> {
  tokio::spawn(async move {
    loop {
      match rx.recv().await {
        Ok(event) => {
          let terminal = event.is_terminal();
          out.event(&event, &id);
          if terminal {
            break;
          }
        }
        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
      }
    }
  })
}

/// 写一条命令回执；`code` 为 `None` 时省略，字段集保持最小。
pub(crate) fn result_line(
  out: &Output,
  id: &str,
  ok: bool,
  code: Option<&str>,
) {
  let mut value = json!({ "type": "result", "id": id, "ok": ok });
  if let (Some(code), Value::Object(map)) = (code, &mut value) {
    map.insert("code".to_string(), json!(code));
  }
  out.line(value);
}

/// 写一条协议错误（未知命令 / 坏请求）；坏请求通常没有 id。
pub(crate) fn error_line(out: &Output, id: &str, code: &str) {
  let mut value = json!({ "type": "error", "code": code });
  if !id.is_empty()
    && let Value::Object(map) = &mut value
  {
    map.insert("id".to_string(), json!(id));
  }
  out.line(value);
}

/// 收敛一次运行：等事件泵排空后按取消标志写最终 result。
///
/// 由 supervisor 任务调用：`run` 完成后事件可能仍在泵里，先等泵把事件写完，
/// 再写 result，保证「事件 → result」的输出顺序。
pub(crate) async fn finish_run(
  id: &str,
  cancelled: &AtomicBool,
  events: JoinHandle<()>,
  run: JoinHandle<Result<Vec<Message>, RiboError>>,
  out: &Output,
) {
  let _ = events.await;
  let outcome = match run.await {
    Ok(Ok(_)) if cancelled.load(Ordering::Relaxed) => {
      Some("provider.cancelled")
    }
    Ok(Ok(_)) => None,
    Ok(Err(err)) => Some(err.code()),
    Err(_) => Some("rpc.task_failed"),
  };
  result_line(out, id, outcome.is_none(), outcome);
  tracing::info!(ok = outcome.is_none(), "rpc run finished");
}

/// 一条命令的处理结果：启动新运行，或维持当前状态。
pub(crate) enum LineOutcome {
  Started {
    control: ActiveRun,
    events: JoinHandle<()>,
    run: JoinHandle<Result<Vec<Message>, RiboError>>,
  },
  Continue,
}

/// 运行收尾 supervisor：等事件泵排空、按取消标志写 result，再通知主循环。
pub(crate) fn spawn_supervisor(
  id: String,
  cancelled: Arc<AtomicBool>,
  events: JoinHandle<()>,
  run: JoinHandle<Result<Vec<Message>, RiboError>>,
  out: Output,
  done_tx: mpsc::UnboundedSender<()>,
) {
  tokio::spawn(async move {
    finish_run(&id, &cancelled, events, run, &out).await;
    let _ = done_tx.send(());
    tracing::debug!(id = %id, "rpc supervisor done");
  });
}

/// `rpc` 模式：stdin NDJSON 命令循环。
///
/// 运行期用 `select!` 同时监听 stdin 与 supervisor 完成信号，保证 abort
/// 能被读到。EOF 时若仍有运行，等 supervisor 写完尾帧再优雅退出。
///
/// `approval` 为审批桥（装配层交互形态注入）：运行期审批请求作为独立
/// NDJSON 行推送（`type=approval_request`，带关联 id 字段），决策经
/// `{"type":"approve",...}` 命令回传；未装配时 approve 命令回
/// `approval.not_found`，工具执行链遇 `Ask` 维持 fail-closed 拒绝。
pub async fn run_rpc(
  session: &CliSession,
  default_key: &str,
  approval: Option<(
    crate::approval::ApprovalBridge,
    tokio::sync::mpsc::UnboundedReceiver<ra_tools::approval::ApprovalRequest>,
  )>,
) -> Result<(), RiboError> {
  let (out, writer) = spawn_writer();
  let harness = Arc::clone(&session.harness);
  let mut lines = BufReader::new(tokio::io::stdin()).lines();
  let (done_tx, mut done_rx) = mpsc::unbounded_channel::<()>();
  let mut active: Option<ActiveRun> = None;
  // 审批流（None = 未装配，分支永不触发）
  let bridge = approval.as_ref().map(|(bridge, _)| bridge.clone());
  let mut approval_rx = approval.map(|(_, rx)| rx);

  loop {
    let line = if active.is_some() {
      tokio::select! {
        line = lines.next_line() => line,
        // 完成信号到达：运行已收尾，回到空闲态。
        _ = done_rx.recv() => {
          active = None;
          continue;
        }
        // 审批请求：独立 NDJSON 行推送（观察通知，决策走 approve 命令）
        req = approval_request_rpc(approval_rx.as_mut()) => {
          if let Some(req) = req {
            out.line(json!({
              "type": "approval_request",
              "id": req.request_id,
              "session": req.session_key,
              "tool": req.tool,
              "call_id": req.call_id,
              "args_display": req.args_display,
              "suggested_edit": req.suggested_edit,
              "reason": req.reason,
            }));
          }
          continue;
        }
      }
    } else {
      lines.next_line().await
    };

    match line {
      Ok(Some(line)) => {
        let next = handle_line(
          &line,
          &out,
          &harness,
          default_key,
          active.as_ref(),
          &session.provider_id,
          &session.model_name,
          &done_tx,
          bridge.as_ref(),
        )
        .await;
        match next {
          LineOutcome::Started {
            control,
            events,
            run,
          } => {
            spawn_supervisor(
              control.id.clone(),
              Arc::clone(&control.cancelled),
              events,
              run,
              out.clone(),
              done_tx.clone(),
            );
            active = Some(control);
          }
          LineOutcome::Continue => {}
        }
      }
      Ok(None) => break,
      Err(err) => {
        tracing::warn!(error = %err, "rpc stdin read failed");
        break;
      }
    }
  }

  // EOF：若运行仍在进行，等 supervisor 写完 result 再退出。
  if active.is_some() {
    let _ = done_rx.recv().await;
  }
  drop(out);
  let _ = writer.await;
  Ok(())
}

/// RPC 审批请求流的 select 辅助：未装配（`None`）时永不触发。
pub(crate) async fn approval_request_rpc(
  rx: Option<
    &mut tokio::sync::mpsc::UnboundedReceiver<
      ra_tools::approval::ApprovalRequest,
    >,
  >,
) -> Option<ra_tools::approval::ApprovalRequest> {
  match rx {
    Some(rx) => rx.recv().await,
    None => std::future::pending().await,
  }
}
