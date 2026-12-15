//! 200 成功响应体模型（OpenAPI schema 的声明来源）。
//!
//! 请求体模型见 [`crate::payload`]，错误响应见 [`crate::error`]。本模块
//! 的 DTO 描述各端点成功响应的 JSON 形状；handler 直接序列化等价结构，
//! 字段命名与标签保持一致，避免文档与实际返回脱节。

use utoipa::ToSchema;

/// 停止请求结果：`stopped` 表示是否确有活动运行被打断。
#[derive(Debug, serde::Serialize, ToSchema)]
pub struct StoppedResponse {
  /// `true` 表示有一个活动运行接收了停止请求。
  pub stopped: bool,
}

/// 会话模型切换结果。
#[derive(Debug, serde::Serialize, ToSchema)]
pub struct ModelSwitchResponse {
  /// 切换后的 `provider/model` 显示名。
  pub model: String,
  /// 恒为 `true`：切换仅在会话内临时生效，重启回落装配默认。
  pub temporary: bool,
}

/// 会话内模型覆盖状态。
#[derive(Debug, serde::Serialize, ToSchema)]
pub struct SessionModelResponse {
  /// 覆盖的 provider id；未设置覆盖时为 `null`。
  pub provider: Option<String>,
  /// 覆盖的 model id；未设置覆盖时为 `null`。
  pub model: Option<String>,
  /// `true` 表示会话设置了临时模型覆盖。
  pub overridden: bool,
}

/// 审批决策回执。
#[derive(Debug, serde::Serialize, ToSchema)]
pub struct DecisionResponse {
  /// 恒为 `true`：决策已送达挂起的审批请求。
  pub decided: bool,
}

/// 快照创建回执。
#[derive(Debug, serde::Serialize, ToSchema)]
pub struct SnapshotSavedResponse {
  /// 已保存的快照名。
  pub name: String,
}

/// 单条命名快照记录。
#[derive(Debug, serde::Serialize, ToSchema)]
pub struct SnapshotEntry {
  /// 记录所在行号（从 1 起始）。
  pub line: usize,
  /// 快照名（允许重名）。
  pub name: String,
  /// 指向的节点 id，可直接作为回滚目标。
  pub node_id: String,
  /// 打标时间，Unix 毫秒时间戳。
  pub ts: i64,
  /// 固定为 `snapshot` 的溯源标记。
  pub run_id: String,
}

/// 回滚结果。
#[derive(Debug, serde::Serialize, ToSchema)]
pub struct RollbackResponse {
  /// 解析后的目标节点 id。
  pub target_node_id: String,
  /// 经快照名解析时的名字；node-id 直达时为 `null`。
  pub via_snapshot_name: Option<String>,
  /// 同名快照数（大于 1 表示回滚到最新一条）。
  pub duplicate_names: usize,
  /// 被放弃的分叉段消息数；0 表示只切活跃叶的 no-op。
  pub abandoned_messages: usize,
  /// 分支摘要文本；no-op 时为 `null`。
  pub summary_text: Option<String>,
}

/// 费用明细（镜像 core 的 `UsageCost` 序列化形状）。
#[derive(Debug, serde::Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct UsageCostView {
  /// 输入 token 费用。
  pub input: f64,
  /// 输出 token 费用。
  pub output: f64,
  /// 缓存读取 token 费用。
  pub cache_read: f64,
  /// 缓存写入 token 费用。
  pub cache_write: f64,
  /// 总费用。
  pub total: f64,
}

/// 用量明细（镜像 core 的 `Usage` 序列化形状）。
#[derive(Debug, serde::Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct UsageView {
  /// 输入 token 数。
  pub input: i64,
  /// 输出 token 数。
  pub output: i64,
  /// 命中缓存读取的 token 数。
  pub cache_read: i64,
  /// 写入缓存的 token 数。
  pub cache_write: i64,
  /// 上报的总 token 数。
  pub total_tokens: i64,
  /// 费用明细。
  pub cost: UsageCostView,
  /// 1 小时有效期缓存写入量；未上报时为 `null`。
  pub cache_write_1h: Option<i64>,
  /// 推理 token 数；未单独上报时为 `null`。
  pub reasoning: Option<i64>,
}

