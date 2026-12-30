use super::*;

/// 构造来源校验策略：读取宿主侧载的 Ed25519 公钥白名单。
///
/// 路径纪律与 wasm / manifest 一致——相对 harness.root、词法无逃逸、
/// canonicalize 后仍归属沙箱。生产模式缺配置或文件不可读即启动致命，
/// 不以「空列表」静默降级（空列表会让所有签名校验失败，掩盖配置错误）。
pub(crate) fn build_verify_policy(
  outcome: &LoadOutcome,
) -> RiboResult<VerificationPolicy> {
  let verify = &outcome.plugins.verify;
  if !verify.require_signature {
    // 插件已启用但来源校验关闭：manifest 与 wasm 可被任何有文件写权限
    // 的主体替换。兼容性考虑不改动默认值，但必须给出显著警告
    tracing::warn!(
      plugins_enabled = outcome.plugins.enabled,
      "plugin signature verification is DISABLED; wasm and manifest files are trusted as-is. Set [plugins.verify] require_signature = true for untrusted sources"
    );
    return Ok(VerificationPolicy::development());
  }
  // 公钥白名单固定为相对 harness.root 的 .ribo/trusted_keys.json
  let keys_path = Path::new(".ribo/trusted_keys.json");
  if escapes_root(keys_path) {
    return Err(ra_core::error::RiboError::new(
      CONFIG_DOMAIN,
      "plugin_load_failed",
      format!(
        "trusted keys path must be relative under harness.root: {}",
        keys_path.display()
      ),
    ));
  }
  let full = outcome.harness.root.join(keys_path);
  let canonical = std::fs::canonicalize(&full).map_err(|e| {
    // 语义区分：文件不存在（尚未配置信任清单）与存在但不可读（权限 /
    // IO 故障）分别报码，便于运维定位；两者均为启动致命（见函数文档）。
    let code = if e.kind() == std::io::ErrorKind::NotFound {
      "plugin_trusted_keys_missing"
    } else {
      "plugin_trusted_keys_unreadable"
    };
    ra_core::error::RiboError::new(
      CONFIG_DOMAIN,
      code,
      format!("trusted keys {} unreadable: {e}", full.display()),
    )
  })?;
  if let Some(root) = std::fs::canonicalize(&outcome.harness.root).ok()
    && !is_within(&root, &canonical)
  {
    return Err(ra_core::error::RiboError::new(
      CONFIG_DOMAIN,
      "plugin_load_failed",
      format!(
        "trusted keys path escapes harness.root: {}",
        canonical.display()
      ),
    ));
  }
  let bytes = std::fs::read(&full).map_err(|e| {
    ra_core::error::RiboError::new(
      CONFIG_DOMAIN,
      "plugin_trusted_keys_unreadable",
      format!("trusted keys {} unreadable: {e}", full.display()),
    )
  })?;
  let keys = TrustedKeys::from_json(&bytes).map_err(|e| {
    ra_core::error::RiboError::new(
      CONFIG_DOMAIN,
      "plugin_trusted_keys_invalid",
      format!("trusted keys {} invalid: {}", full.display(), e.message()),
    )
  })?;
  if keys.is_empty() {
    return Err(ra_core::error::RiboError::new(
      CONFIG_DOMAIN,
      "plugin_trusted_keys_invalid",
      format!("trusted keys {} contains no keys", full.display()),
    ));
  }
  Ok(VerificationPolicy::production(keys))
}

