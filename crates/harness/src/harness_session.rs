use super::*;

impl Harness {
  /// 组装门面。
  ///
  /// `provider` 与 `store` 必须指向同一存储根目录；两处都持有 `Arc` 以避免
  /// 门面与 `BaseAgent` 生命周期不一致。逐轮落盘默认启用
  /// （[`CheckpointPolicy::default`]，每轮落盘、字节触发关闭）；自定义
  /// 阈值用 [`Harness::new_with_checkpoint_policy`]。
  pub fn new(
    agent: BaseAgent,
    provider: Arc<PersistentSessionProvider>,
    store: Arc<JsonlSessionStore>,
  ) -> Self {
    Self::new_with_checkpoint_policy(
      agent,
      provider,
      store,
      CheckpointPolicy::default(),
    )
  }

  /// 组装门面并自定义逐轮落盘策略。
  ///
  /// 循环在轮次边界（上一轮 `CheckingCancellation` 判定续跑之后、本轮
  /// `BuildingRequest` 之前）把截至当前的回合产出经 `StoreRunPersister`
  /// 增量写入会话 JSONL（跳过已落盘前缀、续接 parent 链）；回合收尾
  /// （成功补齐增量或错误补写）后追加 `type=run_end` 闭合标记。回放以
  /// `message` 记录为权威，仅进程中断且无任何 `message` 记录时以
  /// `type=partial` 快照恢复。
  pub fn new_with_checkpoint_policy(
    agent: BaseAgent,
    provider: Arc<PersistentSessionProvider>,
    store: Arc<JsonlSessionStore>,
    policy: CheckpointPolicy,
  ) -> Self {
    let agent = agent.with_checkpoint(CheckpointSink {
      policy,
      persister: Arc::new(StoreRunPersister {
        store: store.clone(),
      }),
    });
    Self {
      agent,
      provider,
      store,
      memory: None,
      compactor: None,
      branch_summary_model: None,
      reachable_models: HashSet::new(),
    }
  }

  /// 装配写后长期记忆投影。
  ///
  /// 仅当 `config.enabled` 时，回合闭合标记写成功后才 spawn 后台投影；
  /// `write_run_end` 本身无条件调用，memory 关闭期间仍积累可补投的闭合回合。
  /// 投影失败只告警，不改变回合结果；同一会话的投影按 `session_key` 串行化。
  pub fn with_memory_projection(
    mut self,
    store: Arc<dyn MemoryStore>,
    extractor: Arc<dyn MemoryExtractor>,
    config: MemoryConfig,
  ) -> Self {
    self.memory = Some(MemoryProjection {
      store,
      extractor,
      config,
      locks: Arc::new(DashMap::new()),
    });
    self
  }

  /// 装配分支摘要能力。
  ///
  /// `compactor` 与上下文装配（[`HarnessContext`]）共享同一
  /// `Arc<Compactor>`；`summarizer_model` 取压缩配置的
  /// `summarizer_model`——`None` 时回滚不生成结构化摘要，直接用
  /// 占位文本（与摘要失败降级同路径）。回滚只消费
  /// 「渲染文本」产物，不消费 `summary_json`（分支摘要无增量更新需求）。
  pub fn with_compactor(
    mut self,
    compactor: Arc<Compactor>,
    summarizer_model: Option<ra_provider::ids::ModelId>,
  ) -> Self {
    self.compactor = Some(compactor);
    self.branch_summary_model = summarizer_model;
    self
  }

  /// 注入可达模型集快照（builder 风格，消费并返回自身）。
  ///
  /// 由装配层在构造时从注册表汇总传入（Gateway 不提供运行期查询
  /// 接口）。空集 = 未配置，跳过快照校验。
  pub fn with_reachable_models(mut self, models: HashSet<ModelRef>) -> Self {
    self.reachable_models = models;
    self
  }

