use super::*;

/// 读取全局域 auth.toml。
///
/// 文件不存在 → 空集（正常）；损坏 → warning + 空集（不致命）；
/// Unix 权限非 0600 → warning 但继续读取（日志不打印完整路径，
/// 避免暴露用户名。
pub(crate) fn load_auth_config(
  root: Option<&Path>,
  warnings: &mut Vec<String>,
) -> AuthConfig {
  let Some(root) = root else {
    return AuthConfig::empty();
  };
  let path = root.join("auth.toml");

  #[cfg(unix)]
  {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(meta) = std::fs::metadata(&path) {
      let mode = meta.permissions().mode() & 0o777;
      if mode != 0o600 {
        warnings.push(format!(
          "auth.toml should be 0600 (current {:o}); continuing to read",
          mode
        ));
      }
    }
  }
  #[cfg(not(unix))]
  let _ = &path;

  match AuthConfig::load(&path) {
    Ok(cfg) => cfg,
    Err(e) => {
      warnings.push(format!(
        "auth.toml load failed: {e}; global providers will not be supplemented"
      ));
      AuthConfig::empty()
    }
  }
}
