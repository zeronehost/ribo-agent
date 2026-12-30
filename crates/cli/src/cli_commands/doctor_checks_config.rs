use super::*;

/// 调试回放：只读回放历史 run。
///
/// 流程：配置定位 sessions 目录 → `load_timeline` 解析 → 无 `--run`
/// 列出全部 run（单 run 自动选中）→ 事件重建 → `--json` NDJSON 输出
/// 或交互单步（工具边界暂停）→ `--show-compaction` 追加压缩对比视图。
/// 全程只读 JSONL：不写盘、不触发模型调用、不物化 Session。
pub(crate) fn execute_replay(args: &ReplayArgs) -> RiboResult<String> {
  use ra_harness::build_events;

  let outcome = LoadOutcome::load_with_global(
    args.config_path.as_deref(),
    args.cli_root.as_deref(),
    args.global_dir.as_deref(),
  );
  let session = args.session.as_str();
  let sessions = crate::config::assemble::sessions_dir(&outcome.harness.root);
  let store = ra_harness::JsonlSessionStore::new(sessions);
  let timeline = store.load_timeline(session)?;
  if timeline.messages.is_empty() {
    return Err(cmd_error(
      "replay_session_not_found",
      format!("session not found or empty: {session}"),
    ));
  }

  // 无 --run：列出全部 run；单 run 自动选中，多 run 提示指定
  let run_id: Option<String> = match args.run.as_deref() {
    Some(run) => Some(run.to_string()),
    None => {
      let runs = timeline.list_runs();
      if runs.len() == 1 {
        Some(runs[0].run_id.clone())
      } else {
        let mut listing =
          format!("session {session} has {} runs:\n", runs.len());
        for summary in &runs {
          listing.push_str(&format!(
            "  {}  lines {}-{}  {} msgs  {}\n",
            summary.run_id,
            summary.first_line,
            summary.last_line,
            summary.message_count,
            if summary.closed { "closed" } else { "unclosed" },
          ));
        }
        listing.push_str("use --run <RUN_ID> to replay one");
        return Ok(listing);
      }
    }
  };

  let (selected, legacy_linear) =
    timeline.select_messages(args.leaf.as_deref());
  let events = build_events(&timeline, &selected, run_id.as_deref());

  if args.json {
    // NDJSON 事件流（外部工具消费），不进交互单步
    let mut out = String::new();
    for event in &events {
      out.push_str(&serde_json::to_string(event).map_err(|err| {
        cmd_error("replay_serialize_failed", err.to_string())
      })?);
      out.push('\n');
    }
    return Ok(out);
  }

  // 交互视图：先打头部标注，再单步推进
  let mut stdout = std::io::stdout().lock();
  let _ = std::io::Write::write_all(
    &mut stdout,
    format!(
      "replay session={session} run={} events={}{}\n",
      run_id.as_deref().unwrap_or("(all)"),
      events.len(),
      if legacy_linear {
        "  [legacy linear session]"
      } else {
        ""
      },
    )
    .as_bytes(),
  );
  let mut source = std::io::stdin().lines().map_while(Result::ok);
  let options = crate::replay_view::StepOptions {
    no_pause: args.no_pause,
  };
  let exit = crate::replay_view::step_through(
    &events,
    &options,
    &mut source,
    &mut stdout,
  )
  .map_err(|err| {
    cmd_error("replay_io_failed", format!("replay terminal io: {err}"))
  })?;
  drop(source);

  // 压缩对比视图：边界 = 该 run 的末条消息（无 run 过滤时为路径末尾）
  let mut summary_lines = Vec::new();
  if args.show_compaction {
    let boundary = match &run_id {
      Some(run) => selected
        .iter()
        .rposition(|message| message.run_id == *run)
        .map_or(selected.len(), |position| position + 1),
      None => selected.len(),
    };
    if let Some(diff) = timeline.compaction_diff(&selected[..boundary]) {
      let mode = if diff.exact {
        "exact"
      } else {
        "reconstructed (approximate)"
      };
      summary_lines.push(format!(
        "compaction diff [{}]: removed={} kept={} model={}",
        mode,
        diff.removed,
        diff.kept.len(),
        diff.model,
      ));
      summary_lines.push(format!("summary:\n{}", diff.summary));
      for message in &diff.kept {
        summary_lines.push(render_kept_message(message));
      }
    } else {
      summary_lines
        .push("no compaction record in range; nothing to compare".to_string());
    }
  }

  let mut output = match exit {
    crate::replay_view::ReplayExit::Quit => "replay quit.".to_string(),
    crate::replay_view::ReplayExit::Completed => {
      format!("replay completed: {} events.", events.len())
    }
  };
  for line in summary_lines {
    output.push_str("\n\n");
    output.push_str(&line);
  }
  Ok(output)
}

