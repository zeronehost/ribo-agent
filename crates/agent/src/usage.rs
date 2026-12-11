//! 按维度用量聚合与预算熔断。
//!
//! [`UsageLedger`] 是会话内存账本：每次助手消息产生时并入总量与模型维度，
//! 工具结果消息并入调用计数维度；同一会话跨回合累计，重启清零（账本级
//! 持久化未实现，账本只存活于进程内）。
//!
//! 预算检查在回合循环轮首进行，语义与 `max_iterations` 一致：超限时已产出
//! 消息保留在转录、可被续跑复用。费用用整数计价单位比较，避免浮点累加
//! 误差导致的临界误判；日志与错误只记数值，不记账单正文。

use std::{collections::BTreeMap, sync::Mutex};

use ra_core::message::Usage;

/// 费用整数化的缩放倍数：纳美元（1 USD = 10⁹ units）。
///
/// 单 token 成本常在 1e-8～1e-6 美元量级，放大后仍落在整数区间；f64 有效位
/// 约 15～16 位，累计到 1e7 美元（1e16 units）前不丢精度。取 1e9 而非更小
/// 倍数，是为保住 1e-8 量级的单 token 成本（×1e6 会截断为 0）。
pub const COST_SCALE: f64 = 1_000_000_000.0;

/// 把美元费用转为整数计价单位（纳美元），用于无浮点误差的阈值比较。
///
/// 非有限值（`NaN` / 无穷）按 0 处理，避免污染熔断判定。
pub fn cost_units(usd: f64) -> i128 {
  if !usd.is_finite() {
    return 0;
  }
  (usd * COST_SCALE).round() as i128
}

/// 工具维度用量：调用次数与成败计数（不记 token / cost）。
///
/// token 挂在助手消息上，并行批与缓存命中都让「工具维度 token」归因失真，
/// 因此该维度只做可靠度量的调用计数。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolUsage {
  /// 调用总次数。
  pub calls: u64,
  /// 成功次数。
  pub succeeded: u64,
  /// 失败次数（`is_error` 回灌）。
  pub failed: u64,
}

/// 账本快照：三维用量的只读视图，供 `/usage` 等消费方展示。
#[derive(Debug, Clone, Default)]
pub struct UsageSnapshot {
  /// 会话总量；`total_tokens` 为逐条助手消息累加值（非上报原值）。
  pub total: Usage,
  /// 模型维度（实际执行模型名 → 用量），按键序稳定输出。
  pub by_model: BTreeMap<String, Usage>,
  /// 工具维度（工具名 → 调用计数）。
  pub by_tool: BTreeMap<String, ToolUsage>,
}

/// 账本内部状态；由 [`UsageLedger`] 的 Mutex 保护。
#[derive(Debug, Default)]
struct LedgerState {
  total: Usage,
  by_model: BTreeMap<String, Usage>,
  by_tool: BTreeMap<String, ToolUsage>,
}

/// 会话内存账本：按总量 / 模型 / 工具三维聚合用量。
///
/// `&self` 即可写入（内部 `std::sync::Mutex`，与会话压缩统计同一并发纪律），
/// 便于从持有 `Arc<Session>` 的循环与门面两处访问。
#[derive(Debug, Default)]
pub struct UsageLedger {
  state: Mutex<LedgerState>,
}

impl UsageLedger {
  /// 创建空账本。
  pub fn new() -> Self {
    Self::default()
  }

  /// 并入一次助手消息的用量。
  ///
  /// `model` 取实际执行模型（优先 `response_model`，回落 `model`），使
  /// fallback / override 后的归因落到真正产生 token 的模型上。
  pub fn record_assistant(&self, usage: &Usage, model: &str) {
    let mut state = self.state.lock().expect("usage ledger lock");
    accumulate(&mut state.total, usage);
    let entry = state
      .by_model
      .entry(model.to_string())
      .or_insert_with(Usage::zero);
    accumulate(entry, usage);
  }

  /// 并入一次工具调用结果（成功 / 失败由 `is_error` 表达）。
  pub fn record_tool(&self, tool: &str, is_error: bool) {
    let mut state = self.state.lock().expect("usage ledger lock");
    let entry = state.by_tool.entry(tool.to_string()).or_default();
    entry.calls += 1;
    if is_error {
      entry.failed += 1;
    } else {
      entry.succeeded += 1;
    }
  }

