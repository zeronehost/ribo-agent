//! 回合进行中状态：阶段、轮级进度、转换历史与运行级指标。
//!
//! [`TurnTracker`] 由主循环持有，只做状态变更并返回快照；事件发布由调用方决定。

use std::ops::AddAssign;
use std::time::{Duration, Instant};

use ra_core::message::Usage;

/// 一轮内的进行中阶段；不含终态。
///
/// # Examples
///
/// ```
/// use ra_agent::turn_state::TurnPhase;
///
/// assert_ne!(TurnPhase::BuildingRequest, TurnPhase::FinalizingTurn);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnPhase {
  /// 构建 LLM 请求。
  BuildingRequest,
  /// 建立并消费 LLM 流。
  StreamingResponse,
  /// 处理助手终端消息。
  ProcessingAssistantMessage,
  /// 收集工具调用。
  GatheringToolCalls,
  /// 执行工具批。
  ExecutingTools,
  /// 回灌工具结果。
  ProcessingToolResults,
  /// 排水 steering 并检查取消。
  CheckingCancellation,
  /// 运行收尾，之后只产出终态。
  FinalizingTurn,
}

/// 轮级进度计数；每轮开始归零。
///
/// # Examples
///
/// ```
/// use ra_agent::turn_state::TurnProgress;
///
/// let progress = TurnProgress::default();
/// assert_eq!(progress.tool_calls_total, 0);
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TurnProgress {
  /// 本轮工具调用总数。
  pub tool_calls_total: usize,
  /// 本轮成功完成的工具调用数。
  pub tool_calls_completed: usize,
  /// 本轮失败的工具调用数。
  pub tool_calls_failed: usize,
  /// 本轮已处理的 LLM 事件数。
  pub events_processed: usize,
}

impl AddAssign<&TurnProgress> for TurnProgress {
  fn add_assign(&mut self, rhs: &Self) {
    self.tool_calls_total += rhs.tool_calls_total;
    self.tool_calls_completed += rhs.tool_calls_completed;
    self.tool_calls_failed += rhs.tool_calls_failed;
    self.events_processed += rhs.events_processed;
  }
}

/// 一次成功的阶段转换记录；由 [`TurnTracker::enter`] 在合法转换时追加。
///
/// `at` 为进入 `to` 的时刻；`duration` 为在 `from` 阶段的停留时长
///（首个转换 `from` 为 `None`，duration 为创建跟踪器至首次进入）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnTransition {
  /// 转换前的阶段；首次进入为 `None`。
  pub from: Option<TurnPhase>,
  /// 转换后的阶段。
  pub to: TurnPhase,
  /// 进入 `to` 的时刻。
  pub at: Instant,
  /// 在 `from` 阶段的停留时长。
  pub duration: Duration,
}

/// 运行级指标；在 [`TurnTracker::finish`] 时由转换历史与 token 用量派生。
///
/// 阶段耗时取自 [`TurnTransition::duration`]（`from` 阶段的停留时长），
/// 因此不含最后一次进入、且未再转出的阶段的停留时间。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TurnMetrics {
  /// 流式响应（LLM）阶段累计耗时。
  pub llm_response_time: Duration,
  /// 工具执行阶段累计耗时。
  pub tool_execution_time: Duration,
  /// 整次运行耗时。
  pub total_run_time: Duration,
  /// 累计 token 用量（取 `usage.total_tokens`，为 0 时回退 `input + output`）。
  pub tokens_processed: i64,
}

/// 对外发布的阶段快照。
///
/// # Examples
///
/// ```
/// use ra_agent::turn_state::{TurnPhase, TurnTracker};
///
/// let mut tracker = TurnTracker::new(0);
/// let snapshot = tracker.enter(TurnPhase::BuildingRequest, 1).expect("first phase");
/// assert_eq!(snapshot.phase, TurnPhase::BuildingRequest);
/// ```
#[derive(Debug, Clone)]
pub struct TurnSnapshot {
  /// 当前轮次。
  pub turn: usize,
  /// 当前阶段。
  pub phase: TurnPhase,
  /// 进入当前阶段前的阶段；失败诊断用。
  pub last_phase: Option<TurnPhase>,
  /// 本轮进度快照。
  pub progress: TurnProgress,
  /// 整次运行起点。
  pub started_at: Instant,
  /// 当前阶段起点。
  pub phase_started_at: Instant,
}

