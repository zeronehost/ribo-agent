use super::*;

impl LoadOutcome {
  /// 日志根目录：由 `[global].logs_to_global` 独立选择，默认项目内部目录
  /// `.ribo/`（logging 层在其下拼接 `logs/`，最终落 `.ribo/logs/`，收敛）。
  ///
  /// 与 `code_trust`（全局域发现与代码信任闸门）完全解耦：全局域启用不会
  /// 自动把日志写到全局目录，只有显式开启 `logs_to_global` 时才切换。
  pub fn log_root(&self) -> PathBuf {
    match &self.log_root_choice {
      LogRootChoice::Global(dir) => dir.clone(),
      LogRootChoice::ProjectRibo => self.log_fallback_root(),
    }
  }

  /// 日志根不可写时的兜底目录（固定为项目内部目录 `.ribo/`）。
  pub fn log_fallback_root(&self) -> PathBuf {
    self.harness.root.join(".ribo")
  }

  /// 加载配置（`path` 为 None 或文件不存在 → 全默认 mock 模式）。
  ///
  /// `cli_root` 为 `--root` 参数，覆盖 harness 层 `root`。
  ///
  /// **兼容入口**：不发现 Global 域、`origins` 恒为空，行为与单一
  /// 配置文件入口完全一致。新入口 [`Self::load_with_global`] 才启用分层合并。
  pub fn load(path: Option<&Path>, cli_root: Option<&Path>) -> LoadOutcome {
    let table = parse_table(path.and_then(|p| std::fs::read_to_string(p).ok()));
    // 兼容入口：从单文件解析 providers（Project 来源），保持旧行为——
    // 展开 $ENV（经由 sourced_providers）、不读 auth.toml、origins 恒空。
    let mut warnings = Vec::new();
    let providers =
      sourced_providers(table.as_ref(), ConfigOrigin::Project, &mut warnings);
    // --config（或兼容入口显式 path）文件父目录作为工作目录
    // 默认值；相对路径 "ribo.toml" 的父目录为空 → 回退 cwd。
    let config_parent = path
      .and_then(|p| p.parent())
      .filter(|p| !p.as_os_str().is_empty());
    Self::from_table(
      table,
      cli_root,
      warnings,
      ConfigOrigins::new(),
      None,
      providers,
      AuthConfig::empty(),
      FsMountsSchema::default(), // 兼容入口无全局域：挂载点不可用
      config_parent,
    )
  }

