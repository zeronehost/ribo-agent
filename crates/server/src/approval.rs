//! HTTP 审批通道：请求通知经会话事件中心广播、决策经审批端点回传。
//!
//! [`HttpApprovalRouter`] 是服务模式宿主的 [`ApprovalChannel`] 实现：
//! `request()` 把审批请求注册进未决表、经 [`SessionEventHub`] 的通知
//! 通道广播 `approval_request` 投影帧（SSE 订阅者据此渲染审批卡片），
//! 然后等待决策——等待期即回合挂起，断连不取消、超时由 manager
//! fail-closed 兜底。决策不走广播：`POST .../approvals/{request_id}`
//! 在 handler 内按 `{actor}/{key}` 命名空间与 `request_id` 双重校验后
//! 调用 [`HttpApprovalRouter::decide`]，跨用户的 `request_id` 与不存在的
//! `request_id` 统一返回 404，不泄露存在性。

use std::collections::{HashMap, hash_map::Entry};
use std::sync::{Arc, Mutex};

use ra_agent::emit::SessionEventHub;
use ra_tools::approval::{
  ApprovalChannel, ApprovalOutcome, ApprovalRequest, CUSTOM_OPTION, HumanAnswer,
};
use tokio::sync::oneshot;

/// 未决审批的应答端：会话键归属 + oneshot 发送端。
struct PendingDecision {
  session_key: String,
  sender: oneshot::Sender<ApprovalOutcome>,
}

/// 即席授权落盘钩子类型：入参为授权 spec 与请求归属的会话键。
type GrantHookFn = dyn Fn(&ra_tools::approval::GrantSpec, &str) + Send + Sync;

/// HTTP 审批路由：多用户共享一个实例，按会话键隔离通知与决策归属。
#[derive(Clone)]
pub struct HttpApprovalRouter {
  /// 会话级事件中心（与 Harness 共享同一组通道）；通知经此广播。
  hub: SessionEventHub,
  /// 未决审批表：request_id 全局唯一（`req-{nanos}-{seq}`），直接作键。
  pending: Arc<Mutex<HashMap<String, PendingDecision>>>,
  /// 即席授权落盘钩子（装配层接线；`None` = Global 域未启用，批准但
  /// 授权不落盘——写盘失败只 warn，本次调用仍按回执放行）。
  grant_hook: Option<Arc<GrantHookFn>>,
}

impl HttpApprovalRouter {
  /// 创建路由：`hub` 取自 [`ra_harness::Harness::session_event_hub`]，
  /// 与 SSE 事件订阅共享同一组会话通知通道。
  pub fn new(hub: SessionEventHub) -> Self {
    Self {
      hub,
      pending: Arc::new(Mutex::new(HashMap::new())),
      grant_hook: None,
    }
  }

  /// 接线即席授权落盘钩子（装配层在 Global 域启用时调用）。
  pub fn with_grant_hook(mut self, hook: Arc<GrantHookFn>) -> Self {
    self.grant_hook = Some(hook);
    self
  }

  /// 指定请求是否仍未决（集成测试等待注册完成；观测用途）。
  pub fn is_pending(&self, request_id: &str) -> bool {
    self
      .pending
      .lock()
      .expect("approval pending lock poisoned")
      .contains_key(request_id)
  }

  /// 回传一次审批决策：`session_key` 必须与请求归属一致（命名空间
  /// 校验在 handler 内完成，这里做最后一道会话键比对）。
  ///
  /// 命中且发送成功返回 `true`；`request_id` 不存在 / 已消费 / 已超时
  /// （应答端已被丢弃）或会话键不匹配，统一返回 `false`——调用方按
  /// 404 处理，不泄露内部状态。
  pub fn decide(
    &self,
    session_key: &str,
    request_id: &str,
    outcome: ApprovalOutcome,
  ) -> bool {
    // 全程持有 pending 锁完成归属判断与条目取出：会话键不匹配时条目留在
    // 原位，消除「先移除、失锁、再插回」期间合法决策被误判为不存在的竞态。
    let mut pending =
      self.pending.lock().expect("approval pending lock poisoned");
    match pending.entry(request_id.to_string()) {
      Entry::Occupied(entry) if entry.get().session_key == session_key => {
        let entry = entry.remove();
        // 发送失败 = manager 侧已超时放弃（fail-closed），决策无处可去
        if entry.sender.send(outcome).is_ok() {
          tracing::info!(request_id = %request_id, "http approval decided");
          true
        } else {
          tracing::warn!(
            request_id = %request_id,
            "http approval decision dropped: receiver gone"
          );
          false
        }
      }
      Entry::Occupied(_) => {
        // 会话键不匹配（跨用户探测）：条目保持原位，决策不作数
        tracing::warn!(
          request_id = %request_id,
          "http approval rejected: session key mismatch"
        );
        false
      }
      Entry::Vacant(_) => {
        tracing::warn!(
          request_id = %request_id,
          "http approval not found"
        );
        false
      }
    }
  }
}

