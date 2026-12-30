use super::*;

/// epoch tick：ticker 每 10ms 推进一次（精度需求固定，量化
/// 区间 `T ∈ [timeout, timeout + EPOCH_TICK]` 依赖此常量）。
pub(crate) const EPOCH_TICK: Duration = Duration::from_millis(10);

/// 由超时时长换算 epoch tick 数：**向上取整**。
///
/// floor 会把 15ms 算成 1 tick（=10ms），实际等待 < 请求的 15ms，
/// 超时断言测试会永远失败；ceil 保证「等待时长 ≥ 请求的 timeout」。
pub(crate) fn epoch_ticks_for(timeout: Duration) -> u64 {
  let tick = EPOCH_TICK.as_millis();
  timeout.as_millis().div_ceil(tick).max(1) as u64
}

/// 构建 wasmtime Engine：开启 epoch interruption（确定性中断的前提），
/// fuel 由配置读取（当前恒 false），组件模型恒开（组件-only）。
pub(crate) fn build_engine(
  runtime_cfg: &PluginRuntimeConfig,
) -> wasmtime::Result<wasmtime::Engine> {
  let mut cfg = wasmtime::Config::new();
  cfg.epoch_interruption(true); // 必须开启，否则 set_epoch_deadline 无效
  cfg.consume_fuel(runtime_cfg.enable_fuel);
  cfg.wasm_component_model(true); // 组件-only：单一 Engine 同时支持组件
  wasmtime::Engine::new(&cfg)
}

/// 组件缓存：以 wasm 字节内容的 blake3 哈希为键，与 Engine 同生命周期。
///
/// 内容哈希（而非路径）保证「同一份 wasm 从不同路径加载也能命中」；
/// blake3 为进程间稳定哈希，未来磁盘缓存不需改键。
/// 容量由 [`PluginRuntimeConfig::module_cache_capacity`] 注入，超限按
/// **LRU** 淘汰最久未使用的条目：
/// 恶意插件反复换字节加载会填充缓存，无上界即无界内存增长。
///
/// 组件-only 后缓存值直接是 `Arc<Component>`（无 core/component enum）。
pub struct CompiledCache {
  pub(crate) entries: Mutex<LruCache<[u8; 32], Arc<Component>>>,
}

/// 缓存临界区的 guard 别名（把 poison 处理收口在 [`CompiledCache::lock_entries`]）。
pub(crate) type EntriesGuard<'a> =
  MutexGuard<'a, LruCache<[u8; 32], Arc<Component>>>;

impl CompiledCache {
  pub(crate) fn new(capacity: usize) -> Self {
    // NonZeroUsize 不接受 0；进程配置保证 > 0，此处防御性兜底为 1。
    let cap = NonZeroUsize::new(capacity.max(1)).expect("non-zero capacity");
    Self {
      entries: Mutex::new(LruCache::new(cap)),
    }
  }

  /// 取缓存锁：poison 时返回错误而非 panic。
  ///
  /// mutex poison 意味着持锁线程曾在临界区内 panic，缓存内部结构可能已
  /// 损坏——不强行 `into_inner()` 恢复，而是把 poison 交给上层按错误路径
  /// 处理（graceful shutdown），避免 panic 在 spawn_blocking / 宿主 线程
  /// 中升级为进程级故障。
  pub(crate) fn lock_entries(&self) -> wasmtime::Result<EntriesGuard<'_>> {
    self.entries.lock().map_err(|e| {
      // 关键错误分支：缓存内部结构可能已损坏，记录后交上层走错误路径
      tracing::error!("module cache mutex poisoned");
      wasmtime::Error::msg(format!("module cache mutex poisoned: {e}"))
    })
  }

  /// 取缓存 Component；未命中则编译并写入缓存（多 host 对同一 wasm 只编译一次）。
  ///
  /// 编译在锁外进行（构建组件可能耗时，持锁会串行化所有插件加载）；
  /// 写回前二次检查，避免并发编译时同一 hash 被重复插入 / 覆盖。
  ///
  /// # Errors
  ///
  /// - 缓存锁 poisoned → `wasmtime::Error`（上层映射为 `plugin_internal`）；
  /// - 组件编译失败 → `wasmtime::Error`。
  pub(crate) fn get_or_compile(
    &self,
    engine: &wasmtime::Engine,
    wasm_bytes: &[u8],
  ) -> wasmtime::Result<Arc<Component>> {
    let hash = *blake3::hash(wasm_bytes).as_bytes();
    if let Some(c) = self.lock_entries()?.get(&hash) {
      return Ok(Arc::clone(c));
    }
    let component = Arc::new(Component::new(engine, wasm_bytes)?);
    let mut entries = self.lock_entries()?;
    if let Some(existing) = entries.get(&hash) {
      return Ok(Arc::clone(existing));
    }
    entries.put(hash, Arc::clone(&component));
    Ok(component)
  }

  /// 缓存条目数（仅测试用）。poison 时取回 guard 只读长度——断言用途，
  /// 不执行插件代码，也不 panic。
  #[cfg(test)]
  pub(crate) fn len(&self) -> usize {
    self.entries.lock().unwrap_or_else(|e| e.into_inner()).len()
  }
}

