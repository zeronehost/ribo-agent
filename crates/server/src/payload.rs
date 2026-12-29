//! 请求体 / 查询参数模型（OpenAPI schema 的唯一来源）。

use serde::Deserialize;
use utoipa::ToSchema;

/// 会话键查询参数（`?stream=1`）。
#[derive(Debug, Deserialize)]
pub struct MessageQuery {
  /// `1` = 以 SSE 流式返回本回合事件；缺省或 `0` 为非流式。
  pub stream: Option<u8>,
}

/// 消息请求体。
#[derive(Debug, Deserialize, ToSchema)]
pub struct MessageBody {
  /// 用户消息文本；空白文本被 400 拒绝。
  pub text: String,
  /// 可选的父消息 id（分支续写锚点）。
  pub parent_id: Option<String>,
}

/// 模型切换请求体：provider 必填（服务端不替客户端
/// 猜默认 provider，避免跨配置歧义）。字段取 `Option` 以便在
/// handler 内统一回 400 + `validation.invalid_request`（axum 的
/// `Json` 提取器对缺字段默认回 422，错误 envelope 形态会不一致）。
#[derive(Debug, Deserialize, ToSchema)]
pub struct ModelBody {
  /// 目标 provider id；不得为空。
  pub provider: Option<String>,
  /// 目标模型 id；不得为空。
  pub model: Option<String>,
}

/// 快照打标请求体（`POST /v1/sessions/{key}/snapshot`）。
#[derive(Debug, Deserialize, ToSchema)]
pub struct SnapshotBody {
  /// 快照名；不得为空。
  pub name: Option<String>,
}

/// 回滚请求体（`POST /v1/sessions/{key}/rollback`）。
#[derive(Debug, Deserialize, ToSchema)]
pub struct RollbackBody {
  /// 目标节点 id 或快照名；不得为空。
  pub target: Option<String>,
}

/// 挂起运行期的消息注入请求体（`POST /v1/sessions/{key}/steer`）。
#[derive(Debug, Deserialize, ToSchema)]
pub struct SteerBody {
  /// 待注入文本；不得为空。
  pub text: Option<String>,
}

/// 即席授权指令（approve 决策的可选携带项；落盘由审批通道实现方完成）。
#[derive(Debug, Deserialize, ToSchema)]
pub struct ApprovalGrantBody {
  /// 授权种类：`oneshot`（仅本次）/ `session`（本会话）/ `ttl`（限时）。
  pub kind: Option<String>,
  /// 授权的工具名（精确匹配）；缺省时不落盘（无效授权）。
  pub tool: Option<String>,
  /// 授权说明（写入授权记录的 note 字段）。
  pub note: Option<String>,
  /// `kind = ttl` 时的有效秒数。
  pub secs: Option<u64>,
}

/// 审批决策请求体（`POST /v1/sessions/{key}/approvals/{request_id}`）。
#[derive(Debug, Deserialize, ToSchema)]
pub struct ApprovalBody {
  /// 决策动作：`approve` / `deny` / `edit` / `answer`（人类参与回答）。
  pub action: Option<String>,
  /// 人工备注：deny 并入拒绝理由回灌模型；edit 随参数一并传递。
  pub note: Option<String>,
  /// `action = edit` 时的改后完整参数对象。
  pub args: Option<serde_json::Value>,
  /// `action = approve` 时的即席授权指令（缺省 = 仅本次批准不落盘）。
  pub grant: Option<ApprovalGrantBody>,
  /// `action = answer` 时选中的预设选项（自定义 / 自由输入留空）。
  pub selected: Option<String>,
  /// `action = answer` 时的回答正文（自定义 / 自由输入必填）。
  pub answer: Option<String>,
}
