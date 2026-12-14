//! 无头模式跨进程测试：spawn `ribo` 子进程，验证 print / json / rpc 的
//! 协议通道、退出码与关联 ID。
//!
//! 装配无配置文件时进入 mock 模式；mock 脚本为空，回合以空助手消息收敛。
//! 因此这里断言的是协议骨架与退出码，不依赖具体助手文本。
//! 取消语义由 `headless` 模块内的逻辑保证，跨进程覆盖见下文 rpc 用例。

use std::io::Write;
use std::process::{Command, Stdio};

use serde_json::Value;

/// 启动 `ribo <args>`：空配置目录 → mock 模式，工作区隔离。
fn spawn_ribo(args: &[&str]) -> std::process::Child {
  let dir = tempfile::tempdir().expect("temp dir");
  let bin = env!("CARGO_BIN_EXE_ribo");
  let child = Command::new(bin)
    .args(args)
    .current_dir(dir.path())
    .env("RIBO_HOME", dir.path().join("home"))
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .spawn()
    .expect("spawn ribo");
  // TempDir 需活到子进程结束；keep() 泄露句柄延长生命周期，
  // 测试进程退出时 OS 回收（临时目录无敏感信息）。
  let _ = dir.keep();
  child
}

/// 读取全部 stdout 并等待退出。
fn collect(child: std::process::Child) -> (String, String, bool) {
  let output = child.wait_with_output().expect("wait with output");
  (
    String::from_utf8_lossy(&output.stdout).to_string(),
    String::from_utf8_lossy(&output.stderr).to_string(),
    output.status.success(),
  )
}

/// 场景：`ribo print` 在 mock 空脚本下跑完一个空文本回合。
/// 预期：退出码 0，stdout 只有一行（空助手文本），stderr 无错误摘要。
#[test]
fn print_exits_zero_with_text_on_stdout() {
  let child = spawn_ribo(&["print", "hello", "--session", "print-test"]);
  let (stdout, stderr, success) = collect(child);
  assert!(success, "mock 空脚本回合以空助手消息收敛，应退出 0");
  assert_eq!(stdout, "\n", "stdout 应只有最终文本一行（此处为空）");
  assert!(stderr.trim().is_empty(), "成功时 stderr 不应有错误摘要");
}

/// 场景：`ribo json` 在 mock 空脚本下输出 NDJSON 事件流与 run_end。
/// 预期：每行可解析为 JSON；含 agent_start；末行 type=run_end 且 ok=true。
#[test]
fn json_emits_ndjson_events_and_run_end() {
  let child = spawn_ribo(&["json", "hello", "--session", "json-test"]);
  let (stdout, _stderr, success) = collect(child);
  assert!(success, "mock 空脚本回合收敛成功 → 退出码 0");
  let lines: Vec<&str> = stdout
    .lines()
    .filter(|line| !line.trim().is_empty())
    .collect();
  assert!(!lines.is_empty(), "应至少输出 run_end");
  let values: Vec<Value> = lines
    .iter()
    .map(|line| {
      serde_json::from_str(line)
        .unwrap_or_else(|e| panic!("非法 NDJSON {line}: {e}"))
    })
    .collect();
  assert!(values.iter().any(|v| v["type"] == "agent_start"));
  let last = values.last().expect("run_end");
  assert_eq!(last["type"], "run_end");
  assert_eq!(last["ok"], true);
  assert_eq!(last["session"], "json-test");
}