impl core::fmt::Debug for CompiledCache {
  fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
    // Debug 绝不可 panic：若 panic 展开期间触发 Debug（如 unwrap_err
    // 打印错误值），二次 panic 会直接 abort 进程。poison 时只报告标记，
    // 不读取可能不一致的缓存内容。
    match self.entries.lock() {
      Ok(entries) => f
        .debug_struct("CompiledCache")
        .field("len", &entries.len())
        .field("cap", &entries.cap().get())
        .finish(),
      Err(_) => f
        .debug_struct("CompiledCache")
        .field("poisoned", &true)
        .finish(),
    }
  }
}

/// 进程级单例：Engine + 唯一 epoch 推进线程 + CompiledCache + 运行参数。
///
/// 职责边界：
///
/// - `engine`：编译 / 实例化配置，供所有 Store 共享；
/// - `compiled_cache`：blake3 内容为键的 Component 缓存（与 engine 同生命周期）；
/// - 后台 ticker：本类型唯一的「时钟」职责（独立 OS 线程，见 `start`）。
///
/// **禁令**：`engine.increment_epoch()` 只允许出现在 `start` 的
/// 线程闭包中；`WasmPluginHost::new()` / `load()` / 取消路径 / host
/// function / `run_tool` 内一律禁止调用。
pub struct PluginRuntime {
  /// 共享 Engine（`epoch_interruption(true)` + `wasm_component_model(true)` 已开启）。
  pub engine: wasmtime::Engine,
  /// 全局 Component 缓存（多 host 共享，同一 wasm 只编译一次）。
  pub compiled_cache: CompiledCache,
  /// 进程级运行参数（内存 / storage / 限流 / fuel），全 host 共享。
  pub cfg: PluginRuntimeConfig,
  /// 进程级共享 HTTP client（连接池 / DNS 守卫构造一次，所有插件复用）。
  /// 每插件各建一个 client 会让连接池按插件数碎片化，且重复构建守卫。
  pub http_client: Arc<reqwest::Client>,
}

impl core::fmt::Debug for PluginRuntime {
  fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
    f.debug_struct("PluginRuntime")
      .field("cfg", &self.cfg)
      .finish()
  }
}

