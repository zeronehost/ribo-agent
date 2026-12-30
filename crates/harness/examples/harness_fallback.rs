//! 真实 provider + 配置驱动 + 跨提供方降级的会话容器示例。
//!
//! 在 [`harness_session`](crate) 的基础上叠加 provider 层真实能力：
//!
//! 1. **配置驱动**：provider 列表与降级路由从 TOML 文件读取
//!    （`harness_fallback.toml`；缺失/不完整时自动回退离线桩，
//!    详见 `harness_fallback_example.toml` 模板）。
//! 2. **真实适配器**：`openai-chat` / `openai-responses` / `anthropic`
//!    三类适配器按配置动态构造并注册网关，不使用 MockProvider。
//! 3. **跨提供方降级**：`[routing.cross_provider]` 声明降级链，
//!    主链建流失败（限流/配额/鉴权）时网关沿链切换候选。
//! 4. **会话容器全套**：[`Harness`] 组合技能加载、系统提示组装、
//!    上下文装配（[`HarnessContext`]）与 JSONL 持久化；
//!    一轮对话后模拟重启，回放转录无重复。
//!
//! 运行（产物固定落 `<workspace>/tmp/harness_fallback/`）：
//!
//! ```text
//! cargo run -p ra-harness --example harness_fallback
//! ```
//!
//! 离线模式的桩只接受一次连接，因此两种模式都只演示**一轮**对话 +
//! 重启回放；多轮对话见 [`harness_session`]。

use std::{collections::HashSet, path::Path, sync::Arc, time::Duration};

use ra_agent::{
  adapter::ToolManagerAdapter, agent::BaseAgent, types::LoopDeps,
};
use ra_core::{error::RiboResult, message::Message};
use ra_harness::{
  CompactionConfig, Compactor, ContextConfig, Harness, HarnessContext,
  JsonlSessionStore, PersistentSessionProvider, SkillsLoader,
  SystemPromptBuilder,
};
use ra_provider::{
  adapters::{
    anthropic::AnthropicProvider, openai::completion::OpenAiCompatibleAdapter,
  },
  gateway::{Gateway, GatewayConfig, RouteMap},
  ids::{ModelId, ProviderId},
  model::Model,
  retry::RetryPolicy,
};
use ra_tools::manager::ToolManager;
use serde::Deserialize;
use tokio::{
  io::{AsyncReadExt, AsyncWriteExt},
  net::TcpListener,
};

#[path = "harness_fallback/config.rs"]
mod config;
pub(crate) use config::*;

#[path = "harness_fallback/offline_stubs.rs"]
mod offline_stubs;
pub(crate) use offline_stubs::*;

// 会话容器组装（两模式共用）

/// 写入两个演示技能（目录型 + 扁平型，覆盖 SkillsLoader 的两种布局）。
pub(crate) fn write_skill_files(skills_dir: &Path) {
  let terminal_dir = skills_dir.join("terminal");
  std::fs::create_dir_all(&terminal_dir).expect("create terminal dir");
  std::fs::write(
    terminal_dir.join("SKILL.md"),
    "---\n\
     name: terminal\n\
     description: Execute shell commands safely\n\
     ---\n\
     Prefer simple, single-command invocations.",
  )
  .expect("write terminal skill");
  std::fs::write(
    skills_dir.join("note.md"),
    "---\n\
     name: note\n\
     description: Take structured notes during the session\n\
     ---\n\
     Always log key decisions in a structured format.",
  )
  .expect("write note skill");
}

/// 组装完整会话容器并执行一轮对话 + 模拟重启回放。
///
/// 与 [`harness_session`] 的差异：上下文装配用
/// [`HarnessContext`]（技能清单 + 系统提示 + 压缩接入）而非直通实现，
/// 展示 harness 在真实 provider 场景下的完整能力。
pub(crate) async fn run_session(
  gateway: Arc<Gateway>,
  model: Model,
  data_dir: &Path,
) -> RiboResult<()> {
  // 技能加载
  let skills_dir = data_dir
    .parent()
    .expect("data_dir has parent")
    .join("skills");
  write_skill_files(&skills_dir);
  let (skills, diagnostics) = SkillsLoader::new(vec![skills_dir]).load();
  tracing::info!(
    skills = skills.len(),
    diagnostics = diagnostics.len(),
    "skills loaded"
  );
  assert_eq!(skills.len(), 2, "terminal + note");

  // Harness 装配（HarnessContext + 持久化）
  let builder = SystemPromptBuilder::new()
    .with_template("You are a helpful assistant with fallback providers.");
  let context = HarnessContext::new(
    builder,
    Some(Arc::new(Compactor::new(gateway.clone(), model))),
    skills,
    ContextConfig {
      // v1 演示不触发压缩；需要演示时把 enabled 置 true 并配置
      // summarizer_model（走同一网关的降级链）。
      compaction: CompactionConfig::default(),
      include_environment: false,
    },
  );

  let store = Arc::new(JsonlSessionStore::new(data_dir.join("sessions")));
  let provider = Arc::new(PersistentSessionProvider::new(store.clone()));
  let deps = LoopDeps {
    gateway,
    model: mid("glm-4.5-flash"),
    tools: Arc::new(ToolManagerAdapter::new(Arc::new(ToolManager::new()))),
    context_provider: Arc::new(context),
  };
  let agent = BaseAgent::new(deps, provider.clone());
  let harness = Harness::new(agent, provider.clone(), store.clone());

  // 一轮对话（离线模式经降级链到兜底桩；真实模式直达）
  let new_messages = harness
    .prompt("demo", "用一句话介绍 Rust 的所有权。")
    .await?;
  println!("回合完成：新增 {} 条消息；", new_messages.len());
  let transcript = harness.session_messages("demo").await?;
  assert_eq!(transcript.len(), 2, "user + assistant");
  // 真实端点不可达时 agent 会把建流错误收敛为 Error 终端消息（Ok 返回），
  // 这里把终态打印出来，便于区分「降级成功」与「端点失败」。
  if let Message::Assistant(assistant) = &transcript[1] {
    println!(
      "助手终态：stop_reason={:?}，文本片段={:?}",
      assistant.stop_reason,
      assistant
        .content
        .iter()
        .filter_map(|c| match c {
          ra_core::message::Content::Text(t) => {
            Some(t.content.chars().take(40).collect::<String>())
          }
          _ => None,
        })
        .collect::<Vec<_>>()
    );
  }

  // 模拟重启，回放无重复
  drop(harness);
  drop(provider);
  drop(store);
  tracing::info!("--- simulating process restart ---");
  let store2 = Arc::new(JsonlSessionStore::new(data_dir.join("sessions")));
  let provider2 = Arc::new(PersistentSessionProvider::new(store2.clone()));
  let agent2 = BaseAgent::new(
    LoopDeps {
      // 重启后只做回放读取，不发起 LLM 调用。
      gateway: Arc::new(Gateway::new(GatewayConfig::default())),
      model: mid("glm-4.5-flash"),
      tools: Arc::new(ToolManagerAdapter::new(Arc::new(ToolManager::new()))),
      context_provider: Arc::new(HarnessContext::new(
        SystemPromptBuilder::new(),
        None,
        Vec::new(),
        ContextConfig::default(),
      )),
    },
    provider2.clone(),
  );
  let harness2 = Harness::new(agent2, provider2, store2);
  let replay = harness2.session_messages("demo").await?;
  assert_eq!(replay.len(), 2, "replay matches, no duplicates");
  assert!(
    matches!(&replay[0], Message::User(_))
      && matches!(&replay[1], Message::Assistant(_)),
    "replay order: user first, assistant last"
  );
  println!("重启回放完成：{} 条消息，无重复。", replay.len());
  Ok(())
}

