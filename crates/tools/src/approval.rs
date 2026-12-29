//! 人工审批（HITL）通道：请求 / 决策类型与链尾风险策略。
//!
//! before 钩子链返回 `Ask` 时，manager 经 [`ApprovalChannel`] 向交互面
//! 发起审批并等待决策（挂起）；未装配通道（`ToolContext::approval`
//! 为 `None`）时维持 fail-closed 拒绝，行为与非交互模式一致。
//!
//! 通道抽象由本 crate 定义、宿主（REPL / TUI / RPC / HTTP）实现：
//! - 通知（观察副本）由宿主自行广播给界面；
//! - 决策经 [`ApprovalChannel::request`] 的回执返回；
//! - 即席授权（`Approve { grant }`）的落盘由通道实现方完成，manager
//!   只按回执收敛执行。
//!
//! `None` 回执语义：通道故障（交互面掉线、回执通道关闭），调用方必须
//! 按 fail-closed 拒绝处理，不得重试等待、不得放行。

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::Value;

/// 审批等待默认超时：到期 fail-closed 拒绝（reason 标注超时）。
///
/// 独立于钩子的 [`crate::hook::DEFAULT_HOOK_TIMEOUT`]——审批等待是
/// 人工交互节奏，不受钩子 5 秒预算约束。
pub const DEFAULT_APPROVAL_TIMEOUT: Duration = Duration::from_secs(120);

/// 同一审批请求的改参（`Edit`）校验失败默认上限，超限 fail-closed 拒绝。
pub const DEFAULT_MAX_EDIT_RETRIES: usize = 3;

/// 审批展示视图的最大字节数（超出截断并附省略标记）。
///
/// 与审计单行上限同量级；展示视图面向人工决策，超长参数截断展示。
pub const ARGS_DISPLAY_MAX_BYTES: usize = 4096;

/// 展示视图的敏感键清单：命中的键值打码为 `***`。
///
/// 与审计侧「键名摘要」规则相互独立：审计只留键名哈希（无值可泄），
/// 展示视图需要值可读（否则审批者只能盲批），因此敏感键打码、
/// 非敏感键原文展示。
pub const SENSITIVE_KEYS: &[&str] = &[
  "password",
  "passwd",
  "secret",
  "token",
  "api_key",
  "apikey",
  "authorization",
  "credential",
  "credentials",
  "private_key",
  "access_key",
];

/// 人类参与提问的候选选项上限（TUI 用数字键 `1`..`9` 直接选择）。
pub const MAX_HUMAN_OPTIONS: usize = 9;

/// 选项模式强制追加的自定义项文案：用户可输入自己的需求。
///
/// 模型提交 `options` 时，界面必须在候选末尾提供该项，保证用户永远
/// 不被模型预设选项框住。
pub const CUSTOM_OPTION: &str = "自定义（输入你的需求）";

/// 人类参与提问：由模型在不确定如何决策时发起。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HumanQuestion {
  /// 向用户展示的问题正文。
  pub question: String,
  /// 模型给出的候选选项；为空表示自由输入模式。
  ///
  /// 不含强制自定义项——展示端由 [`Self::display_options`] 统一补齐。
  pub options: Vec<String>,
}

impl HumanQuestion {
  /// 界面实际展示的选项列表：去重、剔除模型自带的自定义项，并在末尾
  /// **强制**追加 [`CUSTOM_OPTION`]（仅 `options` 非空时为选项模式）。
  pub fn display_options(&self) -> Vec<String> {
    if self.options.is_empty() {
      return Vec::new();
    }
    let mut out = Vec::with_capacity(self.options.len() + 1);
    for option in &self.options {
      let trimmed = option.trim();
      if !trimmed.is_empty()
        && !Self::is_custom_option(trimmed)
        && !out.iter().any(|existing: &String| existing == trimmed)
      {
        out.push(trimmed.to_string());
      }
    }
    out.push(CUSTOM_OPTION.to_string());
    out
  }