/// 运行结束时的诊断信息，不包含终态。
///
/// `progress` 为最后一轮的轮级计数；跨轮运行级总计见 `totals`。
#[derive(Debug, Clone)]
pub struct TurnFinish {
  /// 结束时的轮次。
  pub turn: usize,
  /// 失败发生前正在进行的阶段。
  pub last_phase: Option<TurnPhase>,
  /// 最后一轮的进度。
  pub progress: TurnProgress,
  /// 整次运行时长。
  pub elapsed: Duration,
  /// 全部成功的阶段转换（按发生顺序）。
  pub history: Vec<TurnTransition>,
  /// 运行级指标（由 `history` 与 token 用量派生）。
  pub metrics: TurnMetrics,
  /// 运行级总计（每轮归零前求和派生，非轮级字段）。
  pub totals: TurnProgress,
}

/// 阶段跟踪器：校验合法边、保存轮级进度并产出快照。
///
/// # Examples
///
/// ```
/// use ra_agent::turn_state::{TurnPhase, TurnTracker};
///
/// let mut tracker = TurnTracker::new(0);
/// tracker.enter(TurnPhase::BuildingRequest, 1);
/// let snapshot = tracker.enter(TurnPhase::StreamingResponse, 1).expect("next phase");
/// assert_eq!(snapshot.last_phase, Some(TurnPhase::BuildingRequest));
/// ```
#[derive(Debug)]
pub struct TurnTracker {
  turn: usize,
  phase: Option<TurnPhase>,
  last_phase: Option<TurnPhase>,
  progress: TurnProgress,
  history: Vec<TurnTransition>,
  run_totals: TurnProgress,
  tokens_processed: i64,
  started_at: Instant,
  phase_started_at: Instant,
}

impl TurnTracker {
  /// 创建跟踪器；`initial_turn` 传调用方当前的轮次。
  ///
  /// # Examples
  ///
  /// ```
  /// use ra_agent::turn_state::TurnTracker;
  ///
  /// let tracker = TurnTracker::new(3);
  /// assert_eq!(tracker.finish().turn, 3);
  /// ```
  pub fn new(initial_turn: usize) -> Self {
    let now = Instant::now();
    Self {
      turn: initial_turn,
      phase: None,
      last_phase: None,
      progress: TurnProgress::default(),
      history: Vec::new(),
      run_totals: TurnProgress::default(),
      tokens_processed: 0,
      started_at: now,
      phase_started_at: now,
    }
  }

  /// 进入新阶段；仅在阶段实际变化时返回快照。
  ///
  /// `BuildingRequest` 会写入调用方传入的轮次并归零进度。非法转换在
  /// debug 构建中触发断言，release 构建中忽略并返回 `None`。
  ///
  /// # Examples
  ///
  /// ```
  /// use ra_agent::turn_state::{TurnPhase, TurnTracker};
  ///
  /// let mut tracker = TurnTracker::new(0);
  /// let snapshot = tracker
  ///   .enter(TurnPhase::BuildingRequest, 1)
  ///   .expect("first phase");
  /// assert_eq!(snapshot.turn, 1);
  /// ```
  pub fn enter(
    &mut self,
    phase: TurnPhase,
    turn: usize,
  ) -> Option<TurnSnapshot> {
    if self.phase == Some(phase) {
      return None;
    }

    let from = self.phase;
    let valid = is_valid_transition(from, phase);
    debug_assert!(
      valid,
      "invalid turn phase transition: {from:?} -> {phase:?}"
    );
    if !valid {
      tracing::warn!(
        from = ?from,
        to = ?phase,
        "invalid turn phase transition ignored"
      );
      return None;
    }

    let now = Instant::now();
    self.history.push(TurnTransition {
      from,
      to: phase,
      at: now,
      duration: now.saturating_duration_since(self.phase_started_at),
    });

    if phase == TurnPhase::BuildingRequest {
      self.turn = turn;
      // 运行级总计在归零前并入上一轮（或首轮前的空）计数
      self.run_totals += &self.progress;
      self.progress = TurnProgress::default();
    }

    self.last_phase = from;
    self.phase = Some(phase);
    self.phase_started_at = now;
    Some(self.snapshot())
  }