  /// 加载配置（含 Global 域）：`Global.settings.toml` ← `Project.ribo.toml` ← CLI。
  ///
  /// `cli_root` 覆盖 harness.root；`global_dir` 覆盖 `--global-dir`。
  /// Global 目录不存在 / `[global] enabled = false` → 域禁用（非致命），
  /// 退化为与 [`Self::load`] 相同的单项目配置行为。
  pub fn load_with_global(
    path: Option<&Path>,
    cli_root: Option<&Path>,
    global_dir: Option<&Path>,
  ) -> LoadOutcome {
    let mut warnings = Vec::new();

    // 先读 Project 表（ribo.toml / --config）
    let project_table =
      parse_table(path.and_then(|p| std::fs::read_to_string(p).ok()));

    // 解析 [global]：enabled 开关 + dir 覆盖
    // 全局开关必须写在项目配置里——全局目录尚未发现时无从读取其 [global] 段。
    let global_schema: GlobalSchema =
      load_layer(project_table.as_ref(), "global", &mut warnings);
    // 读写两端共用 resolve_global_dir。
    let effective_dir = resolve_global_dir(global_dir, project_table.as_ref());

    // 发现 Global 域（目录缺失 / enabled=false → None，非致命）
    let global =
      GlobalDomain::discover(effective_dir.as_deref(), global_schema.enabled);

    // 读 Global.settings.toml（单层损坏 → warning + 忽略该层）
    let global_table = global.as_ref().and_then(|g| {
      match std::fs::read_to_string(g.settings_path()) {
        Ok(text) => parse_table(Some(text)),
        Err(_) => None, // settings.toml 不存在属正常（全局域可只有资源目录）
      }
    });
    if global.is_some()
      && global_table.is_none()
      && global.as_ref().is_some_and(|g| g.settings_path().exists())
    {
      warnings.push(
        "global settings.toml parse failed, global layer ignored".to_string(),
      );
    }

    // 分来源解析 providers + 合并 + auth.toml
    // 数组字段 providers 不走 merge_tables 的"整体覆盖"：
    // 分别解析两域、先做 $ENV 展开，再按 provider_id 合并。
    let project_providers = sourced_providers(
      project_table.as_ref(),
      ConfigOrigin::Project,
      &mut warnings,
    );
    let global_providers = sourced_providers(
      global_table.as_ref(),
      ConfigOrigin::Global,
      &mut warnings,
    );
    let merged_providers =
      merge_providers(project_providers, global_providers, &mut warnings);

    // auth.toml 在入口读一次（权限检查 + 脱敏），传给 from_table 补充
    let auth_config = load_auth_config(
      global.as_ref().map(|g| g.root.as_path()),
      &mut warnings,
    );

    // 逐字段合并 + 来源标记
    let mut origins = ConfigOrigins::new();
    let merged =
      merge_tables(global_table.as_ref(), project_table.as_ref(), &mut origins);

    // fs.mounts：仅全局 settings.toml 声明
    // 项目配置无权声明——发现 [fs.*] 键即 warning + 忽略（防项目越权暴露
    // 沙箱外路径：挂载点语义是用户级路径别名，暴露决定权天然属于用户）。
    if project_table.as_ref().is_some_and(|t| t.contains_key("fs")) {
      warnings.push(
        "[fs] declared in project config is ignored; mounts may only be \
         declared in global settings.toml"
          .to_string(),
      );
    }
    let fs_mounts: FsMountsSchema =
      match global_table.as_ref().and_then(|t| t.get("fs")).cloned() {
        Some(fs_val) => match fs_val.try_into() {
          Ok(m) => m,
          Err(_) => {
            warnings.push(
              "global [fs.mounts] parse failed, mounts ignored".to_string(),
            );
            FsMountsSchema::default()
          }
        },
        None => FsMountsSchema::default(),
      };

    // 代码信任上下文
    // 仅当 Global 域存在时启用闸门；无 Global 域 → None（回滚为自动加载）。
    // 信任记录位于 global.root/trusted_projects.toml。
    let code_trust = global.as_ref().map(|g| {
      let trust = self::trust::TrustedProjects::load(
        &g.root.join("trusted_projects.toml"),
      )
      .unwrap_or_else(|e| {
        warnings.push(format!(
          "trusted_projects.toml load failed: {e}; code trust denied"
        ));
        self::trust::TrustedProjects::empty()
      });
      CodeTrustContext::new(trust).with_global_root(&g.root)
    });

    // 已解析配置文件（--config 或向上探测命中）的父目录
    // 作为工作目录默认值；None（零配置）→ 回退 cwd。
    let config_parent = path
      .and_then(|p| p.parent())
      .filter(|p| !p.as_os_str().is_empty());
    let mut outcome = Self::from_table(
      merged,
      cli_root,
      warnings,
      origins,
      code_trust,
      merged_providers,
      auth_config,
      fs_mounts,
      config_parent,
    );
    // 日志根选择独立于全局域发现：仅项目配置显式 logs_to_global=true 才
    // 切到全局目录；全局域不可用则退回项目 .ribo/ 并记告警。
    outcome.log_root_choice = if global_schema.logs_to_global {
      match effective_dir {
        Some(dir) => LogRootChoice::Global(dir),
        None => {
          outcome.warnings.push(
            "[global].logs_to_global=true but global dir unavailable; \
             logs stay in project .ribo/"
              .to_string(),
          );
          LogRootChoice::ProjectRibo
        }
      }
    } else {
      LogRootChoice::ProjectRibo
    };
    outcome
  }
}
