//! ra-harness 集成测试：会话跨「进程重启」持久化与回放。

use std::sync::Arc;

use ra_agent::{
  agent::BaseAgent,
  session_meta::SessionKind,
  traits::{
    PassthroughContextProvider, SessionProvider, ToolProvider,
    user_text_message,
  },
  types::{CheckpointPolicy, LoopDeps, RunAttribution},
};
use ra_core::{
  error::RiboResult,
  message::{
    AssistantMessage, Content, Message, StopReason, TextContent, ToolSchema,
    UserContent,
  },
};
use ra_provider::{
  adapters::mock::{MockProvider, MockStep},
  gateway::{Gateway, GatewayConfig},
  ids::{ModelId, ProviderId},
  model::Model,
};
use ra_tools::{
  context::ToolContext,
  types::{ToolExecutionMode, ToolExecutionResult},
};

use ra_harness::{
  FileMemoryStore, Harness, HarnessConfig, JsonlSessionStore, MemoryConfig,
  MemoryQuery, MemoryScope, MemoryStore, PersistentSessionProvider,
  RuleExtractor, test_util::test_dir,
};

/// 最小工具边界：无工具、执行永不被调用（mock 直接 Stop）。
struct NoTools;

#[async_trait::async_trait]
impl ToolProvider for NoTools {
  async fn get_tool_schemas(&self) -> Vec<ToolSchema> {
    Vec::new()
  }

  async fn execute(
    &self,
    _call: ra_core::message::ToolCall,
    _ctx: ToolContext,
  ) -> RiboResult<ToolExecutionResult> {
    // mock provider 始终返回 Stop，工具执行不会被调用
    unreachable!("NoTools::execute should not be called")
  }

  fn execution_mode(&self, _name: &str) -> ToolExecutionMode {
    ToolExecutionMode::Sequential
  }
}

/// 构造注册了 mock 提供方的网关（模型 ID 固定为 `mock-model`）。
fn mock_gateway(steps: Vec<MockStep>) -> Arc<Gateway> {
  let provider_id = ProviderId::parse("mock").expect("mock 提供方 ID 合法");
  let model = Model::new(
    provider_id.clone(),
    ModelId::parse("mock-model").expect("mock 模型 ID 合法"),
    "Mock Model",
    "http://localhost",
  )
  .with_context_window(8192)
  .with_max_tokens(1024);
  let mock = Arc::new(MockProvider::new(provider_id, vec![model], steps));
  let mut gateway = Gateway::new(GatewayConfig::default());
  gateway.register(mock).expect("mock 提供方注册成功");
  Arc::new(gateway)
}

/// 回显工具边界：执行 echo 调用并返回成功结果（用于制造多轮 tool_use）。
struct EchoTools;

#[async_trait::async_trait]
impl ToolProvider for EchoTools {
  async fn get_tool_schemas(&self) -> Vec<ToolSchema> {
    Vec::new()
  }

  async fn execute(
    &self,
    call: ra_core::message::ToolCall,
    _ctx: ToolContext,
  ) -> RiboResult<ToolExecutionResult> {
    Ok(ToolExecutionResult {
      content: vec![ra_tools::types::ToolOutput::Text(TextContent {
        content: call.arguments["text"].as_str().unwrap_or("ok").to_string(),
        signature: None,
      })],
      ..Default::default()
    })
  }

  fn execution_mode(&self, _name: &str) -> ToolExecutionMode {
    ToolExecutionMode::Sequential
  }
}

/// 组装一轮 Harness（共享同一 store 目录）。
fn build_harness(
  store: Arc<JsonlSessionStore>,
  steps: Vec<MockStep>,
) -> (Harness, Arc<PersistentSessionProvider>) {
  build_harness_tuned(store, steps, None)
}

/// 可注入 max_iterations 的构造器（None = 用默认轮次）。
fn build_harness_tuned(
  store: Arc<JsonlSessionStore>,
  steps: Vec<MockStep>,
  max_iterations: Option<usize>,
) -> (Harness, Arc<PersistentSessionProvider>) {
  build_harness_full(store, steps, max_iterations, Arc::new(NoTools))
}

/// 完整构造器：可替换工具边界（超限场景需要 EchoTools）。
fn build_harness_full(
  store: Arc<JsonlSessionStore>,
  steps: Vec<MockStep>,
  max_iterations: Option<usize>,
  tools: Arc<dyn ToolProvider>,
) -> (Harness, Arc<PersistentSessionProvider>) {
  let provider = Arc::new(PersistentSessionProvider::new(store.clone()));
  let deps = LoopDeps {
    gateway: mock_gateway(steps),
    model: ModelId::parse("mock-model").expect("mock 模型 ID 合法"),
    tools,
    context_provider: Arc::new(PassthroughContextProvider::default()),
  };
  let mut agent = BaseAgent::new(deps, provider.clone());
  if let Some(limit) = max_iterations {
    agent = agent.with_max_iterations(limit);
  }
  (Harness::new(agent, provider.clone(), store), provider)
}

/// 自定义软阈值 checkpoint 策略的构造器。
fn build_harness_with_checkpoint(
  store: Arc<JsonlSessionStore>,
  steps: Vec<MockStep>,
  tools: Arc<dyn ToolProvider>,
  policy: CheckpointPolicy,
) -> (Harness, Arc<PersistentSessionProvider>) {
  let provider = Arc::new(PersistentSessionProvider::new(store.clone()));
  let deps = LoopDeps {
    gateway: mock_gateway(steps),
    model: ModelId::parse("mock-model").expect("mock 模型 ID 合法"),
    tools,
    context_provider: Arc::new(PassthroughContextProvider::default()),
  };
  let agent = BaseAgent::new(deps, provider.clone());
  (
    Harness::new_with_checkpoint_policy(agent, provider.clone(), store, policy),
    provider,
  )
}

/// 取用户消息的文本（时间戳由 now_ms 生成，断言不能直接比整条 Message）。
fn user_text(message: &Message) -> Option<&str> {
  match message {
    Message::User(user) => match &user.content {
      UserContent::Text(text) => Some(text.as_str()),
      _ => None,
    },
    _ => None,
  }
}

