//! ra-harness：Agent 会话容器。
//!
//! 在 `ra-agent` 外部组合三类能力，不侵入主循环：
//! JSONL 会话持久化、上下文压缩、系统提示词与技能注入。

pub mod compaction;
pub mod compaction_state;
pub mod config;
pub mod context;
pub mod input_check;
pub mod instructions;
pub mod memory;
pub mod replay;
pub mod session_provider;
pub mod session_store;
pub mod skills;
pub mod system_prompt;
pub mod test_util;

/// 私有模块：分支拓扑辅助（LCA / 祖先链）。
mod branch;

use std::collections::HashSet;
use std::sync::Arc;

use dashmap::DashMap;

use ra_agent::{
  agent::BaseAgent,
  error::{SESSION_BUSY, context_build_error, model_not_found, session_busy},
  session_meta::SessionKind,
  traits::{RunPersister, SessionProvider, user_text_message},
  types::{CheckpointPolicy, CheckpointSink, RunAttribution},
};
use ra_core::{
  error::RiboResult,
  message::{Message, UserContent, UserMessage},
  utils::time::now_ms,
};
use ra_provider::ids::{ModelId, ModelRef, ProviderId};

pub use self::compaction::{
  CompactionOutcome, CompactionReason, Compactor, estimate_context_tokens,
};
pub use self::compaction_state::{
  CompactionCache, CompactionState, CompactionStateSnapshot,
  fingerprint_message, locate_checkpoint,
};
pub use self::config::{CompactionConfig, ContextConfig, HarnessConfig};
pub use self::context::HarnessContext;
pub use self::instructions::{
  InstructionRoot, Instructions, MAX_AGENTS_BYTES, load_instructions,
};
pub use self::memory::{
  FileMemoryStore, LlmExtractor, MAX_QUERY_CHARS, MAX_RECORDS_PER_MESSAGE,
  MemoryConfig, MemoryCursor, MemoryExtractor, MemoryHit, MemoryKind,
  MemoryQuery, MemoryRecord, MemoryScope, MemoryStore, RuleExtractor,
  format_memory_section, memory_ordinal, memory_record_id, project_run,
  truncate_query,
};
pub use self::replay::{
  CompactionDiff, Landmark, LandmarkView, ReplayEvent, ReplayTimeline,
  RunSummary, TimelineMessage, ToolCallView, build_events, parse_timeline,
  truncate_chars,
};
pub use self::session_provider::PersistentSessionProvider;
pub use self::session_store::{
  JsonlSessionStore, MessageNode, ProjectionBody, ProjectionRecord,
  ReplayDiagnostic, ReplayDiagnosticCode, SessionReplay, SessionSnapshot,
};
pub use self::skills::{
  Skill, SkillDiagnostic, SkillDiagnosticCode, SkillRoot, SkillsLoader,
};
pub use self::system_prompt::{
  PLANNING_INSTRUCTION, SUBAGENT_INSTRUCTION, SystemPromptBuilder, escape_xml,
};

/// `JsonlSessionStore` 的逐轮落盘适配：
/// 实现 [`RunPersister`]，把循环在轮次边界传入的累计产出写入会话
/// JSONL——按运行链状态跳过已落盘前缀、只补增量并续接 parent 链。
/// `ra-agent` 只依赖 trait，不感知存储形态。
struct StoreRunPersister {
  store: Arc<JsonlSessionStore>,
}

#[async_trait::async_trait]
impl RunPersister for StoreRunPersister {
  async fn persist_partial(
    &self,
    session_key: &str,
    run_id: &str,
    messages: &[Message],
  ) -> RiboResult<()> {
    self
      .store
      .append_run_progress(session_key, run_id, messages)
      .await
  }
}