/// 压缩对比视图里保留消息的单行摘要。
pub(crate) fn render_kept_message(
  message: &ra_core::message::Message,
) -> String {
  use ra_core::message::{Content, Message, UserContent};
  let text = match message {
    Message::User(user) => match &user.content {
      UserContent::Text(text) => text.clone(),
      UserContent::Blocks(blocks) => blocks
        .iter()
        .filter_map(|block| match block {
          Content::Text(text) => Some(text.content.as_str()),
          _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n"),
    },
    Message::Assistant(assistant) => assistant
      .content
      .iter()
      .filter_map(|block| match block {
        Content::Text(text) => Some(text.content.as_str()),
        _ => None,
      })
      .collect::<Vec<_>>()
      .join("\n"),
    Message::ToolResult(result) => result.tool_name.clone(),
  };
  format!("  kept: {}", ra_harness::truncate_chars(&text, 120))
}

/// 自检输出的四个分组。
#[derive(Debug, Clone, Copy)]
pub(crate) enum DoctorSection {
  Config,
  Credentials,
  Workspace,
  Audit,
}

/// 把绝对路径收敛为相对工作区的展示形式，避免终端打印用户主目录。
pub(crate) fn relative_to_root(path: &Path, root: &Path) -> String {
  path
    .strip_prefix(root)
    .map(|p| {
      let s = p.to_string_lossy();
      if s.is_empty() {
        ".".to_string()
      } else {
        s.into_owned()
      }
    })
    .unwrap_or_else(|_| path.to_string_lossy().into_owned())
}

/// 静态检查 1：配置解析结果（fatal_error / warnings）。
pub(crate) fn check_config_parse(
  report: &mut DoctorReport,
  outcome: &LoadOutcome,
  config_path: Option<&Path>,
) {
  if let Some(err) = &outcome.fatal_error {
    // 错误 message 含具体文件路径，报告里只泄露错误码，路径由用户从配置自查。
    report.add(
      DoctorSection::Config,
      CheckStatus::Fail,
      format!("配置解析：{}（见 ribo config --explain）", err.code()),
    );
  } else {
    let name = config_path
      .map(|p| relative_to_root(p, &outcome.harness.root))
      .unwrap_or_else(|| "默认配置".to_string());
    report.add(
      DoctorSection::Config,
      CheckStatus::Ok,
      format!("配置解析：{name}"),
    );
  }
  for warning in &outcome.warnings {
    report.add(
      DoctorSection::Config,
      CheckStatus::Warn,
      format!("配置告警：{warning}"),
    );
  }
}

/// 静态检查 2：配置来源表（无失败态，仅展示）。
pub(crate) fn check_config_origin(
  report: &mut DoctorReport,
  outcome: &LoadOutcome,
) {
  let mut entries: Vec<(String, ConfigOrigin)> = outcome
    .origins
    .iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect();
  entries.sort_by(|a, b| a.0.cmp(&b.0));
  if entries.is_empty() {
    report.add(
      DoctorSection::Config,
      CheckStatus::Ok,
      "配置来源：全部为默认值".to_string(),
    );
    return;
  }
  let rendered = entries
    .iter()
    .map(|(field, origin)| format!("{field}={origin:?}"))
    .collect::<Vec<_>>()
    .join(", ");
  report.add(
    DoctorSection::Config,
    CheckStatus::Ok,
    format!("配置来源：{rendered}"),
  );
}

/// 静态检查 3：provider 声明与 `[routing].default` 二元组。
pub(crate) fn check_model_routing(
  report: &mut DoctorReport,
  outcome: &LoadOutcome,
) {
  let routing = &outcome.provider.routing.default;
  if outcome.provider.providers.is_empty() {
    report.add(
      DoctorSection::Config,
      CheckStatus::Fail,
      "模型声明：无 [[providers.models]]（ribo config --explain）".to_string(),
    );
    return;
  }
  let registered = outcome.provider.providers.iter().any(|p| {
    p.provider_id == routing.provider
      && p.models.iter().any(|m| m.id == routing.model)
  });
  if registered {
    let count: usize = outcome
      .provider
      .providers
      .iter()
      .map(|p| p.models.len())
      .sum();
    report.add(
      DoctorSection::Config,
      CheckStatus::Ok,
      format!(
        "模型与路由：{} 个模型，default = {}/{}",
        count, routing.provider, routing.model
      ),
    );
  } else {
    report.add(
      DoctorSection::Config,
      CheckStatus::Fail,
      format!(
        "模型与路由：[routing].default 指向未注册的 {}/{}",
        routing.provider, routing.model
      ),
    );
  }
  // compat 兼容开关提示。只提示不判定网关好坏——这是建议
  // 不是故障，避免 doctor 输出被误读为配置错误。anthropic 无此痛点
  //（max_tokens 必填、usage 与结构化输出机制不同），不提示。
  for entry in &outcome.provider.providers {
    match entry.adapter.as_str() {
      "openai-chat" | "openai-responses" => {
        if entry.compat.is_none() {
          report.add(
            DoctorSection::Config,
            CheckStatus::Warn,
            format!(
              "兼容开关：provider {} 未显式声明 [providers.compat]（网关不支持 stream_options / strict 时请在配置中关闭）",
              entry.provider_id
            ),
          );
        } else {
          report.add(
            DoctorSection::Config,
            CheckStatus::Ok,
            format!(
              "兼容开关：provider {} compat 已显式声明",
              entry.provider_id
            ),
          );
        }
      }
      _ => {}
    }
  }
}

/// 静态检查 4：凭证存在性。只读 auth.toml 的 id 列表，不读取任何密钥值。
///
/// 装配期因 key 缺失被跳过的 provider 会留 `provider entry incomplete: <id>`
/// 告警，这里按 id 点名提示，避免笼统一句「未配置」让人猜是哪个通道。
pub(crate) fn check_credentials(
  report: &mut DoctorReport,
  outcome: &LoadOutcome,
  global_dir: Option<&Path>,
  config_path: Option<&Path>,
) {
  let mut path = global_dir.map(Path::to_path_buf);
  if path.is_none()
    && let Some(table) = config_path
      .and_then(|p| std::fs::read_to_string(p).ok())
      .and_then(|text| text.parse::<toml::Table>().ok())
  {
    path = crate::config::resolve_global_dir(None, Some(&table));
  }
  let ids = match path {
    Some(root) => match AuthConfig::load(&root.join("auth.toml")) {
      Ok(cfg) => cfg.provider_ids(),
      Err(err) => {
        report.add(
          DoctorSection::Credentials,
          CheckStatus::Fail,
          format!("凭证文件：读取失败（{}）", err.code()),
        );
        return;
      }
    },
    None => Vec::new(),
  };
  // 配置声明了但装配期因 key 缺失被跳过的 provider（warning 携带 id）。
  let mut skipped: Vec<String> = outcome
    .warnings
    .iter()
    .filter_map(|w| w.strip_prefix("provider entry incomplete: "))
    .map(str::to_string)
    .collect();
  skipped.sort();
  skipped.dedup();
  for id in &skipped {
    report.add(
      DoctorSection::Credentials,
      CheckStatus::Warn,
      format!("凭证：{id} 未设置 API key（ribo auth login {id}）"),
    );
  }
  if ids.is_empty() {
    report.add(
      DoctorSection::Credentials,
      CheckStatus::Warn,
      "凭证：未设置任何 provider（ribo auth login <provider>）".to_string(),
    );
  } else {
    report.add(
      DoctorSection::Credentials,
      CheckStatus::Ok,
      format!("凭证：已配置 {} 个 provider（未显示密钥）", ids.len()),
    );
  }
}

/// 预算段提示：未配置限额时提示默认不限额（非故障）。
pub(crate) fn check_budget(report: &mut DoctorReport, outcome: &LoadOutcome) {
  let budget = &outcome.budget;
  if budget.session_max_tokens <= 0
    && budget.session_max_cost <= 0.0
    && budget.model_max_tokens <= 0
  {
    report.add(
      DoctorSection::Config,
      CheckStatus::Skip,
      "预算：未配置 [budget]，默认不限额".to_string(),
    );
    return;
  }
  report.add(
    DoctorSection::Config,
    CheckStatus::Ok,
    format!(
      "预算：session_tokens={} session_cost={} model_tokens={}",
      budget.session_max_tokens,
      budget.session_max_cost,
      budget.model_max_tokens
    ),
  );
}