  /// 判断选项文案是否属于模型自带的「自定义」语义（避免重复展示）。
  pub fn is_custom_option(text: &str) -> bool {
    let lower = text.trim().to_ascii_lowercase();
    lower == "custom"
      || lower.contains("自定义")
      || lower.contains("自行输入")
      || lower.contains("输入你")
  }
}

/// 人工参与的回答回执。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HumanAnswer {
  /// 选中的预设选项；自定义输入或自由输入时为 `None`。
  pub selected: Option<String>,
  /// 最终回答文本（预设选项为选项原文；自定义 / 自由输入为用户键入）。
  pub text: String,
}

impl HumanAnswer {
  /// 选中一个预设选项。
  pub fn chosen(option: impl Into<String>) -> Self {
    let text = option.into();
    Self {
      selected: Some(text.clone()),
      text,
    }
  }

  /// 用户自定义输入或自由回答。
  pub fn custom(text: impl Into<String>) -> Self {
    Self {
      selected: None,
      text: text.into(),
    }
  }
}

/// 一次审批请求：工具执行前由 manager 构造并经通道发出。
///
/// 所有标识字段取自 [`crate::context::ToolContext`] 与当前调用；
/// `args_display` 是给审批者看的展示视图（敏感键打码、非敏感原文、
/// 4KB 截断），审计落盘仍走键名摘要，两套视图不可混用。
///
/// `question: Some(...)` 表示该请求是「人类参与提问」而非工具风险审批：
/// 由 `ask_user` 工具经 [`ApprovalChannel::ask`] 发出，等待
/// [`ApprovalOutcome::Answer`]。
#[derive(Debug, Clone)]
pub struct ApprovalRequest {
  /// 全局唯一请求标识，决策关联键（响应 / 审计 / 界面回显共用）。
  pub request_id: String,
  /// 会话键（Harness 层规范化键；服务模式为 `{actor}/{key}`）。
  pub session_key: String,
  /// 回合标识。
  pub run_id: Option<String>,
  /// 工具名。
  pub tool: String,
  /// 工具调用 ID。
  pub call_id: String,
  /// 参数展示视图：敏感键打码 `***`、非敏感键原文、超长截断。
  pub args_display: String,
  /// 改参预填建议（`ask_with_edit` 策略命中时由规则 `edit_suggestion`
  /// 提供；`ask` 恒为 `None`）。
  pub suggested_edit: Option<Value>,
  /// 触发审批的原因（策略 note / 钩子说明），供界面与审计展示。
  pub reason: String,
  /// 人类参与提问载荷；`None` 为普通工具风险审批。
  pub question: Option<HumanQuestion>,
}

/// 人工决策回执。
#[derive(Debug, Clone)]
pub enum ApprovalOutcome {
  /// 批准执行；`grant` 为即席授权指令（落盘由通道实现方完成）。
  Approve {
    /// 即席授权（仅本次 / 本会话 / TTL），`None` 表示不生成授权。
    grant: Option<GrantSpec>,
  },
  /// 拒绝执行；`note` 为人工备注，并入拒绝理由回灌模型。
  Deny {
    /// 人工备注。
    note: Option<String>,
  },
  /// 改参批准：以新参数重新过 schema 校验，失败保持挂起等待再次
  /// 决策，累计失败达上限后 fail-closed 拒绝。
  Edit {
    /// 改后的完整参数对象。
    args: Value,
    /// 人工备注。
    note: Option<String>,
  },
  /// 人类参与提问的回答（选项 / 自定义 / 自由输入）。
  Answer(HumanAnswer),
}

/// 即席授权的生成种类（由通道实现方转换为宿主授权记录）。
#[derive(Debug, Clone)]
pub enum GrantSpecKind {
  /// 仅本次：下次同类调用重新审批。
  Oneshot,
  /// 本会话：当前会话生命周期内同类调用免审批（会话关闭即失效，
  /// 重启时由宿主启动清理兜底）。
  Session,
  /// 限时：指定秒数内同类调用免审批。
  Ttl {
    /// 有效秒数。
    secs: u64,
  },
}

