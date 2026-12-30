//! Agent 主循环：LLM 调用 → ToolCall 收集 → 工具批执行 → 结果回灌 →
//! 终止判定。
//!
//! 关键语义：
//!
//! - **重入双检查**：`running` CAS 快速拒绝 + `run_lock.try_lock` 兜底
//!   竞态窗口，两者任一失败均返回 `agent.session_busy`；
//! - **截断失败不变式**：`StopReason::Length` 且带工具调用时全部原位
//!   失败回灌，不执行任何工具（照常续跑）；
//! - **事件序解耦**：并行批 `ToolExecutionEnd` 按完成序发射，
//!   回灌消息按源顺序发射；
//! - **错误回灌**：工具失败以 `is_error: true` 结果回灌模型，
//!   循环继续；`tool.cancelled` 触发批量终止；
//! - **错误路径也写回转录**：入口收尾统一执行（包括
//!   `max_iterations` 失败），已产出消息不丢失。

use std::sync::{Arc, atomic::Ordering};

use ra_core::{
  error::{RiboError, RiboResult, for_code, for_error},
  message::{
    AssistantMessage, Content, Message, StopReason, TextContent, ToolCall,
    ToolResultMessage,
  },
  redact::redact_text,
  utils::time::now_ms,
};
use ra_provider::{
  options::{CancelToken, StreamOptions},
  stream::ProviderEvent,
};
use ra_tools::{
  context::ToolContext,
  types::{ToolExecutionMode, ToolExecutionResult, ToolOutput},
};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::{
  error::{
    budget_exceeded, context_build_error, max_iterations, repeated_truncation,
    session_busy, tool_exec_error,
  },
  events::AgentEvent,
  human::append_replan_instruction_to_results,
  planning::plan_markdown_text,
  reflection::{
    ReflectionOutcome, latest_plan_goal, reflect_phase, should_reflect,
  },
  session::Session,
  traits::{AgentEmitter, ToolProvider},
  turn_state::{TurnFinish, TurnPhase, TurnTracker},
  types::{
    AgentContext, LoopConfig, LoopDeps, LoopOutcome, LoopReport, RunAttribution,
  },
};
mod loop_guards;
pub(crate) use loop_guards::turn_guards;

mod loop_prepare;
pub(crate) use loop_prepare::prepare_turn;

mod loop_entry;
pub(crate) use loop_entry::*;
pub use loop_entry::{run_agent_loop, run_agent_loop_continue};

mod loop_core;
pub(crate) use loop_core::*;

mod streaming_and_batches;
pub(crate) use streaming_and_batches::*;

mod tool_result_folding;
pub(crate) use tool_result_folding::*;

#[cfg(test)]
mod tests {
  use std::sync::{Arc, Mutex};

  use ra_core::message::{StopReason, Usage, UserContent};
  use ra_provider::{
    adapters::mock::{MockProvider, MockStep},
    context::Context as ProviderContext,
    ids::ModelId,
  };
  use ra_tools::types::ToolExecutionMode;

  use super::*;
  use crate::{
    adapter::ToolManagerAdapter,
    emit::CollectorEmitter,
    error::{
      BUDGET_EXCEEDED, CONTEXT_BUILD_ERROR, MAX_ITERATIONS,
      REPEATED_TRUNCATION, SESSION_BUSY,
    },
    test_support::*,
    traits::{
      ContextProvider, PassthroughContextProvider, RunPersister,
      user_text_message,
    },
    turn_state::TurnProgress,
    types::{CheckpointPolicy, CheckpointSink},
    usage::{BudgetConfig, ToolUsage},
  };
  use ra_tools::manager::ToolManager;

  /// checkpoint 桩：记录 persist_partial 调用（run_id + 传入条数），
  /// 可注入失败以覆盖写盘异常分支。
  #[derive(Default)]
  struct RecordingPersister {
    calls: std::sync::Mutex<Vec<PartialCall>>,
    fail: bool,
  }

  struct PartialCall {
    run_id: String,
    message_count: usize,
  }

  impl Clone for PartialCall {
    fn clone(&self) -> Self {
      Self {
        run_id: self.run_id.clone(),
        message_count: self.message_count,
      }
    }
  }

  impl RecordingPersister {
    fn failing() -> Self {
      Self {
        calls: std::sync::Mutex::new(Vec::new()),
        fail: true,
      }
    }

    fn snapshot(&self) -> Vec<PartialCall> {
      self.calls.lock().expect("桩锁有效").clone()
    }
  }

  #[async_trait::async_trait]
  impl RunPersister for RecordingPersister {
    async fn persist_partial(
      &self,
      _session_key: &str,
      run_id: &str,
      messages: &[Message],
    ) -> RiboResult<()> {
      if self.fail {
        return Err(context_build_error("s1", "injected checkpoint failure"));
      }
      self.calls.lock().expect("桩锁有效").push(PartialCall {
        run_id: run_id.to_string(),
        message_count: messages.len(),
      });
      Ok(())
    }
  }

  /// 一次循环测试的运行环境。
  struct TestRun {
    /// 会话（工具桩持有同一条 Arc 以支持 Steer / CancelRoot 行为）。
    session: Arc<Session>,
    /// 循环配置。
    config: LoopConfig,
    /// 事件收集器。
    collector: Arc<CollectorEmitter>,
    /// 循环依赖。
    deps: LoopDeps,
    /// 工具桩句柄（调用记录断言用）。
    tools: Arc<MockTools>,
    /// mock 提供方句柄（LLM 调用次数断言用）。
    provider: Arc<MockProvider>,
  }

  /// 建立运行环境；`tools_builder` 可定制工具桩，`tune` 可调整循环配置。
  ///
  /// 工具桩构造时统一拿到会话句柄（Steer / CancelRoot 行为的注入点）。
  fn test_run_tuned(
    steps: Vec<MockStep>,
    tools_builder: impl FnOnce(Arc<Session>) -> MockTools,
    tune: impl FnOnce(LoopConfig) -> LoopConfig,
  ) -> TestRun {
    let session = Arc::new(Session::new("s1"));
    let config = tune(LoopConfig::for_session(&session));
    let collector = Arc::new(CollectorEmitter::new());
    let (gateway, provider) = mock_gateway_with_recorder(steps);
    let tools = Arc::new(tools_builder(session.clone()));
    let deps = make_deps(gateway, tools.clone());
    TestRun {
      session,
      config,
      collector,
      deps,
      tools,
      provider,
    }
  }

  /// 建立默认配置的运行环境（全部调用走指定默认行为）。
  fn test_run(steps: Vec<MockStep>, default_behavior: ToolBehavior) -> TestRun {
    test_run_tuned(
      steps,
      |session| MockTools::new(default_behavior).with_session(session),
      |config| config,
    )
  }

  /// 建立禁用网关重试的运行环境：建流失败直接上抛，不被后续脚本步骤掩盖。
  fn test_run_no_retry(
    steps: Vec<MockStep>,
    default_behavior: ToolBehavior,
  ) -> TestRun {
    let session = Arc::new(Session::new("s1"));
    let config = LoopConfig::for_session(&session);
    let collector = Arc::new(CollectorEmitter::new());
    let (gateway, provider) = mock_gateway_no_retry(steps);
    let tools =
      Arc::new(MockTools::new(default_behavior).with_session(session.clone()));
    let deps = make_deps(gateway, tools.clone());
    TestRun {
      session,
      config,
      collector,
      deps,
      tools,
      provider,
    }
  }

  /// 驱动一次循环（收集器已在环境中挂载）。
  async fn drive(run: &TestRun, input: Vec<Message>) -> RiboResult<LoopReport> {
    let emitter: Arc<dyn AgentEmitter> = run.collector.clone();
    run_agent_loop(&run.deps, &run.session, input, &run.config, emitter).await
  }

  /// 单条用户文本输入。
  fn input() -> Vec<Message> {
    vec![user_text_message("hi")]
  }

  /// 构造单工具调用的助手消息步骤（echo 工具）。
  fn tool_use_step(call_id: &str) -> MockStep {
    complete_step(
      StopReason::ToolUse,
      assistant_with_tool_calls(vec![tool_call(
        call_id,
        "echo",
        serde_json::json!({ "text": "hi" }),
      )]),
    )
  }

  /// 取 User 消息的文本载荷（断言辅助）。
  fn user_text(message: &Message) -> String {
    match message {
      Message::User(user) => match &user.content {
        UserContent::Text(text) => text.clone(),
        other => panic!("应为纯文本内容，实际 {other:?}"),
      },
      other => panic!("应为 User 消息，实际 {other:?}"),
    }
  }

  /// 取新增消息中下标为 index 的工具结果。
  fn tool_result_at(messages: &[Message], index: usize) -> &ToolResultMessage {
    let Message::ToolResult(result) = &messages[index] else {
      panic!("第 {index} 条应为工具结果消息");
    };
    result
  }

  #[tokio::test]
  async fn reentry_rejected_by_cas_gate() {
    let session = Arc::new(Session::new("s1"));
    let collector = Arc::new(CollectorEmitter::new());
    let (gateway, provider) = mock_gateway_with_recorder(vec![complete_step(
      StopReason::Stop,
      text_assistant("x"),
    )]);
    let deps = make_deps(gateway, Arc::new(MockTools::new(ToolBehavior::Ok)));
    let config = LoopConfig::for_session(&session);
    session
      .running
      .store(true, std::sync::atomic::Ordering::Release);

    let emitter: Arc<dyn AgentEmitter> = collector.clone();
    let err = run_agent_loop(&deps, &session, input(), &config, emitter)
      .await
      .expect_err("重入应被拒绝");

    assert_eq!(err.code(), SESSION_BUSY);
    assert!(collector.snapshot().is_empty(), "拒绝路径不应发射任何事件");
    assert_eq!(provider.record().len(), 0, "拒绝路径不应发起 LLM 调用");
  }

  #[tokio::test]
  async fn reentry_rejected_by_run_lock_probe() {
    let session = Arc::new(Session::new("s1"));
    let collector = Arc::new(CollectorEmitter::new());
    let (gateway, _provider) = mock_gateway_with_recorder(vec![complete_step(
      StopReason::Stop,
      text_assistant("x"),
    )]);
    let deps = make_deps(gateway, Arc::new(MockTools::new(ToolBehavior::Ok)));
    let config = LoopConfig::for_session(&session);

    // 强制构造「CAS 可通过但锁被占用」的窗口：持有锁并复位运行标志
    let guard = session.run_lock.try_lock().expect("初始应可锁定");
    session
      .running
      .store(false, std::sync::atomic::Ordering::Release);

    let emitter: Arc<dyn AgentEmitter> = collector.clone();
    let err = run_agent_loop(&deps, &session, input(), &config, emitter)
      .await
      .expect_err("锁被占用应拒绝重入");

    assert_eq!(err.code(), SESSION_BUSY);
    assert!(!session.is_running(), "探测失败必须复位运行标志");
    assert!(collector.snapshot().is_empty());
    drop(guard);
  }

