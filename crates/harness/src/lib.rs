//! ra-harness：Agent 会话容器。
//!
//! 在 `ra-agent` 外部组合三类能力，不侵入主循环：
//! JSONL 会话持久化、上下文压缩、系统提示词与技能注入。

pub mod compaction;
pub mod compaction_state;
pub mod config;
pub mod context;
pub mod instructions;
pub mod memory;
pub mod session_provider;
pub mod session_store;
pub mod skills;
pub mod system_prompt;
pub mod test_util;

use std::sync::Arc;

use dashmap::DashMap;

use ra_agent::{
  agent::BaseAgent,
  error::{SESSION_BUSY, session_busy},
  traits::{RunPersister, SessionProvider, user_text_message},
  types::{CheckpointPolicy, CheckpointSink, RunAttribution},
};
use ra_core::{error::RiboResult, message::Message};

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
  FileMemoryStore, MAX_QUERY_CHARS, MAX_RECORDS_PER_MESSAGE, MemoryConfig,
  MemoryCursor, MemoryExtractor, MemoryHit, MemoryKind, MemoryQuery,
  MemoryRecord, MemoryScope, MemoryStore, RuleExtractor, format_memory_section,
  memory_ordinal, memory_record_id, project_run, truncate_query,
};
pub use self::session_provider::PersistentSessionProvider;
pub use self::session_store::{
  JsonlSessionStore, MessageNode, ProjectionBody, ProjectionRecord,
  ReplayDiagnostic, ReplayDiagnosticCode, SessionKeyCodec, SessionReplay,
};
pub use self::skills::{
  Skill, SkillDiagnostic, SkillDiagnosticCode, SkillRoot, SkillsLoader,
};
pub use self::system_prompt::{
  SystemPromptBuilder, escape_xml, format_skill_invocation,
};

/// `JsonlSessionStore` 的 checkpoint 写盘适配（28 号 §4.3 Phase 3）：
/// 实现 [`RunPersister`]，把循环在轮次边界触发的兜底快照写入会话
/// JSONL（`type=partial`）。`ra-agent` 只依赖 trait，不感知存储形态。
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
      .append_partial(session_key, run_id, messages)
      .await
  }
}

/// 写后投影配置（33 号 §6.1）：`write_run_end` 成功后按开关 spawn 投影。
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

/// 会话门面：组合 [`BaseAgent`] + 持久化 Provider，并在回合成功后落盘。
///
/// 门面持有 `provider` 与 `store` 两份 `Arc`：`provider` 注入 `BaseAgent`
/// 作为 `SessionProvider`，`store` 用于回合成功后的增量落盘。两者必须指向
/// 同一存储根目录，由 [`Harness::new`] 的装配方保证。
pub struct Harness {
  agent: BaseAgent,
  provider: Arc<PersistentSessionProvider>,
  store: Arc<JsonlSessionStore>,
  /// 长期记忆投影（33 号 F2）；默认 `None`，由 `with_memory_projection` 装配。
  memory: Option<MemoryProjection>,
}

impl Harness {
  /// 组装门面。
  ///
  /// `provider` 与 `store` 必须指向同一存储根目录；两处都持有 `Arc` 以避免
  /// 门面与 `BaseAgent` 生命周期不一致。软阈值 checkpoint 兜底默认启用
  /// （[`CheckpointPolicy::default`]，10 MB / 50 轮）；自定义阈值用
  /// [`Harness::new_with_checkpoint_policy`]。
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

  /// 组装门面并自定义软阈值 checkpoint 策略（28 号 §4.3 Phase 3）。
  ///
  /// 循环在轮次边界（上一轮 `CheckingCancellation` 判定续跑之后、本轮
  /// `BuildingRequest` 之前）触发兜底快照，经 [`StoreRunPersister`] 写入
  /// 会话 JSONL；回合收尾（成功落盘或错误补写）后追加 `type=run_end`
  /// 闭合标记。回放以 `message` 记录为权威，仅进程中断（无任何
  /// `message` 记录）时以快照恢复。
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
    }
  }

  /// 装配写后长期记忆投影（33 号 §6.1）。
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

  /// 订阅生命周期事件流。
  ///
  /// 透传 [`BaseAgent::subscribe`](ra_agent::agent::BaseAgent::subscribe)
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

  /// 从指定历史节点分支并驱动完整回合（28 号 §5.2）。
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

    let attribution = RunAttribution::new();
    match self
      .agent
      .prompt_messages(key, messages, attribution.clone())
      .await
    {
      Ok(new_messages) => {
        self
          .store
          .append_with_parent(
            key,
            &attribution.run_id,
            parent_id,
            &new_messages,
          )
          .await?;
        self.write_run_end(key, &attribution.run_id).await;
        Ok(new_messages)
      }
      Err(err) => {
        self
          .append_error_path(key, &attribution, parent_id, &err)
          .await;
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
    match self.agent.continue_run(key, attribution.clone()).await {
      Ok(new_messages) => {
        self
          .store
          .append_with_parent(key, &attribution.run_id, None, &new_messages)
          .await?;
        self.write_run_end(key, &attribution.run_id).await;
        Ok(new_messages)
      }
      Err(err) => {
        self.append_error_path(key, &attribution, None, &err).await;
        Err(err)
      }
    }
  }

  /// 写回合闭合标记（28 号 §4.3 Phase 3）：仅在产出实际落盘后调用。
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
  /// 内存、重启即丢。产出归集器由循环在失败路径收尾时填充（28 号 §4.2
  /// Phase 2），归属精确到本调用，替代此前的「调用前后快照长度切片」——
  /// 切片在重入门禁拒绝的调用上会把并发运行方的产出误归属本调用
  /// （`session_busy` 已短路，其余错误路径持运行权、切片恰为本回合产出，
  /// 但该不变式是隐式的；归集器把它变成结构性保证）。落盘失败仅告警、
  /// 不覆盖原始业务错误。
  ///
  /// 例外：`agent.session_busy` 直接短路——被重入门禁拒绝的调用零产出。
  async fn append_error_path(
    &self,
    key: &str,
    attribution: &RunAttribution,
    parent_id: Option<&str>,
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
    if let Err(err) = self
      .store
      .append_with_parent(key, &attribution.run_id, parent_id, &produced)
      .await
    {
      tracing::warn!(
        session_key = %key,
        run_id = %attribution.run_id,
        error = %err,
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

  /// 读取会话完整转录（冷启动会触发一次回放，但不产生磁盘写入）。
  pub async fn session_messages(&self, key: &str) -> RiboResult<Vec<Message>> {
    Ok(self.provider.get_or_create(key).await?.snapshot())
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

  /// 列出全部会话键（内存 ∪ 磁盘，已排序）。
  pub async fn list_sessions(&self) -> Vec<String> {
    self.provider.list().await
  }

  /// 删除会话（内存 + 磁盘 + 回放锁）。
  pub async fn remove_session(&self, key: &str) -> bool {
    self.provider.remove(key).await
  }

  /// 请求取消某会话的当前运行。
  pub async fn stop(&self, key: &str) -> bool {
    self.agent.stop(key).await
  }
}