/// 构造 Stop 终止的纯文本助手步骤。
fn stop_step(text: &'static str) -> MockStep {
  let text = text.to_string();
  MockStep::Complete(Arc::new(move |_ctx| {
    let mut msg = AssistantMessage::empty("mock", "mock-model", 0);
    msg.content = vec![Content::Text(TextContent {
      content: text.clone(),
      signature: None,
    })];
    msg.stop_reason = StopReason::Stop;
    (StopReason::Stop, msg)
  }))
}

/// 构造 ToolUse 助手步骤（触发下一轮，配合极小 max_iterations 制造超限）。
fn tool_use_step(call_id: &'static str) -> MockStep {
  MockStep::Complete(Arc::new(move |_ctx| {
    let mut msg = AssistantMessage::empty("mock", "mock-model", 0);
    msg.content = vec![Content::ToolCall(ra_core::message::ToolCall {
      id: call_id.to_string(),
      name: "echo".to_string(),
      arguments: serde_json::json!({ "text": "hi" }),
      signature: None,
      namespace: None,
    })];
    msg.stop_reason = StopReason::ToolUse;
    (StopReason::ToolUse, msg)
  }))
}

/// 会话跨「重启」持久化，回放无重复，continue_run 成功。
///
/// 场景：两轮 prompt 落盘 → 丢弃全部内存结构（模拟进程重启）→
/// 用同一磁盘目录重建 Provider/Agent → 回放校验 → 模拟一条未处理的
/// user 消息（中断状态）→ continue_run → 再落盘后可二次冷启动。
#[tokio::test]
async fn session_survives_restart_without_duplicates() {
  let dir = test_dir("session_survives_restart_without_duplicates");
  let config = HarnessConfig::new(dir.clone());
  let store = Arc::new(JsonlSessionStore::new(config.sessions_dir()));

  // 第一轮：两步 mock（首轮 prompt + 续跑用）
  let (harness, _provider) = build_harness(
    store.clone(),
    vec![stop_step("reply-1"), stop_step("reply-2")],
  );

  // 首轮 prompt：user1 + assistant1
  let round1 = harness.prompt("s1", "hi").await.unwrap();
  assert_eq!(round1.len(), 2);

  // 二轮 prompt：user2 + assistant2
  let round2 = harness.prompt("s1", "how are you").await.unwrap();
  assert_eq!(round2.len(), 2);

  // 内存转录共 4 条
  let snapshot = harness.session_messages("s1").await.unwrap();
  assert_eq!(snapshot.len(), 4);

  // 模拟重启：丢弃 harness / agent / provider，仅保留磁盘
  drop(harness);

  // 用同一目录重建
  let (harness2, provider2) =
    build_harness(store.clone(), vec![stop_step("reply-continue")]);

  // 冷启动回放：4 条消息，无重复
  let replayed = harness2.session_messages("s1").await.unwrap();
  assert_eq!(replayed.len(), 4, "回放应还原 4 条消息，无重复");

  // 模拟中断状态：转录尾条为 assistant，需追加一条 user 才能 continue_run
  // （对应「进程在用户输入后、助手响应前被杀」的真实场景）
  {
    use ra_agent::traits::SessionProvider;
    let session = provider2.get_or_create("s1").await.unwrap();
    session.append_messages(&[user_text_message("continue?")]);
  }

  // continue_run 应成功并返回新增助手消息
  let continued = harness2.continue_run("s1").await.unwrap();
  assert_eq!(continued.len(), 1);
  assert!(matches!(
    continued[0],
    ra_core::message::Message::Assistant(_)
  ));

  // 落盘后再次冷启动：5 条（4 + continue_run 产出的 1 条）
  drop(harness2);
  let (harness3, _provider3) = build_harness(store.clone(), Vec::new());
  let final_snapshot = harness3.session_messages("s1").await.unwrap();
  assert_eq!(final_snapshot.len(), 5, "二次冷启动应含续跑产物");
}

/// 轮次耗尽的已产出消息不丢失：错误路径落盘 → 重启回放保留 → 可续跑。
///
/// 场景：max_iterations=1 + 首轮 tool_use（产出 user + 助手 + 工具结果后超限）
/// → prompt 返回 agent.max_iterations → 磁盘含 3 条 → 重建后回放 3 条
/// → 追加 user 后续跑成功并再落盘。
#[tokio::test]
async fn max_iterations_output_persists_and_can_continue() {
  let dir = test_dir("max_iterations_output_persists_and_can_continue");
  let config = HarnessConfig::new(dir.clone());
  let store = Arc::new(JsonlSessionStore::new(config.sessions_dir()));

  // 首轮 tool_use 产出工具结果，随后第 2 轮前触发超限（limit=1）。
  let (harness, _provider) = build_harness_full(
    store.clone(),
    vec![tool_use_step("c1")],
    Some(1),
    Arc::new(EchoTools),
  );
  let err = harness
    .prompt("s1", "analyze")
    .await
    .expect_err("应因轮次超限失败");
  assert_eq!(err.code(), "agent.max_iterations");

  // 内存转录含 3 条：user + 助手(tool_use) + 工具结果
  let in_memory = harness.session_messages("s1").await.unwrap();
  assert_eq!(in_memory.len(), 3);

  // 关键：失败路径也已落盘（此前 ? 短路会跳过，重启后丢失）
  drop(harness);
  let (harness2, provider2) =
    build_harness(store.clone(), vec![stop_step("resumed")]);
  let replayed = harness2.session_messages("s1").await.unwrap();
  assert_eq!(replayed.len(), 3, "超限产出应在重启后回放保留");

  // 错误路径补写记录携带统一 run_id：归集器
  // 补写与本回合绑定，日志、记录可互相关联
  let file = JsonlSessionStore::new(config.sessions_dir())
    .session_file_path("s1")
    .unwrap();
  let content = std::fs::read_to_string(file).unwrap();
  let run_ids: Vec<String> = content
    .lines()
    .filter(|l| l.contains("\"type\":\"message\""))
    .map(|line| {
      let value: serde_json::Value = serde_json::from_str(line).unwrap();
      value
        .get("run_id")
        .and_then(serde_json::Value::as_str)
        .expect("message record must carry run_id")
        .to_string()
    })
    .collect();
  assert_eq!(run_ids.len(), 3, "超限产出应以错误路径补写落盘");
  assert_eq!(run_ids[0], run_ids[1], "同一回合的补写记录共用同一 run_id");
  assert_eq!(run_ids[1], run_ids[2]);

  // 尾条为工具结果（非助手），可直接续跑
  {
    use ra_agent::traits::SessionProvider;
    let session = provider2.get_or_create("s1").await.unwrap();
    session.append_messages(&[user_text_message("continue")]);
  }
  let continued = harness2.continue_run("s1").await.unwrap();
  assert_eq!(continued.len(), 1);
  assert!(matches!(
    continued[0],
    ra_core::message::Message::Assistant(_)
  ));

  // 续跑产物落盘，再次冷启动含 4 条：超限产出 3 + 续跑助手 1。
  // 手动 append 的 user 未走 harness 落盘路径，故不计入磁盘。
  drop(harness2);
  let (harness3, _provider3) = build_harness(store.clone(), Vec::new());
  let final_snapshot = harness3.session_messages("s1").await.unwrap();
  assert_eq!(final_snapshot.len(), 4, "续跑产物应落盘");
  assert!(matches!(
    final_snapshot.last().expect("非空转录"),
    ra_core::message::Message::Assistant(_)
  ));
}

