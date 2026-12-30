use super::*;

impl<S: LineSource + Send + 'static> Repl<S> {
  /// `/snapshot <name>`：给当前活跃叶打命名快照标签。
  ///
  /// 运行中拒绝——快照指向的「会话末尾」随回合产出漂移，分支操作
  /// 串行化的落地形态。
  pub(crate) async fn handle_snapshot(&mut self, name: String) {
    if matches!(self.turn, TurnState::Running { .. }) {
      println!("回合进行中：/stop 取消后再打快照。");
      return;
    }
    match self
      .session
      .harness
      .session_snapshot(&self.current_key, &name)
      .await
    {
      Ok(()) => println!("快照 {name} 已保存（指向会话末尾）。"),
      Err(err) => println!("快照失败：{err}"),
    }
  }

  /// `/snapshots`：列出命名快照（重名取最新一条展示）。
  pub(crate) async fn handle_snapshots(&mut self) {
    let snapshots = match self
      .session
      .harness
      .session_snapshots(&self.current_key)
      .await
    {
      Ok(snapshots) => snapshots,
      Err(err) => {
        println!("读取快照失败：{err}");
        return;
      }
    };
    if snapshots.is_empty() {
      println!("（无快照，/snapshot <name> 打标）");
      return;
    }
    // 重名以文件序最后一条为最新；节点摘自行由 session_nodes 反查
    let nodes = self
      .session
      .harness
      .session_nodes(&self.current_key)
      .await
      .unwrap_or_default();
    let mut latest: std::collections::HashMap<
      &str,
      &ra_harness::SessionSnapshot,
    > = std::collections::HashMap::new();
    for snapshot in &snapshots {
      latest.insert(snapshot.name.as_str(), snapshot);
    }
    for (name, snapshot) in latest {
      let node = nodes
        .iter()
        .find(|node| node.id == snapshot.node_id)
        .map(|node| snapshot_preview(&node.message))
        .unwrap_or_else(|| "（节点不可见）".to_string());
      println!("{name} → {}｜{node}", snapshot.node_id);
    }
  }

  /// `/rollback <name|node-id>`：回滚到目标节点，旧分支保留。
  ///
  /// 运行中拒绝 + `Harness::rollback` 内 `session_busy` 双重门禁；
  /// 摘要文本直接展示（结构化六段或降级占位）。
  pub(crate) async fn handle_rollback(&mut self, target: String) {
    if matches!(self.turn, TurnState::Running { .. }) {
      println!("回合进行中：/stop 取消后再回滚。");
      return;
    }
    match self
      .session
      .harness
      .rollback(&self.current_key, &target)
      .await
    {
      Ok(outcome) => {
        if outcome.abandoned_messages == 0 {
          println!(
            "已回滚到 {}（无放弃内容，未生成摘要）。",
            outcome.target_node_id
          );
        } else {
          println!(
            "已回滚到 {}，放弃 {} 条消息（旧分支保留）。",
            outcome.target_node_id, outcome.abandoned_messages
          );
        }
        if outcome.duplicate_names > 1 {
          println!(
            "注意：{} 个同名快照，已回滚到最新。",
            outcome.duplicate_names
          );
        }
        if let Some(text) = &outcome.summary_text {
          println!("分支摘要：\n{text}");
        }
      }
      Err(err) => println!("回滚失败：{err}"),
    }
  }

  /// `/model [provider/]model`：查看或切换会话模型。
  ///
  /// 无参显示当前生效模型与来源（会话 override 或 routing.default）；
  /// 带参切换——provider 省略时沿用装配默认 provider。切换走
  /// `Harness::set_session_model`：可达模型集校验 + 运行中拒绝 +
  /// 落 `<model-switched>` 标签，重启回落默认（临时语义）。
  pub(crate) async fn handle_model(&mut self, arg: Option<String>) {
    let Some(spec) = arg else {
      match self
        .session
        .harness
        .session_model_override(&self.current_key)
        .await
      {
        Some((provider, model)) => {
          println!("当前模型：{provider}/{model}（会话内切换，重启回落默认）");
        }
        None => println!(
          "当前模型：{}/{}（routing.default）",
          self.session.provider_id, self.session.model_name
        ),
      }
      return;
    };
    let (provider, model) = match spec.split_once('/') {
      Some((p, m)) if !p.is_empty() && !m.is_empty() => {
        (p.to_string(), m.to_string())
      }
      _ => {
        // 只有 model 段：沿用装配默认 provider
        (self.session.provider_id.clone(), spec)
      }
    };
    match self
      .session
      .harness
      .set_session_model(&self.current_key, &provider, &model)
      .await
    {
      Ok(display) => println!("已切换到 {display}（临时生效，重启回落默认）。"),
      Err(err) => println!("切换失败：{err}"),
    }
  }

  /// `/status`：状态摘要（会话键 / 模式 / 在途回合 / 上下文三态）。
  ///
  /// 上下文三态（压缩前消息估算 / 已压缩占比 / 当前请求估算）读自最近一次
  /// 上下文装配写入会话的统计；未装配过显示 ctx: —。
  pub(crate) async fn print_status(&mut self) {
    let in_flight = matches!(self.turn, TurnState::Running { .. });
    let mode = match self.session.mode {
      ConfigMode::Real => "real",
      ConfigMode::Mock => "mock",
    };
    tracing::info!(
      session_key = %self.current_key,
      mode,
      in_flight,
      "status command invoked"
    );
    println!(
      "session: {} | mode: {mode} | in_flight: {in_flight} | warnings: {}",
      self.current_key,
      self.session.warnings.len()
    );
    // 三态：压缩前可见消息估算 token（不含 system prompt）；已压缩占其百分比；
    // 当前请求估算 token（system prompt + 压缩后消息）+ 占窗口百分比
    match self
      .session
      .harness
      .session_compaction_stats(&self.current_key)
      .await
    {
      Some(stats) => {
        let compressed_pct = if stats.total_tokens > 0 {
          stats.compressed_tokens as f64 / stats.total_tokens as f64 * 100.0
        } else {
          0.0
        };
        let window = self.session.context_window;
        let current_part = if window > 0 {
          format!(
            " ({:.0}%)",
            stats.current_tokens as f64 / window as f64 * 100.0
          )
        } else {
          String::new()
        };
        println!(
          "ctx: messages={} tokens | compressed={:.0}% | current={}{}",
          stats.total_tokens,
          compressed_pct,
          stats.current_tokens,
          current_part
        );
      }
      None => println!("ctx: —"),
    }
  }

  /// `/usage`：会话三维用量聚合（总量 / 模型 / 工具）。
  pub(crate) async fn print_usage(&mut self) {
    tracing::info!(
      session_key = %self.current_key,
      "usage command invoked"
    );
    let Some(snapshot) =
      self.session.harness.usage_snapshot(&self.current_key).await
    else {
      println!("usage: —（会话尚无用量）");
      return;
    };
    println!(
      "session: tokens={} cost={:.6} USD",
      snapshot.total.context_tokens(),
      snapshot.total.cost.total
    );
    for (model, usage) in &snapshot.by_model {
      println!(
        "  model {model}: tokens={} cost={:.6}",
        usage.context_tokens(),
        usage.cost.total
      );
    }
    for (tool, usage) in &snapshot.by_tool {
      println!(
        "  tool {tool}: calls={} ok={} failed={}",
        usage.calls, usage.succeeded, usage.failed
      );
    }
  }

  /// `/skills`：技能名 + 装配期诊断。
  pub(crate) fn print_skills(&self) {
    tracing::info!(
      session_key = %self.current_key,
      skills = self.session.skills.len(),
      diagnostics = self.session.skill_diagnostics.len(),
      "skills command invoked"
    );
    if self.session.skills.is_empty()
      && self.session.skill_diagnostics.is_empty()
    {
      println!("（无技能）");
      return;
    }
    for (name, origin) in self
      .session
      .skills
      .iter()
      .zip(self.session.skill_origins.iter())
    {
      let origin_label = match origin.as_str() {
        "project" => "来自项目".to_string(),
        "global" => "来自全局".to_string(),
        other if other.starts_with("plugin:") => {
          format!("来自插件 {}", &other["plugin:".len()..])
        }
        other => other.to_string(),
      };
      println!("skill: {name}（{origin_label}）");
    }
    for diagnostic in &self.session.skill_diagnostics {
      println!("diagnostic: {diagnostic}");
    }
  }

  /// `/sessions`：列出全部会话键（内存 ∪ 磁盘）。
  ///
  /// `&mut self`：async 方法跨 await 持有引用时，`&self` 会要求
  /// `Repl: Sync`（`Box<dyn Renderer + Send>` 非 Sync），导致 run 的
  /// future 失去 `Send`（E2E 需 spawn）。全部 async 方法统一 `&mut self`。
  pub(crate) async fn print_sessions(&mut self) {
    let keys = self.session.harness.list_sessions().await;
    if keys.is_empty() {
      println!("（无会话）");
      return;
    }
    println!("{}", keys.join(", "));
  }

  /// `/history [n]`：当前会话最近 n 条历史记录。
  pub(crate) async fn print_history(&mut self, n: usize) {
    let messages = match self
      .session
      .harness
      .session_messages(&self.current_key)
      .await
    {
      Ok(messages) => messages,
      Err(e) => {
        println!("读取历史失败：{e}");
        return;
      }
    };
    if messages.is_empty() {
      println!("（会话 {} 无历史）", self.current_key);
      return;
    }
    let skip = messages.len().saturating_sub(n);
    for message in &messages[skip..] {
      println!("{}", summarize_message(message));
    }
  }
}
