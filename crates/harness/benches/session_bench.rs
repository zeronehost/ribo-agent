//! 会话持久化性能基准：四组量化基线。
//!
//! 手动跑 `cargo bench -p ra-harness --bench session_bench`，不进 CI 门禁。
//! 首次量化只记录数值基线，不设「必须快于 X ms」的硬性达标线。
//!
//! 产品层 `sync_all()` 是硬编码的，无法按开关对照；本基准用对照法量出
//! 同代价：store.append（含 sync_all）对比裸 tokio 文件写（无显式
//! fsync），不改产品 API。

use std::fs;

use criterion::{
  BenchmarkId, Criterion, Throughput, criterion_group, criterion_main,
};
use ra_agent::traits::user_text_message;
use ra_harness::JsonlSessionStore;
use tempfile::TempDir;
use tokio::runtime::Runtime;

/// 准备一个含 N 行合法 message 记录的会话文件，返回 (临时目录, 会话键)。
fn seed_session(lines: usize) -> (TempDir, String) {
  let dir = tempfile::tempdir().expect("tempdir");
  let key = "bench-session".to_string();
  let store = JsonlSessionStore::new(dir.path());
  let rt = Runtime::new().expect("tokio runtime");

  // 分批 append（每批 32 条），避免一次性构造超大 message 切片。
  const BATCH: usize = 32;
  let mut written = 0usize;
  let mut run = 0u64;
  while written < lines {
    let count = BATCH.min(lines - written);
    let texts: Vec<String> = (0..count)
      .map(|i| format!("seed-{}-{i}", written + i))
      .collect();
    let messages: Vec<_> =
      texts.iter().map(|t| user_text_message(t.clone())).collect();
    rt.block_on(store.append(&key, &format!("seed-run-{run}"), &messages))
      .expect("seed append");
    written += count;
    run += 1;
  }
  (dir, key)
}

/// 构造多分支会话：base 节点 + branch_count 条线性链，各挂到 base。
fn seed_branches(
  nodes: usize,
  leaves: usize,
) -> (TempDir, String, Vec<String>) {
  let dir = tempfile::tempdir().expect("tempdir");
  let key = "bench-branches".to_string();
  let store = JsonlSessionStore::new(dir.path());
  let rt = Runtime::new().expect("tokio runtime");

  // 先写 base 分支（nodes 条），拿末节点 id 作为各分支的 parent。
  let base_texts: Vec<String> =
    (0..nodes).map(|i| format!("base-{i}")).collect();
  let base_msgs: Vec<_> = base_texts
    .iter()
    .map(|t| user_text_message(t.clone()))
    .collect();
  rt.block_on(store.append(&key, "base-run", &base_msgs))
    .expect("seed base");
  let all = rt.block_on(store.list_nodes(&key)).expect("list nodes");
  let base_id = all.last().expect("base node").id.clone();

  // 每条分支挂到 base，各写一条叶消息。
  let mut leaf_ids = Vec::new();
  for branch in 0..leaves {
    let text = format!("leaf-{branch}");
    let leaf = user_text_message(text);
    rt.block_on(store.append_with_parent(
      &key,
      &format!("branch-{branch}"),
      Some(&base_id),
      &[leaf],
    ))
    .expect("seed branch");
    let nodes_after = rt.block_on(store.list_nodes(&key)).expect("list nodes");
    leaf_ids.push(nodes_after.last().expect("branch leaf").id.clone());
  }
  (dir, key, leaf_ids)
}

/// 组 1：append 延迟（含 sync_all）与裸文件写（无 fsync）对照。
fn append_latency(c: &mut Criterion) {
  let rt = Runtime::new().expect("tokio runtime");
  let mut group = c.benchmark_group("append_latency");

  group.bench_function("store_append_with_fsync", |b| {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = JsonlSessionStore::new(dir.path());
    let msg = user_text_message("one-shot bench line");
    b.iter(|| {
      rt.block_on(store.append(
        "bench-key",
        "bench-run",
        std::slice::from_ref(&msg),
      ))
      .expect("append");
    });
  });

  group.bench_function("raw_file_write_no_fsync", |b| {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("raw.jsonl");
    b.iter(|| {
      let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .expect("open raw file");
      use std::io::Write;
      file
        .write_all(b"{\"v\":1,\"type\":\"message\",\"message\":\"x\"}\n")
        .expect("write raw");
      // 不调 sync_all：量出省掉 fsync 的对照延迟。
    });
  });
  group.finish();
}

/// 组 2：文件行数增长对 append 延迟的影响（1k / 10k / 100k 行种子后
/// 各追加一条）。组名沿用首次基准留档的口径；checkpoint 写入频率
/// 不在本组测量范围（soft-threshold 兜底见产品层配置）。
fn checkpoint_growth(c: &mut Criterion) {
  let rt = Runtime::new().expect("tokio runtime");
  let mut group = c.benchmark_group("checkpoint_growth");
  for &lines in &[1_000usize, 10_000, 100_000] {
    let (dir, key) = seed_session(lines);
    let store = JsonlSessionStore::new(dir.path());
    let msg = user_text_message("appended after seed");
    group.throughput(Throughput::Elements(lines as u64));
    group.bench_with_input(
      BenchmarkId::from_parameter(lines),
      &lines,
      |b, _| {
        b.iter(|| {
          rt.block_on(store.append(
            &key,
            "bench-run",
            std::slice::from_ref(&msg),
          ))
          .expect("append after seed");
        });
      },
    );
  }
  group.finish();
}

/// 组 3：10k 行 message 记录的冷启动回放（`load` 全量解析）耗时。
fn load_replay(c: &mut Criterion) {
  let rt = Runtime::new().expect("tokio runtime");
  let mut group = c.benchmark_group("load_replay");
  let lines = 10_000usize;
  let (dir, key) = seed_session(lines);
  let store = JsonlSessionStore::new(dir.path());
  group.throughput(Throughput::Elements(lines as u64));
  group.bench_with_input(BenchmarkId::from_parameter(lines), &lines, |b, _| {
    b.iter(|| {
      rt.block_on(store.load(&key)).expect("load replay");
    });
  });
  group.finish();
}

/// 组 4：多分支（1k 节点 / 50 叶）load_leaf 与 list_nodes 耗时。
fn branch_load(c: &mut Criterion) {
  let rt = Runtime::new().expect("tokio runtime");
  let mut group = c.benchmark_group("branch_load");
  let (dir, key, leaves) = seed_branches(1_000, 50);
  let store = JsonlSessionStore::new(dir.path());

  group.bench_function("list_nodes", |b| {
    b.iter(|| {
      rt.block_on(store.list_nodes(&key)).expect("list nodes");
    });
  });

  group.bench_function("load_leaf", |b| {
    b.iter(|| {
      rt.block_on(store.load_leaf(&key, &leaves[0]))
        .expect("load leaf");
    });
  });
  group.finish();
}

criterion_group!(
  benches,
  append_latency,
  checkpoint_growth,
  load_replay,
  branch_load
);
criterion_main!(benches);
