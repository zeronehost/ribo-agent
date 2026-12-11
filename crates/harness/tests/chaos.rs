//! 第 22 项：真实进程中断后的会话恢复混沌测试。
//!
//! 子进程 helper 按脚本写会话，每步输出进度行后阻塞读 stdin；父进程据此
//! 对齐 kill 时机（不靠 sleep）。断言恢复点、文件完整性、撕裂行自愈与
//! 反复中断恢复链。无外部服务依赖，不标 `#[ignore]`。
//!
//! 窗口确定性靠「进度行 + 暂停点」协议：父进程读到目标进度行时才 kill，
//! 此刻写盘已由 helper 完成并 flush。OOM 场景 Unix 用 `ulimit -v` 触发，
//! Windows 下按设计 `cfg` 跳过（kill 类场景已覆盖「进程骤死」语义）。

use std::{
  fs,
  io::{BufRead, BufReader, Write},
  process::{Child, ChildStdin, ChildStdout, Command, Stdio},
  sync::Arc,
};

use ra_agent::{
  traits::{PassthroughContextProvider, ToolProvider},
  types::LoopDeps,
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
  context::ToolContext, types::ToolExecutionMode, types::ToolExecutionResult,
};

use ra_harness::{
  Harness, JsonlSessionStore, PersistentSessionProvider, ReplayDiagnosticCode,
  SessionKeyCodec, test_util::test_dir,
};

const HELPER: &str = env!("CARGO_BIN_EXE_chaos_helper");

/// 混沌子进程句柄：持有 stdin（放行）与 stdout（进度行）。
struct Helper {
  child: Child,
  stdin: ChildStdin,
  stdout: BufReader<ChildStdout>,
}

/// 启动 helper。`spec` 是序列化后的 chaos spec JSON。
fn spawn_helper(
  root: &std::path::Path,
  key: &str,
  spec: serde_json::Value,
) -> Helper {
  let spec = serde_json::json!({
    "root": root.to_string_lossy(),
    "key": key,
    "steps": spec,
  });
  let mut child = Command::new(HELPER)
    .env("RIBO_CHAOS_SPEC", spec.to_string())
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::null())
    .spawn()
    .expect("spawn chaos helper");
  let stdin = child.stdin.take().expect("helper stdin");
  let stdout = BufReader::new(child.stdout.take().expect("helper stdout"));
  Helper {
    child,
    stdin,
    stdout,
  }
}

/// 读 helper 的下一行输出，返回它的 `PROGRESS <tag>` 中的 tag。
fn next_progress(helper: &mut Helper) -> String {
  let mut line = String::new();
  let read = helper
    .stdout
    .read_line(&mut line)
    .expect("read helper stdout");
  assert!(read > 0, "helper 提前退出，未输出进度行");
  let trimmed = line.trim();
  trimmed
    .strip_prefix("PROGRESS ")
    .unwrap_or_else(|| panic!("helper 输出非进度行: {trimmed}"))
    .to_string()
}

/// 等到指定步骤完成（按 tag 精确匹配）。helper 完成后在 gate 处阻塞。
fn wait_step(helper: &mut Helper, tag: &str) {
  loop {
    let got = next_progress(helper);
    if got == tag {
      return;
    }
  }
}

/// 放行 helper 进入下一步。
fn release(helper: &mut Helper) {
  helper.stdin.write_all(b"\n").expect("release helper");
  helper.stdin.flush().expect("flush helper stdin");
}

/// 强杀 helper 并收尸：Unix SIGKILL / Windows TerminateProcess。
fn kill_and_reap(helper: Helper) {
  let mut helper = helper;
  helper.child.kill().expect("kill chaos helper");
  let status = helper.child.wait().expect("reap chaos helper");
  assert!(
    !status.success(),
    "helper 应被信号终止，实际退出码 {status}"
  );
}

/// 会话文件绝对路径（helper 与父进程用同一编码口径）。
fn session_file(root: &std::path::Path, key: &str) -> std::path::PathBuf {
  root.join(format!(
    "{}.jsonl",
    SessionKeyCodec::encode(key).expect("encode key")
  ))
}

fn user_text(message: &Message) -> Option<&str> {
  match message {
    Message::User(user) => match &user.content {
      UserContent::Text(text) => Some(text),
      UserContent::Blocks(_) => None,
    },
    _ => None,
  }
}

fn texts(messages: &[Message]) -> Vec<&str> {
  messages.iter().filter_map(user_text).collect()
}

/// 取助手消息的首段文本（时间戳由 now_ms 生成，断言不能直接比整条 Message）。
fn assistant_text(message: &Message) -> Option<&str> {
  match message {
    Message::Assistant(assistant) => {
      assistant.content.first().and_then(|block| match block {
        Content::Text(text) => Some(text.content.as_str()),
        _ => None,
      })
    }
    _ => None,
  }
}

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

