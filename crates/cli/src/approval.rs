//! REPL / TUI 的审批通道桥：请求转发主循环、应答经 oneshot 送回。
//!
//! `request()` 在 manager 的工具批任务内 await；主循环经 mpsc 收到
//! 请求后展示审批卡片并进入挂起态，用户输入 `/approve` 等命令时按
//! `request_id` 取走 oneshot 发送端送出决策。主循环关闭（退出）或
//! 丢弃 pending 时 `request()` 返回 `None`，manager 按 fail-closed
//! 拒绝收敛——退出路径不悬挂工具批任务。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use ra_tools::approval::{
  ApprovalChannel, ApprovalOutcome, ApprovalRequest, HumanAnswer,
};
use tokio::sync::{mpsc, oneshot};

/// 审批通道桥：通道 trait 端与主循环端共享的 pending 表。
#[derive(Clone, Default)]
pub struct ApprovalBridge {
  /// 请求 → 主循环 → 交互界面；主循环退出即 Sender 释放。
  tx: Option<mpsc::UnboundedSender<ApprovalRequest>>,
  /// 未决请求的应答端（request_id → oneshot sender）。
  pending: Arc<Mutex<HashMap<String, oneshot::Sender<ApprovalOutcome>>>>,
  /// 即席授权落盘句柄（装配层接线；`None` = Global 域未启用，批准
  /// 但授权不落盘——写盘失败只 warn，本次调用仍按回执放行）。
  grant_writer: Option<Arc<crate::config::grants::GrantsHandle>>,
}

impl ApprovalBridge {
  /// 创建桥与主循环侧的请求接收端。
  pub fn new() -> (Self, mpsc::UnboundedReceiver<ApprovalRequest>) {
    let (tx, rx) = mpsc::unbounded_channel();
    let bridge = Self {
      tx: Some(tx),
      pending: Arc::new(Mutex::new(HashMap::new())),
      grant_writer: None,
    };
    (bridge, rx)
  }

  /// 接线即席授权落盘（装配层在 Global 域启用时调用）。
  pub fn with_grant_writer(
    mut self,
    writer: Arc<crate::config::grants::GrantsHandle>,
  ) -> Self {
    self.grant_writer = Some(writer);
    self
  }

  /// 取走指定请求的应答端（主循环收到审批命令时调用）。
  ///
  /// 已应答 / 已丢弃的请求返回 `None`（命令对迟到决策静默忽略——
  /// 迟到决策不写审计）。
  pub fn take(
    &self,
    request_id: &str,
  ) -> Option<oneshot::Sender<ApprovalOutcome>> {
    self
      .pending
      .lock()
      .expect("pending lock poisoned")
      .remove(request_id)
  }

  /// 是否有未决审批（界面渲染提示用）。
  pub fn has_pending(&self) -> bool {
    !self
      .pending
      .lock()
      .expect("pending lock poisoned")
      .is_empty()
  }
}

#[async_trait::async_trait]
impl ApprovalChannel for ApprovalBridge {
  async fn request(&self, req: ApprovalRequest) -> Option<ApprovalOutcome> {
    // 主循环已退出（通道关闭）→ 通道故障，fail-closed
    let tx = self.tx.as_ref()?;
    let (otx, orx) = oneshot::channel();
    self
      .pending
      .lock()
      .expect("pending lock poisoned")
      .insert(req.request_id.clone(), otx);
    if tx.send(req.clone()).is_err() {
      // 主循环 drop 接收端：清掉 pending，返回通道故障
      self
        .pending
        .lock()
        .expect("pending lock poisoned")
        .remove(&req.request_id);
      return None;
    }
    // 主循环丢弃 pending（退出清理）→ RecvError → None
    let outcome = orx.await.ok()?;
    // 即席授权落盘：批准携带授权指令时写 grants.toml（通道实现方职责）
    if let ApprovalOutcome::Approve { grant: Some(spec) } = &outcome
      && let Some(writer) = &self.grant_writer
      && let Err(err) = writer.add_grant_inprocess(spec, &req.session_key)
    {
      tracing::warn!(
        tool = %spec.tool,
        session_key = %req.session_key,
        error = %err.message(),
        "in-process grant persist failed; approval still honored");
    }
    Some(outcome)
  }

  async fn ask(&self, req: ApprovalRequest) -> Option<HumanAnswer> {
    // 复用同一挂起表与请求流；只接受 Answer 回执，其他动作视为通道失配。
    match self.request(req).await? {
      ApprovalOutcome::Answer(answer) => Some(answer),
      _ => None,
    }
  }
}

