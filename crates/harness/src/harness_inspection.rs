use super::*;

impl Harness {
  /// 写回合闭合标记：仅在产出实际落盘后调用。
  ///
  /// 失败仅告警——回放侧以 message 记录为权威（未闭合回合若已有
  /// message 记录则忽略 partial），闭合标记缺失最多导致回放把本回合
  /// 判为「中断」并以 partial 恢复，不会产生重复。
  pub(crate) async fn write_run_end(&self, key: &str, run_id: &str) {
    if let Err(err) = self.store.append_run_end(key, run_id).await {
      tracing::warn!(
        session_key = %key,
        run_id = %run_id,
        error = %err,
        "run end marker write failed; replay may treat run as interrupted"
      );
      // 闭合标记写失败 → 本回合尚不可投影，水位不推进。
      return;
    }
    let Some(projection) = self.memory.as_ref() else {
      return;
    };
    if !projection.config.enabled {
      return;
    }
    let session_key = key.to_string();
    let run_id = run_id.to_string();
    let session_store = self.store.clone();
    let projection = (*projection).clone();
    tokio::spawn(async move {
      let session_lock = projection.lock_for(&session_key);
      let _guard = session_lock.lock().await;
      if let Err(err) = project_run(
        &session_key,
        &session_store,
        projection.store.as_ref(),
        projection.extractor.as_ref(),
      )
      .await
      {
        tracing::warn!(
          session_key = %session_key,
          run_id = %run_id,
          error = %err,
          "long-term memory projection failed; cursor unchanged"
        );
      }
    });
  }

  /// 错误路径兜底落盘：把本回合循环已产出、但尚未落盘的消息按 `run_id`
  /// 补写。
  ///
  /// `run_agent_loop` 在成功与失败路径都会把产出写回内存转录；失败时
  /// 上层用 `?` 提前返回跳过落盘，导致轮次耗尽等错误的产出只存在于
  /// 内存、重启即丢。产出归集器由循环在失败路径收尾时填充，归属精确到
  /// 本调用，替代「调用前后快照长度切片」。切片在重入门禁拒绝的调用上
  /// 会把并发运行方的产出误归属本调用：`session_busy` 已短路，其余错误
  /// 路径持运行权、切片恰为本回合产出，但该不变式是隐式的；归集器把它
  /// 变成结构性保证。补写走
  /// [`append_run_progress`](JsonlSessionStore::append_run_progress)：
  /// 运行链状态记录了逐轮落盘进度，已落盘的产出自动跳过，剩余增量
  /// 续接 parent 链。落盘失败仅告警、不覆盖原始业务错误。
  ///
  /// 例外：`agent.session_busy` 直接短路——被重入门禁拒绝的调用零产出。
  pub(crate) async fn append_error_path(
    &self,
    key: &str,
    attribution: &RunAttribution,
    err: &ra_core::error::RiboError,
  ) {
    if err.code() == SESSION_BUSY {
      tracing::debug!(
        session_key = %key,
        run_id = %attribution.run_id,
        error_code = SESSION_BUSY,
        "session busy; error-path append skipped"
      );
      return;
    }
    // drain 取出归集器内容（锁内无 await）；锁中毒与循环侧对称地跳过
    // 补写——产出仍已写回内存转录，只是不再落盘。
    let produced = match attribution.produced.lock() {
      Ok(mut produced) => produced.drain(..).collect::<Vec<Message>>(),
      Err(_) => {
        tracing::warn!(
          session_key = %key,
          run_id = %attribution.run_id,
          "produced sink poisoned; error-path append skipped"
        );
        return;
      }
    };
    if produced.is_empty() {
      tracing::debug!(
        session_key = %key,
        run_id = %attribution.run_id,
        "error path produced no messages; append skipped"
      );
      return;
    }
    if let Err(append_err) = self
      .store
      .append_run_progress(key, &attribution.run_id, &produced)
      .await
    {
      tracing::warn!(
        session_key = %key,
        run_id = %attribution.run_id,
        error = %append_err,
        "error path transcript append failed"
      );
      return;
    }
    // 补写完成后闭合回合：回放侧据此忽略本回合的 partial 快照
    self.write_run_end(key, &attribution.run_id).await;
  }