/// 构造交互通知投影帧（SSE 帧载荷；`type` 即 SSE event 标签）。
///
/// 普通工具审批发 `approval_request`；人类参与提问发 `human_question`，
/// 其 `options` 已含强制自定义项 `CUSTOM_OPTION`。
fn approval_frame(req: &ApprovalRequest) -> serde_json::Value {
  if let Some(question) = &req.question {
    return serde_json::json!({
      "type": "human_question",
      "request_id": req.request_id,
      "tool": req.tool,
      "call_id": req.call_id,
      "question": question.question,
      "options": question.display_options(),
      "custom_option": CUSTOM_OPTION,
    });
  }
  serde_json::json!({
    "type": "approval_request",
    "request_id": req.request_id,
    "tool": req.tool,
    "call_id": req.call_id,
    "args_display": req.args_display,
    "suggested_edit": req.suggested_edit,
    "reason": req.reason,
  })
}

#[async_trait::async_trait]
impl ApprovalChannel for HttpApprovalRouter {
  async fn request(&self, req: ApprovalRequest) -> Option<ApprovalOutcome> {
    // 注册未决表：request_id → 应答端。决策到达前回合挂起于此。
    let (sender, receiver) = oneshot::channel();
    self
      .pending
      .lock()
      .expect("approval pending lock poisoned")
      .insert(
        req.request_id.clone(),
        PendingDecision {
          session_key: req.session_key.clone(),
          sender,
        },
      );
    // 通知为观察副本：广播投影帧后继续等待，决策必须走 decide 端点。
    // 无 SSE 订阅者时帧被丢弃——通知丢失不影响决策通道的正确性。
    self
      .hub
      .emit_notification(&req.session_key, approval_frame(&req));
    tracing::info!(
      request_id = %req.request_id,
      session_key = %req.session_key,
      tool = %req.tool,
      "http approval requested"
    );
    let outcome = receiver.await.ok()?;
    // 即席授权落盘：批准携带授权指令时经装配钩子写 grants（通道实现方职责）
    if let ApprovalOutcome::Approve { grant: Some(spec) } = &outcome
      && let Some(hook) = &self.grant_hook
    {
      hook(spec, &req.session_key);
    }
    Some(outcome)
  }

  async fn ask(&self, req: ApprovalRequest) -> Option<HumanAnswer> {
    match self.request(req).await? {
      ApprovalOutcome::Answer(answer) => Some(answer),
      _ => None,
    }
  }
}

#[cfg(test)]
mod tests {
  use ra_tools::approval::{
    ApprovalOutcome, ApprovalRequest, GrantSpec, GrantSpecKind,
  };

  use super::*;

  /// 构造一条审批请求样本。
  fn sample_request(request_id: &str, session_key: &str) -> ApprovalRequest {
    ApprovalRequest {
      request_id: request_id.to_string(),
      session_key: session_key.to_string(),
      run_id: None,
      tool: "fs.write".to_string(),
      call_id: "c1".to_string(),
      args_display: "{}".to_string(),
      suggested_edit: None,
      reason: String::new(),
      question: None,
    }
  }

  // 场景：请求 → 通知帧 → 决策回执的完整闭环。
  // 预期：通知订阅端收到 approval_request 帧；decide 后 request()
  // 返回对应回执。
  #[tokio::test]
  async fn request_notifies_and_decide_delivers_outcome() {
    let router = HttpApprovalRouter::new(SessionEventHub::new(16));
    let mut notes = router.hub.subscribe_notifications("alice/work");

    let channel = Arc::new(router.clone());
    let handle = tokio::spawn(async move {
      channel.request(sample_request("req-1", "alice/work")).await
    });

    let frame = notes.recv().await.expect("通知帧已广播");
    assert_eq!(frame["type"], "approval_request");
    assert_eq!(frame["request_id"], "req-1");
    assert_eq!(frame["tool"], "fs.write");

    assert!(router.decide(
      "alice/work",
      "req-1",
      ApprovalOutcome::Approve { grant: None }
    ));
    let outcome = handle.await.expect("no panic");
    assert!(matches!(
      outcome,
      Some(ApprovalOutcome::Approve { grant: None })
    ));
  }

