use super::*;

/// 装配警告浮层文本：非空返回带计数的逐条列表，空返回 `None`。
pub fn warnings_overlay_text(warnings: &[String]) -> Option<String> {
  if warnings.is_empty() {
    return None;
  }
  let mut text =
    format!("装配警告 {} 条（不影响运行，Esc 关闭）：\n", warnings.len());
  for warning in warnings {
    text.push_str(&format!("  - {warning}\n"));
  }
  Some(text)
}

/// 从工具调用参数（`ToolExecutionStart.args`）提取 `subagent` 的任务描述。
pub(crate) fn subagent_task_from_args(
  tool: &str,
  args: &serde_json::Value,
) -> Option<String> {
  if tool != "subagent" {
    return None;
  }
  args
    .get("task")
    .and_then(|v| v.as_str())
    .map(str::to_string)
}

/// 从工具结果 `details` 提取子代理 outcome 与子会话 key。
pub(crate) fn subagent_details(
  details: Option<&serde_json::Value>,
) -> (Option<String>, Option<String>) {
  let Some(details) = details else {
    return (None, None);
  };
  let outcome = details
    .get("outcome")
    .and_then(|v| v.as_str())
    .map(str::to_string);
  let session_key = details
    .get("subagent_session_key")
    .and_then(|v| v.as_str())
    .map(str::to_string);
  (outcome, session_key)
}

/// 组装子代理折叠元数据；仅 `subagent` 工具返回 `Some`。
pub(crate) fn subagent_meta(
  tool: &str,
  task: Option<String>,
  details: Option<&serde_json::Value>,
) -> Option<SubagentMeta> {
  if tool != "subagent" {
    return None;
  }
  let (outcome, session_key) = subagent_details(details);
  Some(SubagentMeta {
    task,
    outcome,
    session_key,
  })
}

/// 聚合真正有内容的推理文本；空白占位块（如 `"\n"`）视为无 think。
pub(crate) fn thinking_text(content: &[ra_core::message::Content]) -> String {
  content
    .iter()
    .filter_map(|b| match b {
      ra_core::message::Content::Thinking(t)
        if !t.content.trim().is_empty() =>
      {
        Some(t.content.as_str())
      }
      _ => None,
    })
    .collect::<Vec<_>>()
    .join("\n")
}

/// 取出并清除 `call_id` 对应的行数种子，结合结果元数据生成文件行数摘要。
pub(crate) fn take_lines_summary(
  pending: &mut std::collections::HashMap<String, ToolLinesSeed>,
  tool: &str,
  call_id: &str,
  details: Option<&serde_json::Value>,
  result_text: &str,
) -> Option<String> {
  let seed = pending.remove(call_id);
  file_lines_summary(tool, seed, details, result_text)
}

/// 审批卡片正文：请求详情 + 键位提示（渲染与测试共用构造）。
pub fn approval_card(req: &ra_tools::approval::ApprovalRequest) -> String {
  let mut text =
    format!("⛔ 待审批 {}（request_id: {}）\n", req.tool, req.request_id);
  if !req.reason.is_empty() {
    text.push_str(&format!("原因：{}\n", req.reason));
  }
  text.push_str(&format!("参数：{}\n", req.args_display));
  if let Some(suggestion) = &req.suggested_edit {
    text.push_str(&format!("改参建议：{suggestion}\n"));
  }
  text.push_str(
    "\n[y] 批准  [n] 拒绝  [s] 批准并生成本会话授权  [e] 改参批准\n（↑↓ / PgUp / PgDn 滚动；挂起期间回合等待；/stop 取消回合，超时 fail-closed）",
  );
  text
}

/// 设置通用浮层文本。
pub fn set_overlay(state: &mut AppState, text: impl Into<String>) {
  state.overlay_text = Some(text.into());
  state.overlay_scroll = 0;
}

/// 对话区可视行数（与 DialogView 的 Block 内高一致；未布局时退回终端高度）。
pub fn dialog_visible_rows(state: &AppState) -> usize {
  let height = if state.dialog_area.height > 0 {
    state.dialog_area.height
  } else {
    state.dialog_height
  };
  usize::from(height.saturating_sub(2).max(1))
}

/// 滚动 N 行（上滚脱离跟随，触底恢复跟随）。
///
/// 与绘制使用同一宽度（对话区有效宽），否则滚动上限错位。
pub fn scroll_by(state: &mut AppState, delta: i32) {
  let width = state.dialog_width;
  let total = render_helpers::refresh_line_cache(state, width) as i32;
  let visible = dialog_visible_rows(state) as i32;
  let max_offset = total.saturating_sub(visible).max(0);
  let scroll = &mut state.scroll;
  if delta < 0 {
    // 粘底态渲染端按 max_offset 定位，offset 字段可能仍停在旧值；
    // 首次上滚先同步到底部，避免一滚跳到顶部。
    let base = if scroll.follow_end {
      max_offset
    } else {
      scroll.offset as i32
    };
    scroll.follow_end = false;
    scroll.offset = (base - delta.unsigned_abs() as i32).max(0) as u16;
  } else {
    let next = (scroll.offset as i32).saturating_add(delta);
    scroll.offset = next.min(max_offset) as u16;
    if next >= max_offset {
      scroll.follow_end = true;
    }
  }
}

/// 翻页（页高 10 行，简单够用）。
pub fn scroll_page(state: &mut AppState, direction: i32) {
  scroll_by(state, direction * 10);
}

/// 广播 Lagged：丢弃本地基线（清流式指针 + 行数缓存），等待 `MessageStart` 重同步。
pub fn on_lagged(state: &mut AppState, skipped: u64) {
  state.chat.streaming_id = None;
  state.chat.streaming_thinking_id = None;
  state.scroll.clear_cache();
  state.chat.push(ChatBubbleBody::Assistant {
    text: format!("(已跳过 {skipped} 条事件，等待重同步)"),
    error: None,
  });
}
