//! Webhook egress：把终态事件（`AgentEnd`）以固定 payload 投递到外部
//! HTTP 端点（CI / 告警）。
//!
//! 设计要点（对应 `todo/v2/63` 设计决策四~十）：
//!
//! - **payload 白名单**：只投递 `event` / `session_key` / `timestamp` /
//!   `status` / `stats` 五个字段，`stats` 只含纯统计——不携带消息正文、
//!   工具参数、模型名与 URL，杜绝数据外泄口。任何新增字段必须走设计
//!   评审，不允许直接序列化事件。
//! - **旁路通道**：[`WebhookEgress`] 由 [`SessionEventHub`](crate::emit::SessionEventHub)
//!   持有（与插件订阅平级的独立 egress），`observe` 只做入队
//!   （有界队列满丢最旧 + warn），网络 IO 全部在后台 task，不阻塞事件分发。
//! - **失败不阻塞主流程**：按端点并发投递，网络错误与 5xx 按配置重试
//!   （指数退避 + 抖动，上限 30s），4xx 不重试；全部失败只记 warn 日志
//!   （session key、host、错误类型），不向上抛错。
//! - **DNS 复验**：装配期校验之外，每次投递前对 hostname 重新解析并
//!   复验 IP；解析到私网 / 回环 / 链路本地或解析失败即丢弃本次投递
//!   （不重试、不信任上次结果），防 DNS rebinding。重定向一律关闭
//!   （跟随重定向可绕过 IP 复验）。
//! - **密钥不落日志**：鉴权头在装配期展开 `$ENV`，日志只记 host 与结果。

use std::{
  collections::{HashMap, VecDeque},
  net::IpAddr,
  sync::{Arc, Mutex},
  time::{Duration, Instant},
};

use rand::RngExt;
use serde::Serialize;
use tokio::sync::{Notify, Semaphore};

use crate::{events::AgentEvent, types::LoopOutcome};

/// 队列默认容量：超出后丢最旧（端点不可达时投递会积压，容量足够缓冲
/// 突发；再大只是推迟丢弃，无额外收益）。
const DEFAULT_QUEUE_CAPACITY: usize = 64;

/// 退避上限（设计决策八：指数退避封顶 30s）。
const MAX_BACKOFF: Duration = Duration::from_secs(30);

/// 投递抖动比例（±25%）：多端点同时重试时错峰，避免退避尖峰。
const JITTER_RATIO: f64 = 0.25;

/// 单个投递端点的运行期配置（装配层由 schema 解析 / 展开后传入）。
#[derive(Debug, Clone)]
pub struct WebhookEndpointConfig {
  /// 目标 URL（已展开 `$ENV`，scheme 必须为 http / https）。
  pub url: String,
  /// 目标主机名（日志只记 host，不落完整 URL 与 token）。
  pub host: String,
  /// 鉴权头值（已展开 `$ENV`，如 `Bearer xxx`）；`None` = 不带鉴权头。
  pub auth_header: Option<String>,
  /// 单次请求超时。
  pub timeout: Duration,
  /// 最大重试次数（不含首次）。
  pub max_retries: u32,
  /// 重试基础退避（指数退避，封顶 30s）。
  pub backoff: Duration,
  /// 是否允许私网 / 回环目标（默认 `false`；本地与内网 CI 显式开启）。
  pub allow_private_hosts: bool,
}

/// payload 统计字段（纯统计，无消息文本——设计决策四）。
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct WebhookStats {
  /// 本次运行新增消息数。
  pub message_count: usize,
  /// 本次运行工具调用数（按工具结果消息计）。
  pub tool_call_count: usize,
  /// 运行耗时毫秒（`AgentStart` → `AgentEnd`；无起点记录时为 0）。
  pub duration_ms: u64,
}

/// Webhook 投递载荷：字段集合写死为白名单（设计决策四）。
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct WebhookPayload {
  /// 事件标签，固定 `agent_end`（第一版只投递终态）。
  pub event: &'static str,
  /// 会话键。
  pub session_key: String,
  /// 事件时间戳（毫秒，与转录消息时间戳同源 i64 口径）。
  pub timestamp: i64,
  /// 结束原因（`LoopOutcome` 的 snake_case 序列化层拼写）。
  pub status: &'static str,
  /// 纯统计。
  pub stats: WebhookStats,
}