/// 从 plugins 层配置收集全部插件声明（固定目录扫描 + 显式清单）。
///
/// 目录扫描项取最小权限（ACL 全关、无注入 config）；需要授予能力 /
/// 注入 config 的插件应走 `[[plugins.entries]]` 清单。同一文件被
/// 固定扫描与 entries 同时引用时按规范化路径只保留一份（canonicalize
/// 兼做存在性检查，缺失即启动致命）。
///
/// 沙箱纪律（与 fs 工具族同源）：插件 wasm 恒位于 harness.root
/// 之下，两道防线——
///
/// 1. **词法**：扫描目录（固定 `.ribo/plugins`）与 entries 的路径必须是
///    root 下的相对子路径（绝对路径或 `..` 逃逸组件直接拒绝）。`Path::join`
///    遇绝对路径会替换基址，故 roots 的校验是扫描目录不越界的必要条件；
/// 2. **归属**：规范化（canonicalize）后的路径必须仍在规范化后的
///    harness.root 之下——堵住词法合法但经符号链接 / 目录联接指向沙箱
///    外的路径。扫描项在加入 `specs` 前即由 [`validate_plugin_path`]
///    校验，清单项在去重阶段由同一校验器复核。
///
/// # Errors
/// - 扫描目录不可读 → `config.plugin_dir_unreadable`；
/// - roots / 清单路径为绝对路径或含 `..` 逃逸组件 → `config.plugin_load_failed`；
/// - 规范化后路径逃逸 harness.root → `config.plugin_load_failed`；
/// - wasm 文件缺失 → `config.plugin_file_missing`。
pub(crate) fn collect_plugin_specs(
  outcome: &LoadOutcome,
) -> RiboResult<Vec<PluginSpec>> {
  let cfg = &outcome.plugins;
  // 规范化后的 harness.root 即沙箱边界；root 不存在时 canonicalize 失败
  // （None），此时 root 下的文件同样不存在——逐条 canonicalize 会以
  // `plugin_file_missing` 终结，故边界缺失按「无边界」处理即可。
  let sandbox = std::fs::canonicalize(&outcome.harness.root).ok();

  // 来源校验策略：信任清单是进程级唯一信任锚
  // 生产模式（require_signature = true）必须配置非空公钥清单；公钥文件与
  // wasm / manifest 同属 harness.root 沙箱，路径逃逸一律启动致命。
  let verify_policy = build_verify_policy(outcome)?;
  let mut specs: Vec<PluginSpec> = Vec::new();

  // 目录扫描：固定 .ribo/plugins 下全部 *.wasm（确定性排序）
  {
    let root = Path::new(".ribo/plugins");
    let dir = outcome.harness.root.join(root);
    let mut scanned: Vec<PathBuf> = Vec::new();
    // 固定路径不存在属正常（项目可只用 entries 清单）——跳过扫描
    if let Ok(entries) = std::fs::read_dir(&dir) {
      for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_some_and(|ext| ext == "wasm") {
          scanned.push(path);
        }
      }
    }
    scanned.sort();
    for path in scanned {
      validate_plugin_path(&path, sandbox.as_deref())?;
      specs.push(PluginSpec {
        full: path,
        config: None,
        acl: PluginAclSchema::default(),
        authority: None,
        verify_policy: verify_policy.clone(),
        source: format!("plugin root `{}`", root.display()),
      });
    }
  }

  // 显式清单：路径安全校验（与 fs 沙箱纪律同源）
  for entry in &cfg.entries {
    if escapes_root(&entry.path) {
      return Err(ra_core::error::RiboError::new(
        CONFIG_DOMAIN,
        "plugin_load_failed",
        format!(
          "plugin path must be relative under harness.root: {}",
          entry.path.display()
        ),
      ));
    }
    // 权威清单侧载：相对 root 解析，缺失 / 解析失败 =
    // 启动致命（信任链不完整不如明确失败）
    let manifest_bytes = match entry.manifest.as_ref() {
      Some(mpath) => {
        if escapes_root(mpath) {
          return Err(ra_core::error::RiboError::new(
            CONFIG_DOMAIN,
            "plugin_load_failed",
            format!(
              "authority manifest path must be relative under harness.root: {}",
              mpath.display()
            ),
          ));
        }
        let mfull = outcome.harness.root.join(mpath);
        let bytes = std::fs::read(&mfull).map_err(|e| {
          ra_core::error::RiboError::new(
            CONFIG_DOMAIN,
            "plugin_manifest_unreadable",
            format!("authority manifest {} unreadable: {e}", mfull.display()),
          )
        })?;
        Some(bytes)
      }
      None => None,
    };
    // 侧载签名块（来源校验）：相对 root、沙箱归属校验同 manifest。
    let provenance_bytes = match entry.provenance.as_ref() {
      Some(ppath) => {
        if escapes_root(ppath) {
          return Err(ra_core::error::RiboError::new(
            CONFIG_DOMAIN,
            "plugin_load_failed",
            format!(
              "provenance path must be relative under harness.root: {}",
              ppath.display()
            ),
          ));
        }
        let pfull = outcome.harness.root.join(ppath);
        let canonical = std::fs::canonicalize(&pfull).map_err(|e| {
          ra_core::error::RiboError::new(
            CONFIG_DOMAIN,
            "plugin_provenance_unreadable",
            format!("provenance {} unreadable: {e}", pfull.display()),
          )
        })?;
        if let Some(root) = std::fs::canonicalize(&outcome.harness.root).ok()
          && !is_within(&root, &canonical)
        {
          return Err(ra_core::error::RiboError::new(
            CONFIG_DOMAIN,
            "plugin_load_failed",
            format!(
              "provenance path escapes harness.root: {}",
              canonical.display()
            ),
          ));
        }
        Some(std::fs::read(&pfull).map_err(|e| {
          ra_core::error::RiboError::new(
            CONFIG_DOMAIN,
            "plugin_provenance_unreadable",
            format!("provenance {} unreadable: {e}", pfull.display()),
          )
        })?)
      }
      None => None,
    };
    let authority = match manifest_bytes {
      Some(bytes) => Some(
        SignedAuthority::from_json(&bytes, provenance_bytes.as_deref())
          .map_err(|e| {
            ra_core::error::RiboError::new(
              CONFIG_DOMAIN,
              "plugin_manifest_invalid",
              format!("authority manifest invalid: {}", e.message()),
            )
          })?,
      ),
      None => None,
    };
    specs.push(PluginSpec {
      full: outcome.harness.root.join(&entry.path),
      config: entry.config.clone(),
      acl: entry.acl.clone(),
      authority,
      verify_policy: verify_policy.clone(),
      source: format!("plugin entry `{}`", entry.path.display()),
    });
  }

  // 按规范化路径去重（归属校验统一由 validate_plugin_path 承担）
  // 扫描项已在 push 前校验；清单项在此统一复核（避免改变 manifest /
  // provenance 的错误优先级）。校验器同时产出规范化路径，供 roots /
  // entries 指向同一文件时去重。
  let mut seen: HashSet<PathBuf> = HashSet::new();
  let mut deduped: Vec<PluginSpec> = Vec::new();
  for spec in specs {
    let canonical = validate_plugin_path(&spec.full, sandbox.as_deref())?;
    if seen.insert(canonical) {
      deduped.push(spec);
    }
  }
  Ok(deduped)
}

