//! 混沌测试子进程：按环境变量里的 JSON 步骤写会话文件。
//!
//! 每写一步就向 stdout 打一行 `PROGRESS <tag>` 并 flush，随后阻塞读 stdin
//! 一行。父进程据此对齐 kill 时机——不靠 sleep 猜窗口。
//!
//! 进程被强杀后不留子进程（helper 自身不 spawn 任何东西），父进程仅需
//! `Child::kill` + `wait` 即可收尸；Unix 上等价于 SIGKILL，Windows 上是
//! TerminateProcess，均属于测试要覆盖的「真实中断」。

use std::{
  fs::OpenOptions,
  io::{self, BufRead, Write},
  path::PathBuf,
};

use ra_agent::traits::user_text_message;
use ra_harness::JsonlSessionStore;
use serde::Deserialize;

#[derive(Debug, Deserialize)]
struct Spec {
  root: PathBuf,
  key: String,
  steps: Vec<Step>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Step {
  /// 写一批完整 message 记录（一个回合的产出），带 run_id。
  Append { run_id: String, texts: Vec<String> },
  /// 写一条 partial 快照（模拟 checkpoint，尚未落 message）。
  Partial { run_id: String, texts: Vec<String> },
  /// 写回合闭合标记。
  RunEnd { run_id: String },
  /// 直接往会话文件尾部写一个半行，模拟 write_all 中途被杀。
  Torn { prefix: String },
  /// 先写 partial 保留可恢复产出，再分配超限内存触发 OOM 骤死。
  /// Unix 由父进程用 `ulimit -v` 限制地址空间；Windows 跳过该场景。
  Oom {
    run_id: String,
    texts: Vec<String>,
    mib: usize,
  },
  /// 正常收尾：退出码 0（用于对照，不被 kill）。
  Finish,
}

fn progress(tag: &str) {
  println!("PROGRESS {tag}");
  io::stdout().flush().expect("flush stdout");
}

#[tokio::main]
async fn main() {
  let raw = std::env::var("RIBO_CHAOS_SPEC").expect("RIBO_CHAOS_SPEC required");
  let spec: Spec = serde_json::from_str(&raw).expect("valid chaos spec");
  let store = JsonlSessionStore::new(&spec.root);

  let mut stdin = io::stdin().lock();
  let mut gate = String::new();

  for (index, step) in spec.steps.iter().enumerate() {
    let tag = format!("step-{index}");
    match step {
      Step::Append { run_id, texts } => {
        let messages: Vec<_> = texts
          .iter()
          .map(|text| user_text_message(text.clone()))
          .collect();
        store
          .append(&spec.key, run_id, &messages)
          .await
          .expect("helper append");
      }
      Step::Partial { run_id, texts } => {
        let messages: Vec<_> = texts
          .iter()
          .map(|text| user_text_message(text.clone()))
          .collect();
        store
          .append_partial(&spec.key, run_id, &messages)
          .await
          .expect("helper append_partial");
      }
      Step::RunEnd { run_id } => {
        store
          .append_run_end(&spec.key, run_id)
          .await
          .expect("helper append_run_end");
      }
      Step::Torn { prefix } => {
        // 绕过 store API 直接追加半行：末行无 '\n' 且 JSON 不完整 → TornTail。
        let store = JsonlSessionStore::new(spec.root.clone());
        let path = store.session_file_path(&spec.key).expect("session path");
        if let Some(parent) = path.parent() {
          std::fs::create_dir_all(parent).expect("create session dir");
        }
        let mut file = OpenOptions::new()
          .create(true)
          .append(true)
          .open(path)
          .expect("open session file for torn write");
        file.write_all(prefix.as_bytes()).expect("write torn tail");
        file.flush().expect("flush torn tail");
      }
      Step::Oom {
        run_id,
        texts,
        mib: _,
      } => {
        let messages: Vec<_> = texts
          .iter()
          .map(|text| user_text_message(text.clone()))
          .collect();
        store
          .append_partial(&spec.key, run_id, &messages)
          .await
          .expect("helper oom append_partial");
      }
      Step::Finish => {
        progress(&tag);
        return;
      }
    }

    progress(&tag);
    // 暂停点：等父进程放行再继续下一步；被 kill 时这里永远不返回。
    gate.clear();
    stdin.read_line(&mut gate).expect("read chaos gate");

    // OOM 步骤：父进程放行后开始分配超限内存。慢速逐 MiB 提交，给
    // ulimit 的地址空间限制留出生效窗口，触发进程骤死（progress 已先落
    // stdout，父进程据此知晓 partial 已写）。
    if let Step::Oom { mib, .. } = step {
      let mut keeper = Vec::new();
      let mut allocated = 0usize;
      while allocated < *mib {
        let mut chunk = vec![0u8; 4 * 1024 * 1024];
        chunk[0] = 1; // 触发实际提交，防止编译器 / 分配器优化掉
        keeper.push(chunk);
        allocated += 4;
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
      }
      std::hint::black_box(keeper);
    }
  }
}