/// 即席授权指令：工具粒度（不含参数谓词），由通道实现方落盘。
#[derive(Debug, Clone)]
pub struct GrantSpec {
  /// 授权种类。
  pub kind: GrantSpecKind,
  /// 授权的工具名（精确匹配）。
  pub tool: String,
  /// 授权说明（写入授权记录的 note 字段）。
  pub note: Option<String>,
}

/// 审批通道抽象：宿主按交互形态实现，未装配 = `None`。
///
/// 实现要求 Send Future：`request` 在 manager 的工具批任务内 `.await`，
/// 该任务经 `tokio::spawn` 执行，Future 必须满足 `Send`；HTTP / RPC
/// 实现内部自有通道转发，不依赖调用方线程。
#[async_trait::async_trait]
pub trait ApprovalChannel: Send + Sync {
  /// 发出审批请求并等待决策（等待期即回合挂起）。
  ///
  /// # 返回
  ///
  /// - `Some(outcome)`：人工决策；
  /// - `None`：通道故障——调用方按 fail-closed 拒绝处理
  ///   （reason = `approval unavailable`），不得重试、不得放行。
  async fn request(&self, req: ApprovalRequest) -> Option<ApprovalOutcome>;

  /// 人类参与提问并等待回答（`req.question` 必须非空）。
  ///
  /// 默认返回 `None`（通道不支持 / 故障），`ask_user` 工具据此降级为
  /// 「无人工通道」提示，由模型自行决策继续。交互宿主覆写本方法，
  /// 复用 [`Self::request`] 的挂起 / 应答表，只接受
  /// [`ApprovalOutcome::Answer`] 回执。
  async fn ask(&self, req: ApprovalRequest) -> Option<HumanAnswer> {
    let _ = req;
    None
  }
}

/// 链尾风险策略评估动作。
///
/// 由 [`RiskPolicy`] 返回，manager 在注册钩子链全部走完且无
/// `Deny` / `Ask` 后单独评估（不占 `register_hook` 槽位）。
#[derive(Debug, Clone)]
pub enum RiskAction {
  /// 放行（无策略命中）。
  Allow,
  /// 拒绝执行（策略兜底，短路——此时已无后续钩子）。
  Deny {
    /// 拒绝理由（进 `is_error` 回灌）。
    reason: String,
  },
  /// 转人工审批（进入审批通道）。
  Ask {
    /// 改参预填建议（`ask_with_edit`）；`None` 即普通 `ask`。
    suggested_edit: Option<Value>,
    /// 策略说明（进审批卡片与审批请求）。
    note: Option<String>,
  },
}

/// 链尾风险策略：按配置规则对工具调用分级（allow / deny / ask /
/// ask_with_edit）。
///
/// 同步纯判定（无 IO）；宿主装配层把配置规则编译为实现该 trait 的
/// 实例并注入 manager。语义约定：
///
/// - **命中即停**：按规则声明顺序求值，首个命中决定动作；
/// - **授权不豁免策略**：`GrantHook` 的 `Allow` 不短路链，链尾策略
///   `Deny` 仍可拒绝已授权调用；
/// - **用户钩子只能收紧不能放宽**：用户钩子的 `Allow` 不阻止链尾
///   策略 `Deny` / `Ask`。
pub trait RiskPolicy: Send + Sync {
  /// 评估一次工具调用的策略动作；`None` 表示未命中任何规则。
  ///
  /// 返回 `Some(RiskAction::Allow)` 与 `None` 等价（均放行），
  /// 区别仅在于「显式 allow 规则命中」可留策略审计痕迹。
  fn evaluate(&self, tool: &str, args: &Value) -> Option<RiskAction>;
}