/// 写后投影配置：`write_run_end` 成功后按开关 spawn 投影。
#[derive(Clone)]
struct MemoryProjection {
  store: Arc<dyn MemoryStore>,
  extractor: Arc<dyn MemoryExtractor>,
  config: MemoryConfig,
  /// 按会话串行化投影，避免同一会话水位竞态。
  locks: Arc<DashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl MemoryProjection {
  fn lock_for(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
    self
      .locks
      .entry(key.to_string())
      .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
      .clone()
  }
}

/// 回滚结果：REPL / 未来 HTTP 入口的展示载荷。
#[derive(Debug, Clone, PartialEq)]
pub struct RollbackOutcome {
  /// 解析后的目标节点 id（node-id 优先于快照名）。
  pub target_node_id: String,
  /// 经快照名解析时的名字；node-id 直达为 `None`。
  pub via_snapshot_name: Option<String>,
  /// 同名快照数（>1 时入口提示「已回滚到最新」）。
  pub duplicate_names: usize,
  /// 被放弃的分叉段消息数；0 = no-op（只切叶，无摘要）。
  pub abandoned_messages: usize,
  /// 摘要文本：结构化成功为渲染文本，降级为占位文本；no-op 为 `None`。
  pub summary_text: Option<String>,
}

/// 会话门面：组合 [`BaseAgent`] + 持久化 Provider，并在回合成功后落盘。
///
/// 门面持有 `provider` 与 `store` 两份 `Arc`：`provider` 注入 `BaseAgent`
/// 作为 `SessionProvider`，`store` 用于回合成功后的增量落盘。两者必须指向
/// 同一存储根目录，由 [`Harness::new`] 的装配方保证。
pub struct Harness {
  agent: BaseAgent,
  provider: Arc<PersistentSessionProvider>,
  store: Arc<JsonlSessionStore>,
  /// 长期记忆投影；默认 `None`，由 `with_memory_projection` 装配。
  memory: Option<MemoryProjection>,
  /// 分支摘要压缩器；默认 `None`，由 `with_compactor` 装配。
  /// 与上下文装配（HarnessContext）共享同一 `Arc<Compactor>`；回滚只
  /// 调用其一次性 `summarize_divergence`，不读写 per-session 压缩状态。
  compactor: Option<Arc<Compactor>>,
  /// 分支摘要使用的摘要模型；`None` 时回滚不调 LLM，直接占位文本。
  branch_summary_model: Option<ra_provider::ids::ModelId>,
  /// 可达模型集快照：装配层从注册表汇总的
  /// `(provider, model)` 二元组，供 `set_session_model` 校验。
  /// 空集 = 未配置（跳过快照校验，模型是否真实可用在请求期仍由
  /// Gateway 目录兜底返回 `provider.model_not_found`）。
  reachable_models: HashSet<ModelRef>,
  /// 会话移除回调（装配层接线；`None` = 无清理动作）。传参为被移除
  /// 的裸 key——HTTP 多用户的规范化键（`{actor}/{key}`）由回调实现方
  /// 自行决定匹配策略；不匹配的残留记录不会被评估命中（死记录），
  /// 由启动清理兜底。
  on_session_removed: Option<SessionRemovedCallback>,
}

/// 会话移除回调类型：入参为被移除的裸会话键。
type SessionRemovedCallback = Arc<dyn Fn(&str) + Send + Sync>;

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
      on_session_removed: None,
    }
  }

  /// 装配会话移除回调（session scope 授权的会话关闭清理入口）。
  pub fn with_on_session_removed(
    mut self,
    hook: Arc<dyn Fn(&str) + Send + Sync>,
  ) -> Self {
    self.on_session_removed = Some(hook);
    self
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
  /// 双门禁（`is_running` + `run_lock.try_lock`，与回滚同口径）。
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
  async fn run_and_persist(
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

  /// 写回合闭合标记：仅在产出实际落盘后调用。
  ///
  /// 失败仅告警——回放侧以 message 记录为权威（未闭合回合若已有
  /// message 记录则忽略 partial），闭合标记缺失最多导致回放把本回合
  /// 判为「中断」并以 partial 恢复，不会产生重复。
  async fn write_run_end(&self, key: &str, run_id: &str) {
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
  async fn append_error_path(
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
  /// [`prompt_messages_from`](Self::prompt_messages_from) 同一口径），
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

  /// 判断会话是否已有落盘记录（不创建会话）。
  ///
  /// 服务模式据此对不存在的会话键返回 404，避免 `session_messages`
  /// 的 `get_or_create` 语义把跨用户探测变成空会话创建。
  pub async fn session_exists(&self, key: &str) -> bool {
    self.store.exists(key).await
  }

  /// 列出全部**用户会话**键（内存 ∪ 磁盘，已排序）。
  ///
  /// 子代理会话（`kind = Subagent`）是内部派生的实现细节，不进入用户
  /// 会话列表；按 `kind` 过滤而非子串匹配，用户自定义含 `/sub/` 的
  /// 键不受影响。
  pub async fn list_sessions(&self) -> Vec<String> {
    self
      .provider
      .list_with_meta()
      .await
      .into_iter()
      .filter(|(_, meta)| meta.kind == SessionKind::User)
      .map(|(key, _)| key)
      .collect()
  }

  /// 删除会话（内存 + 磁盘 + 回放锁）。
  ///
  /// 删除成功后触发会话移除回调（装配层接线：session scope 授权的
  /// 会话关闭清理）；回调失败不影响删除结果。
  pub async fn remove_session(&self, key: &str) -> bool {
    let removed = self.provider.remove(key).await;
    if removed && let Some(hook) = &self.on_session_removed {
      hook(key);
    }
    removed
  }

  /// 请求取消某会话的当前运行。
  pub async fn stop(&self, key: &str) -> bool {
    self.agent.stop(key).await
  }

  /// 向运行中会话插队一条 steering 消息（人工干预入口）。
  ///
  /// 挂起审批期间 REPL / TUI 把普通 prompt 经此注入：审批决策返回后
  /// 回合继续，消息在下一次模型调用前生效。会话不存在或无活动运行
  /// 返回 `false`（不排队）。
  pub async fn steer(&self, key: &str, text: &str) -> bool {
    let message = ra_agent::traits::user_text_message(text);
    self.agent.steer(key, message).await
  }
}