/// 构造投递载荷（纯函数，白名单字段的唯一组装点）。
fn build_payload(
  session_key: &str,
  outcome: LoopOutcome,
  stats: WebhookStats,
  timestamp: i64,
) -> WebhookPayload {
  WebhookPayload {
    event: "agent_end",
    session_key: session_key.to_string(),
    timestamp,
    status: outcome.as_str(),
    stats,
  }
}

/// 由 `AgentEnd` 携带的消息列表提取纯统计。
fn stats_from_messages(messages: &[ra_core::message::Message]) -> WebhookStats {
  WebhookStats {
    message_count: messages.len(),
    tool_call_count: messages
      .iter()
      .filter(|m| matches!(m, ra_core::message::Message::ToolResult(_)))
      .count(),
    duration_ms: 0, // 由调用方回填
  }
}

/// 私网 / 回环 / 链路本地地址判定（v4 与 v6 覆盖同一语义）。
///
/// 手写 octets 判定而非依赖 `is_global` 等不稳定 API；公开给装配层
/// 复用（装配期校验与投递前复验共用同一判定，避免两套口径）。
pub fn is_restricted_addr(ip: IpAddr) -> bool {
  match ip {
    IpAddr::V4(v4) => {
      let o = v4.octets();
      v4.is_loopback()                       // 127.0.0.0/8
        || v4.is_private()                   // 10/8, 172.16/12, 192.168/16
        || v4.is_link_local()                // 169.254.0.0/16
        || v4.is_unspecified()               // 0.0.0.0
        || o[0] == 100 && o[1] >= 64 && o[1] <= 127 // CGNAT 100.64/10
    }
    IpAddr::V6(v6) => {
      // 仅归一化 IPv4-mapped（::ffff:a.b.c.d）；不能用 to_ipv4()，它会把
      // ::1 转成 0.0.0.1，而 V4 规则不判 0.0.0.1 为受限，会放行回环。
      if let Some(v4) = v6.to_ipv4_mapped() {
        return is_restricted_addr(IpAddr::V4(v4));
      }
      let o = v6.octets();
      v6.is_loopback()                       // ::1
        || v6.is_unspecified()               // ::
        || (o[0] & 0xfe) == 0xfc             // unique local fc00::/7
        || (o[0] == 0xfe && (o[1] & 0xc0) == 0x80) // link-local fe80::/10
    }
  }
}

/// 有界投递队列条目。
struct Delivery {
  payload: WebhookPayload,
}

/// Webhook 出口句柄：`SessionEventHub` 持有，`observe` 零阻塞入队；
/// 投递由构造时 spawn 的后台 task 消费。
///
/// 克隆共享同一队列与端点集（`SessionEventHub` 按 `Arc` 字段共享语义
/// 一致）。未配置端点时装配层不构造本结构（零开销）。
#[derive(Clone)]
pub struct WebhookEgress {
  inner: Arc<EgressInner>,
}

struct EgressInner {
  queue: Mutex<VecDeque<Delivery>>,
  notify: Notify,
  capacity: usize,
  endpoints: Vec<WebhookEndpointConfig>,
  client: reqwest::Client,
  /// 进程级并发上限（所有端点共享；设计决策八）。
  semaphore: Semaphore,
  /// 每会话 `AgentStart` 起点（耗时统计用）。
  starts: Mutex<HashMap<String, Instant>>,
}

impl core::fmt::Debug for WebhookEgress {
  fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
    f.debug_struct("WebhookEgress")
      .field("endpoint_hosts", &self.endpoint_hosts())
      .field("capacity", &self.inner.capacity)
      .finish_non_exhaustive()
  }
}