  /// 读取当前三维快照。
  pub fn snapshot(&self) -> UsageSnapshot {
    let state = self.state.lock().expect("usage ledger lock");
    UsageSnapshot {
      total: state.total.clone(),
      by_model: state.by_model.clone(),
      by_tool: state.by_tool.clone(),
    }
  }
}

/// 把一份用量累加到目标上，并修正 `total_tokens` 为逐条累加值。
///
/// [`Usage::add`] 刻意不改写 `total_tokens`（那是提供方上报字段）；账本
/// 需要跨条累计，故在 `add` 后按每条的 `context_tokens()` 增量补写，
/// 使快照的 `total_tokens` 与 [`Usage::context_tokens`] 口径一致。
fn accumulate(target: &mut Usage, usage: &Usage) {
  let delta = usage.context_tokens();
  target.add(usage);
  target.total_tokens += delta;
}

/// 预算限额：三个维度，0 表示不限额。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BudgetConfig {
  /// 会话累计 token 上限（0 = 不限）。
  pub session_max_tokens: i64,
  /// 会话累计费用上限，单位美元（0 = 不限）。
  pub session_max_cost: f64,
  /// 单个模型累计 token 上限（0 = 不限）。
  pub model_max_tokens: i64,
}

/// 熔断命中的维度与数值描述（错误消息直接用它拼装，只含数值）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BudgetBreach {
  /// 形如 `session tokens 512000/500000` 的可解释描述。
  pub detail: String,
}

impl BudgetBreach {
  fn new(detail: impl Into<String>) -> Self {
    Self {
      detail: detail.into(),
    }
  }
}

impl BudgetConfig {
  /// 是否全部维度不限额（装配期可据此跳过检查）。
  pub fn is_unlimited(&self) -> bool {
    self.session_max_tokens <= 0
      && self.session_max_cost <= 0.0
      && self.model_max_tokens <= 0
  }

  /// 按当前快照与即将使用的模型检查三档限额。
  ///
  /// - `session_max_tokens` / `session_max_cost` 查会话总量；
  /// - `model_max_tokens` 只查 `current_model` 一个维度（轮首模型已确定），
  ///   切换模型后不受前者累计影响；
  /// - 费用未上报（累计 0）时 cost 维度不熔断，与「0 = 不限」语义一致。
  ///
  /// 返回首个命中的维度；检查顺序：会话 token → 模型 token → 会话费用。
  pub fn check(
    &self,
    snapshot: &UsageSnapshot,
    current_model: &str,
  ) -> Option<BudgetBreach> {
    let used_tokens = snapshot.total.context_tokens();
    if self.session_max_tokens > 0 && used_tokens >= self.session_max_tokens {
      return Some(BudgetBreach::new(format!(
        "session tokens {used_tokens}/{}",
        self.session_max_tokens
      )));
    }

    if self.model_max_tokens > 0
      && let Some(usage) = snapshot.by_model.get(current_model)
    {
      let model_tokens = usage.context_tokens();
      if model_tokens >= self.model_max_tokens {
        return Some(BudgetBreach::new(format!(
          "model {current_model} tokens {model_tokens}/{}",
          self.model_max_tokens
        )));
      }
    }

    // 费用整数化比较：未上报（0）与不限额（0）语义一致，均不熔断。
    if self.session_max_cost > 0.0
      && snapshot.total.cost.total > 0.0
      && cost_units(snapshot.total.cost.total)
        >= cost_units(self.session_max_cost)
    {
      return Some(BudgetBreach::new(format!(
        "session cost {:.6}/{:.6} USD",
        snapshot.total.cost.total, self.session_max_cost
      )));
    }

    None
  }
}

#[cfg(test)]
mod tests {
  use ra_core::message::UsageCost;

  use super::*;

  fn usage(tokens: i64, cost: f64) -> Usage {
    Usage {
      input: tokens,
      output: 0,
      cache_read: 0,
      cache_write: 0,
      total_tokens: 0,
      cost: UsageCost {
        total: cost,
        ..UsageCost::default()
      },
      ..Usage::zero()
    }
  }