  /// 更新本轮进度；不触发事件发布。
  ///
  /// # Examples
  ///
  /// ```
  /// use ra_agent::turn_state::{TurnPhase, TurnTracker};
  ///
  /// let mut tracker = TurnTracker::new(0);
  /// tracker.enter(TurnPhase::BuildingRequest, 1);
  /// tracker.note_progress(|progress| progress.tool_calls_total = 2);
  /// assert_eq!(tracker.finish().progress.tool_calls_total, 2);
  /// ```
  pub fn note_progress(&mut self, update: impl FnOnce(&mut TurnProgress)) {
    update(&mut self.progress);
  }

  /// 累计 token 用量。
  ///
  /// 总量取 `total_tokens`，为 0 时回退 `input + output`（与
  /// `Usage::context_tokens` 的降级口径一致）。
  pub fn note_usage(&mut self, usage: &Usage) {
    let total = if usage.total_tokens > 0 {
      usage.total_tokens
    } else {
      usage.input + usage.output
    };
    self.tokens_processed += total;
  }

  /// 结束跟踪并产出诊断信息。
  ///
  /// `metrics` 由转换历史与 token 用量派生；`totals` 为运行级总计
  ///（每轮归零前并入 + 最后一轮收尾并入）。
  ///
  /// # Examples
  ///
  /// ```
  /// use ra_agent::turn_state::TurnTracker;
  ///
  /// let tracker = TurnTracker::new(2);
  /// assert_eq!(tracker.finish().turn, 2);
  /// ```
  pub fn finish(self) -> TurnFinish {
    let mut totals = self.run_totals;
    totals += &self.progress;
    let metrics = derive_metrics(
      &self.history,
      self.started_at.elapsed(),
      self.tokens_processed,
    );
    TurnFinish {
      turn: self.turn,
      last_phase: self.last_phase,
      progress: self.progress,
      elapsed: self.started_at.elapsed(),
      history: self.history,
      metrics,
      totals,
    }
  }

  fn snapshot(&self) -> TurnSnapshot {
    TurnSnapshot {
      turn: self.turn,
      phase: self.phase.expect("phase set before snapshot"),
      last_phase: self.last_phase,
      progress: self.progress.clone(),
      started_at: self.started_at,
      phase_started_at: self.phase_started_at,
    }
  }
}

/// 从转换历史派生运行级指标（纯函数，便于离线测试）。
///
/// 阶段耗时取自各转换中 `from` 阶段的停留时长；最后一次进入、
/// 且未再转出的阶段不计入（收尾阶段停留极短，可忽略）。
fn derive_metrics(
  history: &[TurnTransition],
  total_run_time: Duration,
  tokens_processed: i64,
) -> TurnMetrics {
  let mut metrics = TurnMetrics {
    total_run_time,
    tokens_processed,
    ..TurnMetrics::default()
  };
  for transition in history {
    match transition.from {
      Some(TurnPhase::StreamingResponse) => {
        metrics.llm_response_time += transition.duration;
      }
      Some(TurnPhase::ExecutingTools) => {
        metrics.tool_execution_time += transition.duration;
      }
      _ => {}
    }
  }
  metrics
}