/// 挂起工具：执行时等待测试放行（制造「A 在途执行工具」窗口）。
struct GatedTools(Arc<tokio::sync::Notify>);

#[async_trait::async_trait]
impl ToolProvider for GatedTools {
  async fn get_tool_schemas(&self) -> Vec<ToolSchema> {
    Vec::new()
  }

  async fn execute(
    &self,
    _call: ra_core::message::ToolCall,
    _ctx: ToolContext,
  ) -> RiboResult<ToolExecutionResult> {
    self.0.notified().await;
    Ok(ToolExecutionResult {
      content: vec![ra_tools::types::ToolOutput::Text(TextContent {
        content: "gated-ok".to_string(),
        signature: None,
      })],
      ..Default::default()
    })
  }

  fn execution_mode(&self, _name: &str) -> ToolExecutionMode {
    ToolExecutionMode::Sequential
  }
}

/// `session_busy` 错误路径短路：被重入门禁拒绝的调用不落盘。
///
/// 场景：A 在工具执行处挂起（持有运行权）→ B prompt 被 CAS 拒绝返回
/// `agent.session_busy` → 此前 B 的差量补写会把 A 已写回内存的产出误
/// 归属 B 并重复落盘；Phase 1 短路后零产出不落盘。放行 A 完成 → 磁盘
/// 恰好 4 条（A 的 user + 助手 + 工具结果 + 助手），无重复、无 B 的输入。
#[tokio::test]
async fn session_busy_error_path_does_not_persist_concurrent_output() {
  use ra_agent::{error::SESSION_BUSY, events::AgentEvent};

  let dir =
    test_dir("session_busy_error_path_does_not_persist_concurrent_output");
  let config = HarnessConfig::new(dir.clone());
  let store = Arc::new(JsonlSessionStore::new(config.sessions_dir()));
  let gate = Arc::new(tokio::sync::Notify::new());

  let (harness, _provider) = build_harness_full(
    store.clone(),
    vec![tool_use_step("c1"), stop_step("done")],
    None,
    Arc::new(GatedTools(gate.clone())),
  );
  let harness = Arc::new(harness);

  // 订阅事件流：用于确定 A 已进入工具执行（挂起窗口确立）
  let mut rx = harness.subscribe();

  // A：prompt 后在 GatedTools::execute 处挂起
  let run_a = tokio::spawn({
    let harness = harness.clone();
    async move { harness.prompt("s1", "start").await }
  });
  loop {
    match rx.try_recv() {
      Ok(AgentEvent::ToolExecutionStart { .. }) => break,
      Ok(_) => continue,
      Err(tokio::sync::broadcast::error::TryRecvError::Empty) => {
        tokio::task::yield_now().await;
      }
      Err(other) => panic!("事件流意外关闭：{other:?}"),
    }
  }

  // B：被重入门禁拒绝
  let busy_err = harness.prompt("s1", "second").await.unwrap_err();
  assert_eq!(busy_err.code(), SESSION_BUSY);

  // 放行 A 完成
  gate.notify_one();
  let out_a = run_a.await.unwrap().unwrap();
  // A 产出：user("start") + 助手(tool_use) + 工具结果 + 助手("done")
  assert_eq!(out_a.len(), 4);

  // 磁盘恰好 4 条消息记录：A 的产出一次落盘，B 的输入与差量补写均未发生
  let replay = store.load("s1").await.unwrap();
  assert_eq!(replay.messages.len(), 4, "不应出现重复落盘");
  assert!(replay.diagnostics.is_empty());
  let file = JsonlSessionStore::new(config.sessions_dir())
    .session_file_path("s1")
    .unwrap();
  let content = std::fs::read_to_string(file).unwrap();
  assert!(!content.contains("second"), "B 的输入不应落盘");
  let message_records = content
    .lines()
    .filter(|l| l.contains("\"type\":\"message\""))
    .count();
  assert_eq!(message_records, 4);
}