impl PluginRuntime {
  /// 全局唯一入口（`OnceLock` 单例）。
  ///
  /// **不可重试语义（有意为之）**：一旦初始化返回 `Err`，
  /// `OnceLock` 会**永久缓存该错误**，整个进程无法恢复——epoch 基础
  /// 设施是进程级前提，初始化失败意味着运行环境不可用，应定位根因而
  /// 非靠重试掩盖。
  pub fn global() -> ra_core::error::RiboResult<&'static PluginRuntime> {
    static RUNTIME: std::sync::OnceLock<
      ra_core::error::RiboResult<PluginRuntime>,
    > = std::sync::OnceLock::new();
    // RiboError: Clone（source 为 Arc 持有），失败时可安全取出错误副本
    RUNTIME
      .get_or_init(Self::start)
      .as_ref()
      .map_err(Clone::clone)
  }

  /// 实际初始化：构建 Engine 并 spawn 唯一的 epoch 推进线程。
  ///
  /// ticker 是**进程级后台线程**：用独立 OS 线程 + `thread::sleep`
  /// （不绑定任何 tokio runtime，避免 `OnceLock` 里的 task 绑定首个
  /// 短生命周期测试 runtime）；`JoinHandle` 有意丢弃（detached）——
  /// `OnceLock` 保证全进程只会 spawn 一个，不提供
  /// stop / shutdown（撤销 `shutdown_for_test`：停 ticker 后
  /// 单例无法重启会导致后续同进程测试假死）。
  pub(crate) fn start() -> ra_core::error::RiboResult<Self> {
    // 初始化：进程参数仅此处构造一次（OnceLock 后不可变）
    let cfg = PluginRuntimeConfig::from_env();
    let engine = build_engine(&cfg)
      .map_err(|e| plugin_internal("engine init failed", e))?;
    // HTTP client 同样是进程级基础设施：一次构造，所有插件共享同一连接池
    let http_client = Arc::new(crate::wasm::hostfns::build_http_client()?);

    // 后台 ticker：唯一 epoch 推进者
    let e = engine.clone();
    std::thread::Builder::new()
      .name("ra-plugins-epoch-ticker".into())
      .spawn(move || {
        loop {
          std::thread::sleep(EPOCH_TICK);
          e.increment_epoch(); // 唯一调用点，实现禁令
        }
      })
      .map_err(|e| plugin_internal("epoch ticker thread spawn", e))?;

    Ok(Self {
      engine,
      compiled_cache: CompiledCache::new(cfg.module_cache_capacity),
      cfg,
      http_client,
    })
  }
}

/// host import 侧的类型化拒绝记录（本次 execute 内）。
///
/// 组件 ABI 把 ACL / URL 策略 / 配额拒绝作为 WIT `result` 错误值返回
/// guest，guest 再以 `Err(String)` 交给工具作者——原始拒绝原因在
/// guest 侧被抹平。宿主在 host import 内顺手记录到当前 `HostState`，
/// `run_tool` 收口时据此把 guest 的 `GuestError` 还原为
/// `plugin.plugin_forbidden` / "response too large" 语义。
///
/// 仅存在于当前 Store 的 `HostState`（每次 execute 新建），不跨调用
/// 存活，也不会串味到其它并发工具。
#[derive(Clone, Debug)]
pub enum HostDenial {
  /// 能力未授予 / URL 策略拒绝（不计熔断）。
  Forbidden(String),
  /// HTTP 响应体超上限（业务级，可回灌 LLM）。
  ResponseTooLarge,
}

/// Store 的 data：所有 host function 的访问入口。
///
/// 每次 execute 新建，但插件级共享状态经 `Arc<PluginShared>` 跨调用
/// 存活（storage / 限流器 / 连接池不被 Stateless Store 重置）。
/// 约束：`Send + 'static`（编译期断言见本模块测试）。
pub struct HostState {
  /// 本插件被授予的能力集合（含单工具收紧后的内存覆写）。
  pub acl: PluginAcl,
  /// 取消信号（`ctx.signal().clone()` 传入；host function 内响应）。
  pub signal: CancellationToken,
  /// 插件 ID（log / 错误 context 用）。
  pub plugin_id: String,
  /// 当前工具短名（log / 错误 context 用）。
  pub tool_name: String,
  /// HTTP 客户端（进程级单例的 Arc，连接池跨插件 / 跨调用复用）。
  pub client: Arc<reqwest::Client>,
  /// 插件级 storage（跨 Stateless Store 存活）。
  pub storage: Arc<Storage>,
  /// 插件级日志限流器。
  pub log_limiter: Arc<LogRateLimiter>,
  /// 内置 ResourceLimiter：线性内存上限（默认 32MB，可被插件收紧）
  /// 与单 Store 实例数上限（组件模型下 > 1，见 [`HostState::new`]）。
  pub limits: wasmtime::StoreLimits,
  /// 本次 execute 内 host import 侧最近一次类型化拒绝（详见
  /// [`HostDenial`]）；`run_tool` 收口时据此还原错误语义。
  pub denial: Option<HostDenial>,
}

