use std::sync::Arc;

use ra_core::{
  error::RiboResult,
  message::{Schema, TextContent, ToolSchema},
  path::path_invalid,
};

use ra_tools::{
  context::ToolContext,
  error::{exec_failed, invalid_arguments},
  traits::AgentTool,
  types::{ToolExecutionResult, ToolOutput},
};

use ra_tools::fs::{FsRoot, check_cancel};

/// move 工具：在同一沙箱根内移动 / 重命名文件或目录。
pub struct MoveTool {
  /// 构造期固化的工具声明。
  schema: ToolSchema,
  /// 沙箱根。
  root: FsRoot,
}

impl MoveTool {
  /// 构造并固化 schema 与沙箱根。
  pub(super) fn new(root: FsRoot) -> Self {
    Self {
      schema: ToolSchema {
        name: "move".to_string(),
        description: "Move or rename a file or directory within the \
 workspace. Destination must not exist unless overwrite=true. \
 Cross-domain moves are rejected."
          .to_string(),
        input_schema: Schema(serde_json::json!({
          "type": "object",
          "properties": {
            "source": { "type": "string", "description": "Source path" },
            "destination": { "type": "string", "description": "Destination path" },
            "overwrite": { "type": "boolean", "description": "Overwrite existing destination (default false)" }
          },
          "required": ["source", "destination"],
          "additionalProperties": false
        })),
        constrained_sampling: None,
      },
      root,
    }
  }
}

#[async_trait::async_trait]
impl AgentTool for MoveTool {
  fn schema(&self) -> &ToolSchema {
    &self.schema
  }

  fn label(&self) -> &str {
    "Move"
  }

  async fn execute(
    &self,
    _tool_call_id: &str,
    args: serde_json::Value,
    ctx: &ToolContext,
  ) -> RiboResult<ToolExecutionResult> {
    let source = args["source"].as_str().ok_or_else(|| {
      invalid_arguments("move", "field 'source' must be a string")
    })?;
    let destination = args["destination"].as_str().ok_or_else(|| {
      invalid_arguments("move", "field 'destination' must be a string")
    })?;
    let overwrite = args["overwrite"].as_bool().unwrap_or(false);
    // 源路径不跟随末段符号链接：move 移动的是链接自身
    let from = self.root.resolve_source_no_follow(source, "move")?;
    let to = self.root.resolve_for_write(destination, "move")?;
    // 根保护：源与目标都不能是工作区根 / 挂载根
    if self.root.is_root_target(&from) || self.root.is_root_target(&to) {
      return Err(invalid_arguments(
        "move",
        "workspace root and mount roots cannot be moved",
      ));
    }
    // 禁止把源移进自身的子树（含源 == 目标）——否则目录自嵌套或原地覆盖
    if to.starts_with(&from) {
      return Err(path_invalid(
        "destination must not be source or inside source directory",
        "fs.move.self_nesting",
      ));
    }
    check_cancel(ctx, "move")?;
    // 源必须存在；symlink_metadata 不跟随符号链接
    tokio::fs::symlink_metadata(&from).await.map_err(|e| {
      let reason = if e.kind() == std::io::ErrorKind::NotFound {
        format!("source not found: {source}")
      } else {
        format!("source stat failed ({:?}): {source}", e.kind())
      };
      exec_failed("move", reason)
    })?;
    // 目标存在性：默认拒绝覆盖；overwrite=true 时仅允许覆盖文件（不覆盖目录）
    match tokio::fs::symlink_metadata(&to).await {
      Ok(_) if !overwrite => {
        return Err(exec_failed(
          "move",
          format!("destination already exists: {destination}"),
        ));
      }
      Ok(meta) if meta.is_dir() => {
        return Err(exec_failed(
          "move",
          format!("cannot overwrite a directory: {destination}"),
        ));
      }
      _ => {}
    }
    // 目标父目录必须已存在（不隐式建目录，保持与 write 一致）
    if let Some(parent) = to.parent()
      && !parent.exists()
    {
      return Err(exec_failed(
        "move",
        format!("destination parent does not exist: {destination}"),
      ));
    }
    tokio::fs::rename(&from, &to).await.map_err(|e| {
      // 跨设备 rename 会 EXDEV：给出明确提示而非笼统 io 错误
      let hint = if e.raw_os_error() == Some(18) {
        "cross-device move is not supported".to_string()
      } else {
        format!("rename failed ({:?})", e.kind())
      };
      exec_failed("move", format!("{hint}: {source} -> {destination}"))
    })?;
    tracing::info!(source, destination, overwrite, "move tool: target moved");
    Ok(ToolExecutionResult {
      content: vec![ToolOutput::Text(TextContent {
        content: format!("Moved {source} to {destination}"),
        signature: None,
      })],
      ..Default::default()
    })
  }
}

/// 工厂函数。
pub fn create_move_tool(root: &FsRoot) -> Arc<dyn AgentTool> {
  Arc::new(MoveTool::new(root.clone()))
}

#[cfg(test)]
mod tests {
  use std::sync::Arc;

  use serde_json::json;

  use super::*;
  use crate::test_support::TempRoot;
  use ra_tools::error::{EXEC_FAILED, PLUGIN_FORBIDDEN};