  #[tokio::test]
  async fn context_build_failure_resets_running() {
    struct FailingContextProvider;

    #[async_trait::async_trait]
    impl ContextProvider for FailingContextProvider {
      async fn build(
        &self,
        _session: &Session,
        _input: Vec<Message>,
      ) -> RiboResult<AgentContext> {
        Err(context_build_error("s1", "injected failure"))
      }
    }

    let session = Arc::new(Session::new("s1"));
    let collector = Arc::new(CollectorEmitter::new());
    let deps = LoopDeps {
      gateway: mock_gateway(Vec::new()),
      model: ModelId::parse("mock-model").expect("mock 模型 ID 合法"),
      tools: Arc::new(MockTools::new(ToolBehavior::Ok)),
      context_provider: Arc::new(FailingContextProvider),
    };
    let config = LoopConfig::for_session(&session);

    let emitter: Arc<dyn AgentEmitter> = collector.clone();
    let err = run_agent_loop(&deps, &session, input(), &config, emitter)
      .await
      .expect_err("构建失败应上抛");

    assert_eq!(err.code(), CONTEXT_BUILD_ERROR);
    assert!(!session.is_running(), "失败路径必须复位运行标志");
    assert!(
      collector.snapshot().is_empty(),
      "构建失败发生在起始事件之前"
    );
  }

  #[tokio::test]
  async fn empty_input_with_empty_transcript_is_rejected() {
    let run = test_run(
      vec![complete_step(StopReason::Stop, text_assistant("x"))],
      ToolBehavior::Ok,
    );

    let err = drive(&run, Vec::new()).await.expect_err("空转录不可续跑");

    assert_eq!(err.code(), CONTEXT_BUILD_ERROR);
    assert!(!run.session.is_running());
    assert!(run.collector.snapshot().is_empty());
    assert_eq!(run.provider.record().len(), 0);
  }

  #[tokio::test]
  async fn empty_input_ending_with_assistant_is_rejected() {
    let run = test_run(
      vec![complete_step(StopReason::Stop, text_assistant("x"))],
      ToolBehavior::Ok,
    );
    run
      .session
      .append_messages(&[Message::from(text_assistant("done"))]);

    let err = drive(&run, Vec::new())
      .await
      .expect_err("尾条为助手不可续跑");

    assert_eq!(err.code(), CONTEXT_BUILD_ERROR);
    assert!(!run.session.is_running());
    assert_eq!(run.provider.record().len(), 0);
  }

  #[tokio::test]
  async fn single_turn_completes_with_event_sequence() {
    let run = test_run(
      vec![complete_step(StopReason::Stop, text_assistant("reply"))],
      ToolBehavior::Ok,
    );

    let report = drive(&run, input()).await.expect("正常完成");

    assert_eq!(report.outcome, LoopOutcome::Completed);
    assert_eq!(report.new_messages.len(), 2);
    assert_eq!(run.session.snapshot(), report.new_messages);
    assert!(!run.session.is_running());
    assert!(
      run
        .config
        .attribution
        .produced
        .lock()
        .expect("归集器锁有效")
        .is_empty(),
      "成功路径不填充产出归集器（调用方直接消费返回值）"
    );

    // 事件序：Complete 步骤只有 Start+Done，无 MessageUpdate。
    // 状态事件与生命周期事件同流共存，此处只断言生命周期序。
    assert_eq!(
      run.collector.lifecycle_tags(),
      vec![
        "agent_start",
        "turn_start",
        "message_start",
        "message_end",
        "message_start",
        "message_end",
        "turn_end",
        "agent_end",
      ]
    );
    let events = run.collector.snapshot();
    assert!(events.last().expect("至少一个事件").is_terminal());
    assert_eq!(
      events.iter().filter(|event| event.is_terminal()).count(),
      1,
      "恰好一个终态事件"
    );
  }

  //（否则 TUI turn 永久停留 InFlight）。
  #[tokio::test]
  async fn max_iterations_returns_error_and_writes_back() {
    let run = test_run_tuned(
      vec![tool_use_step("c1")],
      |session| MockTools::new(ToolBehavior::Ok).with_session(session),
      |config| config.with_max_iterations(1),
    );

    let err = drive(&run, input()).await.expect_err("应超限");

    assert_eq!(err.code(), MAX_ITERATIONS);
    assert_eq!(
      run.provider.record().len(),
      1,
      "超限发生在第二次 LLM 调用之前"
    );
    assert!(!run.session.is_running());

    // 错误路径也写回转录：输入 + 助手 + 工具结果
    let snapshot = run.session.snapshot();
    assert_eq!(snapshot.len(), 3);
    assert!(matches!(&snapshot[1], Message::Assistant(_)));
    let result = tool_result_at(&snapshot, 2);
    assert_eq!(result.tool_call_id, "c1");
    assert!(!result.is_error);

    // 失败路径填充产出归集器：调用方据此补写
    assert_eq!(
      run
        .config
        .attribution
        .produced
        .lock()
        .expect("归集器锁有效")
        .len(),
      3,
      "失败路径应把全部产出移入归集器"
    );

    // 错误路径仍补发 agent_end：恰好一个终态事件，且为末事件
    let tags = run.collector.tags();
    assert_eq!(tags.last().copied(), Some("agent_end"));
    assert_eq!(
      run
        .collector
        .snapshot()
        .iter()
        .filter(|event| event.is_terminal())
        .count(),
      1,
      "仅一个终态事件"
    );

    // 终态事件携带失败语义：轮次超限的 outcome 为 failed，
    // webhook / headless JSON 消费者据此不把失败当成成功。
    let outcome =
      run
        .collector
        .snapshot()
        .iter()
        .rev()
        .find_map(|event| match event {
          AgentEvent::AgentEnd { outcome, .. } => Some(*outcome),
          _ => None,
        });
    assert_eq!(outcome, Some(LoopOutcome::Failed));
  }

  #[tokio::test]
  async fn truncated_tool_calls_fail_in_place_without_execution() {
    let run = test_run(
      vec![
        complete_step(
          StopReason::Length,
          truncated_assistant_with_tool_calls(vec![tool_call(
            "c1",
            "echo",
            serde_json::json!({ "text": "hi" }),
          )]),
        ),
        complete_step(StopReason::Stop, text_assistant("recovered")),
      ],
      ToolBehavior::Ok,
    );

    let report = drive(&run, input()).await.expect("应正常收敛");

    assert_eq!(report.outcome, LoopOutcome::Completed);
    assert_eq!(run.provider.record().len(), 2);
    assert!(run.tools.calls().is_empty(), "截断路径不得执行任何工具");

    let result = tool_result_at(&report.new_messages, 2);
    assert!(result.is_error);
    assert!(
      matches!(&result.content[0], Content::Text(t) if t.content.contains("truncated")),
      "截断原因应进入回灌文本"
    );
  }

  #[tokio::test]
  async fn tool_round_event_sequence_and_transcript() {
    let run = test_run(
      vec![
        tool_use_step("c1"),
        complete_step(StopReason::Stop, text_assistant("done")),
      ],
      ToolBehavior::Ok,
    );

    let report = drive(&run, input()).await.expect("正常收敛");

    assert_eq!(report.outcome, LoopOutcome::Completed);
    assert_eq!(run.provider.record().len(), 2);
    assert_eq!(report.new_messages.len(), 4);
    assert_eq!(run.session.snapshot(), report.new_messages);

    let result = tool_result_at(&report.new_messages, 2);
    assert_eq!(result.tool_call_id, "c1");
    assert!(!result.is_error);

    // 状态事件与生命周期事件同流共存，此处只断言生命周期序。
    assert_eq!(
      run.collector.lifecycle_tags(),
      vec![
        "agent_start",
        "turn_start",
        "message_start",
        "message_end",
        "message_start",
        "message_end",
        "tool_execution_start",
        "tool_execution_end",
        "message_start",
        "message_end",
        "turn_end",
        "turn_start",
        "message_start",
        "message_end",
        "turn_end",
        "agent_end",
      ]
    );
  }

  #[tokio::test]
  async fn tool_error_backfills_and_continues() {
    let run = test_run(
      vec![
        tool_use_step("c1"),
        complete_step(StopReason::Stop, text_assistant("self-corrected")),
      ],
      ToolBehavior::Err("injected failure"),
    );

    let report = drive(&run, input()).await.expect("错误应回灌而非上抛");

    assert_eq!(report.outcome, LoopOutcome::Completed);
    assert_eq!(run.provider.record().len(), 2, "失败后循环应继续");

    let result = tool_result_at(&report.new_messages, 2);
    assert!(result.is_error);
    assert!(
      matches!(&result.content[0], Content::Text(t) if t.content.contains("injected failure")),
      "错误文本应进入回灌内容"
    );
  }

  #[tokio::test]
  async fn tool_cancelled_terminates_batch_and_completes() {
    let run = test_run(vec![tool_use_step("c1")], ToolBehavior::Cancel);

    let report = drive(&run, input()).await.expect("取消走回灌路径");

    assert_eq!(
      report.outcome,
      LoopOutcome::Completed,
      "取消标志在批量终止后不再被检查"
    );
    assert_eq!(run.provider.record().len(), 1);

    let result = tool_result_at(&report.new_messages, 2);
    assert!(result.is_error);
  }

  #[tokio::test]
  async fn terminate_result_ends_loop_as_completed() {
    let run = test_run(vec![tool_use_step("c1")], ToolBehavior::Terminate);

    let report = drive(&run, input()).await.expect("terminate 应正常收敛");

    assert_eq!(report.outcome, LoopOutcome::Completed);
    assert_eq!(run.provider.record().len(), 1);

    let result = tool_result_at(&report.new_messages, 2);
    assert!(!result.is_error);
  }

  #[tokio::test]
  async fn parallel_tool_panic_folds_into_error_backfill() {
    let run = test_run(
      vec![
        tool_use_step("c1"),
        complete_step(StopReason::Stop, text_assistant("recovered")),
      ],
      ToolBehavior::Panic,
    );

    let report = drive(&run, input()).await.expect("panic 应被折叠");

    assert_eq!(report.outcome, LoopOutcome::Completed);
    assert_eq!(run.provider.record().len(), 2);

    let result = tool_result_at(&report.new_messages, 2);
    assert!(result.is_error);
    assert!(
      matches!(&result.content[0], Content::Text(t) if t.content.contains("panicked")),
      "panic 折叠文本应进入回灌内容"
    );
  }