/// 工具维度用量（只含调用计数）。
#[derive(Debug, serde::Serialize, ToSchema)]
pub struct ToolUsageView {
  /// 调用总次数。
  pub calls: u64,
  /// 成功次数。
  pub succeeded: u64,
  /// 失败次数。
  pub failed: u64,
}

/// 会话累计用量快照。
///
/// 总量与模型维度为 [`UsageView`]，工具维度为 [`ToolUsageView`]。
#[derive(Debug, serde::Serialize, ToSchema)]
pub struct SessionUsageView {
  /// 全会话累计用量。
  pub total: UsageView,
  /// 实际执行模型名 → 该模型的累计用量。
  pub by_model: std::collections::BTreeMap<String, UsageView>,
  /// 工具名 → 该工具的调用计数。
  pub by_tool: std::collections::BTreeMap<String, ToolUsageView>,
}

/// 挂起运行期消息注入结果。
#[derive(Debug, serde::Serialize, ToSchema)]
pub struct SteeredResponse {
  /// `true` 表示确有活动运行接收了注入。
  pub injected: bool,
}

/// 会话消息视图，按 `role` 内部标签区分三种形态。
#[derive(Debug, serde::Serialize, ToSchema)]
#[serde(tag = "role", rename_all = "camelCase")]
pub enum MessageView {
  /// 用户消息。
  User {
    /// 纯文本字符串或多内容块数组。
    content: serde_json::Value,
    /// Unix 毫秒时间戳。
    timestamp: i64,
  },
  /// 助手消息。
  Assistant {
    /// 输出内容块数组（文本 / 思考 / 图片 / 工具调用）。
    content: serde_json::Value,
    /// 实际生成回复的模型标识。
    model: String,
    /// 提供方标识。
    provider: String,
    /// 本次回复的 token 用量与费用。
    usage: UsageView,
    /// 停止原因短名（如 `stop` / `tool_use`）。
    #[serde(rename = "stopReason")]
    stop_reason: String,
    /// Unix 毫秒时间戳。
    timestamp: i64,
    /// 提供方实际路由到的模型名；未透传时为 `null`。
    #[serde(rename = "responseModel")]
    response_model: Option<String>,
    /// 提供方响应 id；未透传时为 `null`。
    #[serde(rename = "responseId")]
    response_id: Option<String>,
    /// 错误描述；正常回复时为 `null`。
    #[serde(rename = "errorMessage")]
    error_message: Option<String>,
    /// 原始停止原因字符串；未透传时为 `null`。
    #[serde(rename = "rawStopReason")]
    raw_stop_reason: Option<String>,
    /// 是否结束本轮的透传标记；未透传时为 `null`。
    #[serde(rename = "endTurn")]
    end_turn: Option<bool>,
  },
  /// 工具结果消息。
  ToolResult {
    /// 对应的工具调用 id。
    #[serde(rename = "toolCallId")]
    tool_call_id: String,
    /// 工具名。
    #[serde(rename = "toolName")]
    tool_name: String,
    /// 结果是否为错误。
    #[serde(rename = "isError")]
    is_error: bool,
    /// Unix 毫秒时间戳。
    timestamp: i64,
    /// 结果内容块数组。
    content: serde_json::Value,
    /// 附加结构化细节；无则为 `null`。
    details: Option<serde_json::Value>,
    /// 工具内触发模型调用时的额外用量；无则为 `null`。
    usage: Option<UsageView>,
    /// 执行期间新发现的工具名列表。
    #[serde(rename = "addedToolNames")]
    added_tool_names: Vec<String>,
  },
}
