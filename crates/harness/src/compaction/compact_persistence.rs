use super::*;

impl Compactor {
  /// 滑窗回退的可见保留预算（与 defer 预判同一保守规则）。
  pub(crate) fn defer_visible_budget(&self, last_overhead: usize) -> usize {
    (self.model.context_window as usize)
      .saturating_sub(last_overhead)
      .saturating_sub(self.model.max_tokens as usize)
      .saturating_sub(DEFER_SAFETY_MARGIN_TOKENS)
  }

  /// 触发但未压缩（NoSplit / defer）的结构化 warn：不含 prompt 正文。
  #[allow(clippy::too_many_arguments)]
  pub(crate) fn log_uncompressed(
    &self,
    session_key: &str,
    disposition: &str,
    config: &CompactionConfig,
    summarizer: &ModelId,
    attempted_models: &[String],
    estimated: usize,
    budget: usize,
    user_turns: usize,
    failures: u32,
  ) {
    tracing::warn!(
      session_key = %session_key,
      disposition,
      summarizer = %summarizer,
      attempted_models = ?attempted_models,
      estimated,
      budget,
      user_turns,
      keep_recent_ratio = config.keep_recent_ratio,
      context_window = self.model.context_window,
      consecutive_summary_failures = failures,
      "compaction triggered but not compressed"
    );
  }

  /// 强制切 / 空 recent 的超限例外 warn（只记量值，不记正文）。
  pub(crate) fn log_uncompressed_if_forced(
    session_key: &str,
    prefix: &[Message],
    recent: &[Message],
    recent_budget: usize,
    user_turns: usize,
  ) {
    let recent_est = estimate_tokens(recent);
    if recent_est > recent_budget {
      tracing::warn!(
        session_key = %session_key,
        recent_estimated = recent_est,
        recent_budget,
        prefix_len = prefix.len(),
        recent_len = recent.len(),
        user_turns,
        "forced split exceeds recent budget; relying on final gateway gate"
      );
    }
    if recent.is_empty() {
      tracing::warn!(
        session_key = %session_key,
        recent_budget,
        "split produced empty recent; synthetic user message required"
      );
    }
  }

  // 内部辅助：状态恢复与更新

  /// 首次遇到某会话时，从 JSONL 摘要记录惰性恢复状态。
  ///
  /// 失效判定：摘要模型与 effective summarizer 不一致、检查点指纹在
  /// transcript 中找不到、或检查点距当前超过 `cooldown_checks × 2` 次
  /// 判定（严重过期）→ 忽略记录，记 `StaleCompaction` 诊断日志，走全量路径。
  pub(crate) async fn restore_state_if_needed(
    &self,
    key: &str,
    messages: &[Message],
    config: &CompactionConfig,
  ) {
    if self.states.contains_key(key) {
      return;
    }
    let Some(store) = &self.store else {
      return;
    };
    let cache = match store.load_compaction(key).await {
      Ok(cache) => cache,
      Err(err) => {
        tracing::warn!(
          session_key = %key,
          error = %err,
          "load compaction cache failed; starting fresh"
        );
        return;
      }
    };
    let Some(cache) = cache else {
      return;
    };

    // 失效判定 1：摘要模型必须与 effective summarizer 一致（模型变更即失效）
    let model_matches =
      self.effective_summarizer(config).as_str() == cache.summarizer_model;
    if !model_matches {
      tracing::info!(
        session_key = %key,
        "stale compaction cache: summarizer model changed"
      );
      return;
    }

    // 失效判定 2：检查点指纹须能在当前 transcript 中定位
    let Some(index) = locate_checkpoint(messages, cache.checkpoint_fingerprint)
    else {
      tracing::info!(
        session_key = %key,
        "stale compaction cache: checkpoint fingerprint not found"
      );
      return;
    };

    // 失效判定 3：严重过期（检查点之后超过 cooldown×2 次判定）不恢复
    let turns_after = messages[index + 1..]
      .iter()
      .filter(|message| matches!(message, Message::User(_)))
      .count();
    let stale_threshold = (config.cooldown_checks as usize).saturating_mul(2);
    if turns_after > stale_threshold {
      tracing::info!(
        session_key = %key,
        turns_after,
        stale_threshold,
        "stale compaction cache: summary too old"
      );
      return;
    }

    let state = CompactionState::from_cache(&cache);
    self.states.insert(key.to_string(), state);
    tracing::info!(
      session_key = %key,
      generated_at = cache.generated_at,
      "compaction state restored from jsonl"
    );
  }