  #[tokio::test]
  async fn parallel_batch_decouples_completion_and_source_order() {
    let run = test_run_tuned(
      vec![
        complete_step(
          StopReason::ToolUse,
          assistant_with_tool_calls(vec![
            tool_call("c1", "echo", serde_json::json!({})),
            tool_call("c2", "echo", serde_json::json!({})),
          ]),
        ),
        complete_step(StopReason::Stop, text_assistant("done")),
      ],
      // 按调用 ID 指定差异化睡眠：c1 慢、c2 快
      |session| {
        MockTools::new(ToolBehavior::Ok)
          .with_session(session)
          .with_call_behavior("c1", ToolBehavior::Sleep(50))
          .with_call_behavior("c2", ToolBehavior::Sleep(5))
      },
      |config| config,
    );

    let report = drive(&run, input()).await.expect("正常收敛");

    assert_eq!(report.outcome, LoopOutcome::Completed);

    // 完成序：c2（5ms）先于 c1（50ms）结束
    let ends: Vec<String> = run
      .collector
      .snapshot()
      .iter()
      .filter_map(|event| match event {
        AgentEvent::ToolExecutionEnd { tool_call_id, .. } => {
          Some(tool_call_id.clone())
        }
        _ => None,
      })
      .collect();
    assert_eq!(ends, vec!["c2", "c1"], "End 事件按完成序发射");

    // 回灌按源顺序
    let first = tool_result_at(&report.new_messages, 2);
    let second = tool_result_at(&report.new_messages, 3);
    assert_eq!(first.tool_call_id, "c1");
    assert_eq!(second.tool_call_id, "c2");
  }

  #[tokio::test]
  async fn sequential_mode_runs_batch_in_order() {
    let run = test_run_tuned(
      vec![
        complete_step(
          StopReason::ToolUse,
          assistant_with_tool_calls(vec![
            tool_call("c1", "echo", serde_json::json!({})),
            tool_call("c2", "ordered", serde_json::json!({})),
          ]),
        ),
        complete_step(StopReason::Stop, text_assistant("done")),
      ],
      // "ordered" 声明为 Sequential → 整批降级为顺序执行
      |session| {
        MockTools::new(ToolBehavior::Ok)
          .with_session(session)
          .with_mode("ordered", ToolExecutionMode::Sequential)
          .with_call_behavior("c1", ToolBehavior::Sleep(50))
          .with_call_behavior("c2", ToolBehavior::Sleep(5))
      },
      |config| config,
    );

    let report = drive(&run, input()).await.expect("正常收敛");

    assert_eq!(report.outcome, LoopOutcome::Completed);

    let tool_events: Vec<(&str, String)> = run
      .collector
      .snapshot()
      .iter()
      .filter_map(|event| match event {
        AgentEvent::ToolExecutionStart { tool_call_id, .. } => {
          Some(("start", tool_call_id.clone()))
        }
        AgentEvent::ToolExecutionEnd { tool_call_id, .. } => {
          Some(("end", tool_call_id.clone()))
        }
        _ => None,
      })
      .collect();
    assert_eq!(
      tool_events,
      vec![
        ("start", "c1".to_string()),
        ("end", "c1".to_string()),
        ("start", "c2".to_string()),
        ("end", "c2".to_string()),
      ],
      "顺序批内 start/end 严格交替"
    );
  }

  #[tokio::test]
  async fn after_hook_early_stop_halts_batch() {
    let run = test_run_tuned(
      vec![
        complete_step(
          StopReason::ToolUse,
          assistant_with_tool_calls(vec![
            tool_call("c1", "seq", serde_json::json!({})),
            tool_call("c2", "seq", serde_json::json!({})),
            tool_call("c3", "seq", serde_json::json!({})),
          ]),
        ),
        complete_step(StopReason::Stop, text_assistant("done")),
      ],
      |session| {
        MockTools::new(ToolBehavior::Ok)
          .with_session(session)
          .with_mode("seq", ToolExecutionMode::Sequential)
          .with_call_behavior("c1", ToolBehavior::HaltBatch)
      },
      |config| config,
    );

    let report = drive(&run, input()).await.expect("正常收敛");

    assert_eq!(report.outcome, LoopOutcome::Completed);
    assert_eq!(run.provider.record().len(), 2, "循环应继续收敛");

    // 只有 c1 真正执行；c2 / c3 未发射
    let executed: Vec<String> =
      run.tools.calls().iter().map(|c| c.id.clone()).collect();
    assert_eq!(executed, vec!["c1"], "EarlyStop 后剩余调用不得执行");

    // 事件：c1 有 start+end，c2 / c3 只有 end（is_error 占位）
    let events = run.collector.snapshot();
    let starts: Vec<&str> = events
      .iter()
      .filter_map(|e| match e {
        AgentEvent::ToolExecutionStart { tool_call_id, .. } => {
          Some(tool_call_id.as_str())
        }
        _ => None,
      })
      .collect();
    assert_eq!(starts, vec!["c1"]);

    // 回灌三条结果配对：c1 成功，c2 / c3 为 is_error
    let results: Vec<(String, bool)> = report
      .new_messages
      .iter()
      .filter_map(|m| match m {
        Message::ToolResult(r) => Some((r.tool_call_id.clone(), r.is_error)),
        _ => None,
      })
      .collect();
    assert_eq!(
      results,
      vec![
        ("c1".to_string(), false),
        ("c2".to_string(), true),
        ("c3".to_string(), true),
      ],
      "回灌按源顺序且剩余调用为 is_error 占位"
    );
  }

  #[tokio::test]
  async fn steering_queued_during_tools_is_injected_next_turn() {
    // 捕获第二次 LLM 请求的完整消息列表（首个 Complete 步骤不含捕获闭包）
    let captured: Arc<Mutex<Vec<Vec<Message>>>> =
      Arc::new(Mutex::new(Vec::new()));
    let recorder = captured.clone();
    let run = test_run(
      vec![
        tool_use_step("c1"),
        complete_with(move |ctx: &ProviderContext| {
          recorder
            .lock()
            .expect("捕获锁有效")
            .push(ctx.message.clone());
          (StopReason::Stop, text_assistant("after-inject"))
        }),
      ],
      ToolBehavior::Steer,
    );

    let report = drive(&run, input()).await.expect("正常收敛");

    assert_eq!(report.outcome, LoopOutcome::Completed);
    assert_eq!(run.provider.record().len(), 2);

    // 第二次请求上下文：输入 + 助手1 + 工具结果 + 注入 = 4 条，末条为注入
    let snapshots = captured.lock().expect("捕获锁有效").clone();
    assert_eq!(snapshots.len(), 1, "捕获闭包仅挂在第二次调用上");
    assert_eq!(snapshots[0].len(), 4);
    assert_eq!(user_text(&snapshots[0][3]), "inject");

    // 注入消息进入新增转录
    assert!(
      report
        .new_messages
        .iter()
        .any(|m| matches!(m, Message::User(u) if matches!(&u.content, UserContent::Text(t) if t == "inject"))),
      "注入消息应进入新增消息"
    );

    // 注入的 message_start 位于第一轮 turn_end 之后
    let events = run.collector.snapshot();
    let inject_index = events
      .iter()
      .position(|event| {
        matches!(
          event,
          AgentEvent::MessageStart { message: Message::User(u) }
            if matches!(&u.content, UserContent::Text(t) if t == "inject")
        )
      })
      .expect("注入消息应有进入转录事件");
    let turn_end_index = events
      .iter()
      .position(|event| matches!(event, AgentEvent::TurnEnd { .. }))
      .expect("应有 turn_end");
    assert!(inject_index > turn_end_index, "注入事件应在 turn_end 之后");
  }

  #[tokio::test]
  async fn cancel_root_during_tools_aborts_run() {
    let run = test_run(vec![tool_use_step("c1")], ToolBehavior::CancelRoot);

    let report = drive(&run, input()).await.expect("取消路径正常返回");

    assert_eq!(report.outcome, LoopOutcome::Aborted);
    assert_eq!(run.provider.record().len(), 1);
    assert!(run.config.signal.is_cancelled());
  }

  #[tokio::test]
  async fn cancel_root_with_queued_steering_drains_before_abort() {
    let captured: Arc<Mutex<Vec<Vec<Message>>>> =
      Arc::new(Mutex::new(Vec::new()));
    let recorder = captured.clone();
    let run = test_run_tuned(
      vec![
        tool_use_step("c1"),
        complete_with(move |ctx: &ProviderContext| {
          recorder
            .lock()
            .expect("捕获锁有效")
            .push(ctx.message.clone());
          (
            StopReason::ToolUse,
            assistant_with_tool_calls(vec![tool_call(
              "c2",
              "echo",
              serde_json::json!({}),
            )]),
          )
        }),
      ],
      // c1 注入 steering（默认行为），c2 触发取消根
      |session| {
        MockTools::new(ToolBehavior::Steer)
          .with_session(session)
          .with_call_behavior("c2", ToolBehavior::CancelRoot)
      },
      |config| config,
    );

    let report = drive(&run, input()).await.expect("取消路径正常返回");

    assert_eq!(report.outcome, LoopOutcome::Aborted);
    assert_eq!(run.provider.record().len(), 2);
    assert!(run.config.signal.is_cancelled());

    // 第二次请求上下文含注入消息（输入 + 助手1 + 工具结果 + 注入）
    let snapshots = captured.lock().expect("捕获锁有效").clone();
    assert_eq!(snapshots.len(), 1, "捕获闭包仅挂在第二次调用上");
    assert_eq!(snapshots[0].len(), 4);
    assert_eq!(user_text(&snapshots[0][3]), "inject");

    // 注入消息进入新增消息（不滞留队列、不丢失）
    assert!(
      report
        .new_messages
        .iter()
        .any(|m| matches!(m, Message::User(u) if matches!(&u.content, UserContent::Text(t) if t == "inject"))),
      "注入消息应进入新增消息"
    );
  }

  #[tokio::test]
  async fn cancel_with_pending_steering_converges_aborted_not_failed() {
    let run = test_run_tuned(
      vec![complete_step(
        StopReason::ToolUse,
        assistant_with_tool_calls(vec![
          tool_call("c1", "echo", serde_json::json!({ "text": "hi" })),
          tool_call("c2", "echo", serde_json::json!({ "text": "hi" })),
        ]),
      )],
      |session| {
        MockTools::new(ToolBehavior::Ok)
          .with_session(session)
          .with_call_behavior("c1", ToolBehavior::Steer)
          .with_call_behavior("c2", ToolBehavior::CancelRoot)
      },
      |config| config,
    );

    let report = drive(&run, input()).await.expect("取消路径正常返回");

    // 批内 c1 注入 steering、c2 触发取消根 → 判定 B 因 steering 非空放行
    // → 下一轮流建流被网关取消检查拒绝 → 折叠为 Aborted（而非 Failed）
    assert_eq!(report.outcome, LoopOutcome::Aborted);
    assert_eq!(
      run.provider.record().len(),
      1,
      "第二次建流应在网关层被拒绝，不触达提供方"
    );
    assert!(run.config.signal.is_cancelled());

    // 终端消息为 Aborted 终止原因（而非 Error）
    let last = report.new_messages.last().expect("存在终端消息");
    let Message::Assistant(assistant) = last else {
      panic!("终端消息应为助手消息，实际 {last:?}")
    };
    assert_eq!(assistant.stop_reason, StopReason::Aborted);

    // steering 注入消息进入新增消息（在建流前已排水，不滞留队列）
    assert!(
      report
        .new_messages
        .iter()
        .any(|m| matches!(m, Message::User(u) if matches!(&u.content, UserContent::Text(t) if t == "inject"))),
      "steering 注入应先于取消建流进入转录"
    );
  }