/// 一条已编译的风险策略规则（由宿主装配层从配置编译而来）。
///
/// `params` 谓词仅匹配**顶层键 + 字符串值**（嵌套与数组不支持）；
/// 值通配：`*` 全段任意、`前缀*` 前缀匹配、其余精确相等。
#[derive(Debug, Clone)]
pub struct RiskRule {
  /// 工具名（精确匹配，必填）。
  pub tool: String,
  /// 参数谓词：键 → 模式（空 = 不限参数）。
  pub params: Vec<(String, String)>,
  /// 命中后的动作种类。
  pub action: RiskActionKind,
  /// 改参预填建议：仅 `action = Ask` 且配置了 `edit_suggestion` 时
  /// 有值（`ask` 恒为 `None`；与 `params` 同结构但**原样填入**，
  /// 不做插值、无通配语义）。
  pub suggested_edit: Option<Value>,
  /// 策略说明（deny 理由与审批卡片展示）。
  pub note: Option<String>,
}

/// 规则动作种类：allow / deny / ask（`ask_with_edit` = `Ask` +
/// `suggested_edit: Some`，`ask` = `Ask` + `None`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RiskActionKind {
  /// 放行。
  Allow,
  /// 拒绝执行。
  Deny,
  /// 转人工审批。
  Ask,
}

/// 规则求值：按声明顺序求值、**命中即停**，未命中返回 `None`。
///
/// 谓词全部满足才命中；工具名精确匹配；参数谓词对顶层键求值
/// （缺失键不匹配）。拒绝理由组装：规则 `note` 优先，缺省用
/// `denied by risk policy rule for {tool}`。
pub fn evaluate_rules(
  rules: &[RiskRule],
  tool: &str,
  args: &Value,
) -> Option<RiskAction> {
  for rule in rules {
    if rule.tool != tool {
      continue;
    }
    // 参数谓词：全部满足才命中
    let matched = rule.params.iter().all(|(key, pattern)| {
      args
        .get(key)
        .and_then(Value::as_str)
        .is_some_and(|value| match_value(pattern, value))
    });
    if !matched {
      continue;
    }
    // 命中即停：首个命中的规则决定动作
    let action = match rule.action {
      RiskActionKind::Allow => RiskAction::Allow,
      RiskActionKind::Deny => RiskAction::Deny {
        reason: rule
          .note
          .clone()
          .unwrap_or_else(|| format!("denied by risk policy rule for {tool}")),
      },
      RiskActionKind::Ask => RiskAction::Ask {
        suggested_edit: rule.suggested_edit.clone(),
        note: rule.note.clone(),
      },
    };
    return Some(action);
  }
  None
}

/// 参数值通配匹配：`*` 全段、`前缀*` 前缀、其余精确相等。
fn match_value(pattern: &str, value: &str) -> bool {
  if pattern == "*" {
    return true;
  }
  if let Some(prefix) = pattern.strip_suffix('*') {
    return value.starts_with(prefix);
  }
  pattern == value
}

/// 请求标识计数器：`req-{unix_nanos}-{seq}`，进程内唯一即可。
static REQUEST_SEQ: AtomicU64 = AtomicU64::new(0);

/// 生成审批请求标识（进程内唯一；审计与决策靠 `request_id` 串联）。
pub fn next_request_id() -> String {
  let seq = REQUEST_SEQ.fetch_add(1, Ordering::Relaxed);
  let nanos = std::time::SystemTime::now()
    .duration_since(std::time::UNIX_EPOCH)
    .map(|d| d.as_nanos())
    .unwrap_or(0);
  format!("req-{nanos}-{seq}")
}

/// 生成参数展示视图：敏感键打码 `***`、非敏感键原文、超长截断。
///
/// 只处理顶层键（嵌套结构原样保留给 serde 序列化，与参数谓词的
/// 顶层匹配口径一致）；截断按字节计，避免多字节字符被劈开时
/// 以字符边界回退。
pub fn args_display(args: &Value) -> String {
  // 逐键替换敏感值，得到展示用副本
  let masked = match args {
    Value::Object(map) => {
      let mut out = serde_json::Map::with_capacity(map.len());
      for (key, value) in map {
        if is_sensitive_key(key) {
          out.insert(key.clone(), Value::String("***".to_string()));
        } else {
          out.insert(key.clone(), value.clone());
        }
      }
      Value::Object(out)
    }
    other => other.clone(),
  };

  let mut text = masked.to_string();
  if text.len() > ARGS_DISPLAY_MAX_BYTES {
    // 截断点回退到最近的字符边界，避免劈开多字节字符
    let mut end = ARGS_DISPLAY_MAX_BYTES;
    while end > 0 && !text.is_char_boundary(end) {
      end -= 1;
    }
    text = format!("{}…(truncated)", &text[..end]);
  }
  text
}

