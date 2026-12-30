use super::*;

impl JsonlSessionStore {
  /// 追加一条回合闭合标记。
  ///
  /// 回合收尾（成功全量落盘或失败补写完成）后写入；回放侧据此判定
  /// 该 `run_id` 的 `partial` 快照可安全忽略。文件不存在时自动补
  /// meta 首行（零产出回合也产生闭合语义）。
  ///
  /// # Errors
  ///
  /// 键编码 / 目录创建 / 序列化 / 写入失败 → `agent.session_create_failed`。
  pub async fn append_run_end(
    &self,
    key: &str,
    run_id: &str,
  ) -> RiboResult<()> {
    let hash = Self::session_hash(key)?;
    let lock = self.write_lock(&hash);
    let _guard = lock.lock().await;

    let mut file = self.open_for_append(key, &hash).await?;

    let record = WriteRecord {
      v: RECORD_VERSION,
      body: WriteBody::RunEnd {
        run_id,
        created_at: now_ms(),
      },
    };
    let line = serde_json::to_string(&record).map_err(|err| {
      session_create_failed(key, format!("serialize run_end record: {err}"))
    })?;

    let mut buffer = String::new();
    buffer.push_str(&line);
    buffer.push('\n');

    file.write_all(buffer.as_bytes()).await.map_err(|err| {
      session_create_failed(key, format!("append run_end record: {err}"))
    })?;
    file.sync_all().await.map_err(|err| {
      session_create_failed(key, format!("sync run_end record: {err}"))
    })?;

    tracing::info!(
      session_key = %key,
      run_id = %run_id,
      "run end marker appended"
    );
    Ok(())
  }

  /// 追加一条命名快照记录。
  ///
  /// 快照是节点标签，不进转录：`load` 回放忽略该记录（本程序按已知
  /// 类型静默跳过；旧程序记 `UnknownRecordType` 诊断不中断回放）。
  /// 重名允许——[`list_snapshots`](Self::list_snapshots) 按文件序返回，
  /// 展示方取同名最后一条为最新。文件不存在时自动补 meta 首行。
  ///
  /// # Errors
  ///
  /// 键编码 / 目录创建 / 序列化 / 写入失败 → `agent.session_create_failed`。
  pub async fn append_snapshot(
    &self,
    key: &str,
    name: &str,
    node_id: &str,
  ) -> RiboResult<()> {
    let hash = Self::session_hash(key)?;
    let lock = self.write_lock(&hash);
    let _guard = lock.lock().await;

    let mut file = self.open_for_append(key, &hash).await?;

    let record = WriteRecord {
      v: RECORD_VERSION,
      body: WriteBody::Snapshot {
        name,
        node_id,
        ts: now_ms(),
        run_id: SNAPSHOT_RUN_ID,
      },
    };
    let line = serde_json::to_string(&record).map_err(|err| {
      session_create_failed(key, format!("serialize snapshot record: {err}"))
    })?;

    let mut buffer = String::new();
    buffer.push_str(&line);
    buffer.push('\n');

    file.write_all(buffer.as_bytes()).await.map_err(|err| {
      session_create_failed(key, format!("append snapshot record: {err}"))
    })?;
    file.sync_all().await.map_err(|err| {
      session_create_failed(key, format!("sync snapshot record: {err}"))
    })?;

    tracing::info!(
      session_key = %key,
      snapshot = %name,
      node_id = %node_id,
      "snapshot record appended"
    );
    Ok(())
  }

  /// 列出会话的全部命名快照（文件序，`line` 递增）。
  ///
  /// 复用回放解析（损坏行容错规则与 [`load`](Self::load) 一致）；
  /// 文件不存在返回空列表。
  ///
  /// # Errors
  ///
  /// 文件读取失败 → `agent.context_build_error`。
  pub async fn list_snapshots(
    &self,
    key: &str,
  ) -> RiboResult<Vec<SessionSnapshot>> {
    let path = self.session_path(key)?;
    if !fs::try_exists(&path).await.unwrap_or(false) {
      return Ok(Vec::new());
    }
    let content = fs::read_to_string(&path).await.map_err(|err| {
      context_build_error(key, format!("read session file: {err}"))
    })?;
    Ok(Self::collect_replay(key, &content).snapshots)
  }

  /// 打开会话文件追加写（逐键锁由调用方持有）。
  ///
  /// 首次写入前创建文件并写首行 meta；调用方已持写锁，内部不再拿锁。
  pub(crate) async fn open_for_append(
    &self,
    key: &str,
    hash: &str,
  ) -> RiboResult<tokio::fs::File> {
    self
      .create_session(key, &SessionMeta::user(key.to_string(), now_ms()))
      .await?;
    let path = self.session_path_from_hash(hash);
    OpenOptions::new()
      .create(true)
      .append(true)
      .open(&path)
      .await
      .map_err(|err| {
        session_create_failed(key, format!("open session file: {err}"))
      })
  }