  #[tokio::test]
  async fn stream_content_updates_and_error_event_converge_failed() {
    let events = vec![ProviderEvent::TextStart {
      index: 0,
      partial: Arc::new(text_assistant("partial")),
    }];
    let run = test_run(
      vec![MockStep::StreamFail {
        events,
        reason: StopReason::Error,
        code: Some(ra_provider::error::SERVER_ERROR),
      }],
      ToolBehavior::Ok,
    );

    let report = drive(&run, input()).await.expect("失败路径正常返回");

    assert_eq!(report.outcome, LoopOutcome::Failed);
    assert_eq!(run.provider.record().len(), 1);
    assert!(
      run.collector.tags().contains(&"message_update"),
      "内容事件应转发 MessageUpdate"
    );

    // 终端助手消息携带错误文本
    let last = report.new_messages.last().expect("存在终端消息");
    let Message::Assistant(assistant) = last else {
      panic!("终端消息应为助手消息，实际 {last:?}")
    };
    assert_eq!(assistant.stop_reason, StopReason::Error);
    let reason = assistant
      .error_message
      .as_deref()
      .expect("错误摘要应进入终端消息");
    assert!(reason.contains("模型服务暂时不可用"));
    assert!(!reason.contains("mock stream failed as scripted"));
  }

  #[tokio::test]
  async fn gateway_stream_failure_folds_to_error_terminal() {
    let run = test_run_no_retry(
      vec![MockStep::Fail(ra_provider::error::pre_stream(
        ra_provider::error::SERVER_ERROR,
        "upstream down",
      ))],
      ToolBehavior::Ok,
    );

    let report = drive(&run, input()).await.expect("失败路径正常返回");

    assert_eq!(report.outcome, LoopOutcome::Failed);
    assert_eq!(run.provider.record().len(), 1, "建流失败应只调用一次");

    let last = report.new_messages.last().expect("存在终端消息");
    let Message::Assistant(assistant) = last else {
      panic!("终端消息应为助手消息，实际 {last:?}")
    };
    assert_eq!(assistant.stop_reason, StopReason::Error);
    let reason = assistant
      .error_message
      .as_deref()
      .expect("错误摘要应进入终端消息");
    assert!(reason.contains("模型服务暂时不可用"), "实际文案：{reason}");
    assert!(!reason.contains("upstream down"));
    assert!(!reason.contains("no more mock responses queued"));
  }

  #[tokio::test]
  async fn all_content_event_variants_forward_message_update() {
    let partial = || Arc::new(text_assistant("snapshot"));
    let events = vec![
      ProviderEvent::ReasoningStart {
        index: 0,
        partial: partial(),
      },
      ProviderEvent::ReasoningDelta {
        index: 0,
        delta: "think".to_string(),
        partial: partial(),
      },
      ProviderEvent::ReasoningEnd {
        index: 0,
        content: "think".to_string(),
        partial: partial(),
      },
      ProviderEvent::TextStart {
        index: 0,
        partial: partial(),
      },
      ProviderEvent::TextDelta {
        index: 0,
        delta: "text".to_string(),
        partial: partial(),
      },
      ProviderEvent::TextEnd {
        index: 0,
        content: "text".to_string(),
        partial: partial(),
      },
      ProviderEvent::ToolCallStart {
        index: 0,
        partial: partial(),
      },
      ProviderEvent::ToolCallDelta {
        index: 0,
        delta: "{}".to_string(),
        partial: partial(),
      },
      // ToolCallEnd 携带完整调用，但 partial 快照不含 ToolCall 内容块，
      // 最终消息 stop_reason=Stop → 不触发工具批
      ProviderEvent::ToolCallEnd {
        index: 0,
        tool_call: tool_call("c9", "echo", serde_json::json!({})),
        partial: partial(),
      },
    ];
    let run = test_run(vec![MockStep::Events(events)], ToolBehavior::Ok);

    let report = drive(&run, input()).await.expect("内容回放正常返回");

    assert_eq!(report.outcome, LoopOutcome::Completed);
    // 9 个内容事件 → 9 次 MessageUpdate
    let updates = run
      .collector
      .snapshot()
      .iter()
      .filter(|e| e.type_tag() == "message_update")
      .count();
    assert_eq!(updates, 9, "九类内容事件应各转发一次 MessageUpdate");
    assert_eq!(run.tools.calls().len(), 0, "不应触发工具执行");
  }

  #[tokio::test]
  async fn stop_reason_error_converges_failed() {
    let run = test_run(
      vec![complete_step(
        StopReason::Error,
        terminal_assistant(StopReason::Error, "boom"),
      )],
      ToolBehavior::Ok,
    );

    let report = drive(&run, input()).await.expect("Failed 路径正常返回");

    assert_eq!(report.outcome, LoopOutcome::Failed);
    assert_eq!(run.provider.record().len(), 1);
    assert!(run.tools.calls().is_empty());
  }

  #[tokio::test]
  async fn stop_reason_aborted_converges_aborted() {
    let run = test_run(
      vec![complete_step(
        StopReason::Aborted,
        terminal_assistant(StopReason::Aborted, "cancelled"),
      )],
      ToolBehavior::Ok,
    );

    let report = drive(&run, input()).await.expect("Aborted 路径正常返回");

    assert_eq!(report.outcome, LoopOutcome::Aborted);
    assert_eq!(run.provider.record().len(), 1);
  }

  #[tokio::test]
  async fn stop_reason_deferred_completes_without_continuation() {
    let run = test_run(
      vec![complete_step(
        StopReason::Deferred,
        terminal_assistant(StopReason::Deferred, "deferred"),
      )],
      ToolBehavior::Ok,
    );

    let report = drive(&run, input()).await.expect("Deferred 应收敛");

    assert_eq!(report.outcome, LoopOutcome::Completed);
    assert_eq!(run.provider.record().len(), 1);
  }

  #[tokio::test]
  async fn length_without_tool_calls_completes() {
    let mut message = text_assistant("cut off");
    message.stop_reason = StopReason::Length;
    let run = test_run(
      vec![complete_step(StopReason::Length, message)],
      ToolBehavior::Ok,
    );

    let report = drive(&run, input()).await.expect("应正常收敛");

    assert_eq!(report.outcome, LoopOutcome::Completed);
    assert!(run.tools.calls().is_empty(), "无工具调用不应执行工具");
  }

  #[tokio::test]
  async fn follow_up_drains_into_continuation_turn() {
    let run = test_run(
      vec![
        complete_step(StopReason::Stop, text_assistant("first")),
        complete_step(StopReason::Stop, text_assistant("second")),
      ],
      ToolBehavior::Ok,
    );
    run.session.enqueue_follow_up(user_text_message("follow"));

    let report = drive(&run, input()).await.expect("正常收敛");

    assert_eq!(report.outcome, LoopOutcome::Completed);
    assert_eq!(run.provider.record().len(), 2);
    assert_eq!(report.new_messages.len(), 4);
    assert!(
      report
        .new_messages
        .iter()
        .any(|m| matches!(m, Message::User(u) if matches!(&u.content, UserContent::Text(t) if t == "follow"))),
      "follow-up 消息应进入新增消息"
    );
    assert_eq!(run.session.snapshot(), report.new_messages);
  }

  #[tokio::test]
  async fn continue_loop_runs_from_existing_transcript() {
    let run = test_run(
      vec![complete_step(StopReason::Stop, text_assistant("resumed"))],
      ToolBehavior::Ok,
    );
    run.session.append_messages(&[user_text_message("history")]);

    let emitter: Arc<dyn AgentEmitter> = run.collector.clone();
    let report =
      run_agent_loop_continue(&run.deps, &run.session, &run.config, emitter)
        .await
        .expect("可续跑");

    assert_eq!(report.outcome, LoopOutcome::Completed);
    assert_eq!(report.new_messages.len(), 1, "新增消息不含历史");
    assert_eq!(run.session.snapshot().len(), 2);
  }

  // 真实 ToolManager 校验失败的回灌链路

  #[tokio::test]
  async fn int_val_01_schema_validation_failure_returns_tool_result_error() {
    let session = Arc::new(Session::new("s1"));
    let collector = Arc::new(CollectorEmitter::new());
    // 脚本：第一轮要求 echo 非法参数 → 第二轮正常收敛
    let (gateway, provider) = mock_gateway_with_recorder(vec![
      complete_step(
        StopReason::ToolUse,
        assistant_with_tool_calls(vec![tool_call(
          "c1",
          "echo",
          serde_json::json!({ "foo": 1 }),
        )]),
      ),
      complete_step(StopReason::Stop, text_assistant("recovered")),
    ]);

    // 真实工具边界：ToolManager + echo 工具
    let manager = ToolManager::new();
    manager
      .register(ra_builtin_plugins::core::create_echo_tool())
      .expect("echo 工具注册成功");
    let deps = LoopDeps {
      gateway,
      model: ModelId::parse("mock-model").expect("mock 模型 ID 合法"),
      tools: Arc::new(ToolManagerAdapter::new(Arc::new(manager))),
      context_provider: Arc::new(PassthroughContextProvider::new(Vec::new())),
    };
    let config = LoopConfig::for_session(&session);
    let emitter: Arc<dyn AgentEmitter> = collector.clone();

    let report = run_agent_loop(&deps, &session, input(), &config, emitter)
      .await
      .expect("校验失败应折叠为工具结果而非中断循环");

    // 断言：转录含 is_error 工具结果，错误文本在 content Text 块
    let tool_result = report
      .new_messages
      .iter()
      .find_map(|m| match m {
        Message::ToolResult(r) if r.is_error => Some(r),
        _ => None,
      })
      .expect("转录应含 is_error 工具结果");
    assert_eq!(tool_result.tool_name, "echo");
    assert_eq!(tool_result.tool_call_id, "c1");
    let error_text = tool_result
      .content
      .iter()
      .find_map(|c| match c {
        Content::Text(t) => Some(t.content.clone()),
        _ => None,
      })
      .expect("错误文本应为 content 的 Text 块");
    assert!(
      error_text.contains("invalid_arguments") || error_text.contains("text"),
      "错误文本应描述参数校验失败，实际：{error_text}"
    );

    // 断言：循环未中断——消费第二轮脚本正常收敛
    assert_eq!(report.outcome, LoopOutcome::Completed);
    assert_eq!(provider.record().len(), 2, "应发起两次 LLM 调用");
    assert!(!session.is_running(), "收尾应复位运行标志");
  }

