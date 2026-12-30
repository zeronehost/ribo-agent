//! 临时 / 限时工具授权 `grants.toml` 的读写与评估钩子。
//!
//! 授权把某工具的默认审批要求降为放行，供宿主按需调用。
//! 存储沿用 [`super::trust`] 的读写范式（toml_edit 保留注释、原子
//! 保存），但**独立文件** `grants.toml`，不污染项目代码信任语义。
//!
//! scope 枚举三种：
//! - `oneshot`：命中一次即删除，第二次调用重新走审批；
//! - `ttl`：到期惰性失效，`session_key` 可选限定会话维度命中；
//! - `session`：随会话失效，`session_key` 必填。启动时清理全部残留
//!   记录、会话关闭时按键清理（见 [`GrantsHandle`]），授权落盘仍走
//!   本文件——`ribo grants list` 可见、重启即失效。
//!
//! 评估点：钩子链**最前**（装配层保证注册顺序）。命中改判
//! `Allow` 后**按链继续传递，不短路后续 before 钩子**——grant 的语义
//! 是把默认审批要求降为 Allow，用户钩子的显式 `Deny` / `Ask` 仍然
//! 优先。`GrantHook` 每次评估重读文件：跨进程（REPL / server 与
//! `ribo grants` CLI 并存）的添加与撤销即时可见。
//!
//! 已知边界：oneshot 的读-判-删只在**进程内**互斥
//! （[`GrantHook`] 内部锁）；跨进程不做文件锁，REPL 与 server 并存时
//! 同一 oneshot grant 存在双命中窗口，当前接受。

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use ra_core::error::{RiboError, RiboResult};
use ra_tools::{
  context::ToolContext,
  hook::{BeforeDecision, ToolHook},
  types::ToolExecutionResult,
};
use toml_edit::{DocumentMut, Item, Table, Value};

use crate::audit::{AuditKind, AuditLogger, AuditRecord, args_digest};

mod grant_model;
#[allow(unused_imports)]
pub(crate) use grant_model::*;
pub use grant_model::{
  GRANTS_FILE_NAME, Grant, GrantHook, GrantInput, GrantScope, Grants,
  GrantsHandle, SCHEMA_VERSION,
};

mod grant_runtime;
#[allow(unused_imports)]
pub(crate) use grant_runtime::*;

#[cfg(test)]
mod tests {
  use std::path::PathBuf;
  use std::sync::Arc;

  use ra_core::message::{Schema, TextContent, ToolCall, ToolSchema};
  use ra_tools::{
    context::ToolContext,
    hook::{AfterDecision, BeforeDecision, ToolHook},
    manager::{ToolManager, ToolManagerConfig},
    types::ToolOutput,
  };
  use serde_json::json;

  use super::*;

  /// 唯一临时目录（纯 std，Drop 清理）。
  struct TempDir(PathBuf);

  impl TempDir {
    fn new(tag: &str) -> Self {
      let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
      let dir = std::env::temp_dir().join(format!(
        "ra-cli-grants-{tag}-{}-{nanos}",
        std::process::id()
      ));
      std::fs::create_dir_all(&dir).expect("create temp dir");
      Self(dir)
    }

    fn path(&self) -> &Path {
      &self.0
    }
  }

  impl Drop for TempDir {
    fn drop(&mut self) {
      let _ = std::fs::remove_dir_all(&self.0);
    }
  }

  fn oneshot_grant(tool: &str) -> GrantInput {
    GrantInput {
      tool: tool.to_string(),
      scope: GrantScope::Oneshot,
      expires_at: None,
      session_key: None,
      note: None,
    }
  }

  fn ttl_grant(tool: &str, ttl_secs: i64, session: Option<&str>) -> GrantInput {
    GrantInput {
      tool: tool.to_string(),
      scope: GrantScope::Ttl,
      expires_at: Some(Grant::unix_now() + ttl_secs),
      session_key: session.map(str::to_owned),
      note: None,
    }
  }

  fn write_grants(dir: &TempDir, grants: &[GrantInput]) -> PathBuf {
    let path = dir.path().join("grants.toml");
    let mut store = Grants::empty();
    for g in grants {
      store.add(g.clone());
    }
    store.save(&path).expect("save grants");
    path
  }

