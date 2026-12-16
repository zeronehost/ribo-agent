use std::sync::Arc;

use ra_core::{
  error::RiboResult,
  message::{Schema, TextContent, ToolSchema},
};

use crate::{
  context::ToolContext,
  error::{exec_failed, invalid_arguments},
  traits::AgentTool,
  types::{ToolExecutionResult, ToolOutput},
};

use super::{FsRoot, check_cancel};

/// mkdir 工具：创建目录（含缺失父目录，幂等）。
pub struct MkdirTool {
  /// 构造期固化的工具声明。
  schema: ToolSchema,
  /// 沙箱根。
  root: FsRoot,
}

impl MkdirTool {
  /// 构造并固化 schema 与沙箱根。
  pub(super) fn new(root: FsRoot) -> Self {
    Self {
      schema: ToolSchema {
        name: "mkdir".to_string(),
        description: "Create a directory (and missing parents). Idempotent: \
 succeeds when the directory already exists."
          .to_string(),
        input_schema: Schema(serde_json::json!({
          "type": "object",
          "properties": {
            "path": { "type": "string", "description": "Directory path relative to workspace root" }
          },
          "required": ["path"],
          "additionalProperties": false
        })),
        constrained_sampling: None,
      },
      root,
    }
  }
}

#[async_trait::async_trait]
impl AgentTool for MkdirTool {
  fn schema(&self) -> &ToolSchema {
    &self.schema
  }

  fn label(&self) -> &str {
    "Mkdir"
  }

  async fn execute(
    &self,
    _tool_call_id: &str,
    args: serde_json::Value,
    ctx: &ToolContext,
  ) -> RiboResult<ToolExecutionResult> {
    let raw = args["path"].as_str().ok_or_else(|| {
      invalid_arguments("mkdir", "field 'path' must be a string")
    })?;
    let path = self.root.resolve_for_write(raw, "mkdir")?;
    check_cancel(ctx, "mkdir")?;
    // 目标是已存在文件（非目录）→ 失败，不静默覆盖
    if let Ok(meta) = tokio::fs::symlink_metadata(&path).await
      && !meta.is_dir()
    {
      return Err(exec_failed(
        "mkdir",
        format!("path exists and is not a directory: {raw}"),
      ));
    }
    // create_dir_all 幂等：已存在的目录直接成功
    tokio::fs::create_dir_all(&path).await.map_err(|e| {
      exec_failed(
        "mkdir",
        format!("create_dir_all failed ({:?}): {raw}", e.kind()),
      )
    })?;
    tracing::info!(path = %raw, "mkdir tool: directory ready");
    Ok(ToolExecutionResult {
      content: vec![ToolOutput::Text(TextContent {
        content: format!("Directory ready: {raw}"),
        signature: None,
      })],
      ..Default::default()
    })
  }
}

/// 工厂函数。
pub fn create_mkdir_tool(root: &FsRoot) -> Arc<dyn AgentTool> {
  Arc::new(MkdirTool::new(root.clone()))
}

#[cfg(test)]
mod tests {
  use std::sync::Arc;

  use serde_json::json;

  use super::*;
  use crate::{
    builtin::fs::test_support::TempRoot,
    error::{EXEC_FAILED, PLUGIN_FORBIDDEN},
  };

  fn mkdir_tool(tag: &str) -> (TempRoot, Arc<dyn AgentTool>) {
    let tmp = TempRoot::new(tag);
    let root = FsRoot::new(tmp.path()).expect("temp sandbox root exists");
    (tmp, create_mkdir_tool(&root))
  }

  fn first_text(result: &ToolExecutionResult) -> &str {
    match &result.content[0] {
      ToolOutput::Text(t) => &t.content,
      ToolOutput::Image(_) => panic!("expected text output"),
    }
  }

  #[tokio::test]
  async fn creates_nested_directories() {
    let (tmp, tool) = mkdir_tool("mkdir-nested");
    let result = tool
      .execute(
        "call-1",
        json!({ "path": "a/b/c" }),
        &ToolContext::detached(),
      )
      .await
      .expect("nested mkdir should succeed");
    assert_eq!(first_text(&result), "Directory ready: a/b/c");
    assert!(tmp.path().join("a/b/c").is_dir());
  }

  #[tokio::test]
  async fn existing_directory_is_idempotent() {
    let (tmp, tool) = mkdir_tool("mkdir-idem");
    std::fs::create_dir(tmp.path().join("d")).expect("seed dir");
    tool
      .execute("call-1", json!({ "path": "d" }), &ToolContext::detached())
      .await
      .expect("existing directory should be idempotent success");
    assert!(tmp.path().join("d").is_dir());
  }

  #[tokio::test]
  async fn existing_file_is_rejected() {
    let (tmp, tool) = mkdir_tool("mkdir-file");
    std::fs::write(tmp.path().join("f"), "x").expect("seed file");
    let err = tool
      .execute("call-1", json!({ "path": "f" }), &ToolContext::detached())
      .await
      .unwrap_err();
    assert_eq!(err.code(), EXEC_FAILED);
  }

  #[tokio::test]
  async fn rejects_escape_and_mount_points() {
    let (tmp, tool) = mkdir_tool("mkdir-escape");
    let err = tool
      .execute(
        "call-1",
        json!({ "path": "../outside" }),
        &ToolContext::detached(),
      )
      .await
      .unwrap_err();
    assert_eq!(err.code(), "tool.invalid_arguments");

    let root = FsRoot::new(tmp.path()).expect("root");
    let mut mounted = root.clone();
    let read_only =
      FsRoot::named("data", tmp.path(), true).expect("named root");
    mounted.add_named_root("data", read_only);
    let ro_tool = create_mkdir_tool(&mounted);
    let err = ro_tool
      .execute(
        "call-1",
        json!({ "path": "data://d" }),
        &ToolContext::detached(),
      )
      .await
      .unwrap_err();
    assert_eq!(err.code(), PLUGIN_FORBIDDEN);
  }
}
