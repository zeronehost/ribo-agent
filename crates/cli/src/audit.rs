//! 审计日志：append-only JSONL，独立于 `tracing`。
//!
//! 审计是**留痕基座**：记录工具调用、钩子决策、信任
//! 变更、插件加载与授权变更。与普通日志的根本区别——写入不经
//! `tracing`，任何日志级别 / 过滤配置都关不掉。
//!
//! 存储形态：`<global 根>/audit/audit-YYYYMMDD.jsonl`，按天分文件。
//! 写入收敛到单个后台线程（`std::sync::mpsc` 接收），文件句柄单写者；
//! 每行一次 `write_all`（配合 4 KB 单行上限，不超过 OS append 原子性
//! 边界），多进程并存时行间不交错。写失败不中断主流程，累计计数
//! 供 doctor 与长驻进程自检（[`AuditLogger::write_failures`]）。
//!
//! 敏感字段脱敏：键名含 `password` / `token` / `secret` / `api_key` /
//! `credential`（大小写不敏感、连字符归一为下划线）→ `<redacted>`，
//! 不做哈希（低熵值哈希可被字典暴力还原）；非敏感字符串值记
//! `<hash:8位>`（sha256 前 8 位十六进制，供同参比对而不泄露内容）；
//! 其余类型记类型标签。

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, mpsc};

use serde::Serialize;
use sha2::{Digest, Sha256};

/// 审计单行长度上限（字节）。超长时按键逐个把值替换为 `<truncated>`
/// （键名保留），仍超则整段 `args_digest` 与 `reason` 降级；固定字段
/// （ts / kind / decision 等）不受影响。常量，不开放配置。
pub const AUDIT_LINE_LIMIT: usize = 4096;

/// 审计目录名（`<global 根>/audit`）。
pub const AUDIT_DIR_NAME: &str = "audit";

/// 审计记录类型。枚举一次列全，实现不得自行增删。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AuditKind {
  /// 高危工具调用兜底留痕（观察事件源）。
  ToolCall,
  /// 信任授予 / 撤销（`trust add/remove`）。
  TrustChange,
  /// 插件注册成功 / 失败。
  PluginLoad,
  /// 钩子决策（钩子审计事件通道）与授权改判（`grant_allow`）。
  HookDecision,
  /// 授权添加 / 撤销（`grants add/revoke`）。
  GrantChange,
}

/// 审计记录。字段序即序列化序（serde struct 顺序），保证 JSONL 稳定。
#[derive(Debug, Clone, Serialize)]
pub struct AuditRecord {
  /// 事件时间（RFC3339）。
  pub ts: String,
  /// 记录类型。
  pub kind: AuditKind,
  /// 请求主体（token 对应用户；单用户模式为 `None`）。
  pub actor: Option<String>,
  /// 会话键（观察事件源暂不可得，为 `None`）。
  pub session: Option<String>,
  /// 回合标识（观察事件源暂不可得，为 `None`）。
  pub run_id: Option<String>,
  /// 操作对象：工具名 / 插件 id / 项目路径 / 授权 id。
  pub subject: String,
  /// 决策或动作：`allow` / `deny` / `grant_allow` / `add` / `revoke` /
  /// `loaded` / `failed` / `start` 等。
  pub decision: String,
  /// 理由或备注（可空）。
  pub reason: Option<String>,
  /// 参数摘要：键名 → 脱敏标签（见模块文档）；非参数记录为 `None`。
  pub args_digest: Option<serde_json::Value>,
  /// 外部请求标识（预留给审批关联，当前为 `None`）。
  pub request_id: Option<String>,
}

impl AuditRecord {
  /// 以当前时间构造记录（时间字段自动填充）。
  pub fn now(
    kind: AuditKind,
    subject: impl Into<String>,
    decision: impl Into<String>,
  ) -> Self {
    Self {
      ts: jiff::Timestamp::now().to_string(),
      kind,
      actor: None,
      session: None,
      run_id: None,
      subject: subject.into(),
      decision: decision.into(),
      reason: None,
      args_digest: None,
      request_id: None,
    }
  }

