use super::*;

/// 将 wasmtime 错误分类为 [`WasmRuntimeError`]（用于 **instantiate**
/// 及加载期调用，含 start 段 trap）。
///
/// 分类顺序：① 结构化 Trap → ② 取消 trap → ③ epoch / 内存超限措辞 →
/// ④ **其余一律 Internal**（保守默认：计入熔断，暴露问题而非掩盖）。
///
/// 组件模型下 ACL / 配额拒绝不再走错误文本——它们是 WIT `result` 的
/// 类型化返回值，由 `component/host` 直接构造，不经过本分类器。
pub(crate) fn classify_wasmtime_error(e: wasmtime::Error) -> WasmRuntimeError {
  if let Some(classified) = classify_trap(&e) {
    return classified;
  }
  let root = e.root_cause().to_string();
  classify_both(e.to_string(), &root)
    .unwrap_or(WasmRuntimeError::Internal(root))
}

/// 将 **guest 函数调用期间**的 wasmtime 错误分类（与
/// [`classify_wasmtime_error`] 的差别仅在兜底分支）。
///
/// guest 代码在执行期 trap（`unreachable` / 除零 / 主动 trap 等）属于
/// **guest 自身的业务级失败**——按「trap →
/// `plugin.plugin_exec_failed`」映射为 [`WasmRuntimeError::GuestError`]，
/// 可回灌 LLM 自我修正；**不得**归 `Internal`（宿主故障、误计熔断）。
pub(crate) fn classify_guest_call_error(
  e: wasmtime::Error,
) -> WasmRuntimeError {
  if let Some(classified) = classify_trap(&e) {
    return classified;
  }
  let root = e.root_cause().to_string();
  classify_both(e.to_string(), &root)
    .unwrap_or(WasmRuntimeError::GuestError(root))
}

/// 对错误的两层消息（完整 Display 与 root cause）分别做
/// 取消 trap 与资源措辞匹配。文本前缀协议已退役。
pub(crate) fn classify_both(
  msg: String,
  root: &str,
) -> Option<WasmRuntimeError> {
  if is_cancel_message(&msg) || is_cancel_message(root) {
    return Some(WasmRuntimeError::Cancelled);
  }
  classify_resource(&msg).or_else(|| classify_resource(root))
}

