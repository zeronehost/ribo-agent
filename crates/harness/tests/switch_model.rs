//! ra-harness 集成测试：会话内运行时切模型（第 17 项）。
//!
//! 覆盖 50 号设计的测试计划：切换下回合生效、未知模型拒绝、
//! 运行中拒绝、override 内存态语义（重启回落）、标签临时语义、
//! fallback 后落盘助手消息带实际执行模型。

use std::{collections::HashSet, sync::Arc};

use ra_agent::{
  agent::BaseAgent,
  error::{MODEL_NOT_FOUND, SESSION_BUSY},
  traits::{PassthroughContextProvider, SessionProvider, ToolProvider},
  types::LoopDeps,
};
use ra_core::{
  error::RiboResult,
  message::{
    AssistantMessage, Content, Message, StopReason, TextContent, ToolSchema,
  },
};
use ra_harness::{
  Harness, JsonlSessionStore, PersistentSessionProvider, test_util::test_dir,
};
use ra_provider::{
  adapters::mock::{MockProvider, MockStep},
  error::{SERVER_ERROR, pre_stream},
  gateway::{Gateway, GatewayConfig, RouteMap},
  ids::{ModelId, ModelRef, ProviderId},
  model::Model,
};
use ra_tools::{
  context::ToolContext,
  types::{ToolExecutionMode, ToolExecutionResult},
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
    unreachable!("NoTools::execute should not be called")
  }

  fn execution_mode(&self, _name: &str) -> ToolExecutionMode {
    ToolExecutionMode::Sequential
  }
}

/// 可达模型集快照：mock 提供方的两个模型。
fn reachable() -> HashSet<ModelRef> {
  ["mock-model", "mock-model-2"]
    .iter()
    .map(|m| {
      (
        ProviderId::parse("mock").expect("mock provider id 合法"),
        ModelId::parse(m).expect("mock model id 合法"),
      )
    })
    .collect()
}

/// 注册双模型 mock 提供方的网关（可选注入降级路由）。
///
/// 重试固定为 0 次：`MockStep::Fail` 后立即进入降级链解析，
/// 避免「重试消费同一候选的后续 step」与降级语义混淆。
fn gateway_with(steps: Vec<MockStep>, routes: RouteMap) -> Arc<Gateway> {
  let provider_id = ProviderId::parse("mock").expect("mock 提供方 ID 合法");
  let models: Vec<Model> = ["mock-model", "mock-model-2"]
    .iter()
    .map(|id| {
      Model::new(
        provider_id.clone(),
        ModelId::parse(id).expect("mock 模型 ID 合法"),
        "Mock Model",
        "http://localhost",
      )
      .with_context_window(8192)
      .with_max_tokens(1024)
    })
    .collect();
  let mock = Arc::new(MockProvider::new(provider_id, models, steps));
  let config = GatewayConfig {
    retry: ra_provider::retry::RetryPolicy {
      initial_backoff: std::time::Duration::ZERO,
      max_retries: 0,
      jitter_ratio: 0.0,
      ..ra_provider::retry::RetryPolicy::default()
    },
    ..GatewayConfig::default()
  };
  let mut gateway = Gateway::new(config);
  gateway.register(mock).expect("mock 提供方注册成功");
  Arc::new(gateway.with_routes(routes))
}

/// 组装带可达模型集的 Harness（共享同一 store 目录）。
fn build_harness(
  store: Arc<JsonlSessionStore>,
  steps: Vec<MockStep>,
  routes: RouteMap,
) -> (Harness, Arc<PersistentSessionProvider>) {
  let provider = Arc::new(PersistentSessionProvider::new(store.clone()));
  let deps = LoopDeps {
    gateway: gateway_with(steps, routes),
    model: ModelId::parse("mock-model").expect("mock 模型 ID 合法"),
    tools: Arc::new(NoTools),
    context_provider: Arc::new(PassthroughContextProvider::default()),
  };
  let agent = BaseAgent::new(deps, provider.clone());
  let harness = Harness::new(agent, provider.clone(), store)
    .with_reachable_models(reachable());
  (harness, provider)
}

/// 完成步骤：固定返回 Stop + 指定文本（model 归属由适配器改写为
/// 实际请求模型，这正是 fallback 归因断言的依据）。
fn complete_step(text: &str) -> MockStep {
  let message = AssistantMessage::empty("mock", "placeholder", 0);
  let mut message = message;
  message.content = vec![Content::Text(TextContent {
    content: text.to_string(),
    signature: None,
  })];
  message.stop_reason = StopReason::Stop;
  MockStep::Complete(Arc::new(move |_ctx| (StopReason::Stop, message.clone())))
}

