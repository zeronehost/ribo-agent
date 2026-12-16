//! ra-harness 入门示例：写一个技能文件，模型就能用到它。
//!
//! 这是本仓库的最短入门路径：零密钥、零网络、不需要 wasm 工具链，
//! 只需要一个 `SKILL.md`。演示三步：
//!
//! 1. [`SkillsLoader`] 加载静态样例 `examples/hello_skill/hello/SKILL.md`
//!    （与真实布局 `.ribo/skills/hello/SKILL.md` 同构）；
//! 2. [`SystemPromptBuilder`] 把技能描述注入系统提示（示例内断言）；
//! 3. [`Harness`] 跑一次对话，mock provider 按脚本返回一段回答。
//!
//! 运行（无需任何密钥，网络也不拨出）：
//!
//! ```bash,ignore
//! cargo run -p ra-harness --example hello_skill
//! ```
//!
//! 会话产物写在 workspace 的 `tmp/hello_skill/` 下（每次运行前清理），
//! 技能文件只读取，不做任何修改。

use std::{path::PathBuf, sync::Arc};

use ra_agent::{
  adapter::ToolManagerAdapter, agent::BaseAgent,
  traits::PassthroughContextProvider, types::LoopDeps,
};
use ra_core::message::{AssistantMessage, Content, StopReason, TextContent};
use ra_provider::{
  adapters::mock::{MockProvider, MockStep},
  context::Context,
  gateway::{Gateway, GatewayConfig},
  ids::{ModelId, ProviderId},
  model::Model,
};
use ra_tools::manager::ToolManager;

use ra_harness::{
  Harness, JsonlSessionStore, PersistentSessionProvider, SkillsLoader,
  SystemPromptBuilder,
};

#[tokio::main]
async fn main() -> ra_core::error::RiboResult<()> {
  // 静态技能样例：crates/harness/examples/hello_skill/hello/SKILL.md
  // 只读取，示例不往技能目录写任何东西。
  let skills_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
    .join("examples")
    .join("hello_skill");

  // 1. 加载技能
  let loader = SkillsLoader::new(vec![skills_root]);
  let (skills, diagnostics) = loader.load();
  for d in &diagnostics {
    println!("skill diagnostic: {} ({:?})", d.message, d.code);
  }
  assert!(
    diagnostics.is_empty(),
    "static sample skill must load cleanly"
  );
  let skill = skills
    .iter()
    .find(|s| s.name == "hello")
    .expect("static sample skill 'hello' must be present");
  println!("loaded skill: {} — {}", skill.name, skill.description);

  // 2. 组装系统提示：技能描述与正文会出现在提示词里
  let system_prompt = SystemPromptBuilder::new()
    .with_template("You are a helpful assistant.")
    .with_environment(true)
    .build(&skills, None);
  let prompt_text = system_prompt
    .iter()
    .filter_map(|c| match c {
      Content::Text(t) => Some(t.content.as_str()),
      _ => None,
    })
    .collect::<Vec<_>>()
    .join("\n");
  assert!(
    prompt_text.contains(&skill.description),
    "skill description must be injected into the system prompt"
  );
  println!("system prompt contains skill description ✓");

  // 3. 装配 Harness（mock provider，零密钥）并跑一次对话
  let provider_id = ProviderId::parse("mock").expect("valid provider id");
  let model_id = ModelId::parse("mock-model").expect("valid model id");
  let model = Model::new(
    provider_id.clone(),
    model_id.clone(),
    "Mock Model",
    "http://localhost",
  )
  .with_context_window(4096)
  .with_max_tokens(512);
  let reply = "Hello! I loaded the 'hello' skill from a single SKILL.md \
               file — that is how I know to greet you like this.";
  let steps = vec![MockStep::Complete(Arc::new(move |_ctx: &Context| {
    let msg = AssistantMessage {
      visibility: None,
      content: vec![Content::Text(TextContent {
        content: reply.to_string(),
        signature: None,
      })],
      ..AssistantMessage::empty("mock", "mock-model", 0)
    };
    (StopReason::Stop, msg)
  }))];
  let mock = Arc::new(MockProvider::new(provider_id, vec![model], steps));
  let mut gateway = Gateway::new(GatewayConfig::default());
  gateway
    .register(mock.clone())
    .expect("register mock provider");
  let gateway = Arc::new(gateway);

  // 会话产物目录：workspace tmp/hello_skill/（每次运行前清理）
  let data_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
    .ancestors()
    .nth(2)
    .expect("manifest has two ancestors")
    .join("tmp/hello_skill");
  let _ = std::fs::remove_dir_all(&data_dir);

  let store = Arc::new(JsonlSessionStore::new(data_dir.join("sessions")));
  let provider = Arc::new(PersistentSessionProvider::new(store.clone()));
  let deps = LoopDeps {
    gateway,
    model: model_id,
    tools: Arc::new(ToolManagerAdapter::new(Arc::new(ToolManager::new()))),
    context_provider: Arc::new(PassthroughContextProvider::new(system_prompt)),
  };
  let agent = BaseAgent::new(deps, provider.clone());
  let harness = Harness::new(agent, provider.clone(), store.clone());

  let messages = harness.prompt("demo", "Hello!").await?;
  println!("--- transcript ---");
  for message in &messages {
    match message {
      ra_core::message::Message::User(u) => match &u.content {
        ra_core::message::UserContent::Text(t) => {
          println!("user: {t}");
        }
        ra_core::message::UserContent::Blocks(_) => {
          println!("user: <blocks>");
        }
      },
      ra_core::message::Message::Assistant(a) => {
        for block in &a.content {
          if let Content::Text(t) = block {
            println!("assistant: {}", t.content);
          }
        }
      }
      ra_core::message::Message::ToolResult(_) => {
        println!("tool_result");
      }
    }
  }
  assert!(!messages.is_empty(), "prompt must produce messages");
  println!("hello_skill completed successfully");
  Ok(())
}