  // 场景：跨用户决策——会话键与请求归属不一致。
  // 预期：decide 返回 false，未决条目保留；本用户后续决策仍可送达。
  #[tokio::test]
  async fn cross_session_decision_is_rejected_and_entry_kept() {
    let router = HttpApprovalRouter::new(SessionEventHub::new(16));
    let channel = Arc::new(router.clone());

    let handle = tokio::spawn(async move {
      channel.request(sample_request("req-2", "alice/work")).await
    });

    // 等 request 完成注册：轮询未决观测口（注册先于等待决策）
    while !router.is_pending("req-2") {
      tokio::task::yield_now().await;
    }

    // bob 用自己的命名空间键冒充 alice 的请求 → 拒绝
    assert!(!router.decide(
      "bob/work",
      "req-2",
      ApprovalOutcome::Approve { grant: None }
    ));
    // alice 的正常决策仍送达
    assert!(router.decide(
      "alice/work",
      "req-2",
      ApprovalOutcome::Deny { note: None }
    ));
    let outcome = handle.await.expect("no panic");
    assert!(matches!(
      outcome,
      Some(ApprovalOutcome::Deny { note: None })
    ));
  }

  // 场景：决策端点对未知 request_id。
  // 预期：decide 返回 false（handler 统一 404，不泄露存在性）。
  #[test]
  fn decide_unknown_request_id_returns_false() {
    let router = HttpApprovalRouter::new(SessionEventHub::new(16));
    assert!(!router.decide(
      "alice/work",
      "req-ghost",
      ApprovalOutcome::Approve { grant: None }
    ));
  }

  // 场景：批准携带即席授权指令时钩子被调用（会话键透传）。
  // 预期：钩子收到授权 spec 与请求的会话键。
  #[tokio::test]
  async fn approve_with_grant_invokes_grant_hook() {
    let calls: Arc<Mutex<Vec<(String, String)>>> =
      Arc::new(Mutex::new(Vec::new()));
    let hook_calls = Arc::clone(&calls);
    let router = HttpApprovalRouter::new(SessionEventHub::new(16))
      .with_grant_hook(Arc::new(move |spec: &GrantSpec, session_key: &str| {
        hook_calls
          .lock()
          .expect("hook calls lock")
          .push((spec.tool.clone(), session_key.to_string()));
      }));
    let channel = Arc::new(router.clone());

    let handle = tokio::spawn(async move {
      channel.request(sample_request("req-3", "alice/work")).await
    });

    // 等注册完成后再决策
    while !router.is_pending("req-3") {
      tokio::task::yield_now().await;
    }
    assert!(router.decide(
      "alice/work",
      "req-3",
      ApprovalOutcome::Approve {
        grant: Some(GrantSpec {
          kind: GrantSpecKind::Session,
          tool: "fs.write".to_string(),
          note: None,
        })
      }
    ));

    // 先等 request 收敛（钩子在回执处理后调用），再断言钩子调用记录
    assert!(handle.await.expect("no panic").is_some());
    let calls = calls.lock().expect("hook calls lock");
    assert_eq!(
      calls.as_slice(),
      [("fs.write".to_string(), "alice/work".to_string())]
    );
  }

  // 场景：人类参与提问经 HTTP 通道发出并收到回答回执。
  // 预期：通知帧类型为 human_question、选项含强制自定义项；
  // decide(answer) 后 ask() 返回对应 HumanAnswer。
  #[tokio::test]
  async fn ask_notifies_human_question_and_delivers_answer() {
    let router = HttpApprovalRouter::new(SessionEventHub::new(16));
    let mut notes = router.hub.subscribe_notifications("alice/work");
    let channel = Arc::new(router.clone());
    let handle = tokio::spawn(async move {
      channel
        .ask(ApprovalRequest {
          request_id: "req-h1".to_string(),
          session_key: "alice/work".to_string(),
          run_id: None,
          tool: "ask_user".to_string(),
          call_id: "c1".to_string(),
          args_display: String::new(),
          suggested_edit: None,
          reason: String::new(),
          question: Some(ra_tools::approval::HumanQuestion {
            question: "选哪种实现？".to_string(),
            options: vec!["方案 A".to_string(), "方案 B".to_string()],
          }),
        })
        .await
    });

    let frame = notes.recv().await.expect("提问通知帧已广播");
    assert_eq!(frame["type"], "human_question");
    assert_eq!(frame["question"], "选哪种实现？");
    assert_eq!(frame["custom_option"], CUSTOM_OPTION);
    let options = frame["options"].as_array().expect("选项数组");
    assert_eq!(options.len(), 3);
    assert_eq!(options[2], CUSTOM_OPTION);

    assert!(router.decide(
      "alice/work",
      "req-h1",
      ApprovalOutcome::Answer(HumanAnswer::custom("保留旧接口"))
    ));
    let answer = handle.await.expect("no panic").expect("回答送达");
    assert_eq!(answer, HumanAnswer::custom("保留旧接口"));
  }
}