/// 逐轮落盘：轮首把截至当时的产出增量写入转录，回合收尾补齐剩余增量。
///
/// 场景：max_bytes=1 → 第二轮轮首触发 persist_partial（写「截至当时的
/// 全部产出」）→ 回合收尾补写末轮增量 + run_end → 重启回放恰好 4 条，
/// 无重复，且跨批次 parent 链连续（末轮记录续接逐轮批次最后一条）。
#[tokio::test]
async fn checkpoint_turn_persisted_and_closed_run_replays_clean() {
  let dir = test_dir("checkpoint_turn_persisted_and_closed_run_replays_clean");
  let config = HarnessConfig::new(dir.clone());
  let store = Arc::new(JsonlSessionStore::new(config.sessions_dir()));

  let (harness, _provider) = build_harness_with_checkpoint(
    store.clone(),
    vec![tool_use_step("c1"), stop_step("done")],
    Arc::new(EchoTools),
    CheckpointPolicy {
      max_bytes: 1,
      max_turns: usize::MAX,
    },
  );

  let out = harness.prompt("s1", "analyze").await.unwrap();
  assert_eq!(
    out.len(),
    4,
    "user + 助手(tool_use) + 工具结果 + 助手(done)"
  );

  // 磁盘无 partial 快照（逐轮落盘直接写 message 记录），有 run_end
  let file = JsonlSessionStore::new(config.sessions_dir())
    .session_file_path("s1")
    .unwrap();
  let content = std::fs::read_to_string(file).unwrap();
  assert!(
    !content.contains("\"type\":\"partial\""),
    "逐轮落盘不应产生 partial 快照"
  );
  assert!(content.contains("\"type\":\"run_end\""), "应写回合闭合标记");

  // message 记录恰好 4 条，且跨批次 parent 链连续：每条 parent 指向
  // 上一条的 id（首轮批次与末轮增量两个物理写入段共用同一条链）
  let records: Vec<serde_json::Value> = content
    .lines()
    .filter(|l| l.contains("\"type\":\"message\""))
    .map(|l| serde_json::from_str(l).expect("message 记录应为合法 JSON"))
    .collect();
  assert_eq!(records.len(), 4);
  assert!(
    records[0]["parent_id"].is_null(),
    "首批第一条挂根（无分支）"
  );
  for (prev, curr) in records.iter().zip(records.iter().skip(1)) {
    assert_eq!(
      curr["parent_id"].as_str(),
      Some(prev["id"].as_str().expect("记录应有 id")),
      "后续记录应续接上一条记录"
    );
  }

  // 重启回放：恰好 4 条无重复、无诊断
  drop(harness);
  let replay = store.load("s1").await.unwrap();
  assert_eq!(replay.messages.len(), 4);
  assert!(replay.diagnostics.is_empty());
  let (harness2, _p2) = build_harness(store.clone(), Vec::new());
  let replayed = harness2.session_messages("s1").await.unwrap();
  assert_eq!(replayed.len(), 4);
}

/// 中断恢复：逐轮落盘的批次已在盘上、末轮增量与 run_end 未写即
/// 「进程死亡」→ 重启回放恢复已落盘的前几轮产出。
///
/// 场景：跑一回合（第二轮轮首已逐轮落盘前 3 条产出）后，手工删除文件
/// 中末轮 message 与 run_end 行（模拟进程在逐轮批次后、回合收尾前
/// 死亡）→ 重建回放恢复逐轮批次的消息，无需 partial 快照。
#[tokio::test]
async fn interrupted_run_keeps_turn_persisted_messages() {
  let dir = test_dir("interrupted_run_keeps_turn_persisted_messages");
  let config = HarnessConfig::new(dir.clone());
  let store = Arc::new(JsonlSessionStore::new(config.sessions_dir()));

  let (harness, _provider) = build_harness_with_checkpoint(
    store.clone(),
    vec![tool_use_step("c1"), stop_step("done")],
    Arc::new(EchoTools),
    CheckpointPolicy {
      max_bytes: 1,
      max_turns: usize::MAX,
    },
  );
  harness.prompt("s1", "analyze").await.unwrap();

  // 模拟中断：仅保留 meta 与前 3 条 message 行（逐轮批次的产出：
  // user + 助手(tool_use) + 工具结果）；末轮助手与闭合标记被删，
  // 对应「逐轮批次落盘后、收尾增量前崩溃」的窗口
  let file = JsonlSessionStore::new(config.sessions_dir())
    .session_file_path("s1")
    .unwrap();
  let content = std::fs::read_to_string(&file).unwrap();
  let message_lines: Vec<&str> = content
    .lines()
    .filter(|l| l.contains("\"type\":\"message\""))
    .collect();
  assert_eq!(message_lines.len(), 4);
  let survived: String = content
    .lines()
    .filter(|l| {
      l.contains("\"type\":\"meta\"") || message_lines[..3].contains(l)
    })
    .map(|l| format!("{l}\n"))
    .collect();
  std::fs::write(&file, survived).unwrap();

  drop(harness);
  let (harness2, _p2) = build_harness(store.clone(), Vec::new());
  let replayed = harness2.session_messages("s1").await.unwrap();
  assert_eq!(replayed.len(), 3, "中断回合应保留逐轮落盘批次内的产出");
  let replay = store.load("s1").await.unwrap();
  assert!(
    replay.diagnostics.is_empty(),
    "message 记录为权威，无需恢复诊断"
  );
}

/// 从历史节点分支：内存转录、冷启动回放与历史叶回溯三处一致。
#[tokio::test]
async fn branch_prompt_switches_active_leaf_and_keeps_old_leaf() {
  let dir = test_dir("branch_prompt_switches_active_leaf_and_keeps_old_leaf");
  let config = HarnessConfig::new(dir);
  let store = Arc::new(JsonlSessionStore::new(config.sessions_dir()));

  let (harness, _provider) = build_harness(
    store.clone(),
    vec![stop_step("first-answer"), stop_step("branch-answer")],
  );
  harness.prompt("s1", "u1").await.unwrap();

  let nodes = harness.session_nodes("s1").await.unwrap();
  assert_eq!(nodes.len(), 2);
  let branch_point = nodes[0].id.clone(); // u1 节点
  let old_leaf = nodes[1].id.clone(); // first-answer 节点

  // 从 u1 分支（而非当前叶 first-answer）重新提问
  harness
    .prompt_messages_from(
      "s1",
      Some(&branch_point),
      vec![user_text_message("u2")],
    )
    .await
    .unwrap();

  let in_memory = harness.session_messages("s1").await.unwrap();
  assert_eq!(in_memory.len(), 3, "分支后内存转录重置为 u1 + 新回合");

  drop(harness);
  let (harness2, _provider2) = build_harness(store.clone(), Vec::new());
  let replayed = harness2.session_messages("s1").await.unwrap();
  assert_eq!(
    replayed.len(),
    3,
    "冷启动默认回放应沿新的活跃叶（分支）回溯"
  );
  assert_eq!(user_text(&replayed[0]), Some("u1"));
  assert_eq!(user_text(&replayed[1]), Some("u2"));

  let old_path = harness2.session_messages_at("s1", &old_leaf).await.unwrap();
  assert_eq!(old_path.len(), 2, "旧叶路径 = u1 + 首轮助手回复");
  assert_eq!(user_text(&old_path[0]), Some("u1"));
  assert!(
    serde_json::to_string(&old_path[1])
      .unwrap()
      .contains("first-answer"),
    "旧叶应保留首轮助手回复"
  );
  assert!(
    serde_json::to_string(&replayed[2])
      .unwrap()
      .contains("branch-answer"),
    "活跃叶应为分支回合的助手回复"
  );

  let leaves = harness2.session_leaves("s1").await.unwrap();
  assert_eq!(leaves.len(), 2, "first-answer 与 branch-answer 均为叶");
}