/// 解析审批应答行：`/approve` `/deny`（可选备注）与
/// `/approve-edit <json>`。
///
/// 返回 `None` 表示不是审批命令（调用方按普通命令 / prompt 处理）；
/// JSON 解析失败的改参命令返回 `Err`（回显错误、保持挂起）。
pub fn parse_reply(line: &str) -> Option<Result<ApprovalOutcome, String>> {
  let trimmed = line.trim();
  let (head, rest) = match trimmed.split_once(' ') {
    Some((head, rest)) => (head, Some(rest.trim())),
    None => (trimmed, None),
  };
  match head {
    "/approve" => Some(Ok(ApprovalOutcome::Approve { grant: None })),
    "/deny" => Some(Ok(ApprovalOutcome::Deny {
      note: rest.map(str::to_string),
    })),
    "/approve-edit" => {
      let Some(json_text) = rest else {
        return Some(Err("用法：/approve-edit <完整参数 JSON>".to_string()));
      };
      match serde_json::from_str::<serde_json::Value>(json_text) {
        Ok(args) => Some(Ok(ApprovalOutcome::Edit { args, note: None })),
        Err(e) => Some(Err(format!("参数 JSON 解析失败：{e}"))),
      }
    }
    _ => None,
  }
}

#[cfg(test)]
mod tests {
  use ra_tools::approval::ApprovalOutcome;

  use super::*;

  // 场景：approve / deny / approve-edit 三种应答解析。
  // 预期：分别得到对应回执；备注与 JSON 参数正确携带。
  #[test]
  fn parse_reply_matches_commands() {
    assert!(matches!(
      parse_reply("/approve"),
      Some(Ok(ApprovalOutcome::Approve { grant: None }))
    ));
    assert!(matches!(
      parse_reply("/deny 太危险"),
      Some(Ok(ApprovalOutcome::Deny { note: Some(n) })) if n == "太危险"
    ));
    assert!(matches!(
      parse_reply("/deny"),
      Some(Ok(ApprovalOutcome::Deny { note: None }))
    ));
    match parse_reply(r#"/approve-edit {"path":"/tmp"}"#) {
      Some(Ok(ApprovalOutcome::Edit { args, note: None })) => {
        assert_eq!(args["path"], "/tmp");
      }
      other => panic!("expected Edit, got {other:?}"),
    }
  }

  // 场景：非审批命令与非法 JSON。
  // 预期：普通命令返回 None；缺参 / 坏 JSON 返回 Err（保持挂起）。
  #[test]
  fn parse_reply_rejects_non_commands_and_bad_json() {
    assert!(parse_reply("/status").is_none());
    assert!(parse_reply("你好").is_none());
    assert!(matches!(parse_reply("/approve-edit"), Some(Err(_))));
    assert!(matches!(parse_reply("/approve-edit {bad"), Some(Err(_))));
  }

  // 场景：桥的请求转发与应答回传。
  // 预期：request() 阻塞直到主循环侧 take + send；request_id 对上。
  #[tokio::test]
  async fn bridge_delivers_request_and_reply() {
    let (bridge, mut rx) = ApprovalBridge::new();
    let channel = Arc::new(bridge.clone());

    let handle = tokio::spawn(async move {
      channel
        .request(ra_tools::approval::ApprovalRequest {
          request_id: "req-1".to_string(),
          session_key: "work".to_string(),
          run_id: None,
          tool: "fs.write".to_string(),
          call_id: "c1".to_string(),
          args_display: "{}".to_string(),
          suggested_edit: None,
          reason: String::new(),
          question: None,
        })
        .await
    });

    let req = rx.recv().await.expect("request forwarded");
    assert_eq!(req.request_id, "req-1");
    let sender = bridge.take("req-1").expect("pending registered");
    sender
      .send(ApprovalOutcome::Approve { grant: None })
      .expect("reply sent");

    let outcome = handle.await.expect("no panic");
    assert!(matches!(
      outcome,
      Some(ApprovalOutcome::Approve { grant: None })
    ));
  }

  // 场景：主循环关闭（drop 接收端）后 request() 返回 None。
  // 预期：通道故障语义，manager 侧 fail-closed，不悬挂。
  #[tokio::test]
  async fn bridge_returns_none_after_main_loop_drop() {
    let (bridge, rx) = ApprovalBridge::new();
    let channel = Arc::new(bridge.clone());
    drop(rx); // 主循环退出

    let outcome = channel
      .request(ra_tools::approval::ApprovalRequest {
        request_id: "req-2".to_string(),
        session_key: "work".to_string(),
        run_id: None,
        tool: "fs.write".to_string(),
        call_id: "c2".to_string(),
        args_display: "{}".to_string(),
        suggested_edit: None,
        reason: String::new(),
        question: None,
      })
      .await;
    assert!(outcome.is_none(), "closed main loop must signal failure");
  }
}
