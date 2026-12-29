//! 无头驱动模式：`print` / `json` / `rpc` 三种不进 TUI 的入口。
//!
//! 三种模式共用装配好的 [`CliSession`]，只在这里驱动 Harness 并格式化输出。
//! stdout 是协议通道，日志仍走文件；所有输出经单一 writer 任务串行写出，
//! 避免事件与回执交错。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use ra_agent::events::AgentEvent;
use ra_core::error::RiboError;
use ra_core::message::{Content, Message};
use ra_harness::Harness;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Stdout, stdout};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::config::assemble::CliSession;

/// 协议通道写入端：把一行 JSON 交给独占 writer 串行输出。
#[derive(Clone)]
struct Output {
  tx: mpsc::UnboundedSender<String>,
}

impl Output {
  /// 写出一个 JSON 对象作为一行 NDJSON。
  fn line(&self, value: Value) {
    let _ = self.tx.send(value.to_string());
  }

  /// 写出一条事件：JSON 化后附加关联 id（rpc 模式用，其余模式 id 为空）。
  fn event(&self, event: &AgentEvent, id: &str) {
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
fn spawn_writer() -> (Output, JoinHandle<()>) {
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
fn final_text(messages: &[Message]) -> String {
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
struct RpcRequest {
  #[serde(rename = "type")]
  kind: String,
  id: Option<String>,
  session: Option<String>,
  text: Option<String>,
  parent_id: Option<String>,
  provider: Option<String>,
  model: Option<String>,
  // approve 命令字段：`request_id` 关联挂起审批，
  // `action` 取 approve / deny / edit / answer；edit 时 `args` 为改后参数，
  // answer 时 `selected` 为预设选项、`answer` 为自定义 / 自由输入正文
  #[serde(default)]
  request_id: Option<String>,
  #[serde(default)]
  action: Option<String>,
  #[serde(default)]
  args: Option<Value>,
  #[serde(default)]
  note: Option<String>,
  #[serde(default)]
  selected: Option<String>,
  #[serde(default)]
  answer: Option<String>,
}

/// 解析一行请求；坏 JSON 或字段类型不符返回 `Err(rpc.bad_request)`。
fn parse_request(line: &str) -> Result<RpcRequest, RiboError> {
  serde_json::from_str(line)
    .map_err(|_| RiboError::new("rpc", "rpc.bad_request", "malformed request"))
}

/// 主循环持有的运行中控制柄：不含任务句柄，仅供 abort / status 读取。
struct ActiveRun {
  id: String,
  session: String,
  cancelled: Arc<AtomicBool>,
}

/// 事件泵：把会话事件逐行写到协议通道，遇到终态或通道关闭停止。
fn spawn_event_pump(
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
fn result_line(out: &Output, id: &str, ok: bool, code: Option<&str>) {
  let mut value = json!({ "type": "result", "id": id, "ok": ok });
  if let (Some(code), Value::Object(map)) = (code, &mut value) {
    map.insert("code".to_string(), json!(code));
  }
  out.line(value);
}

/// 写一条协议错误（未知命令 / 坏请求）；坏请求通常没有 id。
fn error_line(out: &Output, id: &str, code: &str) {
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
async fn finish_run(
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
enum LineOutcome {
  Started {
    control: ActiveRun,
    events: JoinHandle<()>,
    run: JoinHandle<Result<Vec<Message>, RiboError>>,
  },
  Continue,
}

/// 运行收尾 supervisor：等事件泵排空、按取消标志写 result，再通知主循环。
fn spawn_supervisor(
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
async fn approval_request_rpc(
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

#[allow(clippy::too_many_arguments)]
async fn handle_line(
  line: &str,
  out: &Output,
  harness: &Arc<Harness>,
  default_key: &str,
  running: Option<&ActiveRun>,
  provider_id: &str,
  model_name: &str,
  _done_tx: &mpsc::UnboundedSender<()>,
  bridge: Option<&crate::approval::ApprovalBridge>,
) -> LineOutcome {
  let request = match parse_request(line) {
    Ok(request) => request,
    Err(err) => {
      error_line(out, "", err.code());
      return LineOutcome::Continue;
    }
  };
  let id = request.id.clone().unwrap_or_default();
  let key = request
    .session
    .clone()
    .unwrap_or_else(|| default_key.to_string());

  match request.kind.as_str() {
    "prompt" => {
      if running.is_some() {
        result_line(out, &id, false, Some("rpc.busy"));
        return LineOutcome::Continue;
      }
      let text = request.text.clone().unwrap_or_default();
      if text.trim().is_empty() {
        result_line(out, &id, false, Some("rpc.bad_request"));
        return LineOutcome::Continue;
      }
      let cancelled = Arc::new(AtomicBool::new(false));
      let run_key = key.clone();
      let run_text = text.clone();
      let run_harness = Arc::clone(harness);
      let parent_id = request.parent_id.clone();
      // 订阅必须先于 spawn：否则首段事件可能在订阅建立前发出而丢失。
      let rx = run_harness.subscribe_session(&key);
      let events = spawn_event_pump(rx, out.clone(), id.clone());
      let run = tokio::spawn(async move {
        run_harness
          .prompt_messages_from(
            &run_key,
            parent_id.as_deref(),
            vec![ra_agent::traits::user_text_message(run_text)],
          )
          .await
      });
      LineOutcome::Started {
        control: ActiveRun {
          id,
          session: key,
          cancelled,
        },
        events,
        run,
      }
    }
    "abort" => {
      result_line(out, &id, true, None);
      if let Some(active) = running {
        active.cancelled.store(true, Ordering::Relaxed);
        let stopped = harness.stop(&active.session).await;
        tracing::info!(stopped = stopped, "rpc abort requested");
      }
      LineOutcome::Continue
    }
    "list_sessions" => {
      let sessions = harness.list_sessions().await;
      let mut value = json!({
        "type": "result", "id": id, "ok": true, "sessions": sessions
      });
      if let (Some(map), Some(active)) = (value.as_object_mut(), running) {
        map.insert("running".to_string(), json!(active.id));
      }
      out.line(value);
      LineOutcome::Continue
    }
    "status" => {
      let mut value = json!({
        "type": "result", "id": id, "ok": true,
        "session": key, "provider": provider_id, "model": model_name
      });
      if let (Some(map), Some(active)) = (value.as_object_mut(), running) {
        map.insert("running".to_string(), json!(active.id));
      }
      out.line(value);
      LineOutcome::Continue
    }
    "set_model" => {
      // 会话内运行时切模型。provider 省略时沿用装配默认。
      // 错误码原样回带（agent.model_not_found / agent.session_busy /
      // store.*），运行中切换由 Harness 的运行态门禁拒绝。
      let Some(model) = request
        .model
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .map(str::to_string)
      else {
        result_line(out, &id, false, Some("rpc.bad_request"));
        return LineOutcome::Continue;
      };
      let provider = request
        .provider
        .clone()
        .unwrap_or_else(|| provider_id.to_string());
      match harness.set_session_model(&key, &provider, &model).await {
        Ok(display) => {
          let mut value = json!({
            "type": "result", "id": id, "ok": true, "model": display
          });
          if let (Some(map), Some(active)) = (value.as_object_mut(), running) {
            map.insert("running".to_string(), json!(active.id));
          }
          out.line(value);
        }
        Err(err) => result_line(out, &id, false, Some(err.code())),
      }
      LineOutcome::Continue
    }
    "approve" => {
      // 审批决策：按 request_id 找到挂起的应答端发送。未装配桥或
      // request_id 无匹配（已决策 / 已超时 / 不存在）统一回
      // approval.not_found，不泄露通道内部状态。
      let Some(request_id) = request
        .request_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
      else {
        result_line(out, &id, false, Some("rpc.bad_request"));
        return LineOutcome::Continue;
      };
      let action = request.action.as_deref().unwrap_or("");
      let outcome = rpc_approval_outcome(&request);
      let Some(outcome) = outcome else {
        result_line(out, &id, false, Some("rpc.bad_request"));
        return LineOutcome::Continue;
      };
      let sender = bridge.and_then(|bridge| bridge.take(&request_id));
      match sender {
        Some(sender) => {
          // 应答端若已关闭（运行取消 / 通道故障），决策无处可去，
          // 同样按 not_found 处理——工具链此时已 fail-closed。
          if sender.send(outcome).is_ok() {
            result_line(out, &id, true, None);
            tracing::info!(request_id = %request_id, action, "rpc approval decided");
          } else {
            result_line(out, &id, false, Some("approval.not_found"));
          }
        }
        None => result_line(out, &id, false, Some("approval.not_found")),
      }
      LineOutcome::Continue
    }
    other => {
      tracing::warn!(command = other, "unknown rpc command");
      error_line(out, &id, "rpc.unknown_command");
      LineOutcome::Continue
    }
  }
}

/// 把 RPC `approve` 命令映射为人工决策；非法或缺参返回 `None`（`rpc.bad_request`）。
fn rpc_approval_outcome(
  request: &RpcRequest,
) -> Option<ra_tools::approval::ApprovalOutcome> {
  use ra_tools::approval::{ApprovalOutcome, HumanAnswer};
  match request.action.as_deref()? {
    "approve" => Some(ApprovalOutcome::Approve { grant: None }),
    "deny" => Some(ApprovalOutcome::Deny {
      note: request.note.clone(),
    }),
    "edit" => request.args.clone().map(|args| ApprovalOutcome::Edit {
      args,
      note: request.note.clone(),
    }),
    "answer" => {
      let selected = request
        .selected
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
      let text = request
        .answer
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| selected.clone())?;
      Some(ApprovalOutcome::Answer(HumanAnswer { selected, text }))
    }
    _ => None,
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  // 场景：五类命令的字段可解析，未知 type 也能解析后由主循环分类。
  // 预期：kind 与带 id 的请求字段正确落到结构体。
  #[test]
  fn parse_request_reads_all_command_shapes() {
    let cases = [
      (
        r#"{"type":"prompt","id":"c-1","session":"work","text":"hi","parent_id":null}"#,
        "prompt",
      ),
      (r#"{"type":"abort","id":"c-2","session":"work"}"#, "abort"),
      (r#"{"type":"list_sessions","id":"c-3"}"#, "list_sessions"),
      (r#"{"type":"status","id":"c-4","session":"work"}"#, "status"),
      (
        r#"{"type":"set_model","id":"c-5","session":"work","provider":"openai","model":"gpt-4o"}"#,
        "set_model",
      ),
    ];
    for (line, expected) in cases {
      let request = parse_request(line).expect("valid request");
      assert_eq!(request.kind, expected);
      assert!(request.id.is_some(), "{expected} 应带 id");
    }
  }

  // 场景：坏 JSON 与字段类型错误均回 bad_request。
  #[test]
  fn parse_request_rejects_malformed_lines() {
    for line in [
      "not json",
      r#"{"type":123}"#,
      r#"{"type":"prompt","id":{}}"#,
    ] {
      let err = parse_request(line).expect_err("invalid request");
      assert_eq!(err.code(), "rpc.bad_request");
    }
  }

  // 场景：助手消息含思考块与两个文本块，只取文本块并换行拼接。
  #[test]
  fn final_text_uses_last_assistant_text_blocks() {
    use ra_core::message::{
      AssistantMessage, StopReason, UserContent, UserMessage,
    };
    let mut assistant = AssistantMessage::empty("mock", "model", 1);
    assistant.stop_reason = StopReason::Stop;
    assistant.content = vec![
      Content::Text(ra_core::message::TextContent {
        content: "alpha".to_string(),
        signature: None,
      }),
      Content::Text(ra_core::message::TextContent {
        content: "beta".to_string(),
        signature: None,
      }),
    ];
    let messages = vec![
      Message::from(UserMessage {
        visibility: None,
        content: UserContent::Text("question".to_string()),
        timestamp: 1,
      }),
      Message::Assistant(assistant),
    ];
    assert_eq!(final_text(&messages), "alpha\nbeta");
  }

  // 场景：运行已被取消（flag 置位）但 run 正常收敛 → result 报 provider.cancelled。
  // 预期：事件帧在 result 之前写出，result 的 ok=false、code 为取消码、id 回带。
  #[tokio::test]
  async fn finish_run_maps_cancel_flag_to_cancelled_result() {
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    let out = Output { tx };
    let events = tokio::spawn(async {});
    let run: JoinHandle<Result<Vec<Message>, RiboError>> =
      tokio::spawn(async { Ok(Vec::new()) });
    let cancelled = AtomicBool::new(true);

    finish_run("c-1", &cancelled, events, run, &out).await;

    let line = rx.recv().await.expect("result 已写出");
    let value: Value = serde_json::from_str(&line).expect("合法 JSON");
    assert_eq!(value["type"], "result");
    assert_eq!(value["id"], "c-1");
    assert_eq!(value["ok"], false);
    assert_eq!(value["code"], "provider.cancelled");
  }

  // 场景：未取消且 run 正常收敛 → result ok=true 且不带 code。
  #[tokio::test]
  async fn finish_run_maps_clean_run_to_ok_result() {
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    let out = Output { tx };
    let events = tokio::spawn(async {});
    let run: JoinHandle<Result<Vec<Message>, RiboError>> =
      tokio::spawn(async { Ok(Vec::new()) });
    let cancelled = AtomicBool::new(false);

    finish_run("c-2", &cancelled, events, run, &out).await;

    let line = rx.recv().await.expect("result 已写出");
    let value: Value = serde_json::from_str(&line).expect("合法 JSON");
    assert_eq!(value["ok"], true);
    assert!(value.get("code").is_none(), "成功时不应带 code");
  }

  // 场景：RPC approve 的 answer 动作支持预设选项与自定义文本；缺正文拒绝。
  #[test]
  fn rpc_approval_outcome_parses_answer() {
    let chosen: RpcRequest = serde_json::from_value(serde_json::json!({
      "type": "approve",
      "request_id": "req-1",
      "action": "answer",
      "selected": "方案 B"
    }))
    .expect("request");
    assert!(matches!(
      rpc_approval_outcome(&chosen),
      Some(ra_tools::approval::ApprovalOutcome::Answer(answer))
        if answer.selected.as_deref() == Some("方案 B")
          && answer.text == "方案 B"
    ));

    let custom: RpcRequest = serde_json::from_value(serde_json::json!({
      "type": "approve",
      "request_id": "req-1",
      "action": "answer",
      "answer": "保留旧接口"
    }))
    .expect("request");
    assert!(matches!(
      rpc_approval_outcome(&custom),
      Some(ra_tools::approval::ApprovalOutcome::Answer(answer))
        if answer.selected.is_none() && answer.text == "保留旧接口"
    ));

    let empty: RpcRequest = serde_json::from_value(serde_json::json!({
      "type": "approve",
      "request_id": "req-1",
      "action": "answer"
    }))
    .expect("request");
    assert!(rpc_approval_outcome(&empty).is_none());
  }
}