/// 回合闭合后后台投影，规则提取的记忆可被跨会话检索。
#[tokio::test]
async fn run_end_triggers_background_memory_projection() {
  let dir = test_dir("run_end_triggers_background_memory_projection");
  let config = HarnessConfig::new(dir.clone());
  let store = Arc::new(JsonlSessionStore::new(config.sessions_dir()));
  let memory =
    Arc::new(FileMemoryStore::new(dir.join("memory")).expect("memory store"));

  let (harness, _) = build_harness(store, vec![stop_step("ok")]);
  let harness = harness.with_memory_projection(
    memory.clone(),
    Arc::new(RuleExtractor),
    MemoryConfig {
      enabled: true,
      ..MemoryConfig::default()
    },
  );

  harness
    .prompt("s1", "我喜欢咖啡")
    .await
    .expect("prompt with projection");

  // 投影是分离任务：轮询等待水位推进，避免依赖调度时序。
  for _ in 0..50 {
    if memory.last_projected("s1").await.expect("cursor").is_some() {
      break;
    }
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
  }
  let cursor = memory
    .last_projected("s1")
    .await
    .expect("cursor")
    .expect("projection must have advanced cursor");
  assert!(!cursor.run_id.is_empty());

  let hits = memory
    .search(&MemoryQuery {
      text: "咖啡",
      kinds: &[],
      session_scope: MemoryScope::All,
      limit: 10,
      min_score: 0.0,
    })
    .await
    .expect("search");
  assert_eq!(hits.len(), 1);
  assert_eq!(hits[0].record.content, "我喜欢咖啡");
  assert_eq!(hits[0].record.source_run_id, cursor.run_id);
}

/// memory 未装配时回合落盘照常，且不会触发投影。
#[tokio::test]
async fn memory_disabled_does_not_project() {
  let dir = test_dir("memory_disabled_does_not_project");
  let config = HarnessConfig::new(dir.clone());
  let store = Arc::new(JsonlSessionStore::new(config.sessions_dir()));
  let (harness, _) = build_harness(store, vec![stop_step("ok")]);
  harness.prompt("s1", "我喜欢咖啡").await.expect("prompt");

  let memory = FileMemoryStore::new(dir.join("memory")).expect("memory store");
  assert!(memory.last_projected("s1").await.expect("cursor").is_none());
}

// ============ 会话快照 / 回滚与分支摘要 ============

use ra_harness::Compactor;
use ra_provider::context::Context;

/// 构造合规的结构化摘要 JSON 文本（分支摘要 mock 输出）。
fn branch_summary_json(goal: &str) -> String {
  serde_json::json!({
    "goal": goal,
    "constraints": [],
    "progress": {"done": [], "in_progress": [], "blocked": []},
    "key_decisions": [],
    "next_steps": [],
    "critical_context": []
  })
  .to_string()
}

/// 动态分支摘要步骤：捕获摘要输入的消息条数并返回合规 JSON。
fn branch_summary_step(capture: Arc<std::sync::Mutex<Vec<usize>>>) -> MockStep {
  MockStep::Complete(Arc::new(move |ctx: &Context| {
    capture
      .lock()
      .expect("capture lock")
      .push(ctx.message.len());
    let mut msg = AssistantMessage::empty("mock", "mock-model", 0);
    msg.content = vec![Content::Text(TextContent {
      content: branch_summary_json("abandoned branch"),
      signature: None,
    })];
    msg.stop_reason = StopReason::Stop;
    (StopReason::Stop, msg)
  }))
}

/// 带分支摘要压缩器的 Harness（摘要走独立 mock 网关，主回合步骤另配）。
fn build_harness_with_branch_summary(
  store: Arc<JsonlSessionStore>,
  steps: Vec<MockStep>,
  summary_steps: Vec<MockStep>,
) -> Harness {
  let (harness, _provider) = build_harness(store.clone(), steps);
  let provider_id = ProviderId::parse("mock").expect("mock 提供方 ID 合法");
  let model = Model::new(
    provider_id,
    ModelId::parse("mock-model").expect("mock 模型 ID 合法"),
    "Mock Model",
    "http://localhost",
  )
  .with_context_window(8192)
  .with_max_tokens(1024);
  let compactor = Arc::new(Compactor::new(mock_gateway(summary_steps), model));
  harness.with_compactor(
    compactor,
    Some(ModelId::parse("mock-model").expect("mock 模型 ID 合法")),
  )
}

/// fork → 修改 → 回滚 → 重启后复现同一段会话（核心场景）。
///
/// 场景：u1 → a1（打快照 old-tip）→ 从 u1 分支 u2 → b1 → 回滚 old-tip。
/// 预期：分叉段（u2 + b1）被摘要，摘要消息挂到 a1 并成为活跃叶；
/// 重启回放 = u1 + a1 + 摘要消息；未装配压缩器时降级占位文本。
#[tokio::test]
async fn rollback_replays_same_view() {
  let dir = test_dir("rollback_replays_same_view");
  let config = HarnessConfig::new(dir.clone());
  let store = Arc::new(JsonlSessionStore::new(config.sessions_dir()));

  let (harness, _provider) = build_harness(
    store.clone(),
    vec![stop_step("first-answer"), stop_step("branch-answer")],
  );
  harness.prompt("s1", "u1").await.unwrap();
  let nodes = harness.session_nodes("s1").await.unwrap();
  let fork = nodes[0].id.clone();
  harness.session_snapshot("s1", "old-tip").await.unwrap();

  // 从 u1 分支：u2 + branch-answer
  harness
    .prompt_messages_from("s1", Some(&fork), vec![user_text_message("u2")])
    .await
    .unwrap();

  // 回滚到快照 old-tip（a1 节点）：分叉段 2 条
  let outcome = harness.rollback("s1", "old-tip").await.unwrap();
  assert_eq!(outcome.target_node_id, nodes[1].id);
  assert_eq!(outcome.via_snapshot_name.as_deref(), Some("old-tip"));
  assert_eq!(outcome.abandoned_messages, 2);
  // 未装配压缩器 → 占位文本降级，不阻断回滚
  let summary = outcome.summary_text.expect("分叉段非空必有摘要文本");
  assert!(
    summary.contains("2 messages were abandoned"),
    "占位文本应说明放弃条数：{summary}"
  );

  // 重启复现同一段会话（核心场景）：u1 + a1 + 摘要消息
  drop(harness);
  let (harness2, _p) = build_harness(store.clone(), Vec::new());
  let replayed = harness2.session_messages("s1").await.unwrap();
  assert_eq!(replayed.len(), 3, "回滚后视图 = 目标路径 + 摘要消息");
  assert_eq!(user_text(&replayed[0]), Some("u1"));
  assert!(
    serde_json::to_string(&replayed[1])
      .unwrap()
      .contains("first-answer"),
    "目标路径完整保留"
  );
  let summary_text = serde_json::to_string(&replayed[2]).unwrap();
  assert!(
    summary_text.contains("<branch-summary>")
      && summary_text.contains("System-generated branch summary"),
    "摘要消息应为系统生成标注包裹：{summary_text}"
  );
  assert!(
    summary_text.contains("Rolled back to old-tip"),
    "放弃原因占位应回显目标名"
  );
}

