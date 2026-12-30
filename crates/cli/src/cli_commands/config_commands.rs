use super::*;

/// grants 子命令：工具授权管理（临时 / 限时授权的 CLI 入口）。
pub(crate) fn execute_grants(
  action: &GrantsAction,
  global_dir: Option<&Path>,
  config_path: Option<&Path>,
) -> RiboResult<String> {
  let root = resolve_or_create_global_root(global_dir, config_path)?;
  let path = root.join(GRANTS_FILE_NAME);
  match action {
    GrantsAction::Add {
      tool,
      scope,
      ttl_secs,
      session,
      note,
    } => {
      // scope 校验：oneshot / ttl / session 三种
      let scope = match scope.as_deref().unwrap_or("oneshot") {
        "oneshot" => GrantScope::Oneshot,
        "ttl" => GrantScope::Ttl,
        "session" => GrantScope::Session,
        other => {
          return Err(cmd_error(
            "grants_invalid_scope",
            format!("未知 scope `{other}`；可选值：oneshot | ttl | session"),
          ));
        }
      };
      if scope == GrantScope::Ttl && ttl_secs.is_none() {
        return Err(cmd_error(
          "grants_ttl_requires_secs",
          "--scope ttl 需要 --ttl-secs N",
        ));
      }
      if scope == GrantScope::Session && session.is_none() {
        return Err(cmd_error(
          "grants_session_requires_key",
          "--scope session 需要 --session <key>（会话键必填）",
        ));
      }
      if scope == GrantScope::Oneshot && ttl_secs.is_some() {
        return Err(cmd_error(
          "grants_oneshot_rejects_ttl",
          "--ttl-secs 仅在 --scope ttl 时有效",
        ));
      }
      if scope == GrantScope::Oneshot && session.is_some() {
        return Err(cmd_error(
          "grants_oneshot_rejects_session",
          "--session 仅在 --scope ttl 时有效（会话限定维度）",
        ));
      }
      let mut grants = Grants::load(&path)?;
      let input = GrantInput {
        tool: tool.clone(),
        scope,
        expires_at: ttl_secs
          .map(|secs| jiff::Timestamp::now().as_second() + secs as i64),
        session_key: session.clone(),
        note: note.clone(),
      };
      let added = grants.add(input);
      grants.save(&path)?;
      let scope_text = match added.scope {
        GrantScope::Oneshot => "oneshot".to_string(),
        GrantScope::Ttl => format!(
          "ttl（至 {}）",
          jiff::Timestamp::from_second(added.expires_at.unwrap_or_default())
            .map(|t| t.to_string())
            .unwrap_or_else(|_| "invalid".into())
        ),
        GrantScope::Session => "session（会话关闭即失效）".to_string(),
      };
      audit_global_action(&root, |logger| {
        let mut record =
          AuditRecord::now(AuditKind::GrantChange, &added.tool, "add");
        record.reason = note.clone();
        record.args_digest =
          Some(serde_json::json!({ "id": added.id, "scope": scope_text }));
        logger.log(record);
      });
      Ok(format!(
        "已添加授权 {}：{} {}{}",
        added.id,
        added.tool,
        scope_text,
        added
          .session_key
          .as_ref()
          .map(|s| format!("，限定会话 {s}"))
          .unwrap_or_default()
      ))
    }
    GrantsAction::List => {
      let grants = Grants::load(&path)?;
      let list = grants.list();
      if list.is_empty() {
        return Ok(format!("无授权记录（{}）", path.display()));
      }
      let mut out = String::from("工具授权：\n");
      for grant in list {
        let scope_text = match grant.scope {
          GrantScope::Oneshot => "oneshot".to_string(),
          GrantScope::Session => {
            "session（进程内生成，重启即失效）".to_string()
          }
          GrantScope::Ttl => {
            let expired = grant
              .expires_at
              .is_some_and(|e| e <= jiff::Timestamp::now().as_second());
            format!("ttl{}", if expired { "（已过期）" } else { "" })
          }
        };
        out.push_str(&format!(
          "  - {} {} {}{}{}\n",
          grant.id,
          grant.tool,
          scope_text,
          grant
            .session_key
            .as_ref()
            .map(|s| format!(" @ {s}"))
            .unwrap_or_default(),
          grant
            .note
            .as_ref()
            .map(|n| format!("（{n}）"))
            .unwrap_or_default()
        ));
      }
      Ok(out)
    }
    GrantsAction::Revoke { id } => {
      let mut grants = Grants::load(&path)?;
      let ok = grants.revoke(id);
      if ok {
        grants.save(&path)?;
        audit_global_action(&root, |logger| {
          logger.log(AuditRecord::now(
            AuditKind::GrantChange,
            id.clone(),
            "revoke",
          ));
        });
        Ok(format!("已撤销授权 `{id}`"))
      } else {
        Ok(format!("授权 `{id}` 不存在，无需撤销"))
      }
    }
  }
}