  /// 恒失败工具（真实 ToolManager 熔断测试用）：始终返回
  /// `tool.exec_failed`，错误文本为可识别的「原始错误栈」标记。
  struct AlwaysFailTool {
    schema: ra_core::message::ToolSchema,
  }

  impl AlwaysFailTool {
    fn new() -> Self {
      Self {
        schema: ra_core::message::ToolSchema {
          name: "boom".to_string(),
          description: "always fails".to_string(),
          input_schema: ra_core::message::Schema(serde_json::json!({
            "type": "object", "properties": {}
          })),
          constrained_sampling: None,
        },
      }
    }
  }

  #[async_trait::async_trait]
  impl ra_tools::traits::AgentTool for AlwaysFailTool {
    fn schema(&self) -> &ra_core::message::ToolSchema {
      &self.schema
    }

    fn label(&self) -> &str {
      "Always Fail"
    }

    async fn execute(
      &self,
      _tool_call_id: &str,
      _args: serde_json::Value,
      _ctx: &ToolContext,
    ) -> RiboResult<ToolExecutionResult> {
      Err(RiboError::new(
        "tool",
        ra_tools::error::EXEC_FAILED,
        "boom-original-stack",
      ))
    }
  }

  #[tokio::test]
  async fn circuit_open_feeds_back_unavailable_notice_and_stops() {
    // 真实 ToolManager（默认 failure_threshold = 5）+ 恒失败工具
    let manager = ToolManager::new();
    manager
      .register(std::sync::Arc::new(AlwaysFailTool::new()))
      .expect("boom 工具注册成功");
    let tools = Arc::new(ToolManagerAdapter::new(std::sync::Arc::new(manager)));

    // 7 步 LLM 脚本：模型每一轮都请求同一个失败工具
    let step = || {
      complete_step(
        StopReason::ToolUse,
        assistant_with_tool_calls(vec![tool_call(
          "c1",
          "boom",
          serde_json::json!({}),
        )]),
      )
    };
    let session = Arc::new(Session::new("s1"));
    let collector = Arc::new(CollectorEmitter::new());
    let (gateway, provider) = mock_gateway_with_recorder(vec![
      step(),
      step(),
      step(),
      step(),
      step(),
      step(),
      step(),
    ]);
    let deps = LoopDeps {
      gateway,
      model: ModelId::parse("mock-model").expect("mock 模型 ID 合法"),
      tools,
      context_provider: Arc::new(PassthroughContextProvider::new(Vec::new())),
    };
    let config = LoopConfig::for_session(&session);
    let emitter: Arc<dyn AgentEmitter> = collector.clone();

    let report = run_agent_loop(&deps, &session, input(), &config, emitter)
      .await
      .expect("熔断终止应正常返回，而非错误");

    // ③ 重试次数有上界：恰好 6 次 LLM 调用，
    //    循环在熔断轮终结、未消费第 7 步
    assert_eq!(
      provider.record().len(),
      6,
      "熔断轮应终结循环，不再发起下一次 LLM 调用"
    );
    assert!(matches!(
      report.outcome,
      crate::types::LoopOutcome::Completed
    ));

    // ② 回灌消息：最后一条工具结果为「工具不可用」语义提示
    let last_tool_result = report
      .new_messages
      .iter()
      .rev()
      .find_map(|m| match m {
        Message::ToolResult(r) => Some(r),
        _ => None,
      })
      .expect("至少一条工具结果消息");
    let fed_back = match &last_tool_result.content[0] {
      Content::Text(t) => t.content.clone(),
      other => panic!("应为文本内容，实际 {other:?}"),
    };
    assert!(fed_back.contains("不可用"), "got: {fed_back}");
    assert!(
      !fed_back.contains("boom-original-stack"),
      "不得回灌原始错误栈: {fed_back}"
    );
    assert!(
      !fed_back.contains("circuit open"),
      "不得回灌内部熔断细节: {fed_back}"
    );

    // ② ToolExecutionEnd 事件（UI 渲染来源）同样脱敏
    let events = collector.snapshot();
    let end_texts: Vec<String> = events
      .iter()
      .filter_map(|e| match e {
        AgentEvent::ToolExecutionEnd {
          result, is_error, ..
        } if *is_error => {
          let mut text = String::new();
          for out in &result.content {
            if let ToolOutput::Text(t) = out {
              text.push_str(&t.content);
            }
          }
          Some(text)
        }
        _ => None,
      })
      .collect();
    // 仅熔断轮（最后一个错误事件）脱敏：前 5 轮真实失败按 透传
    // 原始错误（供模型自我修正），属预期行为
    let last = end_texts.last().expect("应有错误结束事件");
    assert!(last.contains("不可用"), "got: {last}");
    assert!(
      !last.contains("boom-original-stack") && !last.contains("circuit open"),
      "熔断轮事件不得携带原始错误栈: {last}"
    );
    // 前 5 轮真实失败：错误原样透传，且确实发生了 5 次
    assert_eq!(
      end_texts.len(),
      6,
      "5 次真实失败 + 1 次熔断拒绝，共 6 个错误结束事件"
    );
  }

  fn state_events(run: &TestRun) -> Vec<AgentEvent> {
    run
      .collector
      .snapshot()
      .into_iter()
      .filter(|event| matches!(event, AgentEvent::TurnStateChanged(_)))
      .collect()
  }

  fn phase_of(event: &AgentEvent) -> TurnPhase {
    match event {
      AgentEvent::TurnStateChanged(snapshot) => snapshot.phase,
      other => panic!("应为状态事件，实际 {other:?}"),
    }
  }

  #[tokio::test]
  async fn turn_state_events_follow_legal_path() {
    let run = test_run(
      vec![complete_step(StopReason::Stop, text_assistant("done"))],
      ToolBehavior::Ok,
    );
    let report = drive(&run, input()).await.expect("text turn succeeds");
    assert_eq!(report.outcome, LoopOutcome::Completed);

    let phases: Vec<TurnPhase> =
      state_events(&run).iter().map(phase_of).collect();
    assert_eq!(
      phases,
      vec![
        TurnPhase::BuildingRequest,
        TurnPhase::StreamingResponse,
        TurnPhase::ProcessingAssistantMessage,
        TurnPhase::GatheringToolCalls,
        TurnPhase::ExecutingTools,
        TurnPhase::ProcessingToolResults,
        TurnPhase::CheckingCancellation,
        TurnPhase::FinalizingTurn,
      ]
    );
    assert!(matches!(
      run.collector.snapshot().last(),
      Some(AgentEvent::AgentEnd { .. })
    ));
  }

  #[tokio::test]
  async fn turn_snapshot_progress_is_per_turn() {
    let run = test_run(
      vec![
        tool_use_step("c1"),
        complete_step(StopReason::Stop, text_assistant("done")),
      ],
      ToolBehavior::Ok,
    );
    drive(&run, input()).await.expect("tool turn succeeds");

    let events = state_events(&run);
    let first_tool_phase = events
      .iter()
      .find_map(|event| match event {
        AgentEvent::TurnStateChanged(snapshot)
          if snapshot.turn == 1
            && snapshot.phase == TurnPhase::ProcessingToolResults =>
        {
          Some(snapshot)
        }
        _ => None,
      })
      .expect("first turn tool result snapshot");
    assert_eq!(first_tool_phase.progress.tool_calls_total, 1);
    assert_eq!(first_tool_phase.progress.tool_calls_completed, 1);
    assert_eq!(first_tool_phase.progress.tool_calls_failed, 0);

    let second_start = events
      .iter()
      .find_map(|event| match event {
        AgentEvent::TurnStateChanged(snapshot)
          if snapshot.turn == 2
            && snapshot.phase == TurnPhase::BuildingRequest =>
        {
          Some(snapshot)
        }
        _ => None,
      })
      .expect("second turn start snapshot");
    assert_eq!(second_start.progress, TurnProgress::default());
  }

  #[tokio::test]
  async fn turn_snapshot_records_failure_phase() {
    let run = test_run(
      vec![complete_step(
        StopReason::Error,
        terminal_assistant(StopReason::Error, "boom"),
      )],
      ToolBehavior::Ok,
    );
    let report = drive(&run, input()).await.expect("error outcome is Ok");
    assert_eq!(report.outcome, LoopOutcome::Failed);

    let events = run.collector.snapshot();
    let finalizing_index = events
      .iter()
      .position(|event| {
        matches!(event, AgentEvent::TurnStateChanged(snapshot)
          if snapshot.phase == TurnPhase::FinalizingTurn)
      })
      .expect("finalizing snapshot");
    let turn_end_index = events
      .iter()
      .position(|event| matches!(event, AgentEvent::TurnEnd { .. }))
      .expect("turn end event");
    assert!(
      turn_end_index < finalizing_index,
      "TurnEnd should precede FinalizingTurn"
    );

    let AgentEvent::TurnStateChanged(snapshot) = &events[finalizing_index]
    else {
      panic!("finalizing event should be state snapshot");
    };
    assert_eq!(
      snapshot.last_phase,
      Some(TurnPhase::ProcessingAssistantMessage)
    );
  }

  #[tokio::test]
  async fn turn_finish_reports_totals_metrics_and_history() {
    let run = test_run(
      vec![
        tool_use_step("c1"),
        complete_step(StopReason::Stop, text_assistant("done")),
      ],
      ToolBehavior::Ok,
    );
    let report = drive(&run, input()).await.expect("tool run succeeds");
    assert_eq!(report.outcome, LoopOutcome::Completed);

    let finish = report.turn.expect("Ok 路径应携带回合诊断");
    // 运行级总计：跨轮求和（末轮无工具时不为 0，保证每轮工具数可追溯）
    assert_eq!(finish.totals.tool_calls_total, 1);
    assert_eq!(finish.totals.tool_calls_completed, 1);
    assert_eq!(finish.totals.tool_calls_failed, 0);
    // 每次流调用 Start+Done 两个事件，2 次 LLM 调用共 4 个
    assert_eq!(finish.totals.events_processed, 4);

    assert!(!finish.history.is_empty(), "转换历史应非空");
    assert_eq!(finish.history[0].from, None);
    assert_eq!(
      finish.history[0].to,
      TurnPhase::BuildingRequest,
      "首条记录应为首轮进入构建阶段"
    );
    assert!(
      finish.history.iter().any(|transition| {
        transition.from == Some(TurnPhase::ExecutingTools)
      }),
      "工具停留时长应有对应转换记录"
    );
    assert!(
      finish.metrics.total_run_time >= finish.metrics.llm_response_time
        && finish.metrics.total_run_time >= finish.metrics.tool_execution_time,
      "运行级总耗时应不小于任一阶段累计耗时"
    );
    assert!(
      finish.metrics.llm_response_time.as_nanos() > 0,
      "LLM 耗时应为正（mock 流至少被完整消费一次）"
    );
  }