/// `run_tool`：执行一次 WASM 插件工具（spawn_blocking 内新建 Stateless
/// Store → 组件实例化 → WIT `execute` 调用 → 读回类型化结果）。
///
/// 取消与超时：
///
/// - 每 Store 独立 `set_epoch_deadline(ticks)`（默认预算来自
///   `ToolManifest.timeout_hint`，默认 2s）；纯 CPU guest 死循环最迟
///   在自身预算到期时被 epoch 确定性中断，不影响其它 Store；
/// - 外层取消经 `ctx.signal()` 传播：host import 内 `select!` 响应；
///   外层 drop Future 时 `spawn_blocking` 线程不可取消，故 host import
///   必须响应 signal（否则最长占用一个超时周期）。
///
/// # Errors
///
/// 返回插件域错误码（按内部 `WasmRuntimeError` 分级映射）。
// 签名由 engine / component / linker / shared / acl / tool / args / ctx /
// plugin_id / timeout 十参，与 WasmPlugin::execute 的调用形态对齐；
// 参数打包成 struct 反而破坏文档契约，故记录理由后豁免参数数量检查。
#[allow(clippy::too_many_arguments)]
#[tracing::instrument(
  skip_all,
  fields(plugin_id = %plugin_id, tool_name = %tool,
         duration_ms = tracing::field::Empty,
         trap_reason = tracing::field::Empty)
)]
pub async fn run_tool(
  engine: &wasmtime::Engine,
  component: &Arc<Component>,
  linker: &Arc<wasmtime::component::Linker<HostState>>,
  shared: &Arc<crate::wasm::host::PluginShared>,
  acl: &PluginAcl,
  tool: &str,
  args: &serde_json::Value,
  ctx: &ra_tools::context::ToolContext,
  plugin_id: &str,
  timeout: Duration,
) -> ra_core::error::RiboResult<serde_json::Value> {
  // 准备：clone 进闭包（Send 边界在 spawn_blocking 入口）
  let started = std::time::Instant::now();
  let signal: CancellationToken = ctx.signal().clone();
  let engine = engine.clone();
  let component = component.clone();
  let linker = linker.clone();
  let shared = shared.clone();
  let acl = acl.clone();
  // WIT execute 签名 `(name: string, args-json: string) -> tool-outcome`：
  // args 以 JSON 字符串承载（信封语义不变，PDK 侧透明解包）。
  let args_json = serde_json::to_string(args).map_err(|e| {
    crate::error::plugin_exec_failed(
      plugin_id,
      tool,
      &format!("args encode: {e}"),
    )
  })?;
  let tool = tool.to_string();
  let plugin_id = plugin_id.to_string();
  let ticks = epoch_ticks_for(timeout);
  let deadline_ms = timeout.as_millis() as u64;
  // 闭包内自持一份（外层副本用于 await 后的错误映射，避免 move 冲突）
  let tool_in_task = tool.clone();
  let plugin_id_out = plugin_id.clone();

  let handle = tokio::task::spawn_blocking(
    move || -> Result<serde_json::Value, WasmRuntimeError> {
      // Store: !Send —— Store::new + instantiate + 执行全部在本线程内完成
      let state = HostState::new(
        acl,
        signal,
        plugin_id.clone(),
        tool_in_task.clone(),
        &shared,
      );
      let mut store = wasmtime::Store::new(&engine, state);
      store.set_epoch_deadline(ticks); // 每 Store 独立 deadline，互不影响
      store.limiter(|s| &mut s.limits); // 配置化内存上限，超限 -> Timeout
      // fuel 与 epoch 并行的第二道确定性中断（进程开关，OnceLock 后固定）
      if shared.config.enable_fuel {
        store
          .set_fuel(shared.config.fuel_limit)
          .map_err(|e| WasmRuntimeError::Internal(format!("set fuel: {e}")))?;
      }
      // 组件实例化（start 段 trap 按结构化 Trap / 资源措辞分类）
      let bindings = crate::wasm::component::bindings::Plugin::instantiate(
        &mut store, &component, &linker,
      )
      .map_err(classify_wasmtime_error)?;
      // WIT execute → tool-outcome（类型化结果，错误不再走文本前缀）
      let outcome = bindings
        .call_execute(&mut store, &tool_in_task, &args_json)
        .map_err(classify_guest_call_error)?;
      let result =
        crate::wasm::component::convert::tool_outcome_to_value(outcome);
      // guest 只能通过 `Err(String)` 把失败交给作者，原始拒绝事实只
      // 存在于 HostState：收口时据此还原宿主错误码 / 文案。
      match result {
        Err(WasmRuntimeError::GuestError(msg)) => match &store.data().denial {
          Some(HostDenial::Forbidden(cap)) => {
            Err(WasmRuntimeError::Forbidden(cap.clone()))
          }
          Some(HostDenial::ResponseTooLarge) => Err(
            WasmRuntimeError::GuestError(format!("response too large: {msg}")),
          ),
          None => Err(WasmRuntimeError::GuestError(msg)),
        },
        other => other,
      }
    },
  );

  let outcome = handle.await;
  // duration_ms 需手动 record（tracing::instrument 的 fields 只是占位）
  tracing::Span::current()
    .record("duration_ms", started.elapsed().as_millis() as u64);

  // 错误映射：WasmRuntimeError → 插件错误码
  match outcome {
    Ok(Ok(v)) => Ok(v),
    Ok(Err(WasmRuntimeError::Timeout(reason))) => {
      tracing::Span::current().record("trap_reason", reason.as_str());
      tracing::warn!(plugin = %plugin_id_out, trap_reason = %reason, "plugin execution timeout");
      Err(plugin_timeout(&plugin_id_out, &tool, deadline_ms, &reason))
    }
    Ok(Err(WasmRuntimeError::GuestError(reason))) => {
      tracing::Span::current().record("trap_reason", reason.as_str());
      // UTF-8 安全截断，完整错误只落日志
      Err(plugin_exec_failed(
        &plugin_id_out,
        &tool,
        &truncate_error(&reason, 4096),
      ))
    }
    Ok(Err(WasmRuntimeError::Forbidden(capability))) => {
      tracing::Span::current().record("trap_reason", capability.as_str());
      tracing::warn!(plugin = %plugin_id_out, tool = %tool, capability = %capability, "plugin capability denied");
      // 越权不计熔断（与 registry 的非计数白名单一致）
      Err(crate::error::plugin_forbidden(&plugin_id_out, &capability))
    }
    Ok(Err(WasmRuntimeError::Cancelled)) => {
      tracing::Span::current().record("trap_reason", "cancelled");
      tracing::warn!(plugin = %plugin_id_out, tool = %tool, "plugin execution cancelled");
      Err(ra_tools::error::cancelled(&tool)) // 复用 tool.cancelled（不计熔断）
    }
    Ok(Err(WasmRuntimeError::Internal(msg))) => {
      tracing::Span::current().record("trap_reason", msg.as_str());
      tracing::error!(plugin = %plugin_id_out, tool = %tool, reason = %msg, "plugin host internal error");
      Err(plugin_internal("run_tool", msg))
    }
    Err(e) => Err(plugin_internal("join error", e)),
  }
}