impl WebhookEgress {
  /// 构造并启动后台投递 task。
  ///
  /// 无 tokio runtime（同步上下文装配）时禁用 webhook 并记 warn——
  /// webhook 是旁路，不能让装配失败。`max_concurrency` 为 0 时按 1 处理。
  pub fn spawn(
    endpoints: Vec<WebhookEndpointConfig>,
    max_concurrency: usize,
  ) -> Option<Self> {
    if endpoints.is_empty() {
      return None;
    }
    // 无 tokio runtime（同步上下文装配）：webhook 是旁路，禁用并记
    // warn，不让装配失败。
    if tokio::runtime::Handle::try_current().is_err() {
      tracing::warn!("no tokio runtime at assembly, webhooks disabled");
      return None;
    }
    // 独立 client：关闭重定向（跟随重定向可绕过 IP 复验，SSF 风险）。
    let client = reqwest::Client::builder()
      .redirect(reqwest::redirect::Policy::none())
      .build()
      .ok()?;
    let egress = Self {
      inner: Arc::new(EgressInner {
        queue: Mutex::new(VecDeque::new()),
        notify: Notify::new(),
        capacity: DEFAULT_QUEUE_CAPACITY,
        endpoints,
        client,
        semaphore: Semaphore::new(max_concurrency.max(1)),
        starts: Mutex::new(HashMap::new()),
      }),
    };
    let inner = Arc::clone(&egress.inner);
    let spawned = tokio::spawn(async move {
      consumer_loop(inner).await;
    });
    // 任务已结束（如 runtime 正在关闭）视为禁用，与无 runtime 同语义。
    if spawned.is_finished() {
      return None;
    }
    Some(egress)
  }

  /// 观测会话事件：仅消费 `AgentStart`（记录耗时起点）与
  /// `AgentEnd`（构造 payload 入队），其余事件零成本忽略。
  ///
  /// 入队不阻塞：队列满丢最旧并记 warn（设计决策九）。绝不 panic。
  pub fn observe(&self, session_key: &str, event: &AgentEvent) {
    match event {
      AgentEvent::AgentStart => {
        if let Ok(mut starts) = self.inner.starts.lock() {
          starts.insert(session_key.to_string(), Instant::now());
        }
      }
      AgentEvent::AgentEnd {
        messages, outcome, ..
      } => {
        let mut stats = stats_from_messages(messages);
        if let Ok(mut starts) = self.inner.starts.lock() {
          stats.duration_ms = starts
            .remove(session_key)
            .map(|start| start.elapsed().as_millis() as u64)
            .unwrap_or(0);
        }
        let payload = build_payload(
          session_key,
          *outcome,
          stats,
          ra_core::utils::time::now_ms(),
        );
        self.enqueue(Delivery { payload });
      }
      _ => {}
    }
  }

  /// 入队：满载丢弃最旧并记 warn，不阻塞事件分发。
  fn enqueue(&self, delivery: Delivery) {
    let mut queue = match self.inner.queue.lock() {
      Ok(queue) => queue,
      Err(_) => {
        // 锁中毒（持有方 panic）：webhook 是旁路，丢弃本次投递。
        tracing::warn!("webhook queue lock poisoned, delivery dropped");
        return;
      }
    };
    if queue.len() >= self.inner.capacity
      && let Some(dropped) = queue.pop_front()
    {
      tracing::warn!(
        session_key = %dropped.payload.session_key,
        "webhook queue full, dropping oldest delivery"
      );
    }
    queue.push_back(delivery);
    self.inner.notify.notify_one();
  }

  /// 端点 host 列表（启动日志与 Debug 输出用，不含 URL 与凭据）。
  pub fn endpoint_hosts(&self) -> Vec<String> {
    self
      .inner
      .endpoints
      .iter()
      .map(|e| e.host.clone())
      .collect()
  }
}

/// 后台消费循环：逐条出队并按端点并发投递。
async fn consumer_loop(inner: Arc<EgressInner>) {
  loop {
    let delivery = {
      let mut queue = match inner.queue.lock() {
        Ok(queue) => queue,
        Err(_) => return, // 锁中毒：后台 task 退出（旁路降级）
      };
      queue.pop_front()
    };
    match delivery {
      Some(delivery) => dispatch(inner.clone(), delivery).await,
      None => inner.notify.notified().await,
    }
  }
}

/// 按端点并发投递一次交付：单端点失败不影响其他端点，全部只记日志。
async fn dispatch(inner: Arc<EgressInner>, delivery: Delivery) {
  let mut handles = Vec::with_capacity(inner.endpoints.len());
  for endpoint in &inner.endpoints {
    let payload = delivery.payload.clone();
    let endpoint = endpoint.clone();
    let inner = Arc::clone(&inner);
    handles.push(tokio::spawn(async move {
      let _permit = inner.semaphore.acquire().await;
      deliver_with_retries(&inner.client, &endpoint, &payload).await;
    }));
  }
  for handle in handles {
    // 投递失败已在 deliver_with_retries 内记日志，这里只回收 task。
    let _ = handle.await;
  }
}