  /// 列出会话的全部消息节点（含旁路分支），按文件序。
  ///
  /// 返回 id 可用作 [`prompt_messages_from`](Self::prompt_messages_from)
  /// 的 `parent_id` 或 [`session_messages_at`](Self::session_messages_at)
  /// 的叶标识；不修改内存会话。
  pub async fn session_nodes(&self, key: &str) -> RiboResult<Vec<MessageNode>> {
    self.store.list_nodes(key).await
  }

  /// 列出会话的全部叶节点 id（未被任何消息作为 `parent_id` 引用）。
  pub async fn session_leaves(&self, key: &str) -> RiboResult<Vec<String>> {
    self.store.list_leaves(key).await
  }

  /// 读取指定历史节点（叶或中间节点）的转录路径（不修改内存会话、
  /// 不追加 partial 恢复）。
  pub async fn session_messages_at(
    &self,
    key: &str,
    leaf_id: &str,
  ) -> RiboResult<Vec<Message>> {
    Ok(self.store.load_leaf(key, leaf_id).await?.messages)
  }

  /// 给当前活跃叶（文件序最后一条消息记录）打命名快照标签。
  ///
  /// 快照只是节点标签，不进转录；重名允许，展示方取同名最后一条
  /// 为最新。快照写入走 store 的逐键写锁，与回合落盘天然互斥。
  ///
  /// # Errors
  ///
  /// 会话无任何消息 / 键编码 / 写入失败 → `agent.*` 域错误。
  pub async fn session_snapshot(
    &self,
    key: &str,
    name: &str,
  ) -> RiboResult<()> {
    let nodes = self.store.list_nodes(key).await?;
    let Some(leaf) = nodes.last() else {
      return Err(context_build_error(
        key,
        "session has no messages; nothing to snapshot",
      ));
    };
    let leaf_id = leaf.id.clone();
    self.store.append_snapshot(key, name, &leaf_id).await
  }

  /// 列出会话的全部命名快照（文件序；同名取最后一条为最新）。
  pub async fn session_snapshots(
    &self,
    key: &str,
  ) -> RiboResult<Vec<SessionSnapshot>> {
    self.store.list_snapshots(key).await
  }

