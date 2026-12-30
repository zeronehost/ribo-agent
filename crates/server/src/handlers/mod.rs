//! HTTP handlers：鉴权入口、会话读写、SSE 流与模型切换。
//!
//! 每个函数对应一个路由，标注了 [`#[utoipa::path]`](::utoipa::path)，
//! OpenAPI 规格由 [`crate::openapi`] 汇总生成。

use axum::{
  Json,
  extract::{Path, Query, State},
  http::{HeaderMap, StatusCode},
  response::{IntoResponse, Response},
};

use crate::{
  auth::authenticate,
  error::{ApiError, codes, error_response},
  payload::{
    ApprovalBody, MessageBody, MessageQuery, ModelBody, RollbackBody,
    SnapshotBody, SteerBody,
  },
  routes::ServerState,
  sse::{event_stream, sse_response},
  validation::{namespaced, validate_key},
};

pub(crate) mod message_and_events;
#[allow(unused_imports)]
pub(crate) use message_and_events::{
  acquire_sse_permit, approval_outcome, get_events, get_messages, join_error,
  list_sessions, new_request_id, post_message, sse_limit_response, stream_run,
  user_text,
};

pub(crate) mod session_mutations;
pub(crate) use session_mutations::{
  get_snapshots, get_usage, post_approval, post_rollback, post_snapshot,
  set_session_model, stop_session,
};

pub(crate) mod usage_and_steer;
pub(crate) use usage_and_steer::{get_session_model, post_steer};

#[cfg(test)]
mod tests {
  use ra_tools::approval::{ApprovalOutcome, HumanAnswer};

  use super::*;

  #[test]
  fn approval_outcome_parses_answer_action() {
    let chosen: ApprovalBody = serde_json::from_value(serde_json::json!({
      "action": "answer",
      "selected": "方案 B"
    }))
    .expect("body");
    assert!(matches!(
      approval_outcome(chosen).expect("valid"),
      ApprovalOutcome::Answer(HumanAnswer { selected, text })
        if selected.as_deref() == Some("方案 B") && text == "方案 B"
    ));

    let custom: ApprovalBody = serde_json::from_value(serde_json::json!({
      "action": "answer",
      "answer": "保留旧接口"
    }))
    .expect("body");
    assert!(matches!(
      approval_outcome(custom).expect("valid"),
      ApprovalOutcome::Answer(HumanAnswer { selected: None, text })
        if text == "保留旧接口"
    ));

    let empty: ApprovalBody = serde_json::from_value(serde_json::json!({
      "action": "answer"
    }))
    .expect("body");
    assert!(approval_outcome(empty).is_err());
  }
}