/// 取转录中最后一条助手消息的 `(model, 正文)`。
fn last_assistant(messages: &[Message]) -> (String, String) {
  let Message::Assistant(assistant) = messages
    .iter()
    .rev()
    .find(|m| matches!(m, Message::Assistant(_)))
    .expect("转录中应有助手消息")
  else {
    unreachable!("已判定为助手消息")
  };
  let text = assistant
    .content
    .iter()
    .find_map(|block| match block {
      Content::Text(text) => Some(text.content.clone()),
      _ => None,
    })
    .unwrap_or_default();
  (assistant.model.clone(), text)
}

// 场景：会话内切模型后下一回合生效，历史保留。
// 预期：首次回合走默认 mock-model；切换落 <model-switched> 标签；
// 第二次回合助手消息 model 为 mock-model-2，先前消息全部保留。
#[tokio::test]
async fn switch_model_takes_effect_next_turn() {
  let store = Arc::new(JsonlSessionStore::new(
    test_dir("switch_effect").join("sessions"),
  ));
  let steps = vec![complete_step("first"), complete_step("second")];
  let (harness, _provider) = build_harness(store, steps, RouteMap::default());

  harness.prompt("s1", "hello").await.expect("首次回合成功");
  let (model, _) =
    last_assistant(&harness.session_messages("s1").await.unwrap());
  assert_eq!(model, "mock-model", "首回合应走装配默认模型");

  let display = harness
    .set_session_model("s1", "mock", "mock-model-2")
    .await
    .expect("切换应成功");
  assert_eq!(display, "mock/mock-model-2");

  harness.prompt("s1", "again").await.expect("切换后回合成功");
  let messages = harness.session_messages("s1").await.unwrap();
  let (model, text) = last_assistant(&messages);
  assert_eq!(model, "mock-model-2", "切换后新消息应走新模型");
  assert_eq!(text, "second");

  // 历史保留：首回合输入、首回合助手回复、切换标签均在转录中
  let first = &messages[0];
  assert!(matches!(first, Message::User(_)));
  let (_, first_text) = last_assistant(&messages[..2]);
  assert_eq!(first_text, "first");
  assert!(
    messages.iter().any(|m| match m {
      Message::User(user) => matches!(
        &user.content,
        ra_core::message::UserContent::Text(t)
          if t.contains("<model-switched>")
      ),
      _ => false,
    }),
    "转录中应有 <model-switched> 标签消息"
  );
}

// 场景：切换到可达模型集之外的双元组。
// 预期：返回 agent.model_not_found，override 不生效。
#[tokio::test]
async fn switch_to_unknown_model_rejected() {
  let store = Arc::new(JsonlSessionStore::new(
    test_dir("switch_unknown").join("sessions"),
  ));
  let (harness, _provider) =
    build_harness(store, Vec::new(), RouteMap::default());

  let err = harness
    .set_session_model("s1", "mock", "ghost-model")
    .await
    .expect_err("未知模型应被拒绝");
  assert_eq!(err.code(), MODEL_NOT_FOUND);
  assert!(harness.session_model_override("s1").await.is_none());
}

// 场景：运行中切换被拒（session_busy 同款语义）。
// 预期：返回 agent.session_busy；运行结束后可正常切换。
#[tokio::test]
async fn switch_rejected_while_running() {
  let store = Arc::new(JsonlSessionStore::new(
    test_dir("switch_running").join("sessions"),
  ));
  let (harness, provider) =
    build_harness(store, Vec::new(), RouteMap::default());
  let session = provider.get_or_create("s1").await.expect("预建会话");
  session
    .running
    .store(true, std::sync::atomic::Ordering::Release);

  let err = harness
    .set_session_model("s1", "mock", "mock-model-2")
    .await
    .expect_err("运行中切换应被拒绝");
  assert_eq!(err.code(), SESSION_BUSY);

  session
    .running
    .store(false, std::sync::atomic::Ordering::Release);
  harness
    .set_session_model("s1", "mock", "mock-model-2")
    .await
    .expect("运行结束后切换应成功");
}