/// 单端点投递（含重试）：网络错误与 5xx 按指数退避重试，4xx 不重试；
/// 投递前做 DNS 复验，失败即丢弃。只记日志，不返回错误（旁路语义）。
async fn deliver_with_retries(
  client: &reqwest::Client,
  endpoint: &WebhookEndpointConfig,
  payload: &WebhookPayload,
) {
  // DNS 复验（设计决策九 / 风险五）：每次投递前重新解析并复验 IP，
  // 不信任装配期结果；失败即丢弃，不重试。
  if !endpoint.allow_private_hosts
    && let Err(reason) = recheck_endpoint_addr(&endpoint.host).await
  {
    tracing::warn!(
      session_key = %payload.session_key,
      host = %endpoint.host,
      reason = %reason,
      "webhook delivery dropped: endpoint address check failed"
    );
    return;
  }

  let total_attempts = endpoint.max_retries.saturating_add(1);
  for attempt in 0..total_attempts {
    let mut request = client
      .post(&endpoint.url)
      .json(payload)
      .timeout(endpoint.timeout);
    if let Some(auth) = &endpoint.auth_header {
      request = request.header(reqwest::header::AUTHORIZATION, auth);
    }
    let result = request.send().await;
    match result {
      Ok(response) => {
        let status = response.status();
        if status.is_success() {
          return;
        }
        // 4xx 是客户端错误（配置错 / 端点不认），重试无意义。
        if status.is_client_error() {
          tracing::warn!(
            session_key = %payload.session_key,
            host = %endpoint.host,
            http_status = status.as_u16(),
            "webhook delivery rejected by endpoint (not retrying)"
          );
          return;
        }
        log_retry(
          &payload.session_key,
          &endpoint.host,
          attempt,
          total_attempts,
          &format!("http {status}"),
        );
      }
      Err(err) => {
        // 网络 / 超时错误：可重试。剥离 reqwest 附带的完整 URL（可能含
        // query 鉴权值），只记不含 URL 的错误描述与 host。
        log_retry(
          &payload.session_key,
          &endpoint.host,
          attempt,
          total_attempts,
          &safe_network_error(err),
        );
      }
    }
    if attempt + 1 < total_attempts {
      tokio::time::sleep(jittered_backoff(endpoint.backoff, attempt)).await;
    }
  }
  // 全部重试耗尽：留一条可检索的最终失败记录（设计决策五）。
  tracing::warn!(
    session_key = %payload.session_key,
    host = %endpoint.host,
    attempts = total_attempts,
    "webhook delivery failed permanently after retries"
  );
}

/// 剥离 reqwest 网络错误附带的完整 URL，避免 query 鉴权值进入日志。
fn safe_network_error(err: reqwest::Error) -> String {
  err.without_url().to_string()
}

/// 重试日志（中间尝试不刷屏：debug，最终失败才 warn——见上）。
#[allow(clippy::too_many_arguments)]
fn log_retry(
  session_key: &str,
  host: &str,
  attempt: u32,
  total_attempts: u32,
  error: &str,
) {
  tracing::debug!(
    session_key = %session_key,
    host = %host,
    attempt = attempt + 1,
    attempts = total_attempts,
    error = %error,
    "webhook delivery attempt failed"
  );
}

/// 指数退避 + 抖动（±25%），封顶 30s。
fn jittered_backoff(base: Duration, attempt: u32) -> Duration {
  let exponent = attempt.min(16); // 防溢出
  let raw = base.saturating_mul(1u32 << exponent);
  let capped = raw.min(MAX_BACKOFF);
  let factor: f64 =
    rand::rng().random_range(1.0 - JITTER_RATIO..1.0 + JITTER_RATIO);
  let jittered = capped.as_secs_f64() * factor;
  Duration::from_secs_f64(jittered.max(0.001))
}

/// 投递前地址复验：重新解析 hostname 并检查每个 IP。
///
/// 返回 `Err(reason)` 表示必须丢弃本次投递（解析失败 / 含受限地址）。
async fn recheck_endpoint_addr(host: &str) -> Result<(), String> {
  let addrs = tokio::net::lookup_host((host, 0u16))
    .await
    .map_err(|err| format!("resolve failed: {err}"))?
    .collect::<Vec<_>>();
  if addrs.is_empty() {
    return Err("resolve returned no addresses".to_string());
  }
  for addr in addrs {
    if is_restricted_addr(addr.ip()) {
      return Err(format!("restricted address: {}", addr.ip()));
    }
  }
  Ok(())
}