impl HostState {
  /// 装配 HostState：内存上限取 `min(插件覆写, 进程默认)`（第二级 min，
  /// 只能收紧；配置注入，不新增 run_tool 参数）。
  pub fn new(
    acl: PluginAcl,
    signal: CancellationToken,
    plugin_id: String,
    tool_name: String,
    shared: &Arc<crate::wasm::host::PluginShared>,
  ) -> Self {
    let cfg = &shared.config;
    let mem_cap = acl
      .memory_limit_bytes
      .map_or(cfg.memory_limit_bytes, |v| v.min(cfg.memory_limit_bytes));
    // 一次 `instantiate` 不只创建一个 instance：component wrapper、
    // guest core module、canonical ABI 适配层都计入 wasmtime 的 instance
    // 配额。限额 4 覆盖当前组件结构，同时阻止单个 Store 内的恶意
    // 嵌套实例化放大。
    let limits = wasmtime::StoreLimitsBuilder::new()
      .memory_size(mem_cap)
      .instances(4)
      .build();
    Self {
      acl,
      signal,
      plugin_id,
      tool_name,
      client: Arc::clone(&shared.client),
      storage: Arc::clone(&shared.storage),
      log_limiter: Arc::clone(&shared.log_limiter),
      limits,
      denial: None,
    }
  }

  /// 取 owned 快照，供 host function 闭包在 `&mut caller` 之前调用：
  /// 消除 `caller.data()` 不可变借用与 `&mut caller` 的借用冲突。
  /// 字段均为 Clone 且共享底层资源（非深拷贝）。
  pub fn snapshot(&self) -> HostStateSnapshot {
    HostStateSnapshot {
      acl: self.acl.clone(),
      signal: self.signal.clone(),
      plugin_id: self.plugin_id.clone(),
      tool_name: self.tool_name.clone(),
      client: Arc::clone(&self.client),
      storage: Arc::clone(&self.storage),
      log_limiter: Arc::clone(&self.log_limiter),
    }
  }
}

/// host function 闭包专用的 owned 快照。
///
/// `func_wrap` 闭包里先 `snapshot()` 取 owned 数据，`caller` 的不可变
/// 借用即结束，之后 `&mut caller` 合法（NLL 不总能证明生命周期不重叠，
/// 显式快照彻底消除 E0502）。
#[derive(Clone, Debug)]
pub struct HostStateSnapshot {
  /// 本插件被授予的能力集合。
  pub acl: PluginAcl,
  /// 取消信号。
  pub signal: CancellationToken,
  /// 插件 ID。
  pub plugin_id: String,
  /// 当前工具短名。
  pub tool_name: String,
  /// HTTP 客户端（共享进程级连接池）。
  pub client: Arc<reqwest::Client>,
  /// 插件级 storage。
  pub storage: Arc<Storage>,
  /// 插件级日志限流器。
  pub log_limiter: Arc<LogRateLimiter>,
}

/// runtime 层与 `RiboError` 之间的中间错误类型（spawn_blocking 闭包返回）。
///
/// 不引入第二套对外错误类型：出 `run_tool` 时全部映射为插件域错误码。
#[derive(Debug)]
pub(crate) enum WasmRuntimeError {
  /// 系统级：epoch 到期 / 内存超限（`trap_reason` 记录来源）。
  Timeout(String),
  /// 业务级：guest 返回错误 / ABI 违约 / guest 自身 trap（可回灌 LLM）。
  GuestError(String),
  /// 越权：host import 记录了类型化拒绝（不计熔断）。
  Forbidden(String),
  /// 取消：host function 内 signal 触发。
  Cancelled,
  /// 宿主内部：Linker / instantiate / join / Engine / host 侧内存读写失败。
  Internal(String),
}