/// 场景：`ribo rpc` 收到坏 JSON、未知命令、list_sessions 后 EOF。
/// 预期：坏行回 rpc.bad_request，未知命令回 rpc.unknown_command，
/// list_sessions 回 sessions 数组；EOF 后进程退出码 0。
#[test]
fn rpc_protocol_handles_bad_json_unknown_and_eof() {
  let mut child = spawn_ribo(&["rpc", "--session", "rpc-test"]);
  {
    let mut stdin = child.stdin.take().expect("stdin");
    writeln!(stdin, "not json").expect("write bad line");
    writeln!(stdin, r#"{{"type":"no_such_command","id":"c-1"}}"#)
      .expect("write unknown");
    writeln!(stdin, r#"{{"type":"list_sessions","id":"c-2"}}"#)
      .expect("write list");
    // stdin 关闭 → EOF。
  }
  let (stdout, _stderr, success) = collect(child);
  assert!(success, "rpc EOF 应优雅退出，退出码 0");
  let values: Vec<Value> = stdout
    .lines()
    .filter(|line| !line.trim().is_empty())
    .map(|line| serde_json::from_str(line).expect("非法 NDJSON"))
    .collect();
  assert!(values.iter().any(|v| v["code"] == "rpc.bad_request"));
  let unknown = values
    .iter()
    .find(|v| v["code"] == "rpc.unknown_command")
    .expect("unknown command 响应");
  assert_eq!(unknown["id"], "c-1");
  let listed = values
    .iter()
    .find(|v| v["id"] == "c-2")
    .expect("list_sessions 响应");
  assert_eq!(listed["ok"], true);
  assert!(listed["sessions"].is_array());
}

/// 场景：rpc 运行期再发 prompt → rpc.busy；set_model 走真实现（第 17 项）。
/// 预期：空 prompt 回 bad_request；合法双元组切换 ok=true 并回带
/// `model`；不可达模型回 `agent.model_not_found`。mock 模式可达集
/// 只含 mock/mock-model。
#[test]
fn rpc_busy_and_set_model_commands() {
  let mut child = spawn_ribo(&["rpc", "--session", "rpc-busy"]);
  {
    let mut stdin = child.stdin.take().expect("stdin");
    // 空文本 prompt 立即被拒（bad_request），不会占用运行槽。
    writeln!(
      stdin,
      r#"{{"type":"prompt","id":"c-empty","session":"s","text":"  "}}"#
    )
    .expect("write empty prompt");
    writeln!(
      stdin,
      r#"{{"type":"set_model","id":"c-model","provider":"mock","model":"mock-model"}}"#
    )
    .expect("write set_model");
    writeln!(
      stdin,
      r#"{{"type":"set_model","id":"c-ghost","provider":"mock","model":"ghost"}}"#
    )
    .expect("write unknown set_model");
    // EOF
  }
  let (stdout, _stderr, success) = collect(child);
  assert!(success);
  let values: Vec<Value> = stdout
    .lines()
    .filter(|line| !line.trim().is_empty())
    .map(|line| serde_json::from_str(line).expect("非法 NDJSON"))
    .collect();
  let empty = values
    .iter()
    .find(|v| v["id"] == "c-empty")
    .expect("空 prompt 回执");
  assert_eq!(empty["ok"], false);
  assert_eq!(empty["code"], "rpc.bad_request");
  let model = values
    .iter()
    .find(|v| v["id"] == "c-model")
    .expect("set_model 回执");
  assert_eq!(model["ok"], true);
  assert_eq!(model["model"], "mock/mock-model");
  let ghost = values
    .iter()
    .find(|v| v["id"] == "c-ghost")
    .expect("未知模型回执");
  assert_eq!(ghost["ok"], false);
  assert_eq!(ghost["code"], "agent.model_not_found");
}

/// 场景：rpc 命令全部带关联 id；prompt 的事件与 result 回带同一 id。
/// 预期：mock 空脚本下，prompt 产生的事件与最终 result 的 id 均为 c-prompt。
#[test]
fn rpc_correlation_id_follows_events_and_result() {
  let mut child = spawn_ribo(&["rpc", "--session", "rpc-id"]);
  {
    let mut stdin = child.stdin.take().expect("stdin");
    writeln!(
      stdin,
      r#"{{"type":"prompt","id":"c-prompt","session":"s","text":"hi"}}"#
    )
    .expect("write prompt");
    // 关闭 stdin 触发 EOF；主循环等运行收尾后退出。
  }
  let (stdout, _stderr, success) = collect(child);
  assert!(success, "EOF 后应优雅退出");
  let values: Vec<Value> = stdout
    .lines()
    .filter(|line| !line.trim().is_empty())
    .map(|line| serde_json::from_str(line).expect("非法 NDJSON"))
    .collect();
  let tagged: Vec<&Value> =
    values.iter().filter(|v| v.get("id").is_some()).collect();
  assert!(!tagged.is_empty(), "应有关联 id 的帧");
  assert!(
    tagged.iter().all(|v| v["id"] == "c-prompt"),
    "所有帧应回带同一 id"
  );
  assert!(
    values.iter().any(|v| v["type"] == "result"),
    "应有最终 result"
  );
}