/// 判断键名是否命中敏感清单（小写化精确匹配）。
fn is_sensitive_key(key: &str) -> bool {
  let lower = key.to_ascii_lowercase();
  SENSITIVE_KEYS.contains(&lower.as_str())
}

#[cfg(test)]
mod tests {
  use serde_json::json;

  use super::*;

  // 场景：参数含敏感键与非敏感键。
  // 预期：敏感键值打码为 `***`，非敏感键值原文保留。
  #[test]
  fn args_display_masks_sensitive_values() {
    let args = json!({
      "path": "/etc/hosts",
      "api_key": "sk-super-secret",
      "Content": "hello"
    });
    let display = args_display(&args);
    assert!(display.contains("\"/etc/hosts\""));
    assert!(display.contains("\"***\""));
    assert!(display.contains("hello"));
    assert!(!display.contains("sk-super-secret"));
  }

  // 场景：参数超长（超过 4KB）。
  // 预期：截断并附省略标记，截断点不劈开多字节字符。
  #[test]
  fn args_display_truncates_oversized_args() {
    let args = json!({ "text": "汉".repeat(3000) });
    let display = args_display(&args);
    assert!(display.ends_with("(truncated)"));
    assert!(display.len() < ARGS_DISPLAY_MAX_BYTES + 32);
  }

  // 场景：非对象参数。
  // 预期：无键可打码，原样展示。
  #[test]
  fn args_display_non_object_passthrough() {
    assert_eq!(args_display(&json!("plain")), "\"plain\"");
  }

  // 场景：敏感键大小写变体。
  // 预期：小写化匹配，`ApiKey` 同样打码。
  #[test]
  fn args_display_matches_case_insensitive_keys() {
    let args = json!({ "ApiKey": "value" });
    assert!(args_display(&args).contains("***"));
  }

  // 场景：选项模式必须包含强制自定义项，去重并剔除模型自带的自定义项。
  // 预期：展示选项末尾恒为 CUSTOM_OPTION；空选项（自由输入）不追加选项。
  #[test]
  fn human_question_display_options_always_include_custom() {
    let question = HumanQuestion {
      question: "选哪种方案？".into(),
      options: vec![
        "方案 A".into(),
        "方案 A".into(),
        "自定义（由用户填写）".into(),
        "方案 B".into(),
      ],
    };
    assert_eq!(
      question.display_options(),
      vec!["方案 A", "方案 B", CUSTOM_OPTION]
    );

    let free = HumanQuestion {
      question: "请说明偏好".into(),
      options: vec![],
    };
    assert!(free.display_options().is_empty());
  }

  // 场景：请求标识唯一性。
  // 预期：连续生成不重复，前缀格式 `req-`。
  #[test]
  fn next_request_id_is_unique() {
    let a = next_request_id();
    let b = next_request_id();
    assert_ne!(a, b);
    assert!(a.starts_with("req-"));
    assert!(b.starts_with("req-"));
  }

  // 规则构造辅助：单条规则。
  fn rule(
    tool: &str,
    params: Vec<(&str, &str)>,
    action: RiskActionKind,
  ) -> RiskRule {
    RiskRule {
      tool: tool.to_string(),
      params: params
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect(),
      action,
      suggested_edit: None,
      note: None,
    }
  }