// 场景：override 是内存态——跨回合保留、重启（新 Harness 实例）回落。
// 预期：同一 harness 跨回合 override 仍在；同 store 重建 harness 后
// override 消失（新会话实例无 override），转录中的标签保留。
#[tokio::test]
async fn switch_persists_across_turns_not_restarts() {
  let store = Arc::new(JsonlSessionStore::new(
    test_dir("switch_memory").join("sessions"),
  ));
  let (harness, _provider) = build_harness(
    store.clone(),
    vec![complete_step("after switch")],
    RouteMap::default(),
  );
  harness
    .set_session_model("s1", "mock", "mock-model-2")
    .await
    .expect("切换应成功");
  harness.prompt("s1", "hi").await.expect("回合成功");

  // 同一实例：override 跨回合保留
  let override_now = harness.session_model_override("s1").await;
  assert_eq!(
    override_now.map(|(p, m)| format!("{p}/{m}")),
    Some("mock/mock-model-2".to_string()),
    "同一进程内 override 应跨回合保留"
  );

  // 「重启」：同 store 重建 Harness（新 provider → 新内存会话）
  let (_restarted, restarted_provider) =
    build_harness(store, Vec::new(), RouteMap::default());
  let restarted_session = restarted_provider
    .get_or_create("s1")
    .await
    .expect("重启后物化会话");
  assert!(
    restarted_session.model_override().is_none(),
    "重启后 override 应失效回落默认"
  );
  // 转录（含标签）持久化保留
  let messages = harness.session_messages("s1").await.unwrap();
  assert!(
    messages.iter().any(|m| match m {
      Message::User(user) => matches!(
        &user.content,
        ra_core::message::UserContent::Text(t)
          if t.contains("<model-switched>")
      ),
      _ => false,
    }),
    "重启后转录中的切换标签应保留"
  );
}

// 场景：标签消息自带临时语义说明。
// 预期：<model-switched> 标签含「临时切换」与「重启回落默认」文本，
// 并声明非用户新指令（与分支摘要同口径）。
#[tokio::test]
async fn switch_label_documents_temporary_semantics() {
  let store = Arc::new(JsonlSessionStore::new(
    test_dir("switch_label").join("sessions"),
  ));
  let (harness, _provider) =
    build_harness(store, Vec::new(), RouteMap::default());

  harness
    .set_session_model("s1", "mock", "mock-model-2")
    .await
    .expect("切换应成功");

  let messages = harness.session_messages("s1").await.unwrap();
  let label = messages
    .iter()
    .find_map(|m| match m {
      Message::User(user) => match &user.content {
        ra_core::message::UserContent::Text(t)
          if t.contains("<model-switched>") =>
        {
          Some(t.clone())
        }
        _ => None,
      },
      _ => None,
    })
    .expect("转录中应有切换标签");
  assert!(
    label.contains("mock/mock-model-2"),
    "标签应指明切换目标: {label}"
  );
  assert!(
    label.contains("temporarily switched"),
    "标签应说明临时语义: {label}"
  );
  assert!(
    label.contains("reverts to the configured default model on restart"),
    "标签应说明重启回落默认: {label}"
  );
  assert!(
    label.contains("not a new user instruction"),
    "标签应声明非用户新指令: {label}"
  );
}

// 场景：override 模型不可用走 fallback，落盘助手消息带实际执行模型。
// 预期：请求目标 mock-model 建流失败 → 降级到 mock-model-2 成功；
// 助手消息的 model 字段为实际执行的 mock-model-2（无占位缺口）。
#[tokio::test]
async fn fallback_records_actual_model() {
  let store = Arc::new(JsonlSessionStore::new(
    test_dir("switch_fallback").join("sessions"),
  ));
  let mut routes = RouteMap::default();
  routes.insert_same_provider(
    ModelId::parse("mock-model").expect("合法模型 ID"),
    vec![ModelId::parse("mock-model-2").expect("合法模型 ID")],
  );
  let steps = vec![
    MockStep::Fail(pre_stream(SERVER_ERROR, "boom")),
    complete_step("via fallback"),
  ];
  let (harness, _provider) = build_harness(store, steps, routes);

  // 切到主候选（合法双元组），随后主候选建流失败触发降级
  harness
    .set_session_model("s1", "mock", "mock-model")
    .await
    .expect("切换应成功");
  harness
    .prompt("s1", "hi")
    .await
    .expect("fallback 回合应成功");

  let messages = harness.session_messages("s1").await.unwrap();
  let (model, text) = last_assistant(&messages);
  assert_eq!(text, "via fallback");
  assert_eq!(
    model, "mock-model-2",
    "落盘助手消息必须携带实际执行模型（fallback 归因数据源）"
  );
}