/// 旧分支保留不删除（验收）：回滚后旧叶仍可读，叶数含旧分支与新摘要叶。
#[tokio::test]
async fn old_branch_preserved() {
  let dir = test_dir("old_branch_preserved");
  let config = HarnessConfig::new(dir.clone());
  let store = Arc::new(JsonlSessionStore::new(config.sessions_dir()));

  let (harness, _provider) = build_harness(
    store.clone(),
    vec![stop_step("first-answer"), stop_step("branch-answer")],
  );
  harness.prompt("s1", "u1").await.unwrap();
  let nodes = harness.session_nodes("s1").await.unwrap();
  let old_leaf = nodes[1].id.clone();
  let fork = nodes[0].id.clone();
  harness
    .prompt_messages_from("s1", Some(&fork), vec![user_text_message("u2")])
    .await
    .unwrap();
  harness.rollback("s1", &old_leaf).await.unwrap();

  // 叶集合：分支叶 + 摘要叶（旧节点 a1 挂上摘要后不再是叶，但记录
  // 原样保留，仍可按节点回溯）
  let leaves = harness.session_leaves("s1").await.unwrap();
  assert_eq!(leaves.len(), 2, "分支叶、摘要叶各一");
  let old_path = harness.session_messages_at("s1", &old_leaf).await.unwrap();
  assert_eq!(old_path.len(), 2);
  assert!(
    serde_json::to_string(&old_path[1])
      .unwrap()
      .contains("first-answer"),
    "旧分支内容原样保留"
  );
}

/// 分支摘要只取分叉点之后的部分：mock 摘要模型收到的输入恰为分叉段。
#[tokio::test]
async fn branch_summary_covers_divergence_only() {
  let dir = test_dir("branch_summary_covers_divergence_only");
  let config = HarnessConfig::new(dir.clone());
  let store = Arc::new(JsonlSessionStore::new(config.sessions_dir()));
  let capture = Arc::new(std::sync::Mutex::new(Vec::new()));

  let harness = build_harness_with_branch_summary(
    store.clone(),
    vec![stop_step("first-answer"), stop_step("branch-answer")],
    vec![branch_summary_step(capture.clone())],
  );
  harness.prompt("s1", "u1").await.unwrap();
  let nodes = harness.session_nodes("s1").await.unwrap();
  let fork = nodes[0].id.clone();
  harness
    .prompt_messages_from("s1", Some(&fork), vec![user_text_message("u2")])
    .await
    .unwrap();
  let outcome = harness.rollback("s1", &nodes[1].id).await.unwrap();
  assert_eq!(outcome.abandoned_messages, 2);

  // 摘要输入 = u2 + branch-answer 两条（不含 LCA 之前的共享历史）
  let captured = capture.lock().expect("capture lock");
  assert_eq!(captured.as_slice(), &[2], "摘要输入应只含 LCA 之后的消息");
}

/// no-op 短路：回滚到当前叶或其祖先延伸（LCA == 目标）→ 只切叶，
/// 无摘要消息落盘。
#[tokio::test]
async fn rollback_noop_skips_summary() {
  let dir = test_dir("rollback_noop_skips_summary");
  let config = HarnessConfig::new(dir.clone());
  let store = Arc::new(JsonlSessionStore::new(config.sessions_dir()));

  let (harness, _provider) =
    build_harness(store.clone(), vec![stop_step("first-answer")]);
  harness.prompt("s1", "u1").await.unwrap();
  let nodes = harness.session_nodes("s1").await.unwrap();
  let file = JsonlSessionStore::new(config.sessions_dir())
    .session_file_path("s1")
    .unwrap();
  let before = std::fs::read_to_string(&file).unwrap();

  // 回滚到祖先（u1 节点）：当前叶是其延伸，无被放弃的分支
  let outcome = harness.rollback("s1", &nodes[0].id).await.unwrap();
  assert_eq!(outcome.abandoned_messages, 0);
  assert!(outcome.summary_text.is_none());

  // 回滚到当前叶：同 no-op
  let outcome = harness.rollback("s1", &nodes[1].id).await.unwrap();
  assert_eq!(outcome.abandoned_messages, 0);
  assert!(outcome.summary_text.is_none());

  // 磁盘零新增消息记录；内存视图回到最后一次回滚目标（当前叶 u1 + a1）
  let after = std::fs::read_to_string(&file).unwrap();
  assert_eq!(before, after, "no-op 不落盘任何消息");
  let view = harness.session_messages("s1").await.unwrap();
  assert_eq!(view.len(), 2);
  assert_eq!(user_text(&view[0]), Some("u1"));
  assert!(
    serde_json::to_string(&view[1])
      .unwrap()
      .contains("first-answer"),
    "第二次 no-op 回到当前叶，视图为其完整路径"
  );
}

