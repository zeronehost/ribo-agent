use super::*;

impl Compactor {
  /// 判断本轮是否必须全量重建。
  ///
  /// `incremental_count + 1 >= incremental_rebuild_every` 时重建；
  /// `rebuild_every == 1` 等价于每次全量。无 last_summary 也走全量。
  pub(crate) fn should_rebuild(
    &self,
    state: &CompactionState,
    config: &CompactionConfig,
  ) -> bool {
    let rebuild = if !config.enable_incremental || state.last_summary.is_none()
    {
      true
    } else {
      state.incremental_count + 1 >= config.incremental_rebuild_every
    };
    tracing::debug!(
      rebuild,
      incremental = config.enable_incremental,
      has_last_summary = state.last_summary.is_some(),
      incremental_count = state.incremental_count,
      "compaction rebuild decision"
    );
    rebuild
  }

  /// 构造摘要输入消息序列（增量 + 按交互组的窗口保护）。
  ///
  /// - 全量：直接取完整 prefix。
  /// - 增量：上次检查点之后的 prefix 增量，前置 last_summary 文本块。
  /// - 窗口保护：完整摘要请求估算超 `max_summary_input_tokens` 时按
  ///   **完整交互组**丢弃最早部分（不切断 tool_call/result 配对），
  ///   增量路径的 previous-summary 头块恒保留；活动 User 组位于
  ///   prefix 时同样保留。活动 User 组自身加摘要 instruction 就超限
  ///   时返回 `None`（放弃摘要，走任务目标安全回退）。
  pub(crate) fn build_summary_input(
    &self,
    messages: &[Message],
    prefix: &[Message],
    state: &CompactionState,
    rebuild: bool,
    config: &CompactionConfig,
  ) -> Option<Vec<Message>> {
    let mut input = if rebuild {
      prefix.to_vec()
    } else {
      // 增量：定位检查点，取其之后到 prefix 末尾（不含 recent 轮）的增量。
      // split_at 保证 prefix 是 messages 的前缀，故 cut = prefix.len()。
      let cut = prefix.len();
      let checkpoint_index =
        locate_checkpoint(messages, state.checkpoint_fingerprint);
      match checkpoint_index {
        Some(index) if index < cut => {
          let mut incremental = Vec::new();
          // 上次摘要优先以结构化 JSON 下发（模型输出完整更新后的
          // 结构）；JSON 缺失（旧记录 / 渲染失败兜底）时退化为渲染文本块，
          // 等价于结构化改造前的行为。
          let previous_block = match &state.last_summary_json {
            Some(json) => serde_json::to_string_pretty(json).ok(),
            None => None,
          };
          let previous_block = previous_block
            .or_else(|| state.last_summary.clone())
            .filter(|s| !s.is_empty());
          if let Some(block) = previous_block {
            incremental.push(Message::User(UserMessage {
              visibility: None,
              content: UserContent::Text(format!(
                "<{PREVIOUS_SUMMARY_TAG}>\n{block}\n</{PREVIOUS_SUMMARY_TAG}>"
              )),
              timestamp: 0,
            }));
          }
          incremental.extend_from_slice(&messages[index + 1..cut]);
          incremental
        }
        // 检查点丢失 / 落在 recent 内 → 全量回退（失败隔离）
        _ => {
          tracing::warn!(
            checkpoint = state.checkpoint_fingerprint,
            "checkpoint missing or inside recent window; falling back to full summary input"
          );
          prefix.to_vec()
        }
      }
    };

    // 活动 User（最后一个 User 消息）：位于 prefix 内时由摘要输入保留
    //（Goal 载体）；位于 recent 内则不在输入中，由 recent 原文保留。
    let cut = prefix.len();
    let active_user_in_prefix = messages
      .iter()
      .rposition(|message| matches!(message, Message::User(_)))
      .is_some_and(|index| index < cut);
    let instruction_estimate = estimate_prompt_tokens_str(if rebuild {
      FULL_SUMMARY_INSTRUCTION
    } else {
      INCREMENTAL_SUMMARY_INSTRUCTION
    });
    let limit = self.summary_input_limit(config, instruction_estimate);
    if limit > 0 && estimate_tokens(&input) > limit {
      let truncated = truncate_by_groups(
        &mut input,
        limit,
        active_user_in_prefix,
        // 增量路径的首组是 previous-summary 块，恒保留
        !rebuild && state.last_summary.is_some(),
      );
      match truncated {
        Some(dropped_groups) => {
          tracing::warn!(
            truncated_input = input.len(),
            dropped_groups,
            limit,
            "summary input truncated by window protection (group-wise)"
          );
        }
        None => {
          // 活动 User 组自身超限：保留则超限、丢弃则失 Goal，放弃摘要
          return None;
        }
      }
    }
    Some(input)
  }

