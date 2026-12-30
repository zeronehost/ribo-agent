use super::*;

impl Harness {
  /// 判断会话是否已有落盘记录（不创建会话）。
  ///
  /// 服务模式据此对不存在的会话键返回 404，避免 `session_messages`
  /// 的 `get_or_create` 语义把跨用户探测变成空会话创建。
  pub async fn session_exists(&self, key: &str) -> bool {
    self.store.exists(key).await
  }

  /// 列出全部**用户会话**键（内存 ∪ 磁盘，已排序）。
  ///
  /// 子代理会话（`kind = Subagent`）是内部派生的实现细节，不进入用户
  /// 会话列表；按 `kind` 过滤而非子串匹配，用户自定义含 `/sub/` 的
  /// 键不受影响。
  pub async fn list_sessions(&self) -> Vec<String> {
    self
      .provider
      .list_with_meta()
      .await
      .into_iter()
      .filter(|(_, meta)| meta.kind == SessionKind::User)
      .map(|(key, _)| key)
      .collect()
  }

  /// 请求取消某会话的当前运行。
  pub async fn stop(&self, key: &str) -> bool {
    self.agent.stop(key).await
  }

  /// 向运行中会话插队一条 steering 消息（人工干预入口）。
  ///
  /// 挂起审批期间 REPL / TUI 把普通 prompt 经此注入：审批决策返回后
  /// 回合继续，消息在下一次模型调用前生效。会话不存在或无活动运行
  /// 返回 `false`（不排队）。
  pub async fn steer(&self, key: &str, text: &str) -> bool {
    let message = ra_agent::traits::user_text_message(text);
    self.agent.steer(key, message).await
  }
}