  #[tokio::test]
  async fn turn_finish_history_covers_finalizing_on_error_path() {
    let run = test_run_tuned(
      vec![tool_use_step("c1")],
      |session| MockTools::new(ToolBehavior::Ok).with_session(session),
      |config| config.with_max_iterations(1),
    );
    let err = drive(&run, input()).await.expect_err("max iterations");
    assert_eq!(err.code(), MAX_ITERATIONS);

    // Err 路径 finish 只进日志，不进 LoopReport；此处以事件流交叉验证
    let finalizing = state_events(&run)
      .iter()
      .any(|event| phase_of(event) == TurnPhase::FinalizingTurn);
    assert!(finalizing, "错误出口也应进入收尾阶段");
  }

  #[tokio::test]
  async fn max_iterations_emits_finalizing_state() {
    let run = test_run_tuned(
      vec![
        tool_use_step("c1"),
        complete_step(StopReason::Stop, text_assistant("done")),
      ],
      |session| MockTools::new(ToolBehavior::Ok).with_session(session),
      |config| config.with_max_iterations(1),
    );
    let err = drive(&run, input()).await.expect_err("max iterations");
    assert_eq!(err.code(), MAX_ITERATIONS);

    let events = run.collector.snapshot();
    let last_snapshot = events
      .iter()
      .rev()
      .find_map(|event| match event {
        AgentEvent::TurnStateChanged(snapshot) => Some(snapshot),
        _ => None,
      })
      .expect("state snapshot");
    assert_eq!(last_snapshot.phase, TurnPhase::FinalizingTurn);
    assert_eq!(last_snapshot.last_phase, Some(TurnPhase::BuildingRequest));
    assert!(matches!(events.last(), Some(AgentEvent::AgentEnd { .. })));
  }

  #[tokio::test]
  async fn checkpoint_partial_triggered_by_byte_threshold() {
    let persister = Arc::new(RecordingPersister::default());
    let sink = CheckpointSink {
      policy: CheckpointPolicy {
        max_bytes: 1,
        max_turns: usize::MAX,
      },
      persister: persister.clone(),
    };
    let run = test_run_tuned(
      vec![
        tool_use_step("c1"),
        complete_step(StopReason::Stop, text_assistant("done")),
      ],
      |session| MockTools::new(ToolBehavior::Ok).with_session(session),
      move |config| config.with_checkpoint(sink),
    );

    let report = drive(&run, input()).await.expect("正常收敛");

    assert_eq!(report.outcome, LoopOutcome::Completed);
    let calls = persister.snapshot();
    assert_eq!(
      calls.len(),
      1,
      "第二轮轮首触发一次（首轮无产出不触发，末轮后循环收敛不再检查）"
    );
    assert_eq!(calls[0].run_id, run.config.attribution.run_id);
    assert_eq!(
      calls[0].message_count, 3,
      "应传入截至当时的全部产出：输入 + 助手 + 工具结果"
    );
  }

  #[tokio::test]
  async fn checkpoint_partial_triggered_by_turn_threshold() {
    let persister = Arc::new(RecordingPersister::default());
    let sink = CheckpointSink {
      policy: CheckpointPolicy {
        max_bytes: usize::MAX,
        max_turns: 1,
      },
      persister: persister.clone(),
    };
    let run = test_run_tuned(
      vec![
        tool_use_step("c1"),
        complete_step(StopReason::Stop, text_assistant("done")),
      ],
      |session| MockTools::new(ToolBehavior::Ok).with_session(session),
      move |config| config.with_checkpoint(sink),
    );

    let report = drive(&run, input()).await.expect("正常收敛");

    assert_eq!(report.outcome, LoopOutcome::Completed);
    assert_eq!(persister.snapshot().len(), 1);
  }

  #[tokio::test]
  async fn checkpoint_write_failure_does_not_break_run() {
    let persister = Arc::new(RecordingPersister::failing());
    let sink = CheckpointSink {
      policy: CheckpointPolicy {
        max_bytes: 1,
        max_turns: usize::MAX,
      },
      persister: persister.clone(),
    };
    let run = test_run_tuned(
      vec![
        tool_use_step("c1"),
        complete_step(StopReason::Stop, text_assistant("done")),
      ],
      |session| MockTools::new(ToolBehavior::Ok).with_session(session),
      move |config| config.with_checkpoint(sink),
    );

    let report = drive(&run, input()).await.expect("失败兜底不中断回合");

    assert_eq!(report.outcome, LoopOutcome::Completed);
    assert_eq!(report.new_messages.len(), 4, "产出完整不丢失");
    assert!(persister.snapshot().is_empty(), "失败不产生成功调用记录");
  }

  /// 构造带指定用量与归属模型的助手消息步骤（mock 会改写 `model`，
  /// 但保留 `response_model`，用它承载「实际执行模型」归因）。
  fn usage_step(tokens: i64, cost: f64, actual_model: &str) -> MockStep {
    let actual_model = actual_model.to_string();
    complete_with(move |_ctx| {
      let mut assistant = text_assistant("reply");
      assistant.usage = Usage {
        input: tokens,
        total_tokens: tokens,
        cost: ra_core::message::UsageCost {
          total: cost,
          ..ra_core::message::UsageCost::default()
        },
        ..Usage::zero()
      };
      assistant.response_model = Some(actual_model.clone());
      (StopReason::Stop, assistant)
    })
  }

  #[tokio::test]
  async fn ledger_records_three_dimensions_in_loop() {
    let mut tool_assistant = assistant_with_tool_calls(vec![tool_call(
      "c1",
      "echo",
      serde_json::json!({ "text": "hi" }),
    )]);
    tool_assistant.usage = Usage {
      input: 30,
      total_tokens: 30,
      ..Usage::zero()
    };
    tool_assistant.response_model = Some("routed-model".to_string());
    let run = test_run_tuned(
      vec![
        complete_step(StopReason::ToolUse, tool_assistant),
        complete_step(StopReason::Stop, text_assistant("done")),
      ],
      |session| MockTools::new(ToolBehavior::Ok).with_session(session),
      |config| config,
    );

    drive(&run, input()).await.expect("回合应完成");
    let snapshot = run.session.usage().snapshot();

    // 两次助手消息：首条 30 token（归因 routed-model）、末条 0。
    assert_eq!(snapshot.total.total_tokens, 30);
    assert_eq!(snapshot.by_model["routed-model"].total_tokens, 30);
    assert_eq!(snapshot.by_model["mock-model"].total_tokens, 0);
    assert_eq!(
      snapshot.by_tool["echo"],
      ToolUsage {
        calls: 1,
        succeeded: 1,
        failed: 0,
      }
    );
  }

  #[tokio::test]
  async fn zero_reported_usage_accumulates_to_zero() {
    let run = test_run_tuned(
      vec![usage_step(0, 0.0, "mock-model")],
      |session| MockTools::new(ToolBehavior::Ok).with_session(session),
      |config| {
        config.with_budget(BudgetConfig {
          session_max_tokens: 1,
          session_max_cost: 0.01,
          ..BudgetConfig::default()
        })
      },
    );

    drive(&run, input()).await.expect("0 用量不熔断");
    let snapshot = run.session.usage().snapshot();
    assert_eq!(snapshot.total.total_tokens, 0);
    assert!(snapshot.total.cost.total.is_finite());
    assert!(snapshot.total.cost.total >= 0.0);
  }

  #[tokio::test]
  async fn budget_session_tokens_fuses_at_turn_start() {
    let mut first = assistant_with_tool_calls(vec![tool_call(
      "c1",
      "echo",
      serde_json::json!({ "text": "hi" }),
    )]);
    first.usage = Usage {
      input: 600,
      total_tokens: 600,
      ..Usage::zero()
    };
    let run = test_run_tuned(
      vec![complete_step(StopReason::ToolUse, first)],
      |session| MockTools::new(ToolBehavior::Ok).with_session(session),
      |config| {
        config.with_budget(BudgetConfig {
          session_max_tokens: 500,
          ..BudgetConfig::default()
        })
      },
    );

    let err = drive(&run, input()).await.expect_err("第二轮轮首应熔断");
    assert_eq!(err.code(), BUDGET_EXCEEDED);
    assert!(
      err.message().contains("session tokens 600/500"),
      "错误消息应写明维度与数值: {}",
      err.message()
    );
    // 已产出消息（user + 助手 + 工具结果）保留在转录，可续跑。
    assert_eq!(run.session.message_count(), 3);
    assert_eq!(
      run
        .collector
        .tags()
        .iter()
        .filter(|tag| **tag == "agent_end")
        .count(),
      1,
      "熔断走终态路径，恰好一个 AgentEnd"
    );
  }

  #[tokio::test]
  async fn budget_cost_fuses() {
    let mut first = assistant_with_tool_calls(vec![tool_call(
      "c1",
      "echo",
      serde_json::json!({ "text": "hi" }),
    )]);
    first.usage.cost.total = 2.0;
    let run = test_run_tuned(
      vec![complete_step(StopReason::ToolUse, first)],
      |session| MockTools::new(ToolBehavior::Ok).with_session(session),
      |config| {
        config.with_budget(BudgetConfig {
          session_max_cost: 1.0,
          ..BudgetConfig::default()
        })
      },
    );

    let err = drive(&run, input()).await.expect_err("费用超限应熔断");
    assert_eq!(err.code(), BUDGET_EXCEEDED);
    assert!(
      err.message().contains("session cost 2.000000/1.000000"),
      "错误消息应含费用数值: {}",
      err.message()
    );
  }

  #[tokio::test]
  async fn budget_cost_zero_reported_never_fuses() {
    let run = test_run_tuned(
      vec![usage_step(10, 0.0, "mock-model")],
      |session| MockTools::new(ToolBehavior::Ok).with_session(session),
      |config| {
        config.with_budget(BudgetConfig {
          session_max_cost: 0.01,
          ..BudgetConfig::default()
        })
      },
    );

    let report = drive(&run, input()).await.expect("0 费用不熔断");
    assert_eq!(report.outcome, LoopOutcome::Completed);
  }

  //「0 = 立即熔断」的误实现）。
  #[tokio::test]
  async fn budget_zero_means_unlimited() {
    let run = test_run_tuned(
      vec![
        tool_use_step("c1"),
        tool_use_step("c2"),
        complete_step(StopReason::Stop, text_assistant("done")),
      ],
      |session| MockTools::new(ToolBehavior::Ok).with_session(session),
      |config| config,
    );

    let report = drive(&run, input()).await.expect("不限额应正常完成");
    assert_eq!(report.outcome, LoopOutcome::Completed);
  }

  /// 取助手消息的文本内容（非助手消息返回空串，便于遍历断言）。
  fn assistant_text(message: &Message) -> String {
    let Message::Assistant(assistant) = message else {
      return String::new();
    };
    assistant
      .content
      .iter()
      .filter_map(|content| match content {
        Content::Text(text) => Some(text.content.clone()),
        _ => None,
      })
      .collect::<Vec<_>>()
      .join("\n")
  }