  /// 写摘要旁路记录（失败只告警）。
  ///
  /// `summary_json` 是结构化摘要原始 JSON（可选字段）；`None`
  /// 时不写入该字段（保持旧记录形态，两侧兼容）。
  /// `recent` 是本次压缩保留的近期消息：其节点 id（可选字段
  /// `kept_message_ids`）在能定位时随记录写入，否则不写。
  pub(crate) async fn write_compaction_record(
    &self,
    key: &str,
    summary: &str,
    checkpoint: u64,
    summarizer_model: &str,
    summary_json: Option<&serde_json::Value>,
    recent: &[Message],
  ) {
    let Some(store) = &self.store else {
      return;
    };
    let kept_message_ids = self.kept_message_ids(key, recent).await;
    let cache = CompactionCache {
      last_summary: summary.to_string(),
      checkpoint_fingerprint: checkpoint,
      summarizer_model: summarizer_model.to_string(),
      generated_at: ra_core::utils::time::now_ms(),
      summary_json: summary_json.cloned(),
    };
    if let Err(err) = store
      .append_compaction(key, &cache, kept_message_ids.as_deref())
      .await
    {
      tracing::warn!(
        session_key = %key,
        error = %err,
        "append compaction record failed"
      );
    }
  }

  /// 计算保留集的节点 id（`kept_message_ids` 记录的写入来源）。
  ///
  /// 活跃叶 = 最后一条 message 记录，沿 `parent_id` 回溯构建叶路径；
  /// 保留集（`recent`）必须与叶路径尾部逐条一致才做位置映射——
  /// 上下文消息来自该叶路径的转录，正常流程恒一致；不一致（边界
  /// 场景）返回 `None`，视图退化为 approximate 重建，不写错误 id。
  /// 旧会话（记录无 id，按行号合成 `legacy-*`）一律不写：不得对旧
  /// 记录写出引用不存在 id 的字段。
  pub(crate) async fn kept_message_ids(
    &self,
    key: &str,
    recent: &[Message],
  ) -> Option<Vec<String>> {
    let store = self.store.as_ref()?;
    if recent.is_empty() {
      return None;
    }
    let nodes = store.list_nodes(key).await.ok()?;
    if nodes.is_empty() {
      return None;
    }
    let by_index: HashMap<&str, usize> = nodes
      .iter()
      .enumerate()
      .map(|(index, node)| (node.id.as_str(), index))
      .collect();
    // 叶路径回溯：parent 解析与 collect_replay 同语义——null / 缺失
    // = 线性尾部（文件序前一条），显式 id = 分支挂接。
    let mut path: Vec<&crate::session_store::MessageNode> = Vec::new();
    let mut cursor = Some(nodes.len() - 1);
    while let Some(index) = cursor {
      let node = &nodes[index];
      path.push(node);
      cursor = match &node.parent_id {
        Some(parent) => by_index.get(parent.as_str()).copied(),
        None => {
          if index > 0 {
            Some(index - 1)
          } else {
            None
          }
        }
      };
    }
    path.reverse();
    if path.iter().any(|node| node.id.starts_with("legacy-")) {
      return None;
    }
    if path.len() < recent.len() {
      return None;
    }
    let start = path.len() - recent.len();
    for (node, message) in path[start..].iter().zip(recent.iter()) {
      if &node.message != message {
        return None;
      }
    }
    Some(path[start..].iter().map(|node| node.id.clone()).collect())
  }

  /// 摘要失败 / 滑窗回退路径的状态更新（不覆盖好缓存的 last_summary）。
  pub(crate) fn apply_no_summary_state(
    &self,
    key: &str,
    estimated: usize,
    truncated: usize,
    config: &CompactionConfig,
  ) {
    if let Some(mut state) = self.states.get_mut(key) {
      state.last_trigger_tokens = estimated;
      state.cooldown_checks_left = config.cooldown_checks;
      state.last_truncated = truncated;
      state.summary_age_checks = state.summary_age_checks.saturating_add(1);
      // 不改动 last_summary / last_summary_json / checkpoint_fingerprint——保留上次成功缓存
      tracing::debug!(
        session_key = %key,
        estimated,
        truncated,
        cooldown = config.cooldown_checks,
        "compaction state updated on no-summary path"
      );
    }
  }