/// 重名快照：回滚到时间序（文件序）最新者，输出含重复提示。
#[tokio::test]
async fn rollback_duplicate_name_resolves_latest() {
  let dir = test_dir("rollback_duplicate_name_resolves_latest");
  let config = HarnessConfig::new(dir.clone());
  let store = Arc::new(JsonlSessionStore::new(config.sessions_dir()));

  let (harness, _provider) =
    build_harness(store.clone(), vec![stop_step("a1"), stop_step("a2")]);
  harness.prompt("s1", "u1").await.unwrap();
  let nodes = harness.session_nodes("s1").await.unwrap();
  // 手工在中间节点打同名快照（Harness 只支持给当前叶打标）
  store
    .append_snapshot("s1", "checkpoint", &nodes[1].id)
    .await
    .unwrap();
  harness.prompt("s1", "u2").await.unwrap();
  harness.session_snapshot("s1", "checkpoint").await.unwrap();

  let outcome = harness.rollback("s1", "checkpoint").await.unwrap();
  assert_eq!(outcome.duplicate_names, 2);
  assert_eq!(
    outcome.target_node_id,
    harness
      .session_nodes("s1")
      .await
      .unwrap()
      .last()
      .unwrap()
      .id,
    "重名应解析到时间序最新"
  );
}

/// 解析优先级：参数与某 node-id 和某快照名同时匹配 → 按 node-id 回滚。
#[tokio::test]
async fn rollback_by_node_id_takes_precedence() {
  let dir = test_dir("rollback_by_node_id_takes_precedence");
  let config = HarnessConfig::new(dir.clone());
  let store = Arc::new(JsonlSessionStore::new(config.sessions_dir()));

  let (harness, _provider) =
    build_harness(store.clone(), vec![stop_step("a1"), stop_step("a2")]);
  harness.prompt("s1", "u1").await.unwrap();
  let nodes = harness.session_nodes("s1").await.unwrap();
  // 快照名叫 nodes[1].id，但指向当前叶（nodes[2] 之后的 a2 节点）
  harness.session_snapshot("s1", &nodes[1].id).await.unwrap();

  let outcome = harness.rollback("s1", &nodes[1].id).await.unwrap();
  assert_eq!(
    outcome.target_node_id, nodes[1].id,
    "node-id 优先于同名快照"
  );
  assert!(
    outcome.via_snapshot_name.is_none(),
    "node-id 直达不应标 via_snapshot_name"
  );
}

/// 运行中回滚被拒：run_lock 探测兜底 → `agent.session_busy`。
#[tokio::test]
async fn rollback_rejected_while_running() {
  use ra_agent::error::SESSION_BUSY;

  let dir = test_dir("rollback_rejected_while_running");
  let config = HarnessConfig::new(dir.clone());
  let store = Arc::new(JsonlSessionStore::new(config.sessions_dir()));
  let (harness, provider) = build_harness(store.clone(), vec![stop_step("a1")]);
  harness.prompt("s1", "u1").await.unwrap();

  // 手工持锁模拟运行中（与主循环的 reentry 门禁同一把锁）
  let session = provider.get_or_create("s1").await.unwrap();
  let guard = session.run_lock.try_lock().expect("初始应可锁定");
  let err = harness.rollback("s1", "anything").await.unwrap_err();
  assert_eq!(err.code(), SESSION_BUSY);
  drop(guard);
}

/// 摘要消息成为新活跃叶：新消息追加在摘要之后，摘要的 parent 是目标节点
/// （冷启动回溯正确性）。
#[tokio::test]
async fn summary_message_becomes_active_leaf() {
  let dir = test_dir("summary_message_becomes_active_leaf");
  let config = HarnessConfig::new(dir.clone());
  let store = Arc::new(JsonlSessionStore::new(config.sessions_dir()));

  let (harness, _provider) = build_harness(
    store.clone(),
    vec![
      stop_step("first-answer"),
      stop_step("branch-answer"),
      stop_step("after-rollback"),
    ],
  );
  harness.prompt("s1", "u1").await.unwrap();
  let nodes = harness.session_nodes("s1").await.unwrap();
  let old_leaf = nodes[1].id.clone();
  let fork = nodes[0].id.clone();
  harness
    .prompt_messages_from("s1", Some(&fork), vec![user_text_message("u2")])
    .await
    .unwrap();
  harness.rollback("s1", &old_leaf).await.unwrap();

  // 摘要消息：唯一落盘点，parent = 目标节点 a1
  let nodes = harness.session_nodes("s1").await.unwrap();
  let summary_node = nodes
    .iter()
    .find(|node| {
      serde_json::to_string(&node.message)
        .unwrap()
        .contains("<branch-summary>")
    })
    .expect("摘要消息节点应存在");
  assert_eq!(
    summary_node.parent_id.as_deref(),
    Some(old_leaf.as_str()),
    "摘要消息的 parent 应是回滚目标节点"
  );

  // 回滚后新回合：线性尾部追加（文件序紧跟摘要消息），不落在旧分支上
  harness.prompt("s1", "u3").await.unwrap();
  let nodes = harness.session_nodes("s1").await.unwrap();
  let summary_index = nodes
    .iter()
    .position(|node| node.id == summary_node.id)
    .expect("摘要节点仍在");
  let next = &nodes[summary_index + 1];
  assert_eq!(
    user_text(&next.message),
    Some("u3"),
    "新 user 消息应紧跟摘要消息（活跃叶衔接）"
  );
  let view = harness.session_messages("s1").await.unwrap();
  assert_eq!(view.len(), 5, "u1 + a1 + 摘要 + u3 + after-rollback");
  assert_eq!(user_text(&view[3]), Some("u3"));
  assert!(
    serde_json::to_string(&view[4])
      .unwrap()
      .contains("after-rollback"),
    "回合助手回复落在新视图上"
  );
}