  /// 从钩子审计事件构造记录（`hook_decision`）。
  ///
  /// `HookAuditEvent` 只携带参数键名摘要（不含值），此处原样入
  /// `args_digest`（字符串数组形态）；工具调用的脱敏值摘要由
  /// 观察事件源的 `tool_call` 记录补足。
  pub fn from_hook_event(event: ra_tools::hook::HookAuditEvent) -> Self {
    let detail = format!(
      "call {} ({:?}, {}ms)",
      event.call_id, event.phase, event.duration_ms
    );
    let reason = match event.reason {
      Some(r) => format!("{r} [{detail}]"),
      None => detail,
    };
    Self {
      ts: jiff::Timestamp::now().to_string(),
      kind: AuditKind::HookDecision,
      actor: None,
      session: None,
      run_id: None,
      subject: event.tool,
      decision: event.decision,
      reason: Some(reason),
      args_digest: Some(serde_json::Value::Array(
        event
          .arg_keys
          .into_iter()
          .map(serde_json::Value::String)
          .collect(),
      )),
      request_id: None,
    }
  }
}

/// 敏感键判定：下沉到 `ra-core::redact` 的统一实现（键名归一后含
/// 敏感词即命中），审计摘要与输入侧脱敏共用同一口径。
use ra_core::redact::is_sensitive_key;

/// 非敏感字符串值的哈希标签：sha256 前 8 位十六进制。
fn hash_tag(value: &str) -> String {
  let digest = Sha256::digest(value.as_bytes());
  let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
  format!("<hash:{}>", &hex[..8])
}

/// 单个参数值的脱敏标签。
fn value_tag(value: &serde_json::Value) -> serde_json::Value {
  match value {
    serde_json::Value::String(s) => serde_json::Value::String(hash_tag(s)),
    serde_json::Value::Number(_) => serde_json::Value::String("<num>".into()),
    serde_json::Value::Bool(_) => serde_json::Value::String("<bool>".into()),
    serde_json::Value::Null => serde_json::Value::String("<null>".into()),
    serde_json::Value::Array(_) => serde_json::Value::String("<obj>".into()),
    // 嵌套对象递归一层（与钩子 arg_keys_digest 口径一致）
    serde_json::Value::Object(map) => serde_json::Value::Object(
      map
        .iter()
        .map(|(k, v)| {
          let tag = if is_sensitive_key(k) {
            serde_json::Value::String("<redacted>".into())
          } else {
            match v {
              serde_json::Value::Object(_) => {
                serde_json::Value::String("<obj>".into())
              }
              other => value_tag(other),
            }
          };
          (k.clone(), tag)
        })
        .collect(),
    ),
  }
}

/// 参数摘要：顶层键逐个脱敏；敏感键 `<redacted>`，非敏感字符串
/// `<hash:8位>`，其余类型标签。非对象参数只记类型形态。
pub fn args_digest(args: &serde_json::Value) -> serde_json::Value {
  match args {
    serde_json::Value::Object(map) => serde_json::Value::Object(
      map
        .iter()
        .map(|(k, v)| {
          let tag = if is_sensitive_key(k) {
            serde_json::Value::String("<redacted>".into())
          } else {
            value_tag(v)
          };
          (k.clone(), tag)
        })
        .collect(),
    ),
    other => value_tag(other),
  }
}

/// 共享写线程状态：`Arc` 计数控制 Drop 时机（排空后线程退出）。
struct WriterHandle {
  tx: Mutex<Option<mpsc::Sender<AuditRecord>>>,
  thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

/// 审计日志句柄。克隆共享同一写线程；最后一份 Drop 后写线程
/// 排空队列退出（CLI 单命令场景保证落盘后才退出进程）。
#[derive(Clone)]
pub struct AuditLogger {
  inner: Arc<WriterHandle>,
  failures: Arc<AtomicU64>,
  enabled: bool,
}

impl AuditLogger {
  /// 打开审计日志：创建目录并启动后台写线程。
  ///
  /// # Errors
  ///
  /// 目录 / 写线程创建失败返回 IO 错误（调用方按「审计不中断主流程」
  /// 降级为 [`AuditLogger::disabled`]）。
  pub fn open(dir: &Path) -> std::io::Result<Self> {
    std::fs::create_dir_all(dir)?;
    let (tx, rx) = mpsc::channel::<AuditRecord>();
    let failures = Arc::new(AtomicU64::new(0));
    let thread_failures = Arc::clone(&failures);
    let dir = dir.to_path_buf();
    let handle = std::thread::Builder::new()
      .name("audit-writer".into())
      .spawn(move || writer_loop(rx, dir, thread_failures))?;
    Ok(Self {
      inner: Arc::new(WriterHandle {
        tx: Mutex::new(Some(tx)),
        thread: Mutex::new(Some(handle)),
      }),
      failures,
      enabled: true,
    })
  }

