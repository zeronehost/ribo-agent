//! 内置插件测试共用的唯一临时沙箱目录（仅测试构建参与编译）。

use std::{
  path::{Path, PathBuf},
  time::{SystemTime, UNIX_EPOCH},
};

/// 唯一临时沙箱目录（系统临时目录下的子目录），Drop 时递归删除。
pub(crate) struct TempRoot(PathBuf);

impl TempRoot {
  /// 以 `tag` 参与命名创建唯一沙箱目录并返回句柄。
  pub(crate) fn new(tag: &str) -> Self {
    let nanos = SystemTime::now()
      .duration_since(UNIX_EPOCH)
      .expect("system clock before unix epoch")
      .as_nanos();
    let dir = std::env::temp_dir().join(format!(
      "ra-builtin-plugins-{tag}-{}-{nanos}",
      std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("create temp sandbox root");
    Self(dir)
  }

  /// 沙箱根目录路径。
  pub(crate) fn path(&self) -> &Path {
    &self.0
  }
}

impl Drop for TempRoot {
  fn drop(&mut self) {
    // 清理失败不 panic：不影响测试结论（Windows 偶发句柄延迟释放）
    let _ = std::fs::remove_dir_all(&self.0);
  }
}