  #[tokio::test]
  async fn planning_flag_does_not_force_extra_llm_call() {
    let run = test_run_tuned(
      vec![complete_step(StopReason::Stop, text_assistant("ok"))],
      |session| MockTools::new(ToolBehavior::Ok).with_session(session),
      |config| config.with_planning(true),
    );
    let report = drive(&run, input()).await.expect("正常完成");
    assert_eq!(report.outcome, LoopOutcome::Completed);
    assert_eq!(
      run.provider.record().len(),
      1,
      "开启 planning 只提供 plan 工具，不强制额外 LLM 调用"
    );
    assert_eq!(report.new_messages.len(), 2, "仅输入回显 + 循环终答");
  }

  #[tokio::test]
  async fn cancel_stops_whole_turn() {
    let run = test_run_tuned(
      vec![complete_step(StopReason::Stop, text_assistant("ok"))],
      |session| MockTools::new(ToolBehavior::Ok).with_session(session),
      |config| config.with_planning(true),
    );
    run.config.signal.cancel();

    let report = drive(&run, input()).await.expect("取消按 Aborted 收敛");
    assert_eq!(report.outcome, LoopOutcome::Aborted);
    assert_eq!(
      run.provider.record().len(),
      0,
      "取消后不应发出任何 LLM 请求"
    );
    assert!(
      !run
        .session
        .running
        .load(std::sync::atomic::Ordering::Acquire),
      "运行状态应已复位"
    );
    // 事件序列以 AgentEnd 收敛：取消不得让回合停在 InFlight
    let events = run.collector.snapshot();
    assert!(
      events.iter().any(|e| matches!(e, AgentEvent::AgentStart)),
      "取消前应已发射 AgentStart"
    );
    let Some(AgentEvent::AgentEnd { messages, outcome }) = events.last() else {
      panic!("事件序列应以 AgentEnd 收敛，实际末尾: {:?}", events.last());
    };
    assert_eq!(*outcome, LoopOutcome::Aborted);
    assert!(
      messages.iter().all(|m| assistant_text(m).is_empty()),
      "取消后不应有助手文本产出"
    );
  }

  /// 构造结构化步骤的文本助手响应（反思 / 规划共用）。
  fn structured_step(json: &str) -> MockStep {
    complete_step(StopReason::Stop, text_assistant(json))
  }

  /// 构造多工具调用步骤。
  fn multi_tool_step(calls: Vec<ToolCall>) -> MockStep {
    complete_step(StopReason::ToolUse, assistant_with_tool_calls(calls))
  }

  /// 取出新增消息中所有反思诊断正文。
  fn diagnoses(messages: &[Message]) -> Vec<String> {
    messages
      .iter()
      .filter(|message| assistant_text(message).starts_with("## 反思\n\n"))
      .map(assistant_text)
      .collect()
  }

  #[tokio::test]
  async fn reflection_triggered_after_three_failed_batches() {
    let run = test_run_tuned(
      vec![
        tool_use_step("c1"),
        tool_use_step("c2"),
        tool_use_step("c3"),
        structured_step(
          r#"{"diagnosis":"api_key=sk-abcdefghijklmnopqrstuvwxyz retry failed","plan_ok":true}"#,
        ),
        complete_step(StopReason::Stop, text_assistant("done")),
      ],
      |session| {
        MockTools::new(ToolBehavior::Err("api_key=secret1234"))
          .with_session(session)
      },
      |config| config.with_reflection(true),
    );
    let report = drive(&run, input()).await.expect("回合完成");

    assert_eq!(report.reflections, 1);
    assert_eq!(run.provider.record().len(), 5, "4 轮流式 + 1 次反思");
    let found = diagnoses(&report.new_messages);
    assert_eq!(found.len(), 1);
    assert!(found[0].contains("api_key=[REDACTED]"));
    assert!(!found[0].contains("sk-abcdefghijklmnopqrstuvwxyz"));
    assert!(found[0].contains("## 反思"));
    assert_eq!(
      session_reflections_in_transcript(&run.session),
      1,
      "反思消息应落库"
    );
  }

  /// 统计转录中的反思消息条数。
  fn session_reflections_in_transcript(session: &Session) -> usize {
    session
      .snapshot()
      .iter()
      .filter(|message| assistant_text(message).starts_with("## 反思\n\n"))
      .count()
  }

