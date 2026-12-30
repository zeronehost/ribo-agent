use super::*;

impl Compactor {
  /// 以网关与主模型创建压缩器（无持久化，状态仅进程内）。
  pub fn new(gateway: Arc<Gateway>, model: Model) -> Self {
    Self {
      summarizer_context_window: model.context_window,
      summarizer_max_tokens: model.max_tokens,
      gateway,
      model,
      states: DashMap::new(),
      store: None,
    }
  }

  /// 设置 effective summarizer 的窗口与输出上限（builder 风格）。
  ///
  /// 装配期按配置在注册表中解析摘要模型后调用；`summarizer_model`
  /// 未显式指定或与主模型同 id 时无需调用（`new` 已取主模型元数据）。
  pub fn with_summarizer_model_meta(
    mut self,
    context_window: u32,
    max_tokens: u32,
  ) -> Self {
    self.summarizer_context_window = context_window;
    self.summarizer_max_tokens = max_tokens;
    self
  }

  /// 解析 effective summarizer：显式配置优先，否则主模型。
  pub(crate) fn effective_summarizer(
    &self,
    config: &CompactionConfig,
  ) -> ModelId {
    config
      .summarizer_model
      .clone()
      .unwrap_or_else(|| self.model.id.clone())
  }

  /// 摘要降级链候选列表（按尝试顺序；同 id 去重）。
  ///
  /// `Some(m)` 且 `m != 主模型 id` → `[m, 主模型]`；否则只试主模型一次
  /// （`None` 与同 id 两种情形都不重复调用同一模型）。
  pub(crate) fn summary_candidates(
    &self,
    config: &CompactionConfig,
  ) -> Vec<ModelId> {
    let main = self.model.id.clone();
    match &config.summarizer_model {
      Some(model) if model.as_str() != main.as_str() => {
        vec![model.clone(), main]
      }
      _ => vec![main],
    }
  }

  /// 绑定 JSONL 存储，启用 摘要记录写入与重启恢复。
  ///
  /// builder 风格消费并返回自身；装配期在 store 构造后调用。
  pub fn with_store(mut self, store: Arc<JsonlSessionStore>) -> Self {
    self.store = Some(store);
    self
  }

  /// 读取某会话 overhead 基准的只读快照（crate-internal）。
  pub(crate) fn get_state_snapshot(
    &self,
    key: &str,
  ) -> CompactionStateSnapshot {
    self
      .states
      .get(key)
      .map(|state| state.snapshot())
      .unwrap_or_default()
  }

  /// 回写某会话的 overhead 基准（crate-internal）。
  ///
  /// 首次调用会创建状态条目；其余运行时字段保持默认。
  pub(crate) fn set_last_overhead(&self, key: &str, overhead: usize) {
    let mut state =
      self
        .states
        .entry(key.to_string())
        .or_insert_with(|| CompactionState {
          last_overhead: INITIAL_OVERHEAD_TOKENS,
          ..CompactionState::default()
        });
    state.last_overhead = overhead;
  }
}
