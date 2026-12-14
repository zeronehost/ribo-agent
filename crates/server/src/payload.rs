//! 请求体 / 查询参数模型（OpenAPI schema 的唯一来源）。

use serde::Deserialize;
use utoipa::ToSchema;

/// 会话键查询参数（`?stream=1`）。
#[derive(Debug, Deserialize)]
pub struct MessageQuery {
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

/// 模型切换请求体（第 17 项）：provider 必填（服务端不替客户端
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