  #[tokio::test]
  async fn all_success_batch_resets_failed_streak() {
    let run = test_run_tuned(
      vec![
        tool_use_step("c1"),
        tool_use_step("c2"),
        tool_use_step("c3"), // 成功批清零
        tool_use_step("c4"),
        tool_use_step("c5"),
        tool_use_step("c6"),
        structured_step(r#"{"diagnosis":"still failing","plan_ok":true}"#),
        complete_step(StopReason::Stop, text_assistant("done")),
      ],
      |session| {
        MockTools::new(ToolBehavior::Ok)
          .with_session(session)
          .with_call_behavior("c1", ToolBehavior::Err("e1"))
          .with_call_behavior("c2", ToolBehavior::Err("e2"))
          .with_call_behavior("c4", ToolBehavior::Err("e4"))
          .with_call_behavior("c5", ToolBehavior::Err("e5"))
          .with_call_behavior("c6", ToolBehavior::Err("e6"))
      },
      |config| config.with_reflection(true),
    );

    let report = drive(&run, input()).await.expect("回合完成");
    assert_eq!(report.reflections, 1);
    assert_eq!(run.provider.record().len(), 8, "7 轮流式 + 1 次反思");
  }

  #[tokio::test]
  async fn reflection_triggers_early_near_iteration_limit() {
    let run = test_run_tuned(
      vec![
        tool_use_step("c1"),
        structured_step(r#"{"diagnosis":"near limit","plan_ok":true}"#),
        complete_step(StopReason::Stop, text_assistant("done")),
      ],
      |session| MockTools::new(ToolBehavior::Err("e1")).with_session(session),
      |config| config.with_reflection(true).with_max_iterations(11),
    );
    let report = drive(&run, input()).await.expect("回合完成");
    assert_eq!(report.reflections, 1);
    assert_eq!(run.provider.record().len(), 3);
  }

  #[tokio::test]
  async fn reflection_capped_at_two_per_turn() {
    let mut steps = Vec::new();
    for i in 1..=9 {
      steps.push(tool_use_step(&format!("c{i}")));
      if i == 3 || i == 6 {
        steps.push(structured_step(
          r#"{"diagnosis":"retry failed","plan_ok":true}"#,
        ));
      }
    }
    steps.push(complete_step(StopReason::Stop, text_assistant("done")));
    let run = test_run_tuned(
      steps,
      |session| MockTools::new(ToolBehavior::Err("e1")).with_session(session),
      |config| config.with_reflection(true),
    );
    let report = drive(&run, input()).await.expect("回合完成");
    assert_eq!(report.reflections, 2);
    assert_eq!(diagnoses(&report.new_messages).len(), 2);
  }

  #[tokio::test]
  async fn reflection_budget_below_reserve_skips() {
    let run = test_run_tuned(
      vec![
        tool_use_step("c1"),
        tool_use_step("c2"),
        tool_use_step("c3"),
        complete_step(StopReason::Stop, text_assistant("done")),
      ],
      |session| MockTools::new(ToolBehavior::Err("e1")).with_session(session),
      |config| {
        config.with_reflection(true).with_budget(BudgetConfig {
          session_max_tokens: 1500,
          session_max_cost: 0.0,
          model_max_tokens: 0,
        })
      },
    );
    // 已用 600 < 上限 1500（轮首不熔断），剩余 900 < 预留 1000
    run.config.usage.record_assistant(
      &Usage {
        total_tokens: 600,
        ..Default::default()
      },
      "mock-model",
    );
    let report = drive(&run, input()).await.expect("回合完成");
    assert_eq!(report.reflections, 0);
    assert_eq!(run.provider.record().len(), 4);
    assert!(diagnoses(&report.new_messages).is_empty());
  }

  #[tokio::test]
  async fn reflection_call_failure_degrades_direct_loop() {
    let bad = structured_step(r#"{"diagnosis":"missing required"}"#);
    let run = test_run_tuned(
      vec![
        tool_use_step("c1"),
        tool_use_step("c2"),
        tool_use_step("c3"),
        bad.clone(),
        bad.clone(),
        bad,
        complete_step(StopReason::Stop, text_assistant("done")),
      ],
      |session| MockTools::new(ToolBehavior::Err("e1")).with_session(session),
      |config| config.with_reflection(true),
    );
    let report = drive(&run, input()).await.expect("回合完成");
    assert_eq!(report.reflections, 0);
    assert!(diagnoses(&report.new_messages).is_empty());
    assert_eq!(report.outcome, LoopOutcome::Completed, "降级不应中断回合");
  }

  #[tokio::test]
  async fn reflection_cancel_passthrough_emits_agent_end() {
    let run = test_run_tuned(
      vec![
        tool_use_step("c1"),
        tool_use_step("c2"),
        tool_use_step("c3"),
        MockStep::Fail(ra_provider::error::pre_stream(
          ra_provider::error::CANCELLED,
          "cancelled",
        )),
      ],
      |session| MockTools::new(ToolBehavior::Err("e1")).with_session(session),
      |config| config.with_reflection(true),
    );
    let err = drive(&run, input()).await.expect_err("取消应上抛");
    assert_eq!(err.code(), ra_provider::error::CANCELLED);
    let events = run.collector.snapshot();
    let Some(AgentEvent::AgentEnd { outcome, .. }) = events.last() else {
      panic!("反思取消应以 AgentEnd 收敛");
    };
    assert_eq!(*outcome, LoopOutcome::Aborted);
  }

  #[tokio::test]
  async fn a2_revised_plan_appended_and_redacted() {
    let run = test_run_tuned(
      vec![
        tool_use_step("c1"),
        tool_use_step("c2"),
        tool_use_step("c3"),
        structured_step(
          r#"{"diagnosis":"token=secret1234 failed","plan_ok":false,"revised_steps":["api_key=sk-abcdefghijklmnopqrstuvwxyz 换路径","token=secret5678 重试"]}"#,
        ),
        complete_step(StopReason::Stop, text_assistant("done")),
      ],
      |session| MockTools::new(ToolBehavior::Err("e1")).with_session(session),
      |config| config.with_planning(true).with_reflection(true),
    );
    // 预置历史计划（由模型此前按需调用 plan 工具或旧转录保留）
    run
      .session
      .append_messages(&[Message::Assistant(text_assistant(
        "## 目标\n\n整理目录\n\n## 步骤\n\n1. 列出文件\n2. 归类移动\n",
      ))]);
    let report = drive(&run, input()).await.expect("回合完成");
    assert_eq!(report.reflections, 1);

    let transcript = run.session.snapshot();
    let plans: Vec<String> = transcript
      .iter()
      .map(assistant_text)
      .filter(|text| text.starts_with("## 目标\n\n"))
      .collect();
    assert_eq!(plans.len(), 2, "旧计划与新计划都应保留");
    assert_eq!(
      plans[0],
      "## 目标\n\n整理目录\n\n## 步骤\n\n1. 列出文件\n2. 归类移动\n"
    );
    assert!(plans[1].contains("## 目标\n\n整理目录\n\n## 步骤\n\n"));
    assert!(plans[1].contains("1. [pending] api_key=[REDACTED] 换路径\n"));
    assert!(plans[1].contains("2. [pending] token=[REDACTED] 重试\n"));
    assert!(!plans[1].contains("sk-abcdefghijklmnopqrstuvwxyz"));
    assert!(!plans[1].contains("secret5678"));
    let found = diagnoses(&report.new_messages);
    assert_eq!(found.len(), 1);
    assert!(found[0].contains("token=[REDACTED]"));
  }

  #[tokio::test]
  async fn planning_without_reflection_has_no_replan() {
    let run = test_run_tuned(
      vec![
        tool_use_step("c1"),
        tool_use_step("c2"),
        tool_use_step("c3"),
        complete_step(StopReason::Stop, text_assistant("done")),
      ],
      |session| MockTools::new(ToolBehavior::Err("e1")).with_session(session),
      |config| config.with_planning(true),
    );
    run
      .session
      .append_messages(&[Message::Assistant(text_assistant(
        "## 目标\n\n整理目录\n\n## 步骤\n\n1. 列出文件\n",
      ))]);
    let report = drive(&run, input()).await.expect("回合完成");
    assert_eq!(report.reflections, 0);
    let plans = run
      .session
      .snapshot()
      .iter()
      .map(assistant_text)
      .filter(|text| text.starts_with("## 目标\n\n"))
      .count();
    assert_eq!(plans, 1);
    assert!(diagnoses(&report.new_messages).is_empty());
  }

  #[tokio::test]
  async fn human_answer_appends_replan_instruction_only_when_planned() {
    use crate::human::{ASK_USER_TOOL_NAME, REPLAN_INSTRUCTION};

    let ask_tool = |call_id: &str| {
      complete_step(
        StopReason::ToolUse,
        assistant_with_tool_calls(vec![tool_call(
          call_id,
          ASK_USER_TOOL_NAME,
          serde_json::json!({"question": "选哪个方案？", "options": ["A", "B"]}),
        )]),
      )
    };
    let run = test_run_tuned(
      vec![
        ask_tool("c1"),
        complete_step(StopReason::Stop, text_assistant("done")),
      ],
      |session| {
        MockTools::new(ToolBehavior::Ok)
          .with_session(session)
          .with_mode(ASK_USER_TOOL_NAME, ToolExecutionMode::Sequential)
          .with_call_behavior("c1", ToolBehavior::Answer("方案 B"))
      },
      |config| config.with_planning(true),
    );
    run
      .session
      .append_messages(&[Message::Assistant(text_assistant(
        "## 目标\n\n整理目录\n\n## 步骤\n\n1. [pending] 列出文件\n",
      ))]);
    let report = drive(&run, input()).await.expect("回合完成");
    let answer = report
      .new_messages
      .iter()
      .find_map(|message| match message {
        Message::ToolResult(result)
          if result.tool_name == ASK_USER_TOOL_NAME =>
        {
          Some(result.clone())
        }
        _ => None,
      })
      .expect("ask_user 工具结果");
    let joined: String = answer
      .content
      .iter()
      .filter_map(|block| match block {
        Content::Text(text) => Some(text.content.as_str()),
        _ => None,
      })
      .collect();
    assert!(joined.contains("方案 B"));
    assert!(joined.contains(REPLAN_INSTRUCTION));

    // planning 关闭时不追加
    let no_planning = test_run_tuned(
      vec![
        ask_tool("c2"),
        complete_step(StopReason::Stop, text_assistant("done")),
      ],
      |session| {
        MockTools::new(ToolBehavior::Ok)
          .with_session(session)
          .with_mode(ASK_USER_TOOL_NAME, ToolExecutionMode::Sequential)
          .with_call_behavior("c2", ToolBehavior::Answer("方案 A"))
      },
      |config| config.with_planning(false),
    );
    no_planning
      .session
      .append_messages(&[Message::Assistant(text_assistant(
        "## 目标\n\n整理目录\n\n## 步骤\n\n1. [pending] 列出文件\n",
      ))]);
    let report = drive(&no_planning, input()).await.expect("回合完成");
    let answer = report
      .new_messages
      .iter()
      .find_map(|message| match message {
        Message::ToolResult(result)
          if result.tool_name == ASK_USER_TOOL_NAME =>
        {
          Some(result.clone())
        }
        _ => None,
      })
      .expect("ask_user 工具结果");
    assert_eq!(answer.content.len(), 1);
  }

  #[tokio::test]
  async fn tool_notes_success_clear_and_same_batch_order() {
    let run = test_run_tuned(
      vec![
        multi_tool_step(vec![
          tool_call("c1", "echo", serde_json::json!({})),
          tool_call("c2", "write", serde_json::json!({})),
        ]),
        multi_tool_step(vec![
          tool_call("c3", "echo", serde_json::json!({})),
          tool_call("c4", "write", serde_json::json!({})),
          tool_call("c5", "write", serde_json::json!({})),
        ]),
        complete_step(StopReason::Stop, text_assistant("done")),
      ],
      |session| {
        MockTools::new(ToolBehavior::Ok)
          .with_session(session)
          // 批次 1：echo + write 失败；批次 2：echo 与 write 各有一次成功
          // 清除历史，随后同批次 write 再失败 → 只保留本批失败条目。
          .with_call_behavior("c1", ToolBehavior::Err("api_key=secret1234"))
          .with_call_behavior("c2", ToolBehavior::Err("path missing"))
          .with_call_behavior(
            "c5",
            ToolBehavior::Err("path missing api_key=secret1234"),
          )
      },
      |config| config.with_tool_notes(true),
    );

    let report = drive(&run, input()).await.expect("回合完成");
    assert_eq!(report.reflections, 0);
    let summary = run.session.tool_notes_summary();
    assert!(summary.contains("本会话工具失败经验"));
    assert!(
      summary
        .contains("`write`：path missing api_key=[REDACTED]（已失败 1 次）"),
      "同批次成功清历史、失败记入，且凭据脱敏：{summary}"
    );
    assert!(!summary.contains("secret1234"), "凭据应脱敏");
    assert!(!summary.contains("`echo`"), "echo 历史失败条目应已清除");
    assert!(
      !run
        .session
        .snapshot()
        .iter()
        .any(|m| matches!(m, Message::User(u)
          if matches!(&u.content, UserContent::Text(t) if t.contains("本会话工具失败经验")))),
      "经验段不进转录"
    );
  }

  #[tokio::test]
  async fn reflection_records_usage_and_preserves_system_prompt() {
    let prompts: Arc<Mutex<Vec<Vec<Content>>>> =
      Arc::new(Mutex::new(Vec::new()));
    let prompts_ref = prompts.clone();
    let make_step = |text: &'static str| -> MockStep {
      let prompts = prompts_ref.clone();
      complete_with(move |ctx: &ProviderContext| {
        prompts
          .lock()
          .expect("prompts lock")
          .push(ctx.system_prompt.clone());
        let mut message = text_assistant(text);
        message.usage = Usage {
          total_tokens: 10,
          ..Usage::zero()
        };
        (StopReason::Stop, message)
      })
    };

    let run = test_run_tuned(
      vec![
        tool_use_step("c1"),
        tool_use_step("c2"),
        tool_use_step("c3"),
        make_step(r#"{"diagnosis":"ok","plan_ok":true}"#),
        make_step("done"),
      ],
      |session| MockTools::new(ToolBehavior::Err("e1")).with_session(session),
      |config| config.with_reflection(true),
    );
    let report = drive(&run, input()).await.expect("回合完成");
    assert_eq!(report.reflections, 1);
    assert_eq!(
      run.config.usage.snapshot().total.context_tokens(),
      20,
      "反思与终答各 10 token 均应计入账本"
    );
    let seen = prompts.lock().expect("prompts lock");
    assert_eq!(seen.len(), 2, "反思与终答各发起一次请求");
    assert_eq!(seen[0], seen[1], "system prompt 必须逐字节相等");
  }

  #[tokio::test]
  async fn request_view_stats_follow_latest_request() {
    let run = test_run(
      vec![
        tool_use_step("c1"),
        tool_use_step("c2"),
        complete_step(StopReason::Stop, text_assistant("done")),
      ],
      ToolBehavior::Ok,
    );
    let build_stats = crate::session::CompactionStats {
      total_tokens: 7777,
      compressed_tokens: 2222,
      current_tokens: 11,
    };
    run.session.set_compaction_stats(build_stats);

    let report = drive(&run, input()).await.expect("回合完成");
    let stats = run.session.compaction_stats().expect("统计存在");
    assert_eq!(stats.total_tokens, build_stats.total_tokens);
    assert_eq!(stats.compressed_tokens, build_stats.compressed_tokens);
    assert!(
      stats.current_tokens > build_stats.current_tokens,
      "工具循环内请求视图变大后应更新"
    );
    // 最后一轮请求发出前：本轮输入 + 此前所有产出（不含本轮最终回复）
    let before_last_request =
      &report.new_messages[..report.new_messages.len() - 1];
    assert_eq!(
      stats.current_tokens,
      ra_core::message::estimate_context_tokens(before_last_request),
      "current_tokens 应等于最后请求的估算占用"
    );
  }

  #[tokio::test]
  async fn repeated_truncation_stops_loop() {
    let call = tool_call("c1", "echo", serde_json::json!({}));
    let run = test_run(
      vec![
        complete_step(
          StopReason::Length,
          truncated_assistant_with_tool_calls(vec![call.clone()]),
        ),
        complete_step(
          StopReason::Length,
          truncated_assistant_with_tool_calls(vec![call.clone()]),
        ),
        complete_step(
          StopReason::Length,
          truncated_assistant_with_tool_calls(vec![call]),
        ),
      ],
      ToolBehavior::Ok,
    );

    let err = drive(&run, input()).await.expect_err("应收敛终止");

    assert_eq!(err.code(), REPEATED_TRUNCATION);
    assert_eq!(run.provider.record().len(), 3);
    assert!(run.tools.calls().is_empty(), "截断工具调用不应执行");
    let events = run.collector.snapshot();
    assert!(events.last().expect("至少一个事件").is_terminal());
  }

  #[test]
  fn empty_arguments_invalid_error_hints_chunking() {
    let err = ra_tools::error::invalid_arguments(
      "write",
      "\"path\" is a required property",
    );
    let text = user_facing_tool_error_text(&err, true);
    assert!(text.contains("split large content into smaller chunks"));

    let text = user_facing_tool_error_text(&err, false);
    assert!(!text.contains("split large content into smaller chunks"));

    let limited = ra_tools::error::rate_limited("write");
    assert!(
      user_facing_tool_error_text(&limited, true)
        .contains("连续失败已触发保护熔断")
    );
  }
}