/// 子代理会话：预算共享、meta 落盘与按 kind 过滤。
///
/// 场景：父会话建账本 → `get_or_create_with_usage` 派生子会话 →
/// 子会话共享父账本实例、首行 meta 写 `kind=subagent` / `parent_session_key`
/// → 冷启动回放恢复 kind → `list_sessions` 只返回用户会话（自定义含
/// `/sub/` 的用户键不被隐藏，按 kind 过滤而非子串匹配）。
#[tokio::test]
async fn subagent_session_shares_budget_and_filters_by_kind() {
  let dir = test_dir("subagent_session_shares_budget_and_filters_by_kind");
  let store = Arc::new(JsonlSessionStore::new(dir));
  let provider = Arc::new(PersistentSessionProvider::new(Arc::clone(&store)));

  // 父会话（用户）与一个用户自定义含 /sub/ 的键：物化即写首行 meta
  // （created_at 为会话创建时刻），磁盘文件因此存在
  let parent = provider.get_or_create("parent").await.unwrap();
  let custom = provider.get_or_create("user/sub/note").await.unwrap();
  assert_eq!(custom.kind(), SessionKind::User);

  // 派生子会话：注入父账本
  let usage = parent.usage();
  let child = provider
    .get_or_create_with_usage(
      "parent/sub/run_1/call_1",
      Arc::clone(&usage),
      SessionKind::Subagent,
      Some("parent".to_string()),
    )
    .await
    .unwrap();

  // 预算共享与内存标记
  assert!(Arc::ptr_eq(&child.usage(), &usage), "子会话应共享父账本");
  assert_eq!(child.kind(), SessionKind::Subagent);
  assert_eq!(child.parent_session_key().as_deref(), Some("parent"));

  // meta 落盘（子会话尚未 append，ensure_meta 已写首行）
  let meta = store
    .session_meta("parent/sub/run_1/call_1")
    .await
    .unwrap()
    .expect("ensure_meta 应已写首行");
  assert_eq!(meta.kind, SessionKind::Subagent);
  assert_eq!(meta.parent_session_key.as_deref(), Some("parent"));
  assert_eq!(meta.key, "parent/sub/run_1/call_1");

  // 冷启动回放恢复 kind（新 provider，内存为空）
  drop(child);
  drop(parent);
  drop(custom);
  let provider2 = PersistentSessionProvider::new(Arc::clone(&store));
  let replayed = provider2
    .get_or_create("parent/sub/run_1/call_1")
    .await
    .unwrap();
  assert_eq!(replayed.kind(), SessionKind::Subagent);
  assert_eq!(replayed.parent_session_key().as_deref(), Some("parent"));

  // list_sessions 只返回用户会话：子会话被隐藏、自定义 /sub/ 键保留
  let (harness, _p) = build_harness(Arc::clone(&store), Vec::new());
  let mut keys = harness.list_sessions().await;
  keys.sort();
  assert_eq!(
    keys,
    vec!["parent".to_string(), "user/sub/note".to_string()],
    "子会话不出现在用户会话列表，自定义 /sub/ 键保留"
  );
}

/// `prompt_messages_with_attribution`：调用方归因进落盘记录。
///
/// 场景：子会话已物化（get_or_create_with_usage 先建会话与 subagent
/// meta）→ 带 attribution 跑回合 → 落盘记录携带调用方 run_id，子会话
/// meta 的 kind 不被覆盖成 User。
#[tokio::test]
async fn prompt_with_attribution_persists_under_caller_run_id() {
  let dir = test_dir("prompt_with_attribution_persists_under_caller_run_id");
  let store = Arc::new(JsonlSessionStore::new(dir));
  let (harness, provider) =
    build_harness(store.clone(), vec![stop_step("sub reply")]);

  // 先物化子会话与 subagent meta（runner 前置条件）
  let usage = Arc::new(ra_agent::usage::UsageLedger::new());
  provider
    .get_or_create_with_usage(
      "p/sub/run_1/call_1",
      usage,
      SessionKind::Subagent,
      Some("p".to_string()),
    )
    .await
    .unwrap();

  // 带归因跑子回合
  let mut attribution = RunAttribution::new();
  attribution.session_key = Some("p/sub/run_1/call_1".to_string());
  let messages = harness
    .prompt_messages_with_attribution(
      "p/sub/run_1/call_1",
      vec![user_text_message("task")],
      attribution,
    )
    .await
    .unwrap();
  assert_eq!(messages.len(), 2, "task + 助手回复");

  // subagent meta 未被落盘路径覆盖成 User
  let meta = store
    .session_meta("p/sub/run_1/call_1")
    .await
    .unwrap()
    .expect("meta 应存在");
  assert_eq!(meta.kind, SessionKind::Subagent);

  // 回放无重复
  drop(harness);
  let provider2 = PersistentSessionProvider::new(store);
  let replayed = provider2
    .get_or_create("p/sub/run_1/call_1")
    .await
    .unwrap()
    .snapshot();
  assert_eq!(replayed.len(), 2, "回放应还原 2 条消息，无重复");
}

/// 只读读取：内存命中取快照、磁盘未命中仅回放、缺失 key 不写 meta。
#[tokio::test]
async fn read_session_messages_is_strictly_read_only() {
  fn jsonl_files(dir: &std::path::Path) -> usize {
    fn walk(dir: &std::path::Path) -> usize {
      std::fs::read_dir(dir)
        .map(|entries| {
          entries
            .filter_map(Result::ok)
            .map(|e| {
              let path = e.path();
              if path.is_dir() {
                walk(&path)
              } else if path.extension().is_some_and(|ext| ext == "jsonl") {
                1
              } else {
                0
              }
            })
            .sum()
        })
        .unwrap_or(0)
    }
    walk(dir)
  }

  let dir = test_dir("read_session_messages_is_strictly_read_only");
  let store = Arc::new(JsonlSessionStore::new(dir.clone()));
  let key = "parent/sub/run_1/c1";
  store
    .append(key, "run_1", &[user_text_message("子任务输入")])
    .await
    .unwrap();
  assert_eq!(jsonl_files(&dir), 1);

  let (harness, provider) = build_harness(store.clone(), vec![]);
  // 磁盘回放：不物化内存会话，不新增文件
  let disk = harness.read_session_messages(key).await.unwrap();
  assert_eq!(disk.len(), 1);
  assert!(provider.get(key).await.is_none());
  assert_eq!(jsonl_files(&dir), 1);

  // 内存命中：先经 session_messages 物化，再只读读取取同一快照
  let in_mem = harness.session_messages(key).await.unwrap();
  assert_eq!(in_mem.len(), 1);
  assert_eq!(
    harness.read_session_messages(key).await.unwrap().len(),
    in_mem.len()
  );
  assert_eq!(jsonl_files(&dir), 1);

  // 不存在的 key：返回错误且不创建空会话文件
  assert!(harness.read_session_messages("missing/key").await.is_err());
  assert_eq!(jsonl_files(&dir), 1);
  assert!(provider.get("missing/key").await.is_none());
}