  fn hook(path: PathBuf) -> GrantHook {
    GrantHook::new(path, None)
  }

  fn call(name: &str, args: serde_json::Value) -> ToolCall {
    ToolCall {
      id: "c1".into(),
      name: name.to_string(),
      arguments: args,
      signature: None,
      namespace: None,
    }
  }

  fn ctx_with_session(key: Option<&str>) -> ToolContext {
    let ctx = ToolContext::detached();
    ctx.with_identity_parts(key.map(str::to_owned), None, None, None)
  }

  #[tokio::test]
  async fn oneshot_grant_second_call_not_matched() {
    let dir = TempDir::new("oneshot");
    let path = write_grants(&dir, &[oneshot_grant("fs.write")]);
    let hook = hook(path.clone());

    let first = hook
      .before_tool_call(&call("fs.write", json!({})), &ToolContext::detached())
      .await;
    assert!(
      matches!(first, BeforeDecision::Allow { args: None }),
      "第一次应命中放行"
    );
    let store = Grants::load(&path).expect("load");
    assert_eq!(store.list().len(), 0, "oneshot 命中后应删除");

    let second = hook
      .before_tool_call(&call("fs.write", json!({})), &ToolContext::detached())
      .await;
    assert!(matches!(second, BeforeDecision::Allow { .. }));
    // 第二次放行不是因为 grant（文件已空），链上由用户钩子决策。
  }

  #[tokio::test]
  async fn oneshot_grant_concurrent_single_hit() {
    let dir = TempDir::new("concurrent");
    let path = write_grants(&dir, &[oneshot_grant("fs.write")]);
    let hook = Arc::new(hook(path.clone()));

    let a = Arc::clone(&hook);
    let b = Arc::clone(&hook);
    let hook_a = call("fs.write", json!({}));
    let ctx_a = ToolContext::detached();
    let hook_b = call("fs.write", json!({}));
    let ctx_b = ToolContext::detached();
    let (ra, rb) = tokio::join!(
      a.before_tool_call(&hook_a, &ctx_a),
      b.before_tool_call(&hook_b, &ctx_b)
    );
    let store = Grants::load(&path).expect("load");
    assert_eq!(store.list().len(), 0, "文件里应只剩 0 条（至多一次消费）");
    let _ = (ra, rb);
  }

  #[tokio::test]
  async fn ttl_grant_expires() {
    let dir = TempDir::new("ttl-exp");
    let path = write_grants(&dir, &[ttl_grant("fs.write", 60, None)]);
    let hook = hook(path.clone());
    let decision = hook
      .before_tool_call(&call("fs.write", json!({})), &ToolContext::detached())
      .await;
    assert!(matches!(decision, BeforeDecision::Allow { .. }));

    // 直接把 expires_at 拨到过去再评估。
    let mut store = Grants::load(&path).expect("load");
    let mut expired = store.list();
    assert_eq!(expired.len(), 1);
    let mut g = expired.remove(0);
    g.expires_at = Some(Grant::unix_now() - 1);
    store.revoke(&g.id);
    store.add(GrantInput {
      tool: g.tool.clone(),
      scope: g.scope,
      expires_at: g.expires_at,
      session_key: g.session_key.clone(),
      note: g.note.clone(),
    });
    store.save(&path).expect("save");

    let hits =
      Grants::evaluate_and_consume(&path, "fs.write", None, Grant::unix_now());
    assert!(hits.is_none(), "过期授权不应命中");
  }

  #[tokio::test]
  async fn ttl_grant_scoped_to_key() {
    let dir = TempDir::new("ttl-session");
    let path = write_grants(&dir, &[ttl_grant("fs.write", 3600, Some("work"))]);
    let hook = hook(path.clone());

    let other = hook
      .before_tool_call(
        &call("fs.write", json!({})),
        &ctx_with_session(Some("personal")),
      )
      .await;
    assert!(
      matches!(other, BeforeDecision::Allow { args: None }),
      "放行语义不变，但不应消费 grant"
    );
    let hit = hook
      .before_tool_call(
        &call("fs.write", json!({})),
        &ctx_with_session(Some("work")),
      )
      .await;
    assert!(matches!(hit, BeforeDecision::Allow { .. }));
    let store = Grants::load(&path).expect("load");
    assert_eq!(store.list().len(), 1, "ttl 命中不消费，记录保留");
  }