  // 场景：cost 整数化按纳美元缩放，1e-8 量级单 token 成本不被截断。
  // 预期：1e-8 → 10 units；非有限值 → 0。
  #[test]
  fn cost_units_preserves_nanodollar_precision() {
    assert_eq!(cost_units(1e-8), 10);
    assert_eq!(cost_units(10.0), 10_000_000_000);
    assert_eq!(cost_units(f64::NAN), 0);
    assert_eq!(cost_units(f64::INFINITY), 0);
  }

  // 场景：三维聚合——两模型各记一条，总量等于两者之和，工具计数独立累积。
  // 预期：by_model 键序稳定，工具成功/失败计数正确。
  #[test]
  fn ledger_aggregates_three_dimensions() {
    let ledger = UsageLedger::new();
    ledger.record_assistant(&usage(100, 0.01), "gpt-4o");
    ledger.record_assistant(&usage(50, 0.02), "claude");
    ledger.record_tool("grep", false);
    ledger.record_tool("grep", true);
    ledger.record_tool("ls", false);

    let snapshot = ledger.snapshot();
    assert_eq!(snapshot.total.total_tokens, 150);
    assert_eq!(snapshot.total.cost.total, 0.03);
    assert_eq!(snapshot.by_model["gpt-4o"].total_tokens, 100);
    assert_eq!(snapshot.by_model["claude"].total_tokens, 50);
    assert_eq!(
      snapshot.by_tool["grep"],
      ToolUsage {
        calls: 2,
        succeeded: 1,
        failed: 1
      }
    );
    assert_eq!(snapshot.by_tool["ls"].calls, 1);
  }

  // 场景：逐条累加不漏中间轮次，且 total_tokens 不被上报原值覆盖。
  // 预期：总 token = 全部助手消息之和（口径修正的核心断言）。
  #[test]
  fn ledger_accumulates_every_assistant_message() {
    let ledger = UsageLedger::new();
    let mut first = usage(40, 0.0);
    first.total_tokens = 40; // 提供方上报总量：Usage::add 不会改写它
    ledger.record_assistant(&first, "m1");
    ledger.record_assistant(&usage(60, 0.0), "m1");
    let second = usage(0, 0.0);
    ledger.record_assistant(&second, "m1");

    let snapshot = ledger.snapshot();
    assert_eq!(snapshot.total.total_tokens, 100);
    assert_eq!(snapshot.total.context_tokens(), 100);
  }

  // 场景：零限额表示不限，cost 未上报不熔断。
  // 预期：全零配置 check 返回 None；小额 cost 限额遇 0 累计也不熔断。
  #[test]
  fn zero_limits_and_unreported_cost_never_fuse() {
    let ledger = UsageLedger::new();
    ledger.record_assistant(&usage(5000, 0.0), "m1");
    let snapshot = ledger.snapshot();

    assert!(BudgetConfig::default().is_unlimited());
    assert!(BudgetConfig::default().check(&snapshot, "m1").is_none());
    let cost_only = BudgetConfig {
      session_max_cost: 0.01,
      ..BudgetConfig::default()
    };
    assert!(cost_only.check(&snapshot, "m1").is_none());
  }

  // 场景：三个维度各自熔断，错误消息写明维度与数值。
  // 预期：会话 token / 单模型 token / 费用分别命中并给出可解释 detail。
  #[test]
  fn budget_check_reports_dimension_and_values() {
    let ledger = UsageLedger::new();
    ledger.record_assistant(&usage(400, 1.0), "m1");
    ledger.record_assistant(&usage(100, 0.5), "m2");
    let snapshot = ledger.snapshot();

    let session = BudgetConfig {
      session_max_tokens: 450,
      ..BudgetConfig::default()
    };
    assert_eq!(
      session.check(&snapshot, "m1").map(|b| b.detail),
      Some("session tokens 500/450".to_string())
    );

    let model = BudgetConfig {
      model_max_tokens: 350,
      ..BudgetConfig::default()
    };
    assert_eq!(
      model.check(&snapshot, "m1").map(|b| b.detail),
      Some("model m1 tokens 400/350".to_string())
    );
    // 只查当前模型：m2 累计 100 未超，切到 m2 后不熔断。
    assert!(model.check(&snapshot, "m2").is_none());

    let cost = BudgetConfig {
      session_max_cost: 1.0,
      ..BudgetConfig::default()
    };
    let breach = cost.check(&snapshot, "m1").expect("cost 熔断");
    assert!(breach.detail.starts_with("session cost 1.500000/1.000000"));
  }
}