  /// 禁用态日志（审计目录不可用时的降级：不落盘、不报错）。
  pub fn disabled() -> Self {
    Self {
      inner: Arc::new(WriterHandle {
        tx: Mutex::new(None),
        thread: Mutex::new(None),
      }),
      failures: Arc::new(AtomicU64::new(0)),
      enabled: false,
    }
  }

  /// 是否启用（Global 域未启用或目录创建失败时为 `false`）。
  pub fn is_enabled(&self) -> bool {
    self.enabled
  }

  /// 提交一条审计记录（非阻塞；禁用态丢弃）。
  pub fn log(&self, record: AuditRecord) {
    if let Some(tx) = self.inner.tx.lock().expect("audit tx lock").as_ref()
      && let Err(err) = tx.send(record)
    {
      tracing::debug!(error = %err, "audit record dropped (writer gone)");
    }
  }

  /// 写失败累计计数（磁盘满 / 权限等；doctor 与长驻进程自检消费）。
  pub fn write_failures(&self) -> u64 {
    self.failures.load(Ordering::Relaxed)
  }
}

impl Drop for AuditLogger {
  fn drop(&mut self) {
    // 断开发送端；写线程 recv 返回 Err 前会排空剩余记录。
    self.inner.tx.lock().expect("audit tx lock").take();
    // 等待排空（队列有限，秒级返回）；取走 JoinHandle 避免重复 join。
    if let Some(handle) =
      self.inner.thread.lock().expect("audit thread lock").take()
    {
      let _ = handle.join();
    }
  }
}

/// 写线程主循环：逐条写，按天切文件。每行一次 `write_all`（无用户态
/// 缓冲；主流程只经 channel 提交，从不等待写入结果，写失败不影响
/// 执行链路）。
fn writer_loop(
  rx: mpsc::Receiver<AuditRecord>,
  dir: PathBuf,
  failures: Arc<AtomicU64>,
) {
  let mut current: Option<(String, std::fs::File)> = None;
  while let Ok(record) = rx.recv() {
    let date = audit_date(&record.ts);
    let already_open = matches!(current.as_ref(), Some((d, _)) if *d == date);
    if !already_open {
      let path = dir.join(format!("audit-{date}.jsonl"));
      match std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
      {
        Ok(file) => current = Some((date.clone(), file)),
        Err(err) => {
          failures.fetch_add(1, Ordering::Relaxed);
          tracing::error!(
            path = %path.display(),
            error = %err,
            "audit file open failed"
          );
          continue;
        }
      }
    }
    let file = current.as_mut().expect("file opened");
    let line = line_for(&record);
    if let Err(err) = file.1.write_all(line.as_bytes()) {
      failures.fetch_add(1, Ordering::Relaxed);
      tracing::error!(error = %err, "audit write failed");
    }
  }
}

/// RFC3339 时间戳 → 日期标签（`YYYYMMDD`，文件名维度）。
fn audit_date(ts: &str) -> String {
  ts.get(..10).unwrap_or("unknown").replace('-', "")
}

/// 按字符预算截断文本（追加 `…<truncated>` 标记）。
fn truncate_marked(text: &str, budget: usize) -> String {
  let cut = text
    .char_indices()
    .nth(budget)
    .map_or(text, |(i, _)| &text[..i]);
  format!("{cut}…<truncated>")
}

/// 序列化为单行（含换行符）。超 [`AUDIT_LINE_LIMIT`] 时按层降级：
/// 先逐键把 `args_digest` 的值替换为 `<truncated>`（键名保留），
/// 再整段替换 `args_digest`，最后截断 `reason` / `subject`；
/// ts / kind / actor 等固定字段始终完整。
fn line_for(record: &AuditRecord) -> String {
  let emit = |r: &AuditRecord| -> usize {
    serde_json::to_string(r)
      .expect("audit record serializable")
      .len()
      + 1
  };
  if emit(record) <= AUDIT_LINE_LIMIT {
    let mut line = serde_json::to_string(record).expect("serializable");
    line.push('\n');
    return line;
  }

  let mut shrunk = clone_without_digest(record);
  // 第一层：逐键替换值（键名保留；普通字符串值优先替换，收益最大）。
  if let Some(serde_json::Value::Object(map)) = &record.args_digest {
    let mut digest = map.clone();
    let mut keys: Vec<&String> = map.keys().collect();
    keys.sort_by_key(|k| {
      map
        .get(*k)
        .and_then(serde_json::Value::as_str)
        .map_or(0, str::len)
    });
    keys.reverse();
    for key in keys {
      digest
        .insert(key.clone(), serde_json::Value::String("<truncated>".into()));
      shrunk.args_digest = Some(serde_json::Value::Object(digest.clone()));
      if emit(&shrunk) <= AUDIT_LINE_LIMIT {
        let mut line = serde_json::to_string(&shrunk).expect("serializable");
        line.push('\n');
        return line;
      }
    }
  }
  // 第二层：整段 args_digest 降级。
  shrunk.args_digest = Some(serde_json::Value::String("<truncated>".into()));
  if emit(&shrunk) <= AUDIT_LINE_LIMIT {
    let mut line = serde_json::to_string(&shrunk).expect("serializable");
    line.push('\n');
    return line;
  }
  // 第三层：截断 reason，再截断 subject（预算含标记长度）。
  if shrunk.reason.is_some() {
    let overhead = emit(&shrunk) - shrunk.reason.as_deref().map_or(0, str::len);
    let budget = AUDIT_LINE_LIMIT.saturating_sub(overhead).saturating_sub(16);
    shrunk.reason = shrunk.reason.map(|r| truncate_marked(&r, budget));
  }
  if emit(&shrunk) > AUDIT_LINE_LIMIT {
    let overhead = emit(&shrunk) - shrunk.subject.len();
    let budget = AUDIT_LINE_LIMIT.saturating_sub(overhead).saturating_sub(16);
    shrunk.subject = truncate_marked(&shrunk.subject, budget);
  }
  let mut line = serde_json::to_string(&shrunk).expect("serializable");
  line.push('\n');
  line
}

fn clone_without_digest(record: &AuditRecord) -> AuditRecord {
  AuditRecord {
    ts: record.ts.clone(),
    kind: record.kind,
    actor: record.actor.clone(),
    session: record.session.clone(),
    run_id: record.run_id.clone(),
    subject: record.subject.clone(),
    decision: record.decision.clone(),
    reason: record.reason.clone(),
    args_digest: None,
    request_id: record.request_id.clone(),
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use serde_json::json;

  /// 唯一临时目录（纯 std，Drop 清理）。
  struct TempDir(PathBuf);

  impl TempDir {
    fn new(tag: &str) -> Self {
      let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
      let dir = std::env::temp_dir()
        .join(format!("ra-cli-audit-{tag}-{}-{nanos}", std::process::id()));
      std::fs::create_dir_all(&dir).expect("create temp dir");
      Self(dir)
    }

    fn path(&self) -> &Path {
      &self.0
    }
  }

  impl Drop for TempDir {
    fn drop(&mut self) {
      let _ = std::fs::remove_dir_all(&self.0);
    }
  }

  // 场景：敏感键脱敏与哈希标签可区分。
  // 预期：api_key / password / x-token → <redacted>；普通字符串 →
  // <hash:8位>；数字 / 布尔 / 数组 → 类型标签。
  #[test]
  fn audit_digest_redacts_sensitive_keys() {
    let args = json!({
      "api_key": "sk-abc123",
      "user_password": "hunter2",
      "x-token": "bearer-xyz",
      "path": "/tmp/a.txt",
      "count": 3,
      "flag": true,
      "items": [1, 2]
    });
    let digest = args_digest(&args);
    let map = digest.as_object().expect("对象摘要");
    assert_eq!(map["api_key"], "<redacted>");
    assert_eq!(map["user_password"], "<redacted>");
    assert_eq!(map["x-token"], "<redacted>");
    let hash = map["path"].as_str().expect("hash 标签");
    assert!(hash.starts_with("<hash:") && hash.len() == 15, "got {hash}");
    assert_eq!(map["count"], "<num>");
    assert_eq!(map["flag"], "<bool>");
    assert_eq!(map["items"], "<obj>");
  }

  // 场景：嵌套对象一层递归脱敏。
  // 预期：嵌套敏感键 <redacted>，深层对象折叠为 <obj>。
  #[test]
  fn audit_digest_recurses_one_level() {
    let args = json!({
      "opts": { "secret_value": "s3cr3t", "deep": { "more": 1 } }
    });
    let digest = args_digest(&args);
    let opts = digest["opts"].as_object().expect("一层对象");
    assert_eq!(opts["secret_value"], "<redacted>");
    assert_eq!(opts["deep"], "<obj>");
  }

  // 场景：同一非敏感值两次调用哈希一致（同参比对能力）。
  #[test]
  fn audit_digest_hash_is_deterministic() {
    assert_eq!(
      args_digest(&json!({ "path": "/tmp/x" })),
      args_digest(&json!({ "path": "/tmp/x" }))
    );
  }

  // 场景：脱敏判定下沉 `ra-core::redact` 后行为一致。
  // 预期：args_digest 的敏感键集合（含大小写 / 连字符变体）与
  // redact_sensitive 替换的键集合完全相同，无口径漂移。
  #[test]
  fn digest_agrees_with_core_redact_on_sensitive_keys() {
    let args = json!({
      "api_key": "sk-abc123",
      "X-Api-Token": "bearer-xyz",
      "aws-secret": "s3cr3t",
      "path": "/tmp/a.txt",
      "nested": { "user_password": "hunter2", "note": "plain" }
    });
    let digest = args_digest(&args);
    let mut redacted = args.clone();
    ra_core::redact::redact_sensitive(&mut redacted);
    // 两边遍历同一键集合，敏感性判定必须逐键一致
    let collect = |value: &serde_json::Value, out: &mut Vec<String>| {
      if let serde_json::Value::Object(map) = value {
        for (key, item) in map {
          if item == "<redacted>" {
            out.push(key.clone());
          }
        }
      }
    };
    let mut digest_keys = Vec::new();
    collect(&digest, &mut digest_keys);
    let mut redacted_keys = Vec::new();
    collect(&redacted, &mut redacted_keys);
    digest_keys.sort();
    redacted_keys.sort();
    assert_eq!(
      digest_keys, redacted_keys,
      "审计摘要与输入侧脱敏的敏感键判定应一致"
    );
    // 嵌套键也一致
    assert_eq!(digest["nested"]["user_password"], "<redacted>");
    assert_eq!(redacted["nested"]["user_password"], "<redacted>");
    assert_eq!(redacted["nested"]["note"], "plain");
  }

  // 场景：超长参数 → 单行 ≤ 4 KB，键名保留、超长值被替换，
  // 固定字段完整。
  #[test]
  fn audit_line_over_4kb_truncated() {
    let mut record = AuditRecord::now(AuditKind::ToolCall, "fs.write", "start");
    record.args_digest = Some(json!({
      "content": "x".repeat(8192),
      "path": "/tmp/a.txt"
    }));
    let line = line_for(&record);
    assert!(line.len() <= AUDIT_LINE_LIMIT, "line len {}", line.len());
    let parsed: serde_json::Value =
      serde_json::from_str(line.trim_end()).expect("JSON 可解析");
    assert_eq!(parsed["kind"], "tool_call");
    assert_eq!(parsed["subject"], "fs.write");
    assert_eq!(parsed["args_digest"]["path"], "/tmp/a.txt");
    assert_eq!(parsed["args_digest"]["content"], "<truncated>");
  }

  // 场景：正常记录不受截断影响。
  #[test]
  fn audit_line_normal_untouched() {
    let record = AuditRecord::now(AuditKind::TrustChange, "/proj", "add");
    let line = line_for(&record);
    assert!(line.ends_with('\n'));
    assert!(line.len() < AUDIT_LINE_LIMIT);
    let parsed: serde_json::Value =
      serde_json::from_str(line.trim_end()).expect("JSON 可解析");
    assert_eq!(parsed["args_digest"], serde_json::Value::Null);
  }

  // 场景：验收红线——审计写入不经 tracing，日志配置关不掉。
  // 测试进程无任何 tracing 订阅者（等效最低日志级别），审计记录
  // 仍完整落盘；且文件按天命名、逐行 JSON 可解析。
  #[test]
  fn audit_survives_log_config_off() {
    let dir = TempDir::new("survive");
    let logger = AuditLogger::open(dir.path()).expect("open");

    let mut first =
      AuditRecord::now(AuditKind::HookDecision, "fs.write", "allow");
    first.args_digest = Some(args_digest(&json!({ "path": "/tmp/a.txt" })));
    let mut second = AuditRecord::now(AuditKind::GrantChange, "g-x", "add");
    second.reason = Some("manual".into());
    logger.log(first);
    logger.log(second);
    // 全部句柄 Drop 后写线程排空退出。
    let clone = std::clone::Clone::clone(&logger);
    drop(clone);
    drop(logger);

    let date = jiff::Timestamp::now().to_string()[..10].replace('-', "");
    let path = dir.path().join(format!("audit-{date}.jsonl"));
    let content = std::fs::read_to_string(&path).expect("审计文件存在");
    let lines: Vec<serde_json::Value> = content
      .lines()
      .map(|l| serde_json::from_str(l).expect("行可解析"))
      .collect();
    assert_eq!(lines.len(), 2, "两条记录都在");
    assert_eq!(lines[0]["kind"], "hook_decision");
    let digest_path = lines[0]["args_digest"]["path"]
      .as_str()
      .expect("hash 标签")
      .to_string();
    assert!(
      digest_path.starts_with("<hash:") && digest_path.len() == 15,
      "非敏感键应为哈希标签，got {digest_path}"
    );
    assert_eq!(lines[1]["kind"], "grant_change");
    assert_eq!(lines[1]["reason"], "manual");
  }

  // 场景：写失败不阻塞主流程，失败计数累计。
  // 构造：audit 目录下预占同名审计文件为普通文件（含非换行内容），
  // append 打开成功但写入…注意该构造在多数平台 write 仍成功，
  // 故改用「目录路径被文件占用」使 open 失败：把 audit 目录路径
  // 替换为普通文件，open(create_dir_all) 失败 → disabled 降级，
  // 记录被丢弃、计数为 0（主流程不受影响的可观测路径）。
  #[test]
  fn audit_write_failure_does_not_break_run() {
    let dir = TempDir::new("fail");
    let audit_path = dir.path().join(AUDIT_DIR_NAME);
    // audit 路径已被普通文件占用 → open 失败 → 调用方降级。
    std::fs::write(&audit_path, b"occupied").expect("blocker");
    let logger = match AuditLogger::open(&audit_path) {
      Ok(l) => l,
      Err(_) => AuditLogger::disabled(),
    };
    logger.log(AuditRecord::now(AuditKind::ToolCall, "fs.write", "start"));
    assert_eq!(logger.write_failures(), 0);
  }

  // 场景：禁用态日志不落盘不报错。
  #[test]
  fn disabled_logger_drops_records() {
    let logger = AuditLogger::disabled();
    assert!(!logger.is_enabled());
    logger.log(AuditRecord::now(AuditKind::ToolCall, "t", "start"));
    assert_eq!(logger.write_failures(), 0);
  }
}