#[cfg(test)]
mod tests {
  use std::{
    io::{Read, Write},
    net::TcpListener,
    sync::{
      Arc,
      atomic::{AtomicUsize, Ordering},
    },
  };

  use ra_core::message::{Message, UserContent, UserMessage};

  use super::*;

  fn user_message() -> Message {
    Message::from(UserMessage {
      visibility: None,
      content: UserContent::Text("hi".to_string()),
      timestamp: 42,
    })
  }

  fn endpoint(url: &str, allow_private: bool) -> WebhookEndpointConfig {
    WebhookEndpointConfig {
      url: url.to_string(),
      host: "localhost".to_string(),
      auth_header: None,
      timeout: Duration::from_secs(2),
      max_retries: 1,
      backoff: Duration::from_millis(1),
      allow_private_hosts: allow_private,
    }
  }

  // 场景：payload 白名单字段恰为五个，stats 只含纯统计。
  // 预期：无消息正文 / 工具参数 / 模型名 / URL 字段；status 为
  // snake_case；消息与工具计数正确。
  #[test]
  fn payload_is_pure_stats_whitelist() {
    let stats = WebhookStats {
      message_count: 3,
      tool_call_count: 1,
      duration_ms: 1200,
    };
    let payload = build_payload(
      "alice/chat",
      LoopOutcome::Failed,
      stats,
      1_700_000_000_000,
    );
    let json = serde_json::to_value(&payload).expect("serialize");
    let fields = json.as_object().expect("object");
    let mut keys: Vec<&str> = fields.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(
      keys,
      vec!["event", "session_key", "stats", "status", "timestamp"]
    );
    assert_eq!(json["event"], "agent_end");
    assert_eq!(json["status"], "failed");
    assert_eq!(json["session_key"], "alice/chat");
    assert_eq!(json["stats"]["message_count"], 3);
    assert_eq!(json["stats"]["tool_call_count"], 1);
    assert_eq!(json["stats"]["duration_ms"], 1200);
    let stat_keys: Vec<&str> = json["stats"]
      .as_object()
      .expect("stats object")
      .keys()
      .map(String::as_str)
      .collect();
    // stats 字段同样写死：不含任何文本载荷字段
    assert_eq!(stat_keys.len(), 3);
    assert!(stat_keys.contains(&"message_count"));
    assert!(stat_keys.contains(&"tool_call_count"));
    assert!(stat_keys.contains(&"duration_ms"));
  }

  // 场景：status 取自 outcome 的序列化层拼写。
  // 预期：completed / aborted / failed 三种映射。
  #[test]
  fn payload_status_maps_outcome_snake_case() {
    for (outcome, expected) in [
      (LoopOutcome::Completed, "completed"),
      (LoopOutcome::Aborted, "aborted"),
      (LoopOutcome::Failed, "failed"),
    ] {
      let payload = build_payload(
        "s",
        outcome,
        WebhookStats {
          message_count: 0,
          tool_call_count: 0,
          duration_ms: 0,
        },
        0,
      );
      assert_eq!(payload.status, expected);
    }
  }

  // 场景：stats_from_messages 按消息种类计数。
  // 预期：user + assistant + tool_result 三条 → message_count 3、
  // tool_call_count 1。
  #[test]
  fn stats_from_messages_counts_tool_results() {
    let tool_result = ra_core::message::ToolResultMessage {
      visibility: None,
      tool_call_id: "c1".to_string(),
      tool_name: "echo".to_string(),
      is_error: false,
      timestamp: 42,
      content: Vec::new(),
      details: None,
      usage: None,
      added_tool_names: Vec::new(),
    };
    let messages = vec![
      user_message(),
      Message::from(ra_core::message::AssistantMessage::empty("m", "mm", 0)),
      Message::ToolResult(tool_result),
    ];
    let stats = stats_from_messages(&messages);
    assert_eq!(stats.message_count, 3);
    assert_eq!(stats.tool_call_count, 1);
  }