  /// 读取最后一条有效的摘要旁路记录。
  ///
  /// 损坏 / 字段非法 / 指纹解析失败的记录记 `StaleCompaction` 诊断并跳过，
  /// 返回最后一条有效记录；不存在返回 `Ok(None)`。
  ///
  /// # Errors
  ///
  /// 文件读取失败 → `agent.context_build_error`。
  pub async fn load_compaction(
    &self,
    key: &str,
  ) -> RiboResult<Option<CompactionCache>> {
    let path = self.session_path(key)?;
    if !fs::try_exists(&path).await.unwrap_or(false) {
      return Ok(None);
    }
    let content = fs::read_to_string(&path).await.map_err(|err| {
      context_build_error(key, format!("read session file: {err}"))
    })?;

    let mut latest = None;
    for raw in content.lines() {
      let trimmed = raw.trim();
      if trimmed.is_empty() {
        continue;
      }
      let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed) else {
        tracing::debug!(session_key = %key, "non-JSON line skipped in compaction scan");
        continue;
      };
      if value.get("type").and_then(serde_json::Value::as_str)
        != Some("compaction")
      {
        continue;
      }
      match serde_json::from_value::<CompactionRecord>(value) {
        Ok(record) => match record.checkpoint.parse::<u64>() {
          Ok(checkpoint) => {
            latest = Some(CompactionCache {
              last_summary: record.summary,
              checkpoint_fingerprint: checkpoint,
              summarizer_model: record.model,
              generated_at: record.ts,
              summary_json: record.summary_json,
            });
          }
          Err(_) => tracing::warn!(
            session_key = %key,
            "compaction record has invalid checkpoint fingerprint"
          ),
        },
        Err(err) => tracing::warn!(
          session_key = %key,
          error = %err,
          "compaction record corrupt; ignored"
        ),
      }
    }
    Ok(latest)
  }

  /// 回放会话（默认沿当前活跃叶节点的祖先链构建转录）。
  ///
  /// 「活跃叶」= 文件中最后一条 message 记录。线性会话下与既有全量回放
  /// 等价；分支会话下只返回当前分支路径，旁路分支记录保留在日志中，
  /// 可由 [`list_leaves`](Self::list_leaves) / [`load_leaf`](Self::load_leaf)
  /// 检索。未闭合且无任何 message 记录的中断回合仍以 partial 兜底恢复。
  ///
  /// # Errors
  ///
  /// 打开 / 读取文件失败 → `agent.context_build_error`
  /// （回放失败即历史上下文不可恢复，属上下文装配路径）。
  pub async fn load(&self, key: &str) -> RiboResult<SessionReplay> {
    self.load_impl(key, None).await
  }

  /// 按指定节点（叶或任意历史节点）回溯历史路径；传入非叶节点即得到「到该节点为止」的前缀。
  ///
  /// 与 [`load`](Self::load) 的差别：**不追加 partial 恢复消息**——快照
  /// 属于当前活跃回合，不应混入指定历史节点的视图。
  ///
  /// # Errors
  ///
  /// 文件读取失败或 `leaf_id` 不存在 → `agent.context_build_error`。
  pub async fn load_leaf(
    &self,
    key: &str,
    leaf_id: &str,
  ) -> RiboResult<SessionReplay> {
    self.load_impl(key, Some(leaf_id)).await
  }

  /// 列出全部消息节点（含分支旁路），按文件序。
  ///
  /// 旧记录无 `id` 时合成 `legacy-{line}`；无 `parent_id` 时按文件序
  /// 解析为前一条消息的子节点。调用方可用返回的 `id` 作为分支写入的
  /// `parent_id` 或 [`load_leaf`](Self::load_leaf) 的叶标识。
  ///
  /// # Errors
  ///
  /// 文件读取失败 → `agent.context_build_error`。
  pub async fn list_nodes(&self, key: &str) -> RiboResult<Vec<MessageNode>> {
    let path = self.session_path(key)?;
    if !fs::try_exists(&path).await.unwrap_or(false) {
      return Ok(Vec::new());
    }
    let content = fs::read_to_string(&path).await.map_err(|err| {
      context_build_error(key, format!("read session file: {err}"))
    })?;
    Ok(Self::collect_replay(key, &content).nodes)
  }

  /// 列出全部叶节点 id（被任意节点 `parent_id` 引用者以外），按文件序。
  ///
  /// # Errors
  ///
  /// 文件读取失败 → `agent.context_build_error`。
  pub async fn list_leaves(&self, key: &str) -> RiboResult<Vec<String>> {
    let nodes = self.list_nodes(key).await?;
    let parents: HashSet<String> = nodes
      .iter()
      .filter_map(|node| node.parent_id.clone())
      .collect();
    Ok(
      nodes
        .into_iter()
        .filter(|node| !parents.contains(&node.id))
        .map(|node| node.id)
        .collect(),
    )
  }

  pub(crate) async fn load_impl(
    &self,
    key: &str,
    leaf_id: Option<&str>,
  ) -> RiboResult<SessionReplay> {
    let hash = Self::session_hash(key)?;
    let path = self.session_path_from_hash(&hash);

    // 文件不存在 = 空历史（首次会话的正常路径，不报错）；
    // 但显式指定叶节点时不存在即错误，避免静默返回空转录。
    if !fs::try_exists(&path).await.unwrap_or(false) {
      if let Some(leaf) = leaf_id {
        return Err(context_build_error(
          key,
          format!("leaf id not found: {leaf}"),
        ));
      }
      return Ok(SessionReplay::default());
    }

    let content = fs::read_to_string(&path).await.map_err(|err| {
      context_build_error(key, format!("read session file: {err}"))
    })?;
    let collected = Self::collect_replay(key, &content);

    let mut replay = SessionReplay {
      diagnostics: collected.diagnostics,
      compaction: collected.compaction,
      ..SessionReplay::default()
    };

    // 分支回溯：按 id 找叶节点，沿 parent_id 逐级回溯，
    // 反序得到根→叶的完整路径。visited 防止手工构造的环导致死循环。
    let index_by_id: HashMap<String, usize> = collected
      .nodes
      .iter()
      .enumerate()
      .map(|(index, node)| (node.id.clone(), index))
      .collect();
    let leaf_index = match leaf_id {
      Some(id) => Some(index_by_id.get(id).copied().ok_or_else(|| {
        context_build_error(key, format!("leaf id not found: {id}"))
      })?),
      None => collected.nodes.len().checked_sub(1),
    };
    let mut path_nodes = Vec::new();
    if let Some(mut cursor) = leaf_index {
      let mut visited = HashSet::new();
      while let Some(node) = collected.nodes.get(cursor) {
        if !visited.insert(cursor) {
          break;
        }
        path_nodes.push(node.clone());
        match node.parent_id.as_ref() {
          Some(parent) => match index_by_id.get(parent) {
            Some(&index) => cursor = index,
            None => break,
          },
          None => break,
        }
      }
    }
    path_nodes.reverse();
    // 活跃叶路径携带各自行号：与 partial 恢复消息按行号合并，保证中断
    // 回合的恢复消息位于其后新回合的 message 之前。
    let mut events: Vec<(usize, Message)> = path_nodes
      .into_iter()
      .map(|node| (node.line, node.message))
      .collect();

    // 仅默认（活跃叶）视图追加 partial 恢复；指定历史叶时快照与
    // 该路径无关，不混入（见 load_leaf 文档）。
    if leaf_id.is_none() {
      let mut recovered_count = 0usize;
      for (line, run_id, messages) in &collected.partials {
        // 闭合回合：message 记录已完整落盘，快照可安全忽略
        if collected.completed_runs.contains(run_id) {
          continue;
        }
        // 未闭合但已有 message 记录：全量落盘或补写完成（仅 run_end
        // 写失败窗口），message 为权威、忽略快照——避免快照与补写
        // 消息重叠造成重复
        if collected.message_run_ids.contains(run_id) {
          continue;
        }
        // 中断回合：无任何 message 记录，以快照恢复
        recovered_count += 1;
        events.reserve(messages.len());
        for message in messages {
          events.push((*line, message.clone()));
        }
        replay.diagnostics.push(ReplayDiagnostic {
          line: *line,
          code: ReplayDiagnosticCode::InterruptedRunRecovered,
        });
      }
      if recovered_count > 0 {
        tracing::warn!(
          session_key = %key,
          recovered_runs = recovered_count,
          "recovered interrupted runs from partial snapshots"
        );
      }
    }
    // 稳定排序：同快照的多条恢复消息保持快照内顺序；指定历史叶视图
    // 只有节点链消息，行号天然递增，排序结果与原回溯顺序一致。
    events.sort_by_key(|(line, _)| *line);
    replay.messages = events.into_iter().map(|(_, message)| message).collect();

    // TornTail 物理截断自愈：坏行永久留在文件里会让
    // 每次回放都重复报诊断，且后续 append 会在半行之后继续追加。
    if collected.torn_tail {
      self.truncate_torn_tail(key, &hash, &path, &content).await;
    }

    if !replay.diagnostics.is_empty() {
      tracing::warn!(
        session_key = %key,
        messages = replay.messages.len(),
        diagnostics = replay.diagnostics.len(),
        "session replay completed with diagnostics"
      );
    } else {
      tracing::info!(
        session_key = %key,
        messages = replay.messages.len(),
        "session replay loaded"
      );
    }
    Ok(replay)
  }

  /// 会话文件的磁盘路径（诊断与测试使用；回放按行解析）。
  ///
  /// # Errors
  ///
  /// 空键返回 `agent.session_create_failed`。
  pub fn session_file_path(&self, key: &str) -> RiboResult<PathBuf> {
    self.session_path(key)
  }
}