  fn move_tool(tag: &str) -> (TempRoot, Arc<dyn AgentTool>) {
    let tmp = TempRoot::new(tag);
    let root = FsRoot::new(tmp.path()).expect("temp sandbox root exists");
    (tmp, create_move_tool(&root))
  }

  fn first_text(result: &ToolExecutionResult) -> &str {
    match &result.content[0] {
      ToolOutput::Text(t) => &t.content,
      ToolOutput::Image(_) => panic!("expected text output"),
    }
  }

  #[tokio::test]
  async fn renames_file() {
    let (tmp, tool) = move_tool("move-rename");
    std::fs::write(tmp.path().join("a.txt"), "x").expect("seed file");
    let result = tool
      .execute(
        "call-1",
        json!({ "source": "a.txt", "destination": "b.txt" }),
        &ToolContext::detached(),
      )
      .await
      .expect("rename should succeed");
    assert_eq!(first_text(&result), "Moved a.txt to b.txt");
    assert!(!tmp.path().join("a.txt").exists());
    assert_eq!(
      std::fs::read_to_string(tmp.path().join("b.txt")).expect("moved"),
      "x"
    );
  }

  #[tokio::test]
  async fn moves_directory() {
    let (tmp, tool) = move_tool("move-dir");
    std::fs::create_dir(tmp.path().join("src")).expect("seed dir");
    std::fs::write(tmp.path().join("src/f"), "x").expect("seed file");
    tool
      .execute(
        "call-1",
        json!({ "source": "src", "destination": "dst" }),
        &ToolContext::detached(),
      )
      .await
      .expect("directory move should succeed");
    assert!(!tmp.path().join("src").exists());
    assert_eq!(
      std::fs::read_to_string(tmp.path().join("dst/f")).expect("moved"),
      "x"
    );
  }

  #[tokio::test]
  async fn destination_exists_requires_overwrite() {
    let (tmp, tool) = move_tool("move-overwrite");
    std::fs::write(tmp.path().join("a"), "new").expect("seed");
    std::fs::write(tmp.path().join("b"), "old").expect("seed");
    let err = tool
      .execute(
        "call-1",
        json!({ "source": "a", "destination": "b" }),
        &ToolContext::detached(),
      )
      .await
      .unwrap_err();
    assert_eq!(err.code(), EXEC_FAILED);
    assert_eq!(
      std::fs::read_to_string(tmp.path().join("b")).expect("unchanged"),
      "old"
    );

    tool
      .execute(
        "call-1",
        json!({ "source": "a", "destination": "b", "overwrite": true }),
        &ToolContext::detached(),
      )
      .await
      .expect("overwrite should succeed");
    assert_eq!(
      std::fs::read_to_string(tmp.path().join("b")).expect("overwritten"),
      "new"
    );
  }

  #[tokio::test]
  async fn rejects_self_nesting_and_root() {
    let (tmp, tool) = move_tool("move-guard");
    std::fs::create_dir(tmp.path().join("d")).expect("seed dir");
    let err = tool
      .execute(
        "call-1",
        json!({ "source": "d", "destination": "d/inner" }),
        &ToolContext::detached(),
      )
      .await
      .unwrap_err();
    assert_eq!(err.code(), "path.invalid");
    assert!(tmp.path().join("d").is_dir());

    let err = tool
      .execute(
        "call-1",
        json!({ "source": "d", "destination": "." }),
        &ToolContext::detached(),
      )
      .await
      .unwrap_err();
    assert_eq!(err.code(), "tool.invalid_arguments");
  }

  #[tokio::test]
  async fn rejects_read_only_domain() {
    let (tmp, _tool) = move_tool("move-ro");
    let root = FsRoot::new(tmp.path()).expect("root");
    let mut mounted = root.clone();
    let read_only =
      FsRoot::named("data", tmp.path(), true).expect("named root");
    mounted.add_named_root("data", read_only);
    let ro_tool = create_move_tool(&mounted);
    let err = ro_tool
      .execute(
        "call-1",
        json!({ "source": "data://a", "destination": "data://b" }),
        &ToolContext::detached(),
      )
      .await
      .unwrap_err();
    assert_eq!(err.code(), PLUGIN_FORBIDDEN);
  }

  // 场景：符号链接按链接自身移动，不跟随到目标。
  // 预期：链接被移动到新名字，目标文件留在原位且内容不变。
  #[cfg(unix)]
  #[tokio::test]
  async fn moves_symlink_itself_not_target() {
    let (tmp, tool) = move_tool("move-symlink");
    std::fs::write(tmp.path().join("target.txt"), "keep").expect("seed target");
    std::os::unix::fs::symlink("target.txt", tmp.path().join("link"))
      .expect("seed symlink");
    tool
      .execute(
        "call-1",
        json!({ "source": "link", "destination": "moved-link" }),
        &ToolContext::detached(),
      )
      .await
      .expect("symlink move should succeed");
    assert!(!tmp.path().join("link").exists(), "原链接应已移走");
    assert!(tmp.path().join("moved-link").exists(), "新链接应存在");
    assert!(tmp.path().join("target.txt").exists(), "目标文件不应受影响");
    assert_eq!(
      std::fs::read_to_string(tmp.path().join("target.txt")).expect("read"),
      "keep",
      "目标内容不应被改动"
    );
  }
}