  /// 会话内运行时切换模型。
  ///
  /// 校验链：`(provider, model)` 先过可达模型集快照（未配置则跳过，
  /// 解析失败的输入直接按 `agent.model_not_found` 拒绝），再过运行态
  /// 双门禁（`is_running` + `run_lock.try_lock`，与回滚同规则）。
  /// 切换成功后：
  ///
  /// - 会话 override 生效于下一回合（内存态，重启回落默认）；
  /// - 落一条 `<model-switched>` 标签消息（与分支摘要同一套做法）：
  ///   写入 store 成为新活跃叶，并追加进内存转录，下一回合起模型
  ///   可见。标签文本自带临时语义说明，避免重启后历史误导。
  ///
  /// # Returns
  ///
  /// 切换后的展示标识 `provider/model`。
  ///
  /// # Errors
  ///
  /// - 模型不可达 → `agent.model_not_found`；
  /// - 会话运行中 → `agent.session_busy`；
  /// - 标签落盘失败 → `store.*` 域错误（override 已写，但转录与内存
  ///   视图不一致时以落盘错误为准上抛）。
  pub async fn set_session_model(
    &self,
    key: &str,
    provider: &str,
    model: &str,
  ) -> RiboResult<String> {
    let pid = ProviderId::parse(provider)
      .map_err(|_| model_not_found(provider, model))?;
    let mid =
      ModelId::parse(model).map_err(|_| model_not_found(provider, model))?;
    if !self.reachable_models.is_empty()
      && !self.reachable_models.contains(&(pid.clone(), mid.clone()))
    {
      tracing::debug!(
        session_key = %key,
        provider = %provider,
        model = %model,
        "model switch rejected: model not reachable"
      );
      return Err(model_not_found(provider, model));
    }

    let session = self.provider.get_or_create(key).await?;
    if session.is_running() {
      tracing::debug!(
        session_key = %key,
        provider = %provider,
        model = %model,
        "model switch rejected: session is running"
      );
      return Err(session_busy(key));
    }
    let guard = session.run_lock.try_lock().map_err(|_| session_busy(key))?;
    session.set_model_override(Some((pid.clone(), mid.clone())));

    let model_label = format!("{pid}/{mid}");
    let body = format!(
      "<model-switched>\n\
       System-generated notice. Model temporarily switched to {model_label} \
       for this session; it reverts to the configured default model on \
       restart. This is not a new user instruction.\n\
       </model-switched>"
    );
    let label = Message::User(UserMessage {
      visibility: None,
      content: UserContent::Text(body),
      timestamp: now_ms(),
    });
    let attribution = RunAttribution::new();
    self
      .store
      .append_with_parent(
        key,
        &attribution.run_id,
        None,
        std::slice::from_ref(&label),
      )
      .await?;
    session.append_messages(std::slice::from_ref(&label));
    drop(guard);
    tracing::info!(
      session_key = %key,
      model = %model_label,
      "session model switched; takes effect from next run"
    );
    Ok(model_label)
  }

  /// 读取会话当前的模型 override（`None` = 未切换，走装配默认）。
  ///
  /// 不物化会话：会话不存在（未创建）返回 `None`。
  pub async fn session_model_override(&self, key: &str) -> Option<ModelRef> {
    self.provider.get(key).await?.model_override()
  }

  /// 订阅生命周期事件流。
  ///
  /// 透传 `BaseAgent::subscribe`
  /// （`Agent` trait 方法）：REPL 等宿主由此获得 `AgentEvent` 广播接收器，
  /// 无须感知 `BaseAgent`。
  ///
  /// # 返回
  ///
  /// `broadcast::Receiver<AgentEvent>`；同一 Harness 可多次调用，
  /// 各接收器独立（broadcast 多消费者语义）。
  pub fn subscribe(
    &self,
  ) -> tokio::sync::broadcast::Receiver<ra_agent::events::AgentEvent> {
    use ra_agent::traits::Agent;
    self.agent.subscribe()
  }

  /// 订阅指定会话的事件流（服务模式多用户隔离入口）。
  ///
  /// 与全局 [`subscribe`](Self::subscribe) 的广播不同：只投递该会话键的
  /// 事件，订阅方不会收到其他会话的运行事件。`session_key` 应为服务层
  /// 拼接命名空间后的完整键。
  pub fn subscribe_session(
    &self,
    session_key: &str,
  ) -> tokio::sync::broadcast::Receiver<ra_agent::events::AgentEvent> {
    self.agent.subscribe_session(session_key)
  }

  /// 订阅指定会话的宿主投影帧流（审批通知等；与事件流独立）。
  ///
  /// 服务模式 SSE 据此把 `approval_request` 帧合并进事件流；投影帧
  /// 不进 `AgentEvent` 生命周期序，无晚订阅补发。
  pub fn subscribe_session_notifications(
    &self,
    session_key: &str,
  ) -> tokio::sync::broadcast::Receiver<serde_json::Value> {
    self.agent.subscribe_session_notifications(session_key)
  }

  /// 取会话级事件中心的共享克隆（审批通道等投影发射方的构造入口）。
  pub fn session_event_hub(&self) -> ra_agent::emit::SessionEventHub {
    self.agent.session_event_hub()
  }

  /// 发送一条用户文本并驱动完整回合。
  ///
  /// # Returns
  ///
  /// 本次**新增**消息（含输入、助手输出与工具结果）。
  pub async fn prompt(
    &self,
    key: &str,
    text: &str,
  ) -> RiboResult<Vec<Message>> {
    self
      .prompt_messages(key, vec![user_text_message(text)])
      .await
  }

  /// 发送一批消息并驱动完整回合（线性尾部追加）。
  ///
  /// `LoopReport.new_messages` 已包含本轮输入，因此落盘绝不再次拼接入参，
  /// 否则冷启动回放会重复 user 轮。回合归因与落盘语义同
  /// [`prompt_messages_from`](Self::prompt_messages_from)（`parent_id = None`）。
  pub async fn prompt_messages(
    &self,
    key: &str,
    messages: Vec<Message>,
  ) -> RiboResult<Vec<Message>> {
    self.prompt_messages_from(key, None, messages).await
  }