  /// 从被移出 prefix 的消息中采集文件变更。
  ///
  /// 按 `tool_call_id` 把 `ToolCall` 与 `ToolResultMessage` 配对，判定
  /// 成功必须以结果消息为准：结果成功（`is_error == false`）且工具名在
  /// 白名单内才更新——`write` / `edit` 记 `modified`，`read` / `glob` /
  /// `ls` 记 `seen`；路径取参数的 `path` / `target` 字段。失败结果不
  /// 升级：路径此前已存在则保持原状态，此前不存在则不新增。白名单外
  /// 工具（含 grep——pattern 是正则不是路径）不采集。
  ///
  /// 更新是幂等合并，每次压缩尝试（含摘要失败的尝试）都先更新再走摘要
  /// 流程，摘要失败回退不清空。容量超限（[`TRACKED_FILES_CAP`]）按
  /// `last_seen_seq` 最小者淘汰。返回 Critical Context 提示文本（空表
  /// 返回空串）。
  pub(crate) fn update_tracked_files(
    &self,
    key: &str,
    prefix: &[Message],
  ) -> String {
    // 收集调用：tool_call_id → (工具名, 路径参数)
    let mut calls: HashMap<&str, (&str, Option<String>)> = HashMap::new();
    for message in prefix {
      if let Message::Assistant(assistant) = message {
        for block in &assistant.content {
          if let Content::ToolCall(call) = block {
            calls.insert(
              call.id.as_str(),
              (call.name.as_str(), extract_path_arg(&call.arguments)),
            );
          }
        }
      }
    }

    // 只采集成功结果对应的白名单调用；失败跳过（不升级、不新增）
    let mut updates: Vec<(String, FileTrackStatus)> = Vec::new();
    for message in prefix {
      if let Message::ToolResult(result) = message {
        let Some((tool, path)) = calls.get(result.tool_call_id.as_str()) else {
          continue;
        };
        let Some(status) = track_status_for(tool) else {
          continue;
        };
        if result.is_error {
          continue;
        }
        if let Some(path) = path {
          updates.push((path.clone(), status));
        }
      }
    }

    let mut state = self.states.entry(key.to_string()).or_default();
    for (path, status) in updates {
      let seq = state.file_track_seq;
      state.file_track_seq += 1;
      let entry = state.tracked_files.entry(path).or_insert(FileTrack {
        status: FileTrackStatus::Seen,
        last_seen_seq: seq,
      });
      entry.last_seen_seq = seq;
      // modified 不降级：仅升级，seen 刷新只更新淘汰序
      if status == FileTrackStatus::Modified {
        entry.status = FileTrackStatus::Modified;
      }
    }
    // 容量淘汰：按 seq 最小者先出（「最近访问」语义靠 seq 字段实现）
    while state.tracked_files.len() > TRACKED_FILES_CAP {
      let victim = state
        .tracked_files
        .iter()
        .min_by_key(|(_, track)| track.last_seen_seq)
        .map(|(path, _)| path.clone());
      let Some(victim) = victim else {
        break;
      };
      state.tracked_files.remove(&victim);
    }
    let hint = tracked_files_hint(&state.tracked_files);
    drop(state);
    hint
  }

  /// 冷却 / 滞回期复用 last_summary（不调 LLM，+ 过期提示）。
  ///
  /// 若此前无摘要则退化为纯滑窗 + fallback 提示；有摘要则注入该摘要，
  /// 并在摘要已存在多轮时追加过期提示（`summary_age_checks` 递增）。
  pub(crate) fn reuse_summary(
    &self,
    session_key: &str,
    prefix: &[Message],
    recent: &[Message],
    state: &CompactionState,
    reason: CompactionReason,
  ) -> CompactionOutcome {
    // 冷却判定次数递减已在判定时完成（本轮设值不递减，下轮先减）；
    // 这里只维护摘要年龄与 truncated 可观测值
    if let Some(mut current) = self.states.get_mut(session_key) {
      if reason == CompactionReason::CooldownSuppressed
        && current.cooldown_checks_left > 0
      {
        current.cooldown_checks_left -= 1;
      }
      current.summary_age_checks = current.summary_age_checks.saturating_add(1);
      current.last_truncated = prefix.len();
    }

    match &state.last_summary {
      Some(summary) => {
        let age = state.summary_age_checks.saturating_add(1);
        tracing::info!(
          session_key = %session_key,
          reason = ?reason,
          truncated = prefix.len(),
          age_turns = age,
          "compaction suppressed; reusing last summary"
        );
        CompactionOutcome {
          messages: recent.to_vec(),
          summary: Some(summary.clone()),
          truncated: prefix.len(),
          reason,
          rebuild: false,
          fallback_hint: false,
          outdated_hint: (age > 1).then_some(age),
          compressed_tokens: estimate_tokens(prefix),
        }
      }
      None => {
        tracing::warn!(
          session_key = %session_key,
          reason = ?reason,
          truncated = prefix.len(),
          "compaction suppressed but no last summary; falling back"
        );
        CompactionOutcome {
          messages: recent.to_vec(),
          summary: None,
          truncated: prefix.len(),
          reason,
          rebuild: false,
          fallback_hint: true,
          outdated_hint: None,
          compressed_tokens: estimate_tokens(prefix),
        }
      }
    }
  }
}