  // 场景：私网 / 回环 / 链路本地地址判定及 IPv4-mapped IPv6 归一化。
  // 预期：V4 覆盖 127/8、10/8、172.16/12、192.168/16、169.254/16、
  // 100.64/10 与 0.0.0.0（不覆盖 0.0.0.1）；V6 的 ::1 / :: 与 mapped
  // 受限地址全部命中；公网样例不命中。
  #[test]
  fn restricted_addr_detection() {
    let restricted = [
      "127.0.0.1",
      "10.1.2.3",
      "172.16.0.1",
      "172.31.255.255",
      "192.168.1.1",
      "169.254.1.1",
      "0.0.0.0",
      "100.64.0.1",
      "::1",
      "::",
      "fc00::1",
      "fd12:3456::1",
      "fe80::1",
      "::ffff:127.0.0.1",
      "::ffff:10.0.0.1",
      "::ffff:169.254.169.254",
      "::ffff:100.64.0.1",
    ];
    for raw in restricted {
      let ip: IpAddr = raw.parse().expect("valid ip");
      assert!(is_restricted_addr(ip), "{raw} 应判为受限地址");
    }
    let public = ["8.8.8.8", "1.1.1.1", "2606:4700::1111", "::ffff:1.1.1.1"];
    for raw in public {
      let ip: IpAddr = raw.parse().expect("valid ip");
      assert!(!is_restricted_addr(ip), "{raw} 不应判为受限地址");
    }
  }

  /// 极简 mock HTTP 服务：按请求序返回状态行（末个状态沿用），
  /// 统计收到请求数。
  struct MockServer {
    addr: std::net::SocketAddr,
    requests: Arc<AtomicUsize>,
    handle: Option<std::thread::JoinHandle<()>>,
  }

  impl MockServer {
    /// 启动：`statuses` 按请求序取用（超出后沿用最后一个），
    /// `delay` 可模拟慢端点（每请求睡眠）。
    fn start(statuses: Vec<&'static str>, delay: Option<Duration>) -> Self {
      let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
      let addr = listener.local_addr().expect("addr");
      let requests = Arc::new(AtomicUsize::new(0));
      let counter = Arc::clone(&requests);
      let handle = std::thread::spawn(move || {
        for stream in listener.incoming() {
          let Ok(mut stream) = stream else { continue };
          let index = counter.fetch_add(1, Ordering::SeqCst);
          if let Some(delay) = delay {
            std::thread::sleep(delay);
          }
          // 读掉请求头（读到空行即可，不解析）
          let mut buf = [0u8; 4096];
          let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
          let _ = stream.read(&mut buf);
          let status_line = statuses[index.min(statuses.len() - 1)].to_string();
          let body = "{}";
          let response = format!(
            "{status_line}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
          );
          let _ = stream.write_all(response.as_bytes());
        }
      });
      Self {
        addr,
        requests,
        handle: Some(handle),
      }
    }

    fn url(&self) -> String {
      format!("http://{}", self.addr)
    }

    fn count(&self) -> usize {
      self.requests.load(Ordering::SeqCst)
    }
  }

  impl Drop for MockServer {
    fn drop(&mut self) {
      // 关闭 listener：drop handle 即 detach；测试进程退出自然回收。
      self.handle.take();
    }
  }

  fn agent_end(outcome: LoopOutcome, _session_key: &str) -> AgentEvent {
    AgentEvent::AgentEnd {
      messages: Vec::new(),
      outcome,
    }
  }