/// 真实 API 模式：按配置注册适配器与路由后走同一会话容器流程。
async fn run_real(cfg: RealConfig, data_dir: &Path) -> RiboResult<()> {
  println!(
    "===== 真实 API 模式：已注册 {} 个 provider =====",
    cfg.providers.len()
  );
  let mut gateway = Gateway::new(base_config());
  for entry in &cfg.providers {
    let adapter = build_adapter(entry);
    gateway
      .register(adapter)
      .expect("配置文件里的 provider_id 应当通过注册校验");
    tracing::info!(
      provider = %entry.provider_id,
      adapter = %entry.adapter,
      "provider registered"
    );
  }
  let mut routes = RouteMap::default();
  let rules: Vec<ra_provider::gateway::FallbackRule> = cfg
    .routing
    .fallback
    .iter()
    .map(|r| ra_provider::gateway::FallbackRule {
      match_: ra_provider::gateway::FallbackMatch {
        provider: pid(&r.match_rule.provider),
        model: r.match_rule.model.as_ref().map(|m| mid(m)),
      },
      targets: r
        .targets
        .iter()
        .map(|t| match &t.model {
          Some(m) => ra_provider::gateway::FallbackTarget::Model {
            provider: pid(&t.provider),
            model: mid(m),
          },
          None => {
            ra_provider::gateway::FallbackTarget::Provider(pid(&t.provider))
          }
        })
        .collect(),
    })
    .collect();
  routes.insert_fallback_rules(rules);
  tracing::info!("fallback rules registered");
  let gateway = Arc::new(gateway.with_routes(routes));

  // Compactor 的 context_window 估算基准：用 default 二元组指定的主模型。
  let default = cfg.routing.default.as_ref().expect("default 已校验");
  let primary = cfg
    .providers
    .iter()
    .find(|p| p.provider_id == default.provider)
    .expect("default provider 已校验");
  let primary_model = primary
    .models
    .iter()
    .find(|m| m.id == default.model)
    .expect("default model 已校验");
  let compactor_model = model(
    &primary.provider_id,
    &primary_model.id,
    &primary_model.id,
    primary.base_url.clone(),
  );
  run_session(gateway, compactor_model, data_dir).await?;
  Ok(())
}

/// 初始化 `tracing` 订阅者：示例默认输出 INFO 及以上级别的英文日志。
fn init_tracing() {
  let _ = tracing_subscriber::fmt()
    .with_timer(
      tracing_subscriber::fmt::time::OffsetTime::local_rfc_3339()
        .unwrap_or_else(|_| {
          tracing_subscriber::fmt::time::OffsetTime::new(
            time::UtcOffset::UTC,
            time::format_description::well_known::Rfc3339,
          )
        }),
    )
    .try_init();
}

#[tokio::main]
async fn main() -> RiboResult<()> {
  init_tracing();

  // 产物目录：workspace 的 tmp/harness_fallback/（与 test_util 的 tmp/ 约定一致，
  // 与运行 cargo run 时的 shell cwd 无关）。
  let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
    .ancestors()
    .nth(2)
    .expect("manifest has two ancestors")
    .join("tmp/harness_fallback");
  let _ = std::fs::remove_dir_all(&root);
  let data_dir = root.join("data");
  std::fs::create_dir_all(&data_dir).expect("create data dir");

  match load_config() {
    Some(cfg) => run_real(cfg, &data_dir).await?,
    None => run_offline(&data_dir).await?,
  }
  println!("EX-02 completed。产物目录：{}", root.display());
  Ok(())
}
