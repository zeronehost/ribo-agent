use super::*;

#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle_line(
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
pub(crate) fn rpc_approval_outcome(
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