/// config 子命令：来源标记 / 冲突解释。
pub(crate) fn execute_config(
  show_origin: bool,
  config_path: Option<&Path>,
  cli_root: Option<&Path>,
  global_dir: Option<&Path>,
) -> RiboResult<String> {
  if !show_origin {
    return Err(cmd_error(
      "config_arg_missing",
      "config requires --show-origin or --explain",
    ));
  }
  let outcome =
    LoadOutcome::load_with_global(config_path, cli_root, global_dir);
  let mut out = String::from("配置来源（未列出的字段为 default）：\n");
  for (field, origin) in outcome.origins.iter() {
    let label = match origin {
      ConfigOrigin::Default => "default",
      ConfigOrigin::Global => "global",
      ConfigOrigin::Project => "project",
      ConfigOrigin::Cli => "cli",
    };
    out.push_str(&format!("  {field} = {label}\n"));
  }
  Ok(out)
}

/// plugins 子命令：两栏列出条目与域。
pub(crate) fn execute_plugins(
  action: &PluginsAction,
  config_path: Option<&Path>,
  cli_root: Option<&Path>,
  global_dir: Option<&Path>,
) -> RiboResult<String> {
  match action {
    PluginsAction::List => {
      let outcome =
        LoadOutcome::load_with_global(config_path, cli_root, global_dir);
      let mut out = String::from("Plugin Entries:\n");
      for entry in &outcome.plugins.entries {
        out.push_str(&format!("  - {}  [project]\n", entry.path.display()));
      }
      if let Ok(mounts) = crate::config::assemble::validate_fs_mounts(&outcome)
        && !mounts.is_empty()
      {
        out.push_str("\nRead-only mounts:\n");
        for (name, root) in &mounts {
          out.push_str(&format!("  - {:<16} {}\n", name, root.display()));
        }
      }
      Ok(out)
    }
  }
}

/// 自检条目的状态标记。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CheckStatus {
  Ok,
  Warn,
  Fail,
  Skip,
}

impl CheckStatus {
  pub(crate) fn label(self) -> &'static str {
    match self {
      Self::Ok => "OK",
      Self::Warn => "WARN",
      Self::Fail => "FAIL",
      Self::Skip => "SKIP",
    }
  }
}

/// 自检报告：四段输出 + 状态计数。
#[derive(Debug, Default)]
pub(crate) struct DoctorReport {
  pub(crate) config: Vec<String>,
  pub(crate) credentials: Vec<String>,
  pub(crate) workspace: Vec<String>,
  pub(crate) audit: Vec<String>,
  pub(crate) ok: usize,
  pub(crate) warn: usize,
  pub(crate) fail: usize,
}

impl DoctorReport {
  pub(crate) fn add(
    &mut self,
    section: DoctorSection,
    status: CheckStatus,
    text: String,
  ) {
    match status {
      CheckStatus::Ok => self.ok += 1,
      CheckStatus::Warn => self.warn += 1,
      CheckStatus::Fail => self.fail += 1,
      // SKIP 项只展示，不计入通过 / 告警 / 失败汇总。
      CheckStatus::Skip => {}
    }
    let line = format!("  [{}] {text}", status.label());
    match section {
      DoctorSection::Config => self.config.push(line),
      DoctorSection::Credentials => self.credentials.push(line),
      DoctorSection::Workspace => self.workspace.push(line),
      DoctorSection::Audit => self.audit.push(line),
    }
  }

  pub(crate) fn render(&self) -> String {
    let mut out = String::from("配置\n");
    out.push_str(&self.config.join("\n"));
    out.push_str("\n\n凭证\n");
    out.push_str(&self.credentials.join("\n"));
    out.push_str("\n\n工作区\n");
    out.push_str(&self.workspace.join("\n"));
    out.push_str("\n\n审计\n");
    out.push_str(&self.audit.join("\n"));
    out.push_str(&format!(
      "\n\n{} 项通过 / {} 项告警 / {} 项失败",
      self.ok, self.warn, self.fail
    ));
    out
  }
}

/// `ribo replay` 的解析结果与配置定位。
///
/// 参数打包避免函数签名超长；三个路径原样透传
/// `LoadOutcome::load_with_global`。
pub(crate) struct ReplayArgs {
  pub(crate) session: String,
  pub(crate) run: Option<String>,
  pub(crate) leaf: Option<String>,
  pub(crate) json: bool,
  pub(crate) show_compaction: bool,
  pub(crate) no_pause: bool,
  pub(crate) config_path: Option<PathBuf>,
  pub(crate) cli_root: Option<PathBuf>,
  pub(crate) global_dir: Option<PathBuf>,
}