  /// 从指定历史节点分支并驱动完整回合。
  ///
  /// `parent_id = None` 等价于 [`prompt_messages`](Self::prompt_messages)
  /// （线性尾部）；`Some(id)` 时先按该叶节点回溯重置内存转录，再跑循环，
  /// 落盘时把本批消息挂接到该节点（批内后续消息链式衔接）。旧分支记录
  /// 不删除，冷启动 `load` 默认沿新的活跃叶回溯。
  ///
  /// # Errors
  ///
  /// 会话忙 / 叶节点不存在 / 上下文或落盘失败时返回 `agent.*` 域错误。
  pub async fn prompt_messages_from(
    &self,
    key: &str,
    parent_id: Option<&str>,
    messages: Vec<Message>,
  ) -> RiboResult<Vec<Message>> {
    self
      .run_and_persist(key, parent_id, messages, RunAttribution::new())
      .await
  }

  /// 发送一批消息并驱动完整回合，由调用方提供回合归因（子代理派生入口）。
  ///
  /// 落盘与归因语义同 [`prompt_messages_from`](Self::prompt_messages_from)
  /// （`parent_id` 固定为 `None`——子会话是独立会话，不挂到父消息树）；
  /// 差异只在归因来源：`attribution.run_id` 进循环 tracing 与 JSONL 记录，
  /// `session_key` / `actor` / `request_id` 由调用方按派生上下文设置。
  ///
  /// # Errors
  ///
  /// 会话忙 / 上下文或落盘失败时返回 `agent.*` 域错误。
  pub async fn prompt_messages_with_attribution(
    &self,
    key: &str,
    messages: Vec<Message>,
    attribution: RunAttribution,
  ) -> RiboResult<Vec<Message>> {
    self.run_and_persist(key, None, messages, attribution).await
  }

  /// 跑一轮完整回合并落盘（`prompt_messages_from` /
  /// [`prompt_messages_with_attribution`](Self::prompt_messages_with_attribution)
  /// 的共用实现，落盘逻辑只写一份）。
  pub(crate) async fn run_and_persist(
    &self,
    key: &str,
    parent_id: Option<&str>,
    messages: Vec<Message>,
    attribution: RunAttribution,
  ) -> RiboResult<Vec<Message>> {
    // 先物化会话（与 BaseAgent 共享同一 Arc）；物化失败直接返回。
    let session = self.provider.get_or_create(key).await?;

    // 分支切换：短暂持 run_lock 防止与并发运行同时改写转录；换发后的
    // 转录即该叶节点的祖先链，主循环随后在其上追加本轮产出。
    if let Some(parent) = parent_id {
      if session.is_running() {
        return Err(session_busy(key));
      }
      let guard = session.run_lock.try_lock().map_err(|_| session_busy(key))?;
      let replay = self.store.load_leaf(key, parent).await?;
      session.replace_messages(replay.messages);
      drop(guard);
    }
    drop(session);

    // 登记运行链基点：逐轮落盘的首批消息挂到分支叶（或根），
    // 之后各轮增量续接；收尾按增量进度补齐剩余产出
    self
      .store
      .begin_run_chain(key, &attribution.run_id, parent_id);
    match self
      .agent
      .prompt_messages(key, messages, attribution.clone())
      .await
    {
      Ok(new_messages) => {
        // 逐轮落盘已写入的产出由 store 按进度跳过，此处只补剩余增量；
        // 增量补写失败不写闭合标记（与原有语义一致），错误上抛
        let result = self
          .store
          .append_run_progress(key, &attribution.run_id, &new_messages)
          .await;
        if result.is_ok() {
          self.write_run_end(key, &attribution.run_id).await;
        }
        self.store.end_run_chain(key, &attribution.run_id);
        result?;
        Ok(new_messages)
      }
      Err(err) => {
        self.append_error_path(key, &attribution, &err).await;
        self.store.end_run_chain(key, &attribution.run_id);
        Err(err)
      }
    }
  }

  /// 续跑（无新输入）。
  ///
  /// 冷启动必须先物化会话：`BaseAgent::continue_run` 内部走 `sessions.get`，
  /// 未知键会返回 `agent.session_not_found`。归因语义同
  /// [`Harness::prompt_messages`]。
  pub async fn continue_run(&self, key: &str) -> RiboResult<Vec<Message>> {
    // 冷启动必须先物化会话：`BaseAgent::continue_run` 内部走
    // `sessions.get`，未知键会返回 `agent.session_not_found`
    self.provider.get_or_create(key).await?;
    let attribution = RunAttribution::new();
    self.store.begin_run_chain(key, &attribution.run_id, None);
    match self.agent.continue_run(key, attribution.clone()).await {
      Ok(new_messages) => {
        // 逐轮落盘已写入的产出由 store 按进度跳过，此处只补剩余增量；
        // 增量补写失败不写闭合标记（与原有语义一致），错误上抛
        let result = self
          .store
          .append_run_progress(key, &attribution.run_id, &new_messages)
          .await;
        if result.is_ok() {
          self.write_run_end(key, &attribution.run_id).await;
        }
        self.store.end_run_chain(key, &attribution.run_id);
        result?;
        Ok(new_messages)
      }
      Err(err) => {
        self.append_error_path(key, &attribution, &err).await;
        self.store.end_run_chain(key, &attribution.run_id);
        Err(err)
      }
    }
  }
}