/// 加载并注册全部插件（失败语义 = **启动致命**）。
///
/// `PluginRuntime::global()` 为 `OnceLock` 单例，首次初始化失败即
/// 毒化整个进程——半装配状态只会把问题推迟到首次工具调用，故任何
/// 插件加载 / 注册失败都直接上抛，由启动流程终结。
///
/// `allow_duplicate_plugin_id`（逃生舱口）：`false` 时在注册前检测
/// 跨源 `plugin_id` 冲突并**致命**（列出全部来源）；`true` 时降级为
/// Warning + 首声明胜出（与 registry 二道防线行为一致）。
///
/// 同时返回事件订阅白名单（`plugin_id → 已授权事件种类`）：来自
/// `SignedAuthority.manifest.event_subscribe`（宿主侧载，guest 自述不参与
/// 订阅授权；未知 kind 已在 `AuthorityManifest::from_json` 装配期
/// Fail-Fast）。此处做第二层**投影可达性校验**：kind 合法但当前无对应
/// 投影 → `warn!` 而非运行时静默丢弃。
///
/// # Errors
/// - wasm 文件读取失败（`config.plugin_load_failed`）；
/// - [`WasmPluginHost::load`] 失败（编译 / manifest / 命名，`plugin.plugin_*`）；
/// - [`PluginRegistry::register`] 失败（重复 ID / schema 非法 / 批量注入）；
/// - plugin_id 跨源冲突且未传逃生舱口 → `config.plugin_duplicate_id`。
pub(crate) fn load_and_register_plugins(
  outcome: &LoadOutcome,
  registry: &PluginRegistry,
  allow_duplicate_plugin_id: bool,
) -> RiboResult<(Vec<String>, Subscriptions)> {
  let specs = collect_plugin_specs(outcome)?;
  let host = WasmPluginHost::new()?;
  let mut loaded = Vec::with_capacity(specs.len());
  let mut subscriptions: Subscriptions = Vec::new();
  let mut seen: std::collections::HashMap<String, String> =
    std::collections::HashMap::new();
  let mut duplicates: Vec<(String, Vec<String>)> = Vec::new();
  for spec in specs {
    let started = std::time::Instant::now();
    let wasm = std::fs::read(&spec.full).map_err(|e| {
      ra_core::error::RiboError::new(
        CONFIG_DOMAIN,
        "plugin_load_failed",
        format!("read plugin wasm {} failed: {e}", spec.full.display()),
      )
    })?;
    let acl = build_plugin_acl(&spec.acl);
    let plugin = host.load_verified(
      &wasm,
      spec.config.clone(),
      &acl,
      spec.authority.as_ref(),
      &spec.verify_policy,
    )?;
    let plugin_id = plugin.id().to_string();
    tracing::info!(
      plugin = %plugin_id,
      duration_ms = started.elapsed().as_millis() as u64,
      "plugin loaded"
    );

    // 装配期 plugin_id 冲突检测
    if let Some(first_source) = seen.get(&plugin_id) {
      tracing::warn!(
        plugin = %plugin_id,
        first = %first_source,
        later = %spec.source,
        "duplicate plugin_id across sources"
      );
      if allow_duplicate_plugin_id {
        continue; // 首声明胜出，跳过本条
      }
      duplicates.push((
        plugin_id.clone(),
        vec![first_source.clone(), spec.source.clone()],
      ));
    } else {
      seen.insert(plugin_id.clone(), spec.source.clone());
      registry.register(Arc::clone(&plugin))?;
      tracing::info!(plugin = %plugin_id, "plugin registered");
      loaded.push(plugin_id.clone());
      // 事件订阅白名单：仅在插件实际注册时提取（首声明胜出语义一致）
      if let Some(authority) = spec.authority.as_ref() {
        let kinds: HashSet<PluginEventKind> = authority
          .manifest
          .event_subscribe
          .iter()
          .copied()
          .inspect(|kind| {
            if !kind.projectable() {
              // 有授权但无投影：装配期显式告警，不进入运行时静默丢弃
              tracing::warn!(
                plugin = %plugin_id,
                kind = kind.type_tag(),
                "subscribed event kind has no projection; events will be dropped"
              );
            }
          })
          .collect();
        if !kinds.is_empty() {
          subscriptions.push((plugin_id, kinds));
        }
      }
    }
  }
  if !duplicates.is_empty() && !allow_duplicate_plugin_id {
    let mut msg = String::from("duplicate plugin_id from multiple sources:\n");
    for (id, sources) in &duplicates {
      msg.push_str(&format!("  - \"{id}\"\n"));
      for src in sources {
        msg.push_str(&format!("      {src}\n"));
      }
    }
    msg.push_str(
      "Resolve by renaming one plugin, or pass --allow-duplicate-plugin-id \
       to load with the first declaration winning (not recommended).",
    );
    return Err(ra_core::error::RiboError::new(
      CONFIG_DOMAIN,
      "plugin_duplicate_id",
      msg,
    ));
  }
  Ok((loaded, subscriptions))
}

/// 回合在途句柄：TUI 与 CLI 共用 prompt 发起逻辑。
///
/// `done` 的类型为 `RiboResult<()>`（即 `Result<(), RiboError>`），
/// **不是** `Result<(), RiboResult<()>>`——避免嵌套 Result。
///
/// `done` 通道用于测试或主循环**可选**地观察回合结果（成功 / 失败原因）；
/// **Ctrl-C 退出流程直接 `await handle.task` 等待落盘，不消费 `done`**——
/// 任务本身在 `prompt` 返回后才结束，任务结束即等于「一轮对话落盘完成」。
pub struct TurnHandle {
  /// prompt 任务句柄（任务结束 = 落盘完成）。
  pub task: tokio::task::JoinHandle<()>,
  /// 回合结果通道（容量 1；任务在 `prompt` 返回后先投递再结束）。
  pub done: tokio::sync::mpsc::Receiver<RiboResult<()>>,
}