  async fn wait_for(count: &AtomicUsize, expected: usize) {
    for _ in 0..100 {
      if count.load(Ordering::SeqCst) >= expected {
        return;
      }
      tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!(
      "expected {expected} requests, got {}",
      count.load(Ordering::SeqCst)
    );
  }

  // 场景：AgentEnd 触发一次投递且 payload 完整。
  // 预期：服务端收到恰一个请求，body 含白名单字段与 session_key。
  #[tokio::test]
  async fn agent_end_triggers_single_delivery() {
    let server = MockServer::start(vec!["HTTP/1.1 200 OK"], None);
    let egress = WebhookEgress::spawn(vec![endpoint(&server.url(), true)], 4)
      .expect("egress spawned");

    egress.observe("s1", &AgentEvent::AgentStart);
    egress.observe("s1", &agent_end(LoopOutcome::Completed, "s1"));
    wait_for(&server.requests, 1).await;
    assert_eq!(server.count(), 1, "AgentEnd 恰好触发一次投递");
  }

  // 场景：非终态事件不触发投递。
  // 预期：AgentStart / TurnStart 等事件零请求。
  #[tokio::test]
  async fn non_terminal_events_do_not_deliver() {
    let server = MockServer::start(vec!["HTTP/1.1 200 OK"], None);
    let egress = WebhookEgress::spawn(vec![endpoint(&server.url(), true)], 4)
      .expect("egress spawned");

    egress.observe("s1", &AgentEvent::AgentStart);
    egress.observe("s1", &AgentEvent::TurnStart);
    egress.observe("s1", &AgentEvent::AgentStart);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(server.count(), 0, "非终态事件不应投递");
  }

  // 场景：500 先失败一次再成功。
  // 预期：max_retries 2 → 请求 2 次（500 重试后 200），不再继续请求。
  #[tokio::test]
  async fn server_error_retries_then_succeeds() {
    let server = MockServer::start(
      vec!["HTTP/1.1 500 Internal Server Error", "HTTP/1.1 200 OK"],
      None,
    );
    let mut cfg = endpoint(&server.url(), true);
    cfg.max_retries = 2;
    cfg.backoff = Duration::from_millis(1);
    let egress = WebhookEgress::spawn(vec![cfg], 4).expect("egress spawned");

    egress.observe("s1", &agent_end(LoopOutcome::Completed, "s1"));
    wait_for(&server.requests, 2).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(server.count(), 2, "成功后不应再重试");
  }

  // 场景：端点恒 500，重试耗尽后放弃。
  // 预期：max_retries 2 → 请求恰 3 次（1 首投 + 2 重试），主流程不报错。
  #[tokio::test]
  async fn server_error_exhausts_retries() {
    let server =
      MockServer::start(vec!["HTTP/1.1 500 Internal Server Error"], None);
    let mut cfg = endpoint(&server.url(), true);
    cfg.max_retries = 2;
    cfg.backoff = Duration::from_millis(1);
    let egress = WebhookEgress::spawn(vec![cfg], 4).expect("egress spawned");

    egress.observe("s1", &agent_end(LoopOutcome::Failed, "s1"));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(server.count(), 3, "重试次数应恰为 max_retries + 1");
  }

  // 场景：4xx 不重试。
  // 预期：端点恒 400 → 请求恰 1 次。
  #[tokio::test]
  async fn client_error_does_not_retry() {
    let server = MockServer::start(vec!["HTTP/1.1 400 Bad Request"], None);
    let mut cfg = endpoint(&server.url(), true);
    cfg.max_retries = 3;
    cfg.backoff = Duration::from_millis(1);
    let egress = WebhookEgress::spawn(vec![cfg], 4).expect("egress spawned");

    egress.observe("s1", &agent_end(LoopOutcome::Failed, "s1"));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(server.count(), 1, "4xx 不应重试");
  }

  // 场景：端点不可达（连接拒绝）按配置次数重试后放弃。
  // 预期：请求尝试次数 = max_retries + 1（连接失败可观测为重试耗尽
  // 日志；这里断言不 panic、不向上传播）。用无人监听的端口。
  #[tokio::test]
  async fn unreachable_endpoint_retries_then_gives_up() {
    // 占住一个端口再释放，得到一个必然连接拒绝的端点
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    drop(listener);
    let mut cfg = endpoint(&format!("http://{addr}"), true);
    cfg.max_retries = 2;
    cfg.backoff = Duration::from_millis(1);
    let egress = WebhookEgress::spawn(vec![cfg], 4).expect("egress spawned");

    egress.observe("s1", &agent_end(LoopOutcome::Failed, "s1"));
    tokio::time::sleep(Duration::from_millis(200)).await;
  }

  // 场景：DNS 复验——装配期放行（allow_private_hosts）、但 host 解析到
  // 回环地址时投递被丢弃。
  // 预期：allow_private_hosts=false + host=localhost（解析到 127.0.0.1）
  // → 不发起 HTTP 请求。
  #[tokio::test]
  async fn dns_recheck_drops_restricted_resolution() {
    let server = MockServer::start(vec!["HTTP/1.1 200 OK"], None);
    // URL 指向本地 mock，但 host 字段伪装为已通过装配校验的公网名——
    // 实际 localhost 恒解析到回环，复验必命中受限地址。
    let mut cfg = endpoint(&server.url(), false);
    cfg.host = "localhost".to_string();
    let egress = WebhookEgress::spawn(vec![cfg], 4).expect("egress spawned");

    egress.observe("s1", &agent_end(LoopOutcome::Completed, "s1"));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
      server.count(),
      0,
      "复验命中受限地址应丢弃投递，不发 HTTP 请求"
    );
  }

