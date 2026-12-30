use super::*;

/// `JsonlSessionStore` 的逐轮落盘适配：
/// 实现 [`RunPersister`]，把循环在轮次边界传入的累计产出写入会话
/// JSONL——按运行链状态跳过已落盘前缀、只补增量并续接 parent 链。
/// `ra-agent` 只依赖 trait，不感知存储形态。
pub(crate) struct StoreRunPersister {
  pub(crate) store: Arc<JsonlSessionStore>,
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
pub(crate) struct MemoryProjection {
  pub(crate) store: Arc<dyn MemoryStore>,
  pub(crate) extractor: Arc<dyn MemoryExtractor>,
  pub(crate) config: MemoryConfig,
  /// 按会话串行化投影，避免同一会话水位竞态。
  pub(crate) locks: Arc<DashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl MemoryProjection {
  pub(crate) fn lock_for(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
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
  pub(crate) agent: BaseAgent,
  pub(crate) provider: Arc<PersistentSessionProvider>,
  pub(crate) store: Arc<JsonlSessionStore>,
  /// 长期记忆投影；默认 `None`，由 `with_memory_projection` 装配。
  pub(crate) memory: Option<MemoryProjection>,
  /// 分支摘要压缩器；默认 `None`，由 `with_compactor` 装配。
  /// 与上下文装配（HarnessContext）共享同一 `Arc<Compactor>`；回滚只
  /// 调用其一次性 `summarize_divergence`，不读写 per-session 压缩状态。
  pub(crate) compactor: Option<Arc<Compactor>>,
  /// 分支摘要使用的摘要模型；`None` 时回滚不调 LLM，直接占位文本。
  pub(crate) branch_summary_model: Option<ra_provider::ids::ModelId>,
  /// 可达模型集快照：装配层从注册表汇总的
  /// `(provider, model)` 二元组，供 `set_session_model` 校验。
  /// 空集 = 未配置（跳过快照校验，模型是否真实可用在请求期仍由
  /// Gateway 目录兜底返回 `provider.model_not_found`）。
  pub(crate) reachable_models: HashSet<ModelRef>,
}