  // 场景：命中即停——首条命中的规则决定动作，后续规则不再评估。
  // 预期：第一条 ask 生效，即使第二条 deny 更靠后。
  #[test]
  fn evaluate_rules_first_match_wins() {
    let rules = vec![
      rule("fs.write", vec![("path", "/etc/*")], RiskActionKind::Ask),
      rule("fs.write", vec![], RiskActionKind::Deny),
    ];
    let args = json!({ "path": "/etc/hosts" });
    match evaluate_rules(&rules, "fs.write", &args) {
      Some(RiskAction::Ask {
        suggested_edit,
        note,
      }) => {
        assert!(suggested_edit.is_none());
        assert!(note.is_none());
      }
      other => panic!("expected Ask, got {other:?}"),
    }
  }

  // 场景：工具名精确匹配与参数谓词。
  // 预期：工具不匹配返回 None；谓词键缺失不命中；`*` 全段、
  // `前缀*` 前缀、精确值三种模式各自生效。
  #[test]
  fn evaluate_rules_tool_and_params_matching() {
    let rules = vec![rule(
      "fs.write",
      vec![("path", "/etc/*")],
      RiskActionKind::Ask,
    )];
    // 工具名不同 → None
    assert!(evaluate_rules(&rules, "fs.read", &json!({})).is_none());
    // 谓词键缺失 → 不命中
    assert!(evaluate_rules(&rules, "fs.write", &json!({})).is_none());
    // 前缀命中
    assert!(
      evaluate_rules(&rules, "fs.write", &json!({ "path": "/etc/x" }))
        .is_some()
    );
    // 非字符串值不命中
    assert!(
      evaluate_rules(&rules, "fs.write", &json!({ "path": 1 })).is_none()
    );

    // `*` 全段：任意字符串值命中
    let star = vec![rule("net.get", vec![("url", "*")], RiskActionKind::Allow)];
    assert!(
      evaluate_rules(&star, "net.get", &json!({ "url": "https://a" }))
        .is_some()
    );

    // 精确值
    let exact = vec![rule(
      "fs.rm",
      vec![("confirm", "yes")],
      RiskActionKind::Allow,
    )];
    assert!(
      evaluate_rules(&exact, "fs.rm", &json!({ "confirm": "yes" })).is_some()
    );
    assert!(
      evaluate_rules(&exact, "fs.rm", &json!({ "confirm": "no" })).is_none()
    );
  }

  // 场景：ask_with_edit 的建议传递。
  // 预期：Ask 规则的 suggested_edit 原样回传。
  #[test]
  fn evaluate_rules_carries_suggested_edit() {
    let suggestion = json!({ "path": "/tmp/ribo-out" });
    let rules = vec![RiskRule {
      tool: "fs.write".to_string(),
      params: vec![("path".to_string(), "/etc/*".to_string())],
      action: RiskActionKind::Ask,
      suggested_edit: Some(suggestion.clone()),
      note: Some("系统目录写入需人工确认".to_string()),
    }];
    let args = json!({ "path": "/etc/hosts" });
    match evaluate_rules(&rules, "fs.write", &args) {
      Some(RiskAction::Ask {
        suggested_edit,
        note,
      }) => {
        assert_eq!(suggested_edit, Some(suggestion));
        assert_eq!(note.as_deref(), Some("系统目录写入需人工确认"));
      }
      other => panic!("expected Ask with suggestion, got {other:?}"),
    }
  }

  // 场景：deny 理由组装——规则 note 优先，缺省按工具名兜底。
  #[test]
  fn evaluate_rules_deny_reason_from_note() {
    let noted = vec![RiskRule {
      tool: "fs.rm".to_string(),
      params: vec![],
      action: RiskActionKind::Deny,
      suggested_edit: None,
      note: Some("禁止删除".to_string()),
    }];
    match evaluate_rules(&noted, "fs.rm", &json!({})) {
      Some(RiskAction::Deny { reason }) => assert_eq!(reason, "禁止删除"),
      other => panic!("expected Deny, got {other:?}"),
    }

    let plain = vec![rule("fs.rm", vec![], RiskActionKind::Deny)];
    match evaluate_rules(&plain, "fs.rm", &json!({})) {
      Some(RiskAction::Deny { reason }) => {
        assert_eq!(reason, "denied by risk policy rule for fs.rm");
      }
      other => panic!("expected Deny, got {other:?}"),
    }
  }
}