/// 取 wasmtime 错误消息里的 trap 载荷。
///
/// wasmtime 的 trap 消息形如 `"wasm trap: <payload>"`（可能包 backtrace /
/// cause 链）。取**第一个** `"wasm trap: "` 之后的全部内容；没有该标记
/// 时返回 `None`（普通 wasmtime 错误，如 epoch / 内存超限）。用 `find`
/// 而非 `rfind`：payload 是 trap 函数传入的原串，契约上不含
/// `"wasm trap: "` 本身，取第一个即可。
///
/// 仅用于「取消执行」这一个 trap 通道的消息识别。
pub(crate) fn trap_payload(msg: &str) -> Option<&str> {
  msg
    .find("wasm trap: ")
    .map(|i| &msg[i + "wasm trap: ".len()..])
}

/// 线性内存超限的判定。
///
/// **禁止裸 `contains("memory")`**：宿主自造的
/// `plugin_internal("guest memory export missing")` 同样含 "memory"，
/// 裸匹配会把宿主内部错误判成 Timeout（漏计熔断）。只认 wasmtime 的
/// 内存超限措辞候选集合——措辞随版本变化，锁定版本后按实测收敛，
/// 并以回归测试钉住。
pub(crate) fn is_memory_limit_message(msg: &str) -> bool {
  const MARKERS: [&str; 4] = [
    "out of memory",
    "memory limit",
    "memory_limit",
    "exceeds memory limits",
  ];
  MARKERS.iter().any(|m| msg.contains(m))
}

/// epoch 到期判定（措辞候选集合，随版本收敛）。
///
/// wasmtime 50 实测：epoch interruption 触发的是预定义
/// `Trap::Interrupt`（Display 为 `"wasm trap: interrupt"`）；
/// 同时保留旧版措辞候选，锁定版本后按实测收敛。
pub(crate) fn is_epoch_exhausted_message(msg: &str) -> bool {
  msg.contains("wasm trap: interrupt")
    || msg.contains("epoch_exhausted")
    || msg.contains("epoch deadline exceeded")
}

/// 第零层分类：wasmtime 结构化 [`Trap`](wasmtime::Trap)。
///
/// wasmtime 50 的 `wasmtime::Error`（anyhow 兼容）可在错误链中
/// `downcast_ref::<Trap>()`；遍历整条链而非只看 top-level，兼容
/// `Func::call` 用 context 包裹 trap 的形态。结构化判定优先于字符串：
///
/// - `Trap::Interrupt`（epoch）/ `Trap::OutOfFuel`（fuel）→ Timeout
///   （资源限制，计入熔断、不计 guest 责任）；
/// - 其余预定义 trap（`unreachable` / 除零 / OOB 等）→ GuestError
///   （guest 自身业务失败，可回灌 LLM）。
///
/// 锁定的 wasmtime 50 不存在 `Trap::i32_exit_status`（WASI 层的 `I32Exit`
/// 与本宿主无关），故直接以 Trap 枚举变体判定，不做已废弃 API 的字符串模拟。
pub(crate) fn classify_trap(e: &wasmtime::Error) -> Option<WasmRuntimeError> {
  for cause in e.chain() {
    if let Some(trap) = cause.downcast_ref::<wasmtime::Trap>() {
      let reason = trap.to_string();
      return Some(match trap {
        wasmtime::Trap::Interrupt | wasmtime::Trap::OutOfFuel => {
          WasmRuntimeError::Timeout(reason)
        }
        _ => WasmRuntimeError::GuestError(reason),
      });
    }
  }
  None
}

/// 唯一保留的 trap 通道：host import 内检查 `signal.is_cancelled()` 后
/// trap，语义为「中止执行」而非业务结果。
///
/// 必须**完全相等**匹配（裸消息或经 [`trap_payload`] 剥离后相等）——
/// 不得用全文 `contains`：guest 业务文本里的 "cancelled" 字样会被误判
/// 为取消、误杀整个并行工具批。
pub(crate) fn is_cancel_message(msg: &str) -> bool {
  msg == "cancelled" || trap_payload(msg) == Some("cancelled")
}

/// 第二层分类：wasmtime 自身的 epoch / 内存超限措辞（候选集合）。
pub(crate) fn classify_resource(msg: &str) -> Option<WasmRuntimeError> {
  if is_epoch_exhausted_message(msg) || is_memory_limit_message(msg) {
    return Some(WasmRuntimeError::Timeout(msg.to_string()));
  }
  None
}