  #[test]
  fn grants_revoke_removes_effect() {
    let dir = TempDir::new("revoke");
    let path = write_grants(&dir, &[ttl_grant("fs.write", 3600, None)]);
    let store = Grants::load(&path).expect("load");
    let id = store.list()[0].id.clone();
    let mut store = Grants::load(&path).expect("load");
    assert!(store.revoke(&id));
    store.save(&path).expect("save");

    let hit =
      Grants::evaluate_and_consume(&path, "fs.write", None, Grant::unix_now());
    assert!(hit.is_none());
  }

  #[tokio::test]
  async fn grant_hook_does_not_override_user_deny() {
    use ra_tools::error as tools_error;

    let dir = TempDir::new("deny-wins");
    let path = write_grants(&dir, &[oneshot_grant("counting")]);
    let manager = ToolManager::with_config(ToolManagerConfig::default());
    // 顺序契约：GrantHook 在链首，用户钩子在后。
    manager.register_hook(Arc::new(hook(path)));
    manager.register_hook(Arc::new(DenyHook));
    manager
      .register(Arc::new(CountingTool))
      .expect("register counting tool");

    let err = manager
      .execute(
        &call("counting", json!({ "x": "1" })),
        &ToolContext::detached(),
      )
      .await
      .expect_err("用户 Deny 应优先于 grant");
    assert_eq!(err.code(), tools_error::DENIED);
  }

  /// 恒 Deny 的用户钩子（链上第二个）。
  struct DenyHook;

  #[async_trait::async_trait]
  impl ToolHook for DenyHook {
    async fn before_tool_call(
      &self,
      _call: &ToolCall,
      _ctx: &ToolContext,
    ) -> BeforeDecision {
      BeforeDecision::Deny {
        reason: "policy".into(),
      }
    }

    async fn after_tool_call(
      &self,
      _call: &ToolCall,
      _result: &ToolExecutionResult,
      _ctx: &ToolContext,
    ) -> AfterDecision {
      AfterDecision::Passthrough
    }
  }

  /// 最小可执行测试工具（参数 schema 要求 `x: string`）。
  struct CountingTool;

  #[async_trait::async_trait]
  impl ra_tools::traits::AgentTool for CountingTool {
    fn schema(&self) -> &ToolSchema {
      static SCHEMA: std::sync::OnceLock<ToolSchema> =
        std::sync::OnceLock::new();
      SCHEMA.get_or_init(|| ToolSchema {
        name: "counting".into(),
        description: "test tool".into(),
        input_schema: Schema(json!({
          "type": "object",
          "properties": { "x": { "type": "string" } },
          "required": ["x"],
          "additionalProperties": false
        })),
        constrained_sampling: None,
      })
    }

    fn label(&self) -> &str {
      "Counting"
    }

    async fn execute(
      &self,
      _tool_call_id: &str,
      _args: serde_json::Value,
      _ctx: &ToolContext,
    ) -> RiboResult<ra_tools::types::ToolExecutionResult> {
      Ok(ra_tools::types::ToolExecutionResult {
        content: vec![ToolOutput::Text(TextContent {
          content: "ok".into(),
          signature: None,
        })],
        ..Default::default()
      })
    }
  }

