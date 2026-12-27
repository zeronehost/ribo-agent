use std::sync::Arc;

use ra_core::{
  error::RiboResult,
  message::{Schema, TextContent, ToolSchema},
};

use ra_tools::{
  context::ToolContext,
  error::{exec_failed, invalid_arguments},
  traits::AgentTool,
  types::{ToolExecutionResult, ToolOutput},
};

use ra_tools::fs::{FsRoot, check_cancel};

/// rm 工具：删除文件或目录（目录须显式 recursive=true）。
pub struct RmTool {
  /// 构造期固化的工具声明。
  schema: ToolSchema,
  /// 沙箱根。
  root: FsRoot,
}

impl RmTool {
  /// 构造并固化 schema 与沙箱根。
  pub(super) fn new(root: FsRoot) -> Self {
    Self {
      schema: ToolSchema {
        name: "rm".to_string(),
        description: "Remove a file or directory. Directories require \
 recursive=true; the workspace root and mount roots cannot be removed."
          .to_string(),
        input_schema: Schema(serde_json::json!({
          "type": "object",
          "properties": {
            "path": { "type": "string", "description": "Target path relative to workspace root" },
            "recursive": { "type": "boolean", "description": "Allow recursive directory removal (default false)" }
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
impl AgentTool for RmTool {
  fn schema(&self) -> &ToolSchema {
    &self.schema
  }

  fn label(&self) -> &str {
    "Rm"
  }

  async fn execute(
    &self,
    _tool_call_id: &str,
    args: serde_json::Value,
    ctx: &ToolContext,
  ) -> RiboResult<ToolExecutionResult> {
    let raw = args["path"].as_str().ok_or_else(|| {
      invalid_arguments("rm", "field 'path' must be a string")
    })?;
    let recursive = args["recursive"].as_bool().unwrap_or(false);
    // 源路径不跟随末段符号链接：rm 操作的是链接自身
    let path = self.root.resolve_source_no_follow(raw, "rm")?;
    // 根保护：工作区根与具名挂载根都不可删除（防 `rm "."` 抹掉整个沙箱）
    if self.root.is_root_target(&path) {
      return Err(invalid_arguments(
        "rm",
        "workspace root and mount roots cannot be removed",
      ));
    }
    check_cancel(ctx, "rm")?;
    // symlink_metadata：符号链接自身即目标，不跟随（解析阶段已按同样语义处理）
    let meta = tokio::fs::symlink_metadata(&path).await.map_err(|e| {
      let reason = if e.kind() == std::io::ErrorKind::NotFound {
        format!("path not found: {raw}")
      } else {
        format!("stat failed ({:?}): {raw}", e.kind())
      };
      exec_failed("rm", reason)
    })?;
    let removal = if meta.is_dir() {
      if !recursive {
        return Err(exec_failed(
          "rm",
          format!("directory requires recursive=true: {raw}"),
        ));
      }
      tokio::fs::remove_dir_all(&path).await
    } else {
      tokio::fs::remove_file(&path).await
    };
    removal.map_err(|e| {
      exec_failed("rm", format!("remove failed ({:?}): {raw}", e.kind()))
    })?;
    tracing::info!(path = %raw, recursive, "rm tool: target removed");
    Ok(ToolExecutionResult {
      content: vec![ToolOutput::Text(TextContent {
        content: format!("Removed {raw}"),
        signature: None,
      })],
      ..Default::default()
    })
  }
}

/// 工厂函数。
pub fn create_rm_tool(root: &FsRoot) -> Arc<dyn AgentTool> {
  Arc::new(RmTool::new(root.clone()))
}

#[cfg(test)]
mod tests {
  use std::sync::Arc;

  use serde_json::json;

  use super::*;
  use crate::test_support::TempRoot;
  use ra_tools::error::{EXEC_FAILED, PLUGIN_FORBIDDEN};

  fn rm_tool(tag: &str) -> (TempRoot, Arc<dyn AgentTool>) {
    let tmp = TempRoot::new(tag);
    let root = FsRoot::new(tmp.path()).expect("temp sandbox root exists");
    (tmp, create_rm_tool(&root))
  }

  fn first_text(result: &ToolExecutionResult) -> &str {
    match &result.content[0] {
      ToolOutput::Text(t) => &t.content,
      ToolOutput::Image(_) => panic!("expected text output"),
    }
  }

  #[tokio::test]
  async fn removes_file() {
    let (tmp, tool) = rm_tool("rm-file");
    std::fs::write(tmp.path().join("f.txt"), "x").expect("seed file");
    let result = tool
      .execute(
        "call-1",
        json!({ "path": "f.txt" }),
        &ToolContext::detached(),
      )
      .await
      .expect("file removal should succeed");
    assert_eq!(first_text(&result), "Removed f.txt");
    assert!(!tmp.path().join("f.txt").exists());
  }

  #[tokio::test]
  async fn directory_requires_recursive() {
    let (tmp, tool) = rm_tool("rm-dir-guard");
    std::fs::create_dir(tmp.path().join("d")).expect("seed dir");
    let err = tool
      .execute("call-1", json!({ "path": "d" }), &ToolContext::detached())
      .await
      .unwrap_err();
    assert_eq!(err.code(), EXEC_FAILED);
    assert!(tmp.path().join("d").is_dir(), "未确认时目录必须保留");
  }

  #[tokio::test]
  async fn removes_directory_recursively() {
    let (tmp, tool) = rm_tool("rm-dir-ok");
    std::fs::create_dir(tmp.path().join("d")).expect("seed dir");
    std::fs::write(tmp.path().join("d/f"), "x").expect("seed file");
    tool
      .execute(
        "call-1",
        json!({ "path": "d", "recursive": true }),
        &ToolContext::detached(),
      )
      .await
      .expect("recursive removal should succeed");
    assert!(!tmp.path().join("d").exists());
  }

  #[tokio::test]
  async fn rejects_workspace_root() {
    let (_tmp, tool) = rm_tool("rm-root");
    let err = tool
      .execute(
        "call-1",
        json!({ "path": ".", "recursive": true }),
        &ToolContext::detached(),
      )
      .await
      .unwrap_err();
    assert_eq!(err.code(), "tool.invalid_arguments");
  }

  #[tokio::test]
  async fn rejects_mount_root_and_escape() {
    let (tmp, _tool) = rm_tool("rm-mount");
    let root = FsRoot::new(tmp.path()).expect("root");
    let mut mounted = root.clone();
    let read_only =
      FsRoot::named("data", tmp.path(), true).expect("named root");
    mounted.add_named_root("data", read_only);
    let ro_tool = create_rm_tool(&mounted);
    let err = ro_tool
      .execute(
        "call-1",
        json!({ "path": "data://" }),
        &ToolContext::detached(),
      )
      .await
      .unwrap_err();
    assert_eq!(err.code(), PLUGIN_FORBIDDEN);

    let err = ro_tool
      .execute(
        "call-1",
        json!({ "path": "../outside" }),
        &ToolContext::detached(),
      )
      .await
      .unwrap_err();
    assert_eq!(err.code(), "tool.invalid_arguments");
  }

  #[tokio::test]
  async fn missing_path_is_exec_failed() {
    let (_tmp, tool) = rm_tool("rm-missing");
    let err = tool
      .execute(
        "call-1",
        json!({ "path": "nope" }),
        &ToolContext::detached(),
      )
      .await
      .unwrap_err();
    assert_eq!(err.code(), EXEC_FAILED);
  }

  // 场景：符号链接按链接自身删除，不跟随到目标。
  // 预期：链接被删除，目标文件原样保留。
  #[cfg(unix)]
  #[tokio::test]
  async fn removes_symlink_itself_not_target() {
    let (tmp, tool) = rm_tool("rm-symlink");
    std::fs::write(tmp.path().join("target.txt"), "keep").expect("seed target");
    std::os::unix::fs::symlink("target.txt", tmp.path().join("link"))
      .expect("seed symlink");
    tool
      .execute(
        "call-1",
        json!({ "path": "link" }),
        &ToolContext::detached(),
      )
      .await
      .expect("symlink removal should succeed");
    assert!(!tmp.path().join("link").exists(), "链接自身应被删除");
    assert!(tmp.path().join("target.txt").exists(), "目标文件不应受影响");
    assert_eq!(
      std::fs::read_to_string(tmp.path().join("target.txt")).expect("read"),
      "keep",
      "目标内容不应被改动"
    );
  }
}