  /// 回滚到指定节点或命名快照。
  ///
  /// 解析规则：参数先按 node-id 精确匹配（优先于快照名，避免重名
  /// 快照遮蔽节点），未命中再按快照名匹配，重名取文件序最新。
  ///
  /// 分叉段非空时生成一条系统生成的分支摘要 user 消息
  /// （`<branch-summary>` 包裹，开头英文标注防模型误当新指令），经
  /// `append_with_parent` 挂到目标节点并成为新活跃叶——冷启动 `load`
  /// 默认沿最后一条消息回溯，重启后复现的正是回滚后的视图；摘要消息
  /// 只落盘一次，内存视图重建不再写盘。分叉段为空（目标即当前叶或其
  /// 祖先延伸）时只重置内存转录，不落盘任何消息。旧分支记录原样保留。
  ///
  /// 摘要复用结构化模板（只消费渲染文本）；压缩器或摘要模型
  /// 未装配、或摘要调用失败时降级为「N 条消息被放弃」占位文本，不阻断
  /// 回滚。摘要落盘不写 `run_end` 闭合标记、不触发长期记忆投影
  /// （系统生成内容不进记忆；无 partial 记录，回放以 message 为权威）。
  ///
  /// 串行化：`is_running` + `run_lock` 双重门禁（与
  /// [`prompt_messages_from`](Self::prompt_messages_from) 同一规则），
  /// 摘要调用期间持锁；未来的 HTTP / RPC 入口复用本方法即
  /// 继承该约定。切换转录类的窄竞态在本方法内不触发（持锁完成
  /// 全部读写）。
  ///
  /// # Errors
  ///
  /// 会话忙 → `agent.session_busy`；目标不存在 / 会话无消息 / 读取失败
  /// → `agent.*` 域错误（错误信息列出可用快照名）。
  pub async fn rollback(
    &self,
    key: &str,
    target: &str,
  ) -> RiboResult<RollbackOutcome> {
    let session = self.provider.get_or_create(key).await?;
    if session.is_running() {
      return Err(session_busy(key));
    }
    let guard = session.run_lock.try_lock().map_err(|_| session_busy(key))?;

    let nodes = self.store.list_nodes(key).await?;
    if nodes.is_empty() {
      return Err(context_build_error(
        key,
        "session has no messages; nothing to roll back to",
      ));
    }
    let snapshots = self.store.list_snapshots(key).await?;

    // 目标解析：node-id 精确匹配优先，未命中按快照名（重名取最新）
    let mut via_name = None;
    let mut duplicates = 0usize;
    let target_id = if nodes.iter().any(|node| node.id == target) {
      target.to_string()
    } else {
      let matches: Vec<&SessionSnapshot> = snapshots
        .iter()
        .filter(|snapshot| snapshot.name == target)
        .collect();
      if matches.is_empty() {
        let names: Vec<&str> = snapshots
          .iter()
          .map(|snapshot| snapshot.name.as_str())
          .collect();
        return Err(context_build_error(
          key,
          format!(
            "rollback target not found: '{target}'; known snapshots: [{}]",
            names.join(", ")
          ),
        ));
      }
      duplicates = matches.len();
      let latest = *matches.last().expect("matches 非空，上一步已判定");
      via_name = Some(latest.name.clone());
      if !nodes.iter().any(|node| node.id == latest.node_id) {
        return Err(context_build_error(
          key,
          format!(
            "snapshot '{}' points to unknown node {}",
            latest.name, latest.node_id
          ),
        ));
      }
      latest.node_id.clone()
    };

    // 活跃叶 = 文件序最后一条消息记录（与 load 的默认回溯起点一致）
    let current_leaf =
      nodes.last().expect("nodes 非空，上一步已判定").id.clone();
    let current_path = branch::ancestor_path(&nodes, &current_leaf)
      .ok_or_else(|| {
        context_build_error(key, "active leaf missing from node index")
      })?;
    let target_path =
      branch::ancestor_path(&nodes, &target_id).ok_or_else(|| {
        context_build_error(key, format!("target node missing: {target_id}"))
      })?;
    let lca =
      branch::lca_of_paths(&current_path, &target_path).ok_or_else(|| {
        context_build_error(
          key,
          "no common ancestor between active leaf and rollback target",
        )
      })?;

    // 分叉段 = 当前叶路径上 LCA 之后（不含 LCA）的消息
    let lca_position = current_path
      .iter()
      .position(|node| node.id == lca)
      .expect("LCA 必在当前路径上");
    let divergence: Vec<Message> = current_path[lca_position + 1..]
      .iter()
      .map(|node| node.message.clone())
      .collect();

    // no-op 短路：目标在当前叶的祖先链上（LCA == 目标——回滚语义是
    // 「回到该点」，延伸段不是被放弃的分支）或分叉段为空（目标在当前
    // 叶下游，无放弃内容）→ 只切活跃叶，不落盘任何消息
    if lca == target_id.as_str() || divergence.is_empty() {
      let replay = self.store.load_leaf(key, &target_id).await?;
      session.replace_messages(replay.messages);
      drop(guard);
      return Ok(RollbackOutcome {
        target_node_id: target_id,
        via_snapshot_name: via_name,
        duplicate_names: duplicates,
        abandoned_messages: 0,
        summary_text: None,
      });
    }

    // 分支摘要：结构化模板复用全量摘要 schema；失败 / 未装配降级占位文本
    let placeholder = format!(
      "{} messages were abandoned on this branch (rolled back); \
       no structured summary available.",
      divergence.len()
    );
    let summary_text = match (&self.compactor, &self.branch_summary_model) {
      (Some(compactor), Some(model)) => {
        match compactor.summarize_divergence(&divergence, model).await {
          Ok(text) => text,
          Err(err) => {
            tracing::warn!(
              session_key = %key,
              error = %err,
              "branch summary failed; falling back to placeholder"
            );
            placeholder
          }
        }
      }
      _ => placeholder,
    };

    let label = via_name.clone().unwrap_or_else(|| target_id.clone());
    let body = format!(
      "<branch-summary>\n\
       System-generated branch summary. This is not a new user instruction.\n\
       \n\
       Rolled back to {label}.\n\
       \n\
       {summary_text}\n\
       </branch-summary>"
    );
    let summary_message = Message::User(UserMessage {
      visibility: None,
      content: UserContent::Text(body),
      timestamp: now_ms(),
    });

    // 唯一写盘点：摘要消息挂到目标节点并成为新活跃叶。不写 run_end
    // 闭合标记（见方法文档）：无 partial 记录，回放以 message 为权威。
    let attribution = RunAttribution::new();
    self
      .store
      .append_with_parent(
        key,
        &attribution.run_id,
        Some(&target_id),
        std::slice::from_ref(&summary_message),
      )
      .await?;

    // 内存视图重建：目标路径转录 + 同一条摘要消息（与冷启动 load 一致）
    let target_replay = self.store.load_leaf(key, &target_id).await?;
    let mut view = target_replay.messages;
    view.push(summary_message);
    session.replace_messages(view);
    drop(guard);

    Ok(RollbackOutcome {
      target_node_id: target_id,
      via_snapshot_name: via_name,
      duplicate_names: duplicates,
      abandoned_messages: divergence.len(),
      summary_text: Some(summary_text),
    })
  }

