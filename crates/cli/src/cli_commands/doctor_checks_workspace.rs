use super::*;

pub(crate) fn check_fs_mounts(
  report: &mut DoctorReport,
  outcome: &LoadOutcome,
) {
  match crate::config::assemble::validate_fs_mounts(outcome) {
    Ok(mounts) => report.add(
      DoctorSection::Workspace,
      CheckStatus::Ok,
      format!("fs 只读挂载：{} 个合法挂载", mounts.len()),
    ),
    Err(err) => report.add(
      DoctorSection::Workspace,
      CheckStatus::Fail,
      format!("fs 只读挂载：{}", err.message()),
    ),
  }
}

/// 静态检查 6：插件声明路径与代码信任。
pub(crate) fn check_plugins(report: &mut DoctorReport, outcome: &LoadOutcome) {
  if outcome.plugins.entries.is_empty() {
    report.add(
      DoctorSection::Workspace,
      CheckStatus::Ok,
      "插件：无显式声明".to_string(),
    );
    return;
  }
  let mut bad = Vec::new();
  for entry in &outcome.plugins.entries {
    let full = outcome.harness.root.join(&entry.path);
    if !full.is_file() {
      bad.push(relative_to_root(&full, &outcome.harness.root));
    }
  }
  if bad.is_empty() {
    report.add(
      DoctorSection::Workspace,
      CheckStatus::Ok,
      format!(
        "插件：{} 个声明的 wasm 文件存在",
        outcome.plugins.entries.len()
      ),
    );
  } else {
    report.add(
      DoctorSection::Workspace,
      CheckStatus::Fail,
      format!("插件：wasm 文件缺失 {}", bad.join(", ")),
    );
  }
  // 项目声明了插件但没有代码信任记录 → 装配期会跳过加载，给出修复建议。
  let has_trust = outcome
    .code_trust
    .as_ref()
    .is_some_and(|ctx| ctx.is_project_code_trusted(&outcome.harness.root));
  if !has_trust {
    report.add(
      DoctorSection::Workspace,
      CheckStatus::Warn,
      format!(
        "插件信任：项目未授予代码信任（ribo trust add {}）",
        relative_to_root(&outcome.harness.root, &outcome.harness.root)
      ),
    );
  }
}

/// 静态检查 7：技能目录存在性与 frontmatter 可解析性。
pub(crate) fn check_skills(report: &mut DoctorReport, outcome: &LoadOutcome) {
  let roots = crate::config::assemble::doctor_skill_roots(outcome);
  let (skills, diagnostics) = SkillsLoader::with_origins(roots).load();
  let mut listing_failed = 0usize;
  let mut bad_files = Vec::new();
  for diag in diagnostics {
    match diag.code {
      SkillDiagnosticCode::RootMissing | SkillDiagnosticCode::ListFailed => {
        listing_failed += 1
      }
      other => {
        let name = diag
          .location
          .as_deref()
          .map(|p| relative_to_root(p, &outcome.harness.root))
          .unwrap_or_else(|| "<root>".to_string());
        bad_files.push(format!("{name}({other:?})"));
      }
    }
  }
  if !bad_files.is_empty() {
    report.add(
      DoctorSection::Workspace,
      CheckStatus::Fail,
      format!(
        "技能内容：{} 个坏文件 {}",
        bad_files.len(),
        bad_files.join(", ")
      ),
    );
  } else {
    report.add(
      DoctorSection::Workspace,
      CheckStatus::Ok,
      format!("技能目录：{} 个技能解析通过", skills.len()),
    );
  }
  if listing_failed > 0 {
    report.add(
      DoctorSection::Workspace,
      CheckStatus::Warn,
      format!("技能目录：{listing_failed} 个扫描目录不存在或不可读"),
    );
  }
}

/// 静态检查 9：审计目录可用性。
///
/// 审计不可被日志配置关闭（无开关），doctor 只报告落点状态：
/// Global 域未启用 → SKIP（审计与授权均未启用）；目录可创建 →
/// OK（列出既有审计文件数与授权记录数）；创建失败 → FAIL。
/// 写失败计数是进程内状态，doctor 独立进程不可见，仅报告静态可用性。
pub(crate) fn check_audit(report: &mut DoctorReport, outcome: &LoadOutcome) {
  let Some(global_root) = outcome
    .code_trust
    .as_ref()
    .and_then(|ctx| ctx.global_root())
  else {
    report.add(
      DoctorSection::Audit,
      CheckStatus::Skip,
      "审计：未启用（无 Global 域，审计与授权随 Global 域生效）".to_string(),
    );
    return;
  };
  let audit_dir = global_root.join(crate::audit::AUDIT_DIR_NAME);
  match crate::audit::AuditLogger::open(&audit_dir) {
    Ok(logger) => {
      drop(logger);
      let files = std::fs::read_dir(&audit_dir)
        .map(|entries| {
          entries
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().starts_with("audit-"))
            .count()
        })
        .unwrap_or(0);
      let grants_file =
        global_root.join(crate::config::grants::GRANTS_FILE_NAME);
      let grants_note = if grants_file.exists() {
        crate::config::grants::Grants::load(&grants_file)
          .map(|g| format!("，授权 {} 条", g.list().len()))
          .unwrap_or_else(|_| "，授权文件损坏（评估按空表处理）".to_string())
      } else {
        String::new()
      };
      report.add(
        DoctorSection::Audit,
        CheckStatus::Ok,
        format!(
          "审计：{} 可写（既有 {} 个按天文件{grants_note}）",
          audit_dir.display(),
          files
        ),
      );
    }
    Err(err) => {
      report.add(
        DoctorSection::Audit,
        CheckStatus::Fail,
        format!("审计：{} 不可用（{err}）", audit_dir.display()),
      );
    }
  }
}