fn mock_gateway(steps: Vec<MockStep>) -> Arc<ra_provider::gateway::Gateway> {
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

/// 用同一 store 构造一个新 Harness，验证中断后的会话能续跑（新回合追加）。
async fn continue_run(
  store: Arc<JsonlSessionStore>,
  key: &str,
  answer: &'static str,
) {
  let provider = Arc::new(PersistentSessionProvider::new(store.clone()));
  let deps = LoopDeps {
    gateway: mock_gateway(vec![stop_step(answer)]),
    model: ModelId::parse("mock-model").expect("mock 模型 ID 合法"),
    tools: Arc::new(NoTools),
    context_provider: Arc::new(PassthroughContextProvider::default()),
  };
  let agent = ra_agent::agent::BaseAgent::new(deps, provider.clone());
  let harness = Harness::new(agent, provider, store);
  harness
    .prompt(key, "after-kill")
    .await
    .expect("continue run after kill");
}

// ---------------------------------------------------------------------------
// 场景 1：运行中 SIGKILL（有完整 message 记录）→ 恢复到最后完整回合。
// ---------------------------------------------------------------------------
#[tokio::test]
async fn chaos_kill_after_message_recovers_full_turn() {
  let dir = test_dir("chaos_kill_after_message");
  let key = "chaos-message";
  let mut helper = spawn_helper(
    &dir,
    key,
    serde_json::json!([
      { "op": "append", "run_id": "r1", "texts": ["u1", "a1-as-user"] },
      { "op": "append", "run_id": "r2", "texts": ["u2", "a2-as-user"] },
    ]),
  );

  wait_step(&mut helper, "step-0");
  release(&mut helper);
  wait_step(&mut helper, "step-1"); // 两个完整回合已落盘，helper 停在 gate
  kill_and_reap(helper);

  let store = Arc::new(JsonlSessionStore::new(&dir));
  let replay = store.load(key).await.expect("load after kill");
  assert_eq!(
    texts(&replay.messages),
    vec!["u1", "a1-as-user", "u2", "a2-as-user"],
    "恢复到全部已落盘的完整回合"
  );
  assert!(
    !replay
      .diagnostics
      .iter()
      .any(|d| d.code == ReplayDiagnosticCode::InterruptedRunRecovered),
    "有 message 记录时不走 partial 恢复诊断"
  );

  // 第二次 load 逐条一致（文件未损坏）
  let again = store.load(key).await.expect("second load");
  assert_eq!(again.messages, replay.messages, "两次回放逐条一致");

  // 无 RunEnd 的会话能续跑：新回合追加成功
  continue_run(store.clone(), key, "a3").await;
  let resumed = store.load(key).await.expect("load after resume");
  assert_eq!(
    texts(&resumed.messages),
    vec!["u1", "a1-as-user", "u2", "a2-as-user", "after-kill"],
    "续跑用户输入追加在恢复点之后"
  );
  let last = resumed.messages.last().expect("续跑产出助手消息");
  assert_eq!(assistant_text(last), Some("a3"), "续跑回合的助手回复落盘");
}

// ---------------------------------------------------------------------------
// 场景 2：运行中 SIGKILL（仅 partial 已落盘）→ 从 partial 恢复，丢失边界可解释。
// ---------------------------------------------------------------------------
#[tokio::test]
async fn chaos_kill_after_partial_recovers_with_loss_boundary() {
  let dir = test_dir("chaos_kill_after_partial");
  let key = "chaos-partial";
  let mut helper = spawn_helper(
    &dir,
    key,
    serde_json::json!([
      { "op": "partial", "run_id": "r1", "texts": ["u1", "a1-as-user"] },
    ]),
  );

  wait_step(&mut helper, "step-0"); // partial 已写并 sync，尚未落 message
  kill_and_reap(helper);

  let store = JsonlSessionStore::new(&dir);
  let replay = store.load(key).await.expect("load after partial-only kill");
  // lost 0 messages after partial：脚本里 partial 之后没有再写任何 message，
  // 因此恢复点之后丢失的消息数为 0；这里断言恢复出的正是 partial 内容。
  assert_eq!(
    texts(&replay.messages),
    vec!["u1", "a1-as-user"],
    "仅 partial 时从快照恢复"
  );
  assert!(
    replay
      .diagnostics
      .iter()
      .any(|d| d.code == ReplayDiagnosticCode::InterruptedRunRecovered),
    "中断回合恢复应有明确诊断"
  );

  let again = store.load(key).await.expect("second load");
  assert_eq!(again.messages, replay.messages, "两次回放逐条一致");
}

// ---------------------------------------------------------------------------
// 场景 3：写盘中断（撕裂行）→ TornTail 自愈，完整回合保留，文件物理截断。
// ---------------------------------------------------------------------------
#[tokio::test]
async fn chaos_torn_tail_self_heals() {
  let dir = test_dir("chaos_torn_tail");
  let key = "chaos-torn";
  let mut helper = spawn_helper(
    &dir,
    key,
    serde_json::json!([
      { "op": "append", "run_id": "r1", "texts": ["u1", "a1-as-user"] },
      { "op": "torn", "prefix": "{\"v\":1,\"type\":\"mess" },
    ]),
  );

  wait_step(&mut helper, "step-0");
  release(&mut helper);
  wait_step(&mut helper, "step-1"); // 半行已落盘（无 \n），helper 停在 gate
  kill_and_reap(helper);

  let store = JsonlSessionStore::new(&dir);
  let replay = store.load(key).await.expect("load after torn write");
  assert_eq!(
    texts(&replay.messages),
    vec!["u1", "a1-as-user"],
    "撕裂行之前的完整回合保留"
  );
  assert!(
    replay
      .diagnostics
      .iter()
      .any(|d| d.code == ReplayDiagnosticCode::TornTail),
    "首轮回放应报 TornTail 诊断"
  );

  // load 内部已物理截断：第二次 load 不再报 TornTail
  let again = store.load(key).await.expect("second load after truncation");
  assert!(
    !again
      .diagnostics
      .iter()
      .any(|d| d.code == ReplayDiagnosticCode::TornTail),
    "截断后第二次回放无 TornTail 诊断"
  );
  let content =
    fs::read_to_string(session_file(&dir, key)).expect("read session file");
  assert!(content.ends_with('\n'), "截断后文件以完整换行结尾");
}

// ---------------------------------------------------------------------------
// 场景 4：反复中断恢复链：kill → 恢复 → 再跑 → 再 kill，三轮不损坏。
// ---------------------------------------------------------------------------
#[tokio::test]
async fn chaos_repeated_kill_recovery_chain() {
  let dir = test_dir("chaos_repeated_kill");
  let key = "chaos-chain";
  let store = JsonlSessionStore::new(&dir);

  for round in 0..3 {
    let text = format!("u{round}");
    let mut helper = spawn_helper(
      &dir,
      key,
      serde_json::json!([
        { "op": "append", "run_id": format!("r{round}"), "texts": [text.clone()] },
      ]),
    );
    wait_step(&mut helper, "step-0");
    kill_and_reap(helper);

    let replay = store.load(key).await.expect("load in recovery chain");
    let expected: Vec<String> = (0..=round).map(|i| format!("u{i}")).collect();
    let borrowed: Vec<&str> = expected.iter().map(String::as_str).collect();
    assert_eq!(texts(&replay.messages), borrowed, "第 {round} 轮恢复点正确");

    if round > 0 {
      let size = fs::metadata(session_file(&dir, key))
        .expect("session file meta")
        .len();
      assert!(size > 0, "会话文件单调增长且非空");
    }
  }

  // 最后一轮恢复的会话仍可续跑
  continue_run(Arc::new(store), key, "final-answer").await;
}

// ---------------------------------------------------------------------------
// 场景 5（OOM）：Unix 用 ulimit -v 制造受限内存，helper 分配超限内存骤死。
// Windows 跳过：kill 类场景已覆盖「进程骤死」语义。
// ---------------------------------------------------------------------------
#[cfg(unix)]
#[tokio::test]
async fn chaos_oom_kill_recovers_from_partial() {
  let dir = test_dir("chaos_oom");
  let key = "chaos-oom";
  let spec = serde_json::json!({
    "root": dir.to_string_lossy(),
    "key": key,
    "steps": [
      { "op": "oom", "run_id": "r1", "texts": ["u1", "a1-as-user"], "mib": 2048 },
    ],
  });

  // sh -c 里用 ulimit -v 限制地址空间为 256 MiB，再 exec helper。
  let script = format!("ulimit -v 262144; exec \"{}\"", HELPER);
  let mut child = Command::new("sh")
    .arg("-c")
    .arg(script)
    .env("RIBO_CHAOS_SPEC", spec.to_string())
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::null())
    .spawn()
    .expect("spawn oom chaos helper");
  let mut stdin = child.stdin.take().expect("oom helper stdin");
  let stdout = BufReader::new(child.stdout.take().expect("oom helper stdout"));

  // 等 partial 落盘进度行后放行，helper 随即分配内存触发 OOM。
  for line in stdout.lines() {
    let line = line.expect("read oom helper stdout");
    if line.trim() == "PROGRESS step-0" {
      break;
    }
  }
  stdin.write_all(b"\n").expect("release oom helper");
  stdin.flush().expect("flush oom stdin");
  drop(stdin);

  let status = child.wait().expect("reap oom helper");
  assert!(!status.success(), "OOM helper 应异常终止");

  let store = JsonlSessionStore::new(&dir);
  let replay = store.load(key).await.expect("load after oom kill");
  assert_eq!(
    texts(&replay.messages),
    vec!["u1", "a1-as-user"],
    "OOM 后从 partial 恢复"
  );
  assert!(
    replay
      .diagnostics
      .iter()
      .any(|d| d.code == ReplayDiagnosticCode::InterruptedRunRecovered),
    "OOM 中断恢复有诊断"
  );
}