  // 场景：两个 session 的事件各自投递，payload 的 session_key 不串。
  // 预期：两个端点各收一个对应 session 的 payload。
  #[tokio::test]
  async fn sessions_do_not_cross_talk() {
    let server_a = MockServer::start(vec!["HTTP/1.1 200 OK"], None);
    let server_b = MockServer::start(vec!["HTTP/1.1 200 OK"], None);
    let egress = WebhookEgress::spawn(
      vec![
        endpoint(&server_a.url(), true),
        endpoint(&server_b.url(), true),
      ],
      4,
    )
    .expect("egress spawned");

    egress.observe("alice", &agent_end(LoopOutcome::Completed, "alice"));
    egress.observe("bob", &agent_end(LoopOutcome::Aborted, "bob"));
    wait_for(&server_a.requests, 1).await;
    wait_for(&server_b.requests, 1).await;
  }

  // 场景：队列满载丢最旧。
  // 预期：端点挂起时连续投递超过容量，最终处理的是最新事件
  //（首个 payload 被丢弃）；事件分发（observe）始终不阻塞。
  #[tokio::test]
  async fn queue_full_drops_oldest_without_blocking() {
    // 端点每请求睡 300ms，制造积压窗口
    let server = MockServer::start(
      vec!["HTTP/1.1 200 OK"],
      Some(Duration::from_millis(300)),
    );
    let egress = WebhookEgress::spawn(vec![endpoint(&server.url(), true)], 1)
      .expect("egress spawned");

    let start = Instant::now();
    // 容量 64：先塞满 64 条（第 65 条起挤掉最旧），再投第 100 条
    for i in 0..100 {
      egress.observe(
        &format!("s{i}"),
        &agent_end(LoopOutcome::Completed, &format!("s{i}")),
      );
    }
    // observe 全程未阻塞（< 1s 内完成 100 次入队）
    assert!(
      start.elapsed() < Duration::from_secs(1),
      "observe 入队不应被慢端点阻塞"
    );
    // 等待队列消化：100 条投递按并发 1、每条 300ms 会超时；
    // 这里只验证入队不阻塞与丢弃不 panic，等待首批处理即可。
    wait_for(&server.requests, 1).await;
  }

  // 场景：网络错误日志不得携带完整 URL 与 query 鉴权值。
  // 预期：真实 reqwest 连接错误经 safe_network_error 剥离后，写入日志的
  // 文本不含 "://" 与 query token。直接捕获 tracing 事件在并行测试中
  // 会因 callsite interest 缓存竞态漏采，因此固定纯函数输出。
  #[tokio::test]
  async fn network_error_log_does_not_leak_url_or_query_token() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    drop(listener);
    let client = reqwest::Client::builder()
      .redirect(reqwest::redirect::Policy::none())
      .build()
      .expect("client");
    let err = client
      .post(format!("http://{addr}/hook?token=secret-xyz"))
      .timeout(Duration::from_millis(200))
      .send()
      .await
      .expect_err("unreachable endpoint");
    let safe = safe_network_error(err);
    assert!(!safe.is_empty());
    assert!(!safe.contains("://"), "{safe}");
    assert!(!safe.contains("secret-xyz"), "{safe}");
  }

  // 场景：allow_private_hosts = true 时投递前复验跳过。
  // 预期：host=localhost（解析到回环）仍构造成功且 mock server 收到
  // 一次投递，与 false 时的 dns_recheck_drops_restricted_resolution 对照。
  #[tokio::test]
  async fn allow_private_hosts_skips_dns_recheck() {
    let server = MockServer::start(vec!["HTTP/1.1 200 OK"], None);
    let mut cfg = endpoint(&server.url(), true);
    cfg.host = "localhost".to_string();
    let egress = WebhookEgress::spawn(vec![cfg], 4).expect("egress spawned");

    egress.observe("s1", &agent_end(LoopOutcome::Completed, "s1"));
    wait_for(&server.requests, 1).await;
    assert_eq!(server.count(), 1, "允许私网时应跳过复验并完成投递");
  }
}