fn is_valid_transition(from: Option<TurnPhase>, to: TurnPhase) -> bool {
  matches!(
    (from, to),
    (None, TurnPhase::BuildingRequest)
      | (
        Some(TurnPhase::BuildingRequest),
        TurnPhase::StreamingResponse
      )
      | (
        Some(TurnPhase::StreamingResponse),
        TurnPhase::ProcessingAssistantMessage
      )
      | (
        Some(TurnPhase::ProcessingAssistantMessage),
        TurnPhase::GatheringToolCalls | TurnPhase::FinalizingTurn
      )
      | (
        Some(TurnPhase::GatheringToolCalls),
        TurnPhase::ExecutingTools
      )
      | (
        Some(TurnPhase::ExecutingTools),
        TurnPhase::ProcessingToolResults
      )
      | (
        Some(TurnPhase::ProcessingToolResults),
        TurnPhase::CheckingCancellation
      )
      | (
        Some(TurnPhase::CheckingCancellation),
        TurnPhase::BuildingRequest | TurnPhase::FinalizingTurn
      )
      | (Some(_), TurnPhase::FinalizingTurn)
  )
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn legal_path_updates_snapshot() {
    let mut tracker = TurnTracker::new(0);
    let first = tracker
      .enter(TurnPhase::BuildingRequest, 1)
      .expect("first phase");
    assert_eq!(first.turn, 1);
    assert_eq!(first.phase, TurnPhase::BuildingRequest);
    assert_eq!(first.last_phase, None);
    assert_eq!(first.progress, TurnProgress::default());

    let second = tracker
      .enter(TurnPhase::StreamingResponse, 1)
      .expect("next phase");
    assert_eq!(second.last_phase, Some(TurnPhase::BuildingRequest));
    assert_eq!(second.turn, 1);
  }

  #[test]
  fn same_phase_does_not_publish_snapshot() {
    let mut tracker = TurnTracker::new(0);
    tracker.enter(TurnPhase::BuildingRequest, 1);
    assert!(tracker.enter(TurnPhase::BuildingRequest, 1).is_none());
  }

  #[test]
  fn building_request_resets_progress() {
    let mut tracker = TurnTracker::new(0);
    tracker.enter(TurnPhase::BuildingRequest, 1);
    tracker.note_progress(|progress| {
      progress.tool_calls_total = 2;
      progress.tool_calls_completed = 1;
      progress.tool_calls_failed = 1;
    });
    tracker.enter(TurnPhase::StreamingResponse, 1);
    tracker.enter(TurnPhase::ProcessingAssistantMessage, 1);
    tracker.enter(TurnPhase::GatheringToolCalls, 1);
    tracker.enter(TurnPhase::ExecutingTools, 1);
    tracker.enter(TurnPhase::ProcessingToolResults, 1);
    tracker.enter(TurnPhase::CheckingCancellation, 1);

    let next_turn = tracker
      .enter(TurnPhase::BuildingRequest, 2)
      .expect("next turn");
    assert_eq!(next_turn.turn, 2);
    assert_eq!(next_turn.progress, TurnProgress::default());
  }

  #[test]
  fn finish_reports_last_phase_and_progress() {
    let mut tracker = TurnTracker::new(0);
    tracker.enter(TurnPhase::BuildingRequest, 1);
    tracker.enter(TurnPhase::StreamingResponse, 1);
    tracker.enter(TurnPhase::ProcessingAssistantMessage, 1);
    tracker.enter(TurnPhase::GatheringToolCalls, 1);
    tracker.enter(TurnPhase::ExecutingTools, 1);
    tracker.note_progress(|progress| {
      progress.tool_calls_total = 3;
      progress.tool_calls_completed = 2;
      progress.tool_calls_failed = 1;
    });
    tracker.enter(TurnPhase::ProcessingToolResults, 1);
    tracker.enter(TurnPhase::FinalizingTurn, 1);

    let finish = tracker.finish();
    assert_eq!(finish.turn, 1);
    assert_eq!(finish.last_phase, Some(TurnPhase::ProcessingToolResults));
    assert_eq!(finish.progress.tool_calls_total, 3);
    assert_eq!(finish.progress.tool_calls_completed, 2);
    assert_eq!(finish.progress.tool_calls_failed, 1);
  }

  #[test]
  fn transition_table_covers_normal_and_error_edges() {
    assert!(is_valid_transition(None, TurnPhase::BuildingRequest));
    assert!(!is_valid_transition(None, TurnPhase::StreamingResponse));
    assert!(is_valid_transition(
      Some(TurnPhase::BuildingRequest),
      TurnPhase::StreamingResponse
    ));
    assert!(is_valid_transition(
      Some(TurnPhase::CheckingCancellation),
      TurnPhase::BuildingRequest
    ));
    assert!(is_valid_transition(
      Some(TurnPhase::ExecutingTools),
      TurnPhase::FinalizingTurn
    ));
    assert!(!is_valid_transition(
      Some(TurnPhase::ExecutingTools),
      TurnPhase::StreamingResponse
    ));
  }

  // 场景：转换历史按发生顺序累积。
  // 预期：每次合法转换追加一条记录，from / to 与转换序一致。
  #[test]
  fn history_records_transitions_in_order() {
    let mut tracker = TurnTracker::new(0);
    tracker.enter(TurnPhase::BuildingRequest, 1);
    tracker.enter(TurnPhase::StreamingResponse, 1);
    tracker.enter(TurnPhase::ProcessingAssistantMessage, 1);
    tracker.enter(TurnPhase::FinalizingTurn, 1);

    let history = &tracker.finish().history;
    assert_eq!(history.len(), 4);
    assert_eq!(history[0].from, None);
    assert_eq!(history[0].to, TurnPhase::BuildingRequest);
    assert_eq!(history[1].from, Some(TurnPhase::BuildingRequest));
    assert_eq!(history[1].to, TurnPhase::StreamingResponse);
    assert_eq!(history[3].to, TurnPhase::FinalizingTurn, "收尾转换也应入史");
  }

  // 场景：指标由转换历史派生（纯函数离线测试）。
  // 预期：StreamingResponse / ExecutingTools 的停留时长分别计入
  // llm / tool 指标；其余阶段与最后未转出的阶段不计入。
  #[test]
  fn metrics_derive_from_history() {
    let at = Instant::now();
    let history = vec![
      TurnTransition {
        from: None,
        to: TurnPhase::BuildingRequest,
        at,
        duration: Duration::from_millis(1),
      },
      TurnTransition {
        from: Some(TurnPhase::BuildingRequest),
        to: TurnPhase::StreamingResponse,
        at,
        // duration 是在 from（BuildingRequest）阶段的停留时长
        duration: Duration::from_millis(2),
      },
      TurnTransition {
        from: Some(TurnPhase::StreamingResponse),
        to: TurnPhase::ProcessingAssistantMessage,
        at,
        // LLM 耗时取转出 StreamingResponse 的这条停留时长
        duration: Duration::from_millis(100),
      },
      TurnTransition {
        from: Some(TurnPhase::ProcessingAssistantMessage),
        to: TurnPhase::ExecutingTools,
        at,
        duration: Duration::from_millis(3),
      },
      TurnTransition {
        from: Some(TurnPhase::ExecutingTools),
        to: TurnPhase::ProcessingToolResults,
        at,
        duration: Duration::from_millis(50),
      },
      TurnTransition {
        from: Some(TurnPhase::ProcessingToolResults),
        to: TurnPhase::FinalizingTurn,
        at,
        duration: Duration::from_millis(4),
      },
    ];

    let metrics = derive_metrics(&history, Duration::from_millis(160), 42);
    assert_eq!(metrics.llm_response_time, Duration::from_millis(100));
    assert_eq!(metrics.tool_execution_time, Duration::from_millis(50));
    assert_eq!(metrics.total_run_time, Duration::from_millis(160));
    assert_eq!(metrics.tokens_processed, 42);
  }

  // 场景：运行级总计跨轮累积（归零前并入 + 收尾并入）。
  // 预期：totals 为各轮之和，progress 仍只反映最后一轮。
  // 跨轮必须经合法边 CheckingCancellation -> BuildingRequest；
  // 同 phase 重复 enter 是 no-op，不会并入 totals。
  #[test]
  fn totals_accumulate_across_turns() {
    let mut tracker = TurnTracker::new(0);
    tracker.enter(TurnPhase::BuildingRequest, 1);
    tracker.note_progress(|progress| {
      progress.tool_calls_total = 2;
      progress.tool_calls_completed = 2;
      progress.events_processed = 10;
    });
    // 第一轮正常推进到取消检查，随后进入第二轮
    for phase in [
      TurnPhase::StreamingResponse,
      TurnPhase::ProcessingAssistantMessage,
      TurnPhase::GatheringToolCalls,
      TurnPhase::ExecutingTools,
      TurnPhase::ProcessingToolResults,
      TurnPhase::CheckingCancellation,
    ] {
      tracker.enter(phase, 1);
    }
    tracker.enter(TurnPhase::BuildingRequest, 2);
    tracker.note_progress(|progress| {
      progress.tool_calls_total = 1;
      progress.tool_calls_failed = 1;
    });

    let finish = tracker.finish();
    assert_eq!(finish.totals.tool_calls_total, 3);
    assert_eq!(finish.totals.tool_calls_completed, 2);
    assert_eq!(finish.totals.tool_calls_failed, 1);
    assert_eq!(finish.totals.events_processed, 10);
    assert_eq!(finish.progress.tool_calls_total, 1, "轮级进度仍是最后一轮");
  }

  // 场景：token 用量累计。
  // 预期：total_tokens 优先；为 0 时回退 input + output。
  #[test]
  fn note_usage_accumulates_tokens() {
    let mut tracker = TurnTracker::new(0);

    let mut usage = Usage::zero();
    usage.total_tokens = 24;
    tracker.note_usage(&usage);
    assert_eq!(tracker.finish().metrics.tokens_processed, 24);

    let mut tracker = TurnTracker::new(0);
    let mut usage = Usage::zero();
    usage.input = 6;
    usage.output = 18;
    tracker.note_usage(&usage);
    assert_eq!(tracker.finish().metrics.tokens_processed, 24);
  }
}