  /// 摘要输入 token 上限：手动配置与自动值都受同一可用输入预算约束。
  ///
  /// 自动值 = `min(摘要模型窗口 70%, 可用输入预算)`；可用输入预算 =
  /// 窗口 − 摘要 instruction 估算 − 输出预留 − 安全余量。手动配置
  /// （> 0）在装配期校验过上限，此处仍按可用预算收紧。
  pub(crate) fn summary_input_limit(
    &self,
    config: &CompactionConfig,
    instruction_estimate: usize,
  ) -> usize {
    let usable = usable_input_budget(
      self.summarizer_context_window,
      self.summarizer_max_tokens,
      instruction_estimate,
    );
    if usable == 0 {
      return 0;
    }
    let automatic = ((self.summarizer_context_window as f64
      * SUMMARY_INPUT_WINDOW_RATIO) as usize)
      .min(usable);
    if config.max_summary_input_tokens > 0 {
      config.max_summary_input_tokens.min(usable)
    } else {
      automatic
    }
  }

  /// 装配期校验手动摘要输入上限（fail-fast）。
  ///
  /// `max_summary_input_tokens = 0` 表示自动计算，恒通过；正数表示手动
  /// 上限，不得超过 effective summarizer 的可用输入预算（窗口 − 摘要
  /// instruction 估算 − 输出预留 − 安全余量），越界返回错误原因。
  ///
  /// # Errors
  ///
  /// 手动上限超过可用输入预算，或可用预算为 0（窗口过小无法容纳摘要
  /// 请求的基本构成）时返回错误描述。
  pub fn validate_summary_input_config(
    &self,
    config: &CompactionConfig,
  ) -> Result<(), String> {
    if config.max_summary_input_tokens == 0 {
      return Ok(());
    }
    let usable = usable_input_budget(
      self.summarizer_context_window,
      self.summarizer_max_tokens,
      estimate_prompt_tokens_str(FULL_SUMMARY_INSTRUCTION),
    );
    if usable == 0 {
      return Err(format!(
        "usable summary input budget is zero (window {}, max_tokens {}); \
         cannot accommodate summary instruction and output reserve",
        self.summarizer_context_window, self.summarizer_max_tokens
      ));
    }
    if config.max_summary_input_tokens > usable {
      return Err(format!(
        "max_summary_input_tokens {} exceeds usable input budget {} \
         (summarizer window {} minus instruction, output reserve and margin)",
        config.max_summary_input_tokens, usable, self.summarizer_context_window
      ));
    }
    Ok(())
  }

  // 内部辅助：摘要请求

  /// 向网关发起结构化摘要请求，返回（渲染文本，结构化 JSON）。
  ///
  /// 走 [`structured_call`]：schema 校验失败自动修复重试
  /// （额度在 `StreamOptions::max_format_repair_attempts`，与网络重试
  /// 独立计数），额度耗尽或校验不过返回 `Err` → 滑窗回退。渲染文本
  /// 与 JSON 同源（渲染失败同样按摘要失败处理），渲染是唯一落盘文本。
  pub(crate) async fn run_summarize(
    &self,
    input: &[Message],
    instruction: &str,
    summarizer_model: &ra_provider::ids::ModelId,
    cancel: Option<CancelToken>,
  ) -> Result<(String, serde_json::Value), String> {
    let context = Context {
      system_prompt: vec![Content::Text(TextContent {
        content: instruction.to_string(),
        signature: None,
      })],
      message: input.to_vec(),
      ..Context::default()
    };

    // StreamOptions::default() 的 cancel 字段默认是一个新 CancelToken——
    // 与本会话取消树无关；显式替换为调用方传入的令牌以联动 stop
    let options = StreamOptions {
      cancel,
      response_format: Some(ResponseFormat {
        schema: summary_schema(),
        strict: true,
      }),
      ..StreamOptions::default()
    };

    let out =
      structured_call(&self.gateway, summarizer_model, &context, options)
        .await
        .map_err(|err| err.to_string())?;

    let value = out
      .value
      .ok_or_else(|| "structured summary returned no value".to_string())?;
    let text = render_summary(&value)?;
    Ok((text, value))
  }

  /// 分支摘要：对回滚放弃的分叉段做一次性结构化摘要。
  ///
  /// 复用结构化模板与 `run_summarize`
  /// 管线（schema 校验 + 修复重试），只返回渲染文本——调用方
  /// 不消费 `summary_json`（分支摘要无增量更新需求）。不读不写
  /// per-session 状态、不落盘（落盘由 `Harness::rollback` 负责）。
  /// 超时使用模块常量（不跟随运行时 `summary_timeout_secs` 配置）。
  /// 失败由调用方降级为占位文本，不阻断回滚。
  pub async fn summarize_divergence(
    &self,
    input: &[Message],
    summarizer_model: &ra_provider::ids::ModelId,
  ) -> Result<String, String> {
    let fut = self.run_summarize(
      input,
      BRANCH_SUMMARY_INSTRUCTION,
      summarizer_model,
      None,
    );
    match tokio::time::timeout(
      Duration::from_secs(DEFAULT_SUMMARY_TIMEOUT_SECS),
      fut,
    )
    .await
    {
      Ok(result) => result.map(|(text, _)| text),
      Err(_elapsed) => Err("branch summary timeout".to_string()),
    }
  }
}
