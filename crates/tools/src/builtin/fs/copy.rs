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

/// 复制失败后的回滚：把目标恢复到操作前状态（成功路径不调用）。
///
/// - 有备份（文件源 + `overwrite = true`）：恢复原文件内容，删备份；
/// - 目录源（目标为本次新建）：整体删除目标子树——子树全部为本次
///   复制产出的普通文件 / 目录（`copy_dir` 拒绝符号链接），删除不
///   跟随链接，不会波及源侧内容；
/// - 文件源本次新建：删除目标文件。
///
/// 目标本就未创建（`NotFound`）视为已回滚，不算错误。
async fn rollback_copy(
  to: &Path,
  backup: Option<&Path>,
  was_dir: bool,
) -> std::io::Result<()> {
  if let Some(backup_path) = backup {
    tokio::fs::copy(backup_path, to).await?;
    tokio::fs::remove_file(backup_path).await?;
    return Ok(());
  }
  match tokio::fs::symlink_metadata(to).await {
    Ok(meta) if meta.is_dir() && was_dir => tokio::fs::remove_dir_all(to).await,
    Ok(_) => tokio::fs::remove_file(to).await,
    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
    Err(e) => Err(e),
  }
}

/// 复制阶段的统一回滚出口包装：成功清理备份，失败（含取消）恢复
/// 目标到操作前状态。回滚 / 清理失败只记 warn，不改变主错误。
async fn copy_with_rollback(
  copy: impl std::future::Future<Output = RiboResult<()>>,
  to: &Path,
  backup: Option<&Path>,
  was_dir: bool,
) -> RiboResult<()> {
  match copy.await {
    Ok(()) => {
      // 成功提交：清理临时备份（失败不影响主结果）
      if let Some(backup_path) = backup
        && let Err(e) = tokio::fs::remove_file(backup_path).await
      {
        tracing::warn!(
          error = %e,
          backup = %backup_path.display(),
          "copy backup cleanup failed"
        );
      }
      Ok(())
    }
    Err(err) => {
      if let Err(rb_err) = rollback_copy(to, backup, was_dir).await {
        tracing::warn!(
          error = %rb_err,
          target = %to.display(),
          "copy rollback failed; partial state may remain"
        );
      }
      Err(err)
    }
  }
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
    let from = self.root.resolve_source_no_follow(source, "copy")?;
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
    if meta.file_type().is_symlink() {
      return Err(exec_failed(
        "copy",
        format!("symbolic link source not supported: {source}"),
      ));
    }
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
    // ===== 复制阶段（统一回滚出口）=====
    // overwrite=true 时目标为已存在文件：先备份原内容到同目录临时
    // 文件（随机后缀防冲突），失败恢复、成功清理；overwrite=false
    // 目标为本次新建，失败整体删除。取消与错误走同一出口，不留半成品。
    let backup = if overwrite {
      let name = to
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
      let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
      let backup_path = to
        .parent()
        .unwrap_or(Path::new("."))
        .join(format!("{name}.ribo-copy-backup-{nanos}"));
      let backup_result = tokio::fs::copy(&to, &backup_path).await;
      match backup_result {
        Ok(_) => Some(backup_path),
        Err(e) => {
          // 备份失败即中止：目标尚未被修改，清理可能的半份备份
          let _ = tokio::fs::remove_file(&backup_path).await;
          return Err(exec_failed(
            "copy",
            format!(
              "backup before overwrite failed ({:?}): {destination}",
              e.kind()
            ),
          ));
        }
      }
    } else {
      None
    };
    let mut entries = 0usize;
    // 两分支 Future 类型不同，统一装箱为 trait object 供回滚出口消费
    let copy_result: std::pin::Pin<
      Box<dyn std::future::Future<Output = RiboResult<()>> + Send + '_>,
    > = if meta.is_dir() {
      Box::pin(copy_dir(&from, &to, 0, &mut entries, ctx))
    } else {
      Box::pin(async {
        tokio::fs::copy(&from, &to).await.map(|_| ()).map_err(|e| {
          exec_failed("copy", format!("copy failed ({:?}): {source}", e.kind()))
        })
      })
    };
    copy_with_rollback(copy_result, &to, backup.as_deref(), meta.is_dir())
      .await?;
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

  // 场景：目录源超过条目上限，复制中途报错。
  // 预期：目标目录被回滚删除，不留半成品；源目录原样保留。
  #[tokio::test]
  async fn copy_partial_failure_leaves_no_target() {
    let (tmp, tool) = copy_tool("copy-partial");
    // 构造 501 个条目（超过 MAX_COPY_ENTRIES = 500）
    let src = tmp.path().join("big-src");
    std::fs::create_dir_all(&src).expect("seed src dir");
    for i in 0..501 {
      std::fs::write(src.join(format!("f{i}")), "x").expect("seed file");
    }
    let err = tool
      .execute(
        "call-1",
        json!({ "source": "big-src", "destination": "big-dst" }),
        &ToolContext::detached(),
      )
      .await
      .unwrap_err();
    assert_eq!(err.code(), EXEC_FAILED);
    assert!(
      !tmp.path().join("big-dst").exists(),
      "失败后目标目录不应残留半成品"
    );
    assert!(src.exists(), "源目录必须原样保留");
  }

  // 场景：目录树中途遇到符号链接报错（部分条目已复制）。
  // 预期：同一回滚出口生效，目标目录整体不存在。
  // 注：copy_dir 对每个条目先查取消再复制，取消与错误走同一出口，
  // 本测试以确定性错误路径覆盖该出口（预取消路径另行覆盖）。
  #[cfg(unix)]
  #[tokio::test]
  async fn copy_symlink_failure_rolls_back_partial() {
    let (tmp, tool) = copy_tool("copy-symlink");
    let src = tmp.path().join("src");
    std::fs::create_dir_all(&src).expect("seed src dir");
    std::fs::write(src.join("a"), "x").expect("seed file");
    std::os::unix::fs::symlink("/nonexistent", src.join("link"))
      .expect("seed symlink");
    let err = tool
      .execute(
        "call-1",
        json!({ "source": "src", "destination": "dst" }),
        &ToolContext::detached(),
      )
      .await
      .unwrap_err();
    assert_eq!(err.code(), EXEC_FAILED);
    assert!(!tmp.path().join("dst").exists());
    assert!(src.join("a").exists(), "源侧内容不受回滚影响");
  }

  // 场景：取消信号已置位（递归前置检查命中），目标不应被创建。
  #[tokio::test]
  async fn copy_cancel_precheck_creates_nothing() {
    let (tmp, tool) = copy_tool("copy-cancel");
    let src = tmp.path().join("src");
    std::fs::create_dir_all(&src).expect("seed src dir");
    std::fs::write(src.join("a"), "x").expect("seed file");
    let token = tokio_util::sync::CancellationToken::new();
    token.cancel();
    let ctx = ToolContext::new(token, Arc::new(|_| {}));
    let err = tool
      .execute(
        "call-1",
        json!({ "source": "src", "destination": "dst" }),
        &ctx,
      )
      .await
      .unwrap_err();
    assert_eq!(err.code(), "tool.cancelled");
    assert!(!tmp.path().join("dst").exists(), "取消后目标不应存在");
  }

  // 场景：覆盖失败恢复原目标内容。
  // 构造：源文件存在但读失败——备份已建立，复制阶段失败后恢复原目标。
  // 平台分支：Unix 用 000 权限使读取报 PermissionDenied（要求非 root 运行）；
  // Windows 用共享模式独占打开源文件使 CopyFileExW 报共享冲突。
  #[cfg(unix)]
  #[tokio::test]
  async fn copy_overwrite_failure_restores_original() {
    use std::os::unix::fs::PermissionsExt;
    let (tmp, tool) = copy_tool("copy-restore");
    let source = tmp.path().join("a");
    std::fs::write(&source, "new").expect("seed source");
    std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o000))
      .expect("chmod source");
    assert!(
      std::fs::File::open(&source).is_err(),
      "测试要求以非 root 用户运行，使 000 权限源文件不可读"
    );
    std::fs::write(tmp.path().join("b"), "old").expect("seed target");
    let err = tool
      .execute(
        "call-1",
        json!({
          "source": "a",
          "destination": "b",
          "overwrite": true
        }),
        &ToolContext::detached(),
      )
      .await
      .unwrap_err();
    assert_eq!(err.code(), EXEC_FAILED);
    assert_eq!(
      std::fs::read_to_string(tmp.path().join("b")).expect("restored"),
      "old",
      "覆盖失败后原目标内容应恢复"
    );
    // 临时备份与目标同目录：失败恢复后必须清理，不留扫描残留
    let leftovers: Vec<String> = std::fs::read_dir(tmp.path())
      .expect("read sandbox")
      .filter_map(|e| e.ok())
      .filter(|e| e.file_name().to_string_lossy().contains("ribo-copy-backup"))
      .map(|e| e.file_name().to_string_lossy().to_string())
      .collect();
    assert!(leftovers.is_empty(), "备份应清理干净: {leftovers:?}");
  }

  // 场景：源为符号链接（copy 不跟随符号链接）——断链或指向沙箱内文件都拒绝；
  // 父目录中的外指符号链接仍由沙箱路径校验拦下。
  // 预期：符号链接源返回 tool.exec_failed，越界父目录返回
  // tool.invalid_arguments，目标文件保持原样。
  #[cfg(unix)]
  #[tokio::test]
  async fn copy_symlink_source_is_rejected() {
    let (tmp, tool) = copy_tool("copy-symlink-source");
    std::fs::write(tmp.path().join("target"), "secret").expect("seed target");
    std::os::unix::fs::symlink("target", tmp.path().join("link"))
      .expect("seed symlink");
    std::os::unix::fs::symlink(
      "/nonexistent-target",
      tmp.path().join("broken"),
    )
    .expect("seed broken symlink");
    std::os::unix::fs::symlink("/tmp", tmp.path().join("outside"))
      .expect("seed outside symlink");
    std::fs::write(tmp.path().join("dst"), "old").expect("seed target file");
    for source in ["link", "broken"] {
      let err = tool
        .execute(
          "call-1",
          json!({ "source": source, "destination": "dst", "overwrite": true }),
          &ToolContext::detached(),
        )
        .await
        .unwrap_err();
      assert_eq!(err.code(), EXEC_FAILED, "符号链接源 {source} 应被拒绝");
    }
    let err = tool
      .execute(
        "call-1",
        json!({
          "source": "outside/any-file",
          "destination": "dst",
          "overwrite": true
        }),
        &ToolContext::detached(),
      )
      .await
      .unwrap_err();
    assert_eq!(err.code(), "tool.invalid_arguments");
    assert_eq!(
      std::fs::read_to_string(tmp.path().join("dst")).expect("kept"),
      "old",
      "被拒绝的复制不应改动目标"
    );
  }

  // 场景：目录源 + overwrite=true——目录源不支持覆盖（现有约束），
  // 前置拒绝且不产生任何副作用。
  #[tokio::test]
  async fn copy_dir_overwrite_is_rejected() {
    let (tmp, tool) = copy_tool("copy-dir-ow");
    std::fs::create_dir_all(tmp.path().join("src/sub")).expect("seed");
    std::fs::write(tmp.path().join("existing"), "keep").expect("seed");
    let err = tool
      .execute(
        "call-1",
        json!({
          "source": "src",
          "destination": "existing",
          "overwrite": true
        }),
        &ToolContext::detached(),
      )
      .await
      .unwrap_err();
    assert_eq!(err.code(), "tool.invalid_arguments");
    assert_eq!(
      std::fs::read_to_string(tmp.path().join("existing")).expect("kept"),
      "keep"
    );
  }

  // 场景：覆盖成功后临时备份清理干净（备份与目标同目录，不能被
  // 后续目录扫描扫到）。
  #[tokio::test]
  async fn copy_overwrite_success_cleans_backup() {
    let (tmp, tool) = copy_tool("copy-ow-clean");
    std::fs::write(tmp.path().join("a"), "new").expect("seed");
    std::fs::write(tmp.path().join("b"), "old").expect("seed");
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
    let leftovers: Vec<String> = std::fs::read_dir(tmp.path())
      .expect("read sandbox")
      .filter_map(|e| e.ok())
      .filter(|e| e.file_name().to_string_lossy().contains("ribo-copy-backup"))
      .map(|e| e.file_name().to_string_lossy().to_string())
      .collect();
    assert!(leftovers.is_empty(), "备份应清理干净: {leftovers:?}");
  }

  // Windows 覆盖失败构造：零共享模式独占打开源文件持锁，
  // CopyFileExW 报共享冲突（备份已建立，失败后恢复）。
  #[cfg(windows)]
  #[tokio::test]
  async fn copy_overwrite_failure_restores_original() {
    use std::os::windows::fs::OpenOptionsExt;
    let (tmp, tool) = copy_tool("copy-restore");
    std::fs::write(tmp.path().join("a"), "new").expect("seed source");
    std::fs::write(tmp.path().join("b"), "old").expect("seed target");
    // 持锁句柄存活期间源文件不可读 → 复制阶段失败
    let _lock = std::fs::OpenOptions::new()
      .read(true)
      .share_mode(0)
      .open(tmp.path().join("a"))
      .expect("lock source");
    let err = tool
      .execute(
        "call-1",
        json!({
          "source": "a",
          "destination": "b",
          "overwrite": true
        }),
        &ToolContext::detached(),
      )
      .await
      .unwrap_err();
    assert_eq!(err.code(), EXEC_FAILED);
    assert_eq!(
      std::fs::read_to_string(tmp.path().join("b")).expect("restored"),
      "old",
      "覆盖失败后原目标内容应恢复"
    );
    let leftovers: Vec<String> = std::fs::read_dir(tmp.path())
      .expect("read sandbox")
      .filter_map(|e| e.ok())
      .filter(|e| e.file_name().to_string_lossy().contains("ribo-copy-backup"))
      .map(|e| e.file_name().to_string_lossy().to_string())
      .collect();
    assert!(leftovers.is_empty(), "备份应清理干净: {leftovers:?}");
  }
}