  #[test]
  fn grants_store_roundtrip_preserves_entries() {
    let dir = TempDir::new("roundtrip");
    let path = dir.path().join("grants.toml");
    let mut store = Grants::empty();
    let added = store.add(GrantInput {
      tool: "fs.write".into(),
      scope: GrantScope::Ttl,
      expires_at: Some(Grant::unix_now() + 60),
      session_key: Some("work".into()),
      note: Some("approved by alice".into()),
    });
    store.save(&path).expect("save");
    let loaded = Grants::load(&path).expect("load");
    let list = loaded.list();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].id, added.id);
    assert_eq!(list[0].tool, "fs.write");
    assert_eq!(list[0].scope, GrantScope::Ttl);
    assert_eq!(list[0].session_key.as_deref(), Some("work"));
    assert_eq!(list[0].note.as_deref(), Some("approved by alice"));
  }

  #[test]
  fn grants_unknown_scope_skipped() {
    let dir = TempDir::new("unknown-scope");
    let path = dir.path().join("grants.toml");
    std::fs::write(
      &path,
      "version = 1\n\n[[grants]]\nid = \"g-a\"\ntool = \"fs.write\"\nscope = \"session\"\nsession_key = \"work\"\ncreated_at = 1\n\n[[grants]]\nid = \"g-b\"\ntool = \"fs.edit\"\nscope = \"nonsense\"\ncreated_at = 1\n\n[[grants]]\nid = \"g-c\"\ntool = \"fs.edit\"\nscope = \"ttl\"\ncreated_at = 1\nexpires_at = 9999999999\n",
    )
    .expect("write");
    let store = Grants::load(&path).expect("load");
    let list = store.list();
    // session scope 合法，条目被保留；真正未知的
    // scope（nonsense）跳过
    assert_eq!(list.len(), 2);
    assert_eq!(list[0].id, "g-a");
    assert_eq!(list[0].scope, GrantScope::Session);
    assert_eq!(list[1].id, "g-c");
  }

  #[test]
  fn session_grant_hits_repeatedly_without_consumption() {
    let dir = TempDir::new("session-grant");
    let path = dir.path().join("grants.toml");
    std::fs::write(
      &path,
      "version = 1\n\n[[grants]]\nid = \"g-s\"\ntool = \"fs.write\"\nscope = \"session\"\nsession_key = \"work\"\ncreated_at = 1\n",
    )
    .expect("write");
    // 同一会话两次评估：均命中
    for _ in 0..2 {
      let hit =
        Grants::evaluate_and_consume(&path, "fs.write", Some("work"), 100);
      assert!(hit.is_some(), "session grant must match repeatedly");
    }
    // 其他会话不命中
    assert!(
      Grants::evaluate_and_consume(&path, "fs.write", Some("other"), 100)
        .is_none()
    );
    // 记录未被消费
    assert_eq!(Grants::load(&path).expect("load").list().len(), 1);
  }

  #[test]
  fn startup_cleanup_removes_all_session_grants() {
    let dir = TempDir::new("startup-cleanup");
    let path = dir.path().join("grants.toml");
    std::fs::write(
      &path,
      "version = 1\n\n[[grants]]\nid = \"g-s1\"\ntool = \"fs.write\"\nscope = \"session\"\nsession_key = \"work\"\ncreated_at = 1\n\n[[grants]]\nid = \"g-s2\"\ntool = \"fs.edit\"\nscope = \"session\"\nsession_key = \"other\"\ncreated_at = 1\n\n[[grants]]\nid = \"g-o\"\ntool = \"fs.read\"\nscope = \"oneshot\"\ncreated_at = 1\n",
    )
    .expect("write");
    let handle = GrantsHandle::new(path.clone(), None);
    assert_eq!(handle.cleanup_startup_session_grants(), 2);
    let list = Grants::load(&path).expect("load").list();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].id, "g-o");
    // 二次清理无残留
    assert_eq!(handle.cleanup_startup_session_grants(), 0);
  }

  #[test]
  fn inprocess_add_grant_is_evaluated() {
    let dir = TempDir::new("inprocess-add");
    let path = dir.path().join("grants.toml");
    let handle = GrantsHandle::new(path.clone(), None);
    let record = handle
      .add_grant_inprocess(
        &ra_tools::approval::GrantSpec {
          kind: ra_tools::approval::GrantSpecKind::Session,
          tool: "fs.write".to_string(),
          note: Some("审批批准".to_string()),
        },
        "work",
      )
      .expect("add in-process");
    assert_eq!(record.scope, GrantScope::Session);
    assert!(
      Grants::evaluate_and_consume(&path, "fs.write", Some("work"), 100)
        .is_some()
    );
  }
}