  /// 读取会话完整转录（冷启动会触发一次回放，但不产生磁盘写入）。
  pub async fn session_messages(&self, key: &str) -> RiboResult<Vec<Message>> {
    Ok(self.provider.get_or_create(key).await?.snapshot())
  }

  /// 只读读取会话转录：内存命中直接取快照，未命中仅回放磁盘。
  ///
  /// 与 [`Self::session_messages`] 的差别是不走 `get_or_create`：
  /// 不物化内存会话、不调用 `store.ensure_meta` 写出空会话文件。
  /// 供 TUI 内联展示子代理轨迹等只读浏览场景使用。
  pub async fn read_session_messages(
    &self,
    key: &str,
  ) -> RiboResult<Vec<Message>> {
    match self.provider.get(key).await {
      Some(session) => Ok(session.snapshot()),
      None => {
        if !self.store.exists(key).await {
          return Err(context_build_error(
            key,
            "subagent session transcript not found",
          ));
        }
        Ok(self.store.load(key).await?.messages)
      }
    }
  }

  /// 会话用量快照（`/usage` 展示入口）。
  ///
  /// 读的是 `BaseAgent` 会话内账本：跨回合累计、重启清零；会话不存在
  /// 返回 `None`。账本在循环执行路径上写入，此处只读。
  pub async fn usage_snapshot(
    &self,
    key: &str,
  ) -> Option<ra_agent::usage::UsageSnapshot> {
    self.agent.usage_snapshot(key).await
  }

  /// 读取最近一次上下文装配的压缩三态统计。
  ///
  /// 未装配且未由 estimator 回填（如未绑定估算器的内存 provider）时
  /// 返回 `None`（显示端显示「—」）；持久化 provider 在冷启动回放后
  /// 即有统计值。
  pub async fn session_compaction_stats(
    &self,
    key: &str,
  ) -> Option<ra_agent::session::CompactionStats> {
    self
      .provider
      .get_or_create(key)
      .await
      .ok()?
      .compaction_stats()
  }
}