/// 静态检查 8：工作区可写与会话目录可创建。
///
/// doctor 只读，不真正创建目录：逐层向上找第一个已存在的祖先，
/// 用 `readonly` 标志判定可写性，推断 `.ribo/sessions` 能否创建。
pub(crate) fn check_workspace(
  report: &mut DoctorReport,
  outcome: &LoadOutcome,
) {
  let root = &outcome.harness.root;
  if !root.is_dir() {
    report.add(
      DoctorSection::Workspace,
      CheckStatus::Fail,
      "工作区：harness.root 不是目录".to_string(),
    );
    return;
  }
  let sessions = crate::config::assemble::sessions_dir(root);
  let ancestor = std::iter::successors(Some(sessions.as_path()), |p| {
    p.parent().filter(|parent| !parent.as_os_str().is_empty())
  })
  .find(|p| p.exists());
  let writable = ancestor
    .and_then(|p| std::fs::metadata(p).ok())
    .is_some_and(|m| !m.permissions().readonly());
  if writable {
    report.add(
      DoctorSection::Workspace,
      CheckStatus::Ok,
      "工作区：.ribo/sessions 可创建".to_string(),
    );
  } else {
    report.add(
      DoctorSection::Workspace,
      CheckStatus::Fail,
      "工作区：.ribo/sessions 不可写（readonly 或祖先缺失）".to_string(),
    );
  }
}

/// 连通段：在 `--live` 下用默认模型发一次最小请求。
///
/// 子命令在 async main 中同步执行，这里起一个 current-thread runtime
/// 承载异步探测，避免与外层 runtime 冲突；结果只取可达性与耗时。
pub(crate) fn check_live(
  report: &mut DoctorReport,
  outcome: &LoadOutcome,
  live: bool,
) {
  if !live {
    report.add(
      DoctorSection::Config,
      CheckStatus::Skip,
      "模型连通：加 --live 检查".to_string(),
    );
    return;
  }
  // mock 模式无真实 provider，装配探测会在定位 default 时失败；按 SKIP 报告，
  // 不伪造一次网络调用。
  if outcome.mode == ConfigMode::Mock {
    report.add(
      DoctorSection::Config,
      CheckStatus::Skip,
      "模型连通：mock 模式无真实 provider".to_string(),
    );
    return;
  }
  let probe: Option<crate::config::assemble::ConnectivityProbe> =
    std::thread::scope(|scope| {
      scope
        .spawn(|| {
          let runtime = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
          {
            Ok(rt) => rt,
            Err(_) => return None,
          };
          runtime
            .block_on(crate::config::assemble::probe_default_model(outcome))
            .ok()
        })
        .join()
    })
    .unwrap_or_default();
  match probe {
    Some(p) if p.reachable => report.add(
      DoctorSection::Config,
      CheckStatus::Ok,
      format!("模型连通：可达（{} ms）", p.elapsed_ms),
    ),
    Some(p) => report.add(
      DoctorSection::Config,
      CheckStatus::Warn,
      format!("模型连通：不可达（{} ms）", p.elapsed_ms),
    ),
    None => report.add(
      DoctorSection::Config,
      CheckStatus::Fail,
      "模型连通：探测失败（装配错误，见 config --explain）".to_string(),
    ),
  }
}

/// doctor 子命令：拼装静态段与可选连通段的报告。
///
/// 有 FAIL 项时仍返回 `Ok(String)`，保证一次看全所有检查项；只有
/// 命令自身无法执行才走 `execute` 的 `Err` 契约。
pub(crate) fn execute_doctor(
  outcome: &LoadOutcome,
  live: bool,
  config_path: Option<&Path>,
  global_dir: Option<&Path>,
) -> String {
  let mut report = DoctorReport::default();
  check_config_parse(&mut report, outcome, config_path);
  check_config_origin(&mut report, outcome);
  check_model_routing(&mut report, outcome);
  check_budget(&mut report, outcome);
  check_credentials(&mut report, outcome, global_dir, config_path);
  check_fs_mounts(&mut report, outcome);
  check_plugins(&mut report, outcome);
  check_skills(&mut report, outcome);
  check_workspace(&mut report, outcome);
  check_audit(&mut report, outcome);
  check_live(&mut report, outcome, live);
  // 关键检查项名称与状态留痕；子命令阶段文件日志未初始化，仅进程内可见。
  tracing::debug!(
    passed = report.ok,
    warned = report.warn,
    failed = report.fail,
    "doctor checks completed"
  );
  report.render()
}
