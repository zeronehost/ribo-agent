use std::{path::Path, sync::Arc};

use ra_core::{
  error::RiboResult,
  message::{Schema, TextContent, ToolSchema},
  path::path_invalid,
};

use crate::{
  context::ToolContext,
  error::{exec_failed, invalid_arguments},
  traits::AgentTool,
  types::{ToolExecutionResult, ToolOutput},
};

use super::{FsRoot, check_cancel};

/// copy 递归深度上限（与 grep 目录递归同口径）。
const MAX_COPY_DEPTH: usize = 10;
/// copy 单次调用的条目上限（文件 + 目录，防超大目录打爆输出与时长）。
const MAX_COPY_ENTRIES: usize = 500;

/// copy 工具：在同一沙箱根内复制文件或目录树。
pub struct CopyTool {
  /// 构造期固化的工具声明。
  schema: ToolSchema,
  /// 沙箱根。
  root: FsRoot,
}

impl CopyTool {
  /// 构造并固化 schema 与沙箱根。
  pub(super) fn new(root: FsRoot) -> Self {
    Self {
      schema: ToolSchema {
        name: "copy".to_string(),
        description: "Copy a file or directory tree within the workspace. \
 Destination must not exist unless overwrite=true for files. \
 Symbolic links are not followed. Cross-domain copies are rejected."
          .to_string(),
        input_schema: Schema(serde_json::json!({
          "type": "object",
          "properties": {
            "source": { "type": "string", "description": "Source path" },
            "destination": { "type": "string", "description": "Destination path" },
            "overwrite": { "type": "boolean", "description": "Overwrite existing destination file (default false)" }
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

/// 递归复制目录树；符号链接不跟随（按链接本身复制为普通项时跳过并报错）。
async fn copy_dir(
  from: &Path,
  to: &Path,
  depth: usize,
  entries: &mut usize,
  ctx: &ToolContext,
) -> RiboResult<()> {
  if depth > MAX_COPY_DEPTH {
    return Err(exec_failed(
      "copy",
      format!("directory depth exceeds {MAX_COPY_DEPTH}"),
    ));
  }
  tokio::fs::create_dir(to).await.map_err(|e| {
    exec_failed(
      "copy",
      format!("create_dir failed ({:?}): {}", e.kind(), to.display()),
    )
  })?;
  let mut reader = tokio::fs::read_dir(from).await.map_err(|e| {
    exec_failed(
      "copy",
      format!("read_dir failed ({:?}): {}", e.kind(), from.display()),
    )
  })?;
  while let Some(entry) = reader.next_entry().await.map_err(|e| {
    exec_failed(
      "copy",
      format!("read_dir entry failed ({:?}): {}", e.kind(), from.display()),
    )
  })? {
    *entries += 1;
    if *entries > MAX_COPY_ENTRIES {
      return Err(exec_failed(
        "copy",
        format!("too many entries (limit {MAX_COPY_ENTRIES})"),
      ));
    }
    let name = entry.file_name();
    let src = entry.path();
    let dst = to.join(&name);
    let meta = entry.metadata().await.map_err(|e| {
      exec_failed(
        "copy",
        format!("metadata failed ({:?}): {}", e.kind(), src.display()),
      )
    })?;
    if meta.file_type().is_symlink() {
      // 不跟随符号链接：复制语义下跟随会把沙箱外内容带入。
      return Err(exec_failed(
        "copy",
        format!("symbolic link not supported: {}", name.to_string_lossy()),
      ));
    }
    check_cancel(ctx, "copy")?;
    if meta.is_dir() {
      Box::pin(copy_dir(&src, &dst, depth + 1, entries, ctx)).await?;
    } else {
      tokio::fs::copy(&src, &dst).await.map_err(|e| {
        exec_failed(
          "copy",
          format!("copy failed ({:?}): {}", e.kind(), src.display()),
        )
      })?;
    }
  }
  Ok(())
}

#[async_trait::async_trait]
impl AgentTool for CopyTool {
  fn schema(&self) -> &ToolSchema {
    &self.schema
  }

  fn label(&self) -> &str {
    "Copy"
  }

  async fn execute(
    &self,
    _tool_call_id: &str,
    args: serde_json::Value,
    ctx: &ToolContext,
  ) -> RiboResult<ToolExecutionResult> {
    let source = args["source"].as_str().ok_or_else(|| {
      invalid_arguments("copy", "field 'source' must be a string")
    })?;
    let destination = args["destination"].as_str().ok_or_else(|| {
      invalid_arguments("copy", "field 'destination' must be a string")
    })?;
    let overwrite = args["overwrite"].as_bool().unwrap_or(false);
    let from = self.root.resolve_for_write(source, "copy")?;
    let to = self.root.resolve_for_write(destination, "copy")?;
    if self.root.is_root_target(&from) || self.root.is_root_target(&to) {
      return Err(invalid_arguments(
        "copy",
        "workspace root and mount roots cannot be copied",
      ));
    }
    // 禁止目标落入源子树（目录自嵌套会无限复制）
    if to.starts_with(&from) {
      return Err(path_invalid(
        "destination must not be source or inside source directory",
        "fs.copy.self_nesting",
      ));
    }
    check_cancel(ctx, "copy")?;
    let meta = tokio::fs::symlink_metadata(&from).await.map_err(|e| {
      let reason = if e.kind() == std::io::ErrorKind::NotFound {
        format!("source not found: {source}")
      } else {
        format!("source stat failed ({:?}): {source}", e.kind())
      };
      exec_failed("copy", reason)
    })?;
    if meta.is_dir() && overwrite {
      return Err(invalid_arguments(
        "copy",
        "overwrite is only supported for file sources",
      ));
    }
    match tokio::fs::symlink_metadata(&to).await {
      Ok(_) if !overwrite => {
        return Err(exec_failed(
          "copy",
          format!("destination already exists: {destination}"),
        ));
      }
      Ok(existing) if existing.is_dir() => {
        return Err(exec_failed(
          "copy",
          format!("cannot overwrite a directory: {destination}"),
        ));
      }
      _ => {}
    }
    if let Some(parent) = to.parent()
      && !parent.exists()
    {
      return Err(exec_failed(
        "copy",
        format!("destination parent does not exist: {destination}"),
      ));
    }
    let mut entries = 0usize;
    if meta.is_dir() {
      copy_dir(&from, &to, 0, &mut entries, ctx).await?;
    } else {
      tokio::fs::copy(&from, &to).await.map_err(|e| {
        exec_failed("copy", format!("copy failed ({:?}): {source}", e.kind()))
      })?;
    }
    tracing::info!(source, destination, entries, "copy tool: target copied");
    Ok(ToolExecutionResult {
      content: vec![ToolOutput::Text(TextContent {
        content: format!(
          "Copied {source} to {destination} ({entries} entries)"
        ),
        signature: None,
      })],
      ..Default::default()
    })
  }
}

/// 工厂函数。
pub fn create_copy_tool(root: &FsRoot) -> Arc<dyn AgentTool> {
  Arc::new(CopyTool::new(root.clone()))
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

  fn copy_tool(tag: &str) -> (TempRoot, Arc<dyn AgentTool>) {
    let tmp = TempRoot::new(tag);
    let root = FsRoot::new(tmp.path()).expect("temp sandbox root exists");
    (tmp, create_copy_tool(&root))
  }

  fn first_text(result: &ToolExecutionResult) -> &str {
    match &result.content[0] {
      ToolOutput::Text(t) => &t.content,
      ToolOutput::Image(_) => panic!("expected text output"),
    }
  }

  #[tokio::test]
  async fn copies_file() {
    let (tmp, tool) = copy_tool("copy-file");
    std::fs::write(tmp.path().join("a"), "hello").expect("seed file");
    let result = tool
      .execute(
        "call-1",
        json!({ "source": "a", "destination": "b" }),
        &ToolContext::detached(),
      )
      .await
      .expect("file copy should succeed");
    assert_eq!(first_text(&result), "Copied a to b (0 entries)");
    assert_eq!(
      std::fs::read_to_string(tmp.path().join("b")).expect("copied"),
      "hello"
    );
    assert!(tmp.path().join("a").exists(), "source must remain");
  }

  #[tokio::test]
  async fn copies_directory_tree() {
    let (tmp, tool) = copy_tool("copy-dir");
    std::fs::create_dir_all(tmp.path().join("src/sub")).expect("seed dirs");
    std::fs::write(tmp.path().join("src/f"), "x").expect("seed file");
    std::fs::write(tmp.path().join("src/sub/g"), "y").expect("seed file");
    let result = tool
      .execute(
        "call-1",
        json!({ "source": "src", "destination": "dst" }),
        &ToolContext::detached(),
      )
      .await
      .expect("directory copy should succeed");
    assert!(first_text(&result).starts_with("Copied src to dst (3 entries)"));
    assert_eq!(
      std::fs::read_to_string(tmp.path().join("dst/sub/g")).expect("copied"),
      "y"
    );
  }

  #[tokio::test]
  async fn destination_exists_requires_overwrite() {
    let (tmp, tool) = copy_tool("copy-overwrite");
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
    let (tmp, tool) = copy_tool("copy-guard");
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
    let (tmp, _tool) = copy_tool("copy-ro");
    let root = FsRoot::new(tmp.path()).expect("root");
    let mut mounted = root.clone();
    let read_only =
      FsRoot::named("data", tmp.path(), true).expect("named root");
    mounted.add_named_root("data", read_only);
    let ro_tool = create_copy_tool(&mounted);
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
}
