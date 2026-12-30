use super::*;

// 估算与切分辅助

/// 工具名 → 文件跟踪状态（白名单）；白名单外返回 `None` 不采集。
pub(crate) fn track_status_for(tool: &str) -> Option<FileTrackStatus> {
  match tool {
    "write" | "edit" => Some(FileTrackStatus::Modified),
    "read" | "glob" | "ls" => Some(FileTrackStatus::Seen),
    _ => None,
  }
}

/// 从工具调用参数中提取文件路径（`path` 优先，`target` 兜底）。
pub(crate) fn extract_path_arg(
  arguments: &serde_json::Value,
) -> Option<String> {
  for key in ["path", "target"] {
    if let Some(path) = arguments.get(key).and_then(serde_json::Value::as_str) {
      return Some(path.to_string());
    }
  }
  None
}

/// tracked files 的 Critical Context 提示文本（空表返回空串）。
pub(crate) fn tracked_files_hint(
  files: &BTreeMap<String, FileTrack>,
) -> String {
  if files.is_empty() {
    return String::new();
  }
  let list = files
    .iter()
    .map(|(path, track)| match track.status {
      FileTrackStatus::Modified => format!("{path} (modified)"),
      FileTrackStatus::Seen => path.clone(),
    })
    .collect::<Vec<_>>()
    .join(", ");
  format!("Files touched so far: {list}")
}

/// 把 tracked files 提示段追加到摘要指令尾部（空提示原样返回）。
pub(crate) fn append_tracked_files_hint(
  instruction: &str,
  hint: &str,
) -> String {
  if hint.is_empty() {
    instruction.to_string()
  } else {
    format!("{instruction}\n\n{hint}")
  }
}

/// 把结构化摘要 JSON 渲染为六段英文文本（与落盘 `summary` 字段同源）。
///
/// 六段标题即摘要 JSON 的六个字段；缺段或类型不符返回 `Err` →
/// `SummaryFailed` 回退滑窗，不产出残缺文本。`schema` 已在
/// `structured_call` 校验过一轮，此处是防御性二次检查（校验器与渲染
/// 不共享实现，失败路径必须收敛）。
pub(crate) fn render_summary(
  value: &serde_json::Value,
) -> Result<String, String> {
  let obj = value
    .as_object()
    .ok_or_else(|| "summary is not a JSON object".to_string())?;

  let str_field = |key: &str| -> Result<&str, String> {
    obj
      .get(key)
      .and_then(serde_json::Value::as_str)
      .ok_or_else(|| format!("missing string field '{key}'"))
  };
  let str_list = |key: &str| -> Result<Vec<String>, String> {
    let Some(items) = obj.get(key).and_then(serde_json::Value::as_array) else {
      return Err(format!("missing array field '{key}'"));
    };
    items
      .iter()
      .map(|item| {
        item
          .as_str()
          .map(str::to_string)
          .ok_or_else(|| format!("non-string item in '{key}'"))
      })
      .collect()
  };

  let goal = str_field("goal")?;
  let constraints = str_list("constraints")?;
  let progress = obj
    .get("progress")
    .and_then(serde_json::Value::as_object)
    .ok_or_else(|| "missing object field 'progress'".to_string())?;
  let progress_list = |key: &str| -> Result<Vec<String>, String> {
    let Some(items) = progress.get(key).and_then(serde_json::Value::as_array)
    else {
      return Err(format!("missing array field 'progress.{key}'"));
    };
    items
      .iter()
      .map(|item| {
        item
          .as_str()
          .map(str::to_string)
          .ok_or_else(|| format!("non-string item in 'progress.{key}'"))
      })
      .collect()
  };
  let done = progress_list("done")?;
  let in_progress = progress_list("in_progress")?;
  let blocked = progress_list("blocked")?;
  let key_decisions = str_list("key_decisions")?;
  let next_steps = str_list("next_steps")?;
  let critical_context = str_list("critical_context")?;

  let mut out = String::new();
  out.push_str(&format!("Goal: {goal}\n"));
  push_list_section(&mut out, "Constraints & Preferences", &constraints);
  out.push_str("Progress:\n");
  push_list_section(&mut out, "Done", &done);
  push_list_section(&mut out, "In Progress", &in_progress);
  push_list_section(&mut out, "Blocked", &blocked);
  push_list_section(&mut out, "Key Decisions", &key_decisions);
  push_list_section(&mut out, "Next Steps", &next_steps);
  push_list_section(&mut out, "Critical Context", &critical_context);
  Ok(out.trim_end().to_string())
}

/// 追加一个「标题 + 条目列表」段；条目为空时只保留标题行。
pub(crate) fn push_list_section(
  out: &mut String,
  title: &str,
  items: &[String],
) {
  out.push('\n');
  out.push_str(title);
  out.push_str(":\n");
  for item in items {
    out.push_str(&format!("- {item}\n"));
  }
}

/// 把消息序列划分为完整交互组（窗口保护的最小丢弃单位）。
///
/// 组边界保证 tool_call 与 result 同组同去留：
/// `[User 独立消息]`、`[Assistant(工具调用), 其全部 ToolResult]`、
/// `[无工具的独立 Assistant]`。返回升序 `(start, end)` 范围。
pub(crate) fn group_ranges(messages: &[Message]) -> Vec<(usize, usize)> {
  let mut groups = Vec::new();
  let mut index = 0;
  while index < messages.len() {
    let end = match &messages[index] {
      Message::User(_) | Message::ToolResult(_) => index + 1,
      Message::Assistant(assistant) => {
        let has_calls = assistant
          .content
          .iter()
          .any(|block| matches!(block, Content::ToolCall(_)));
        if has_calls {
          // 吸收后续连续 ToolResult（无工具调用的 assistant 后不会出现 TR）
          let mut end = index + 1;
          while end < messages.len()
            && matches!(messages[end], Message::ToolResult(_))
          {
            end += 1;
          }
          end
        } else {
          index + 1
        }
      }
    };
    groups.push((index, end));
    index = end;
  }
  groups
}

/// 按交互组从最早开始丢弃，直到估算不超限。
///
/// `keep_active_user` 为 true 时活动 User 组（最后一个 User 消息，由
/// 调用方确认位于输入内）恒保留；`keep_head` 为 true 时首组（增量路径
/// 的 previous-summary 块）恒保留。返回丢弃组数；`None` 表示可丢弃组
/// 删尽仍超限（超限必含被保留组），调用方应放弃摘要走安全回退。
pub(crate) fn truncate_by_groups(
  input: &mut Vec<Message>,
  limit: usize,
  keep_active_user: bool,
  keep_head: bool,
) -> Option<usize> {
  let active_user_index = if keep_active_user {
    input
      .iter()
      .rposition(|message| matches!(message, Message::User(_)))
  } else {
    None
  };
  let mut dropped = 0;
  loop {
    if estimate_tokens(input) <= limit {
      return Some(dropped);
    }
    let groups = group_ranges(input);
    // 最早的「可丢弃组」：不含活动 User，且非受保护头块
    let victim = groups
      .into_iter()
      .enumerate()
      .filter(|(group_index, (start, end))| {
        if keep_head && *group_index == 0 && *start == 0 {
          return false;
        }
        active_user_index.is_none_or(|active| active < *start || active >= *end)
      })
      .map(|(_, range)| range)
      .next();
    let Some((start, end)) = victim else {
      // 只剩受保护组仍超限：保留则超限、丢弃则失 Goal / 失增量基
      return None;
    };
    input.drain(start..end);
    dropped += 1;
  }
}

/// 可用摘要输入预算：窗口 − instruction 估算 − 输出预留 − 安全余量。
///
/// 为 0 表示窗口无法容纳摘要请求的基本构成，装配期 fail-fast。
pub(crate) fn usable_input_budget(
  window: u32,
  max_tokens: u32,
  instruction_estimate: usize,
) -> usize {
  (window as usize).saturating_sub(
    instruction_estimate
      .saturating_add(max_tokens as usize)
      .saturating_add(DEFER_SAFETY_MARGIN_TOKENS),
  )
}

/// 摘要 instruction 的 token 估算（窗口保护与输入上限统一规则）。
///
/// 全量 / 增量指令差异在此忽略（取较长者作保守估算），tracked files
/// 提示段的附加量由同一余量覆盖。
pub(crate) fn estimate_prompt_tokens_str(text: &str) -> usize {
  let content = Content::Text(TextContent {
    content: text.to_string(),
    signature: None,
  });
  ra_core::message::estimate_prompt_tokens(&[content])
}

/// 按加权字符规则估算 token（ASCII 0.25 / CJK 1.0 / 其他 0.5）。
pub use ra_core::message::estimate_context_tokens;

pub(crate) fn estimate_tokens(messages: &[Message]) -> usize {
  ra_core::message::estimate_context_tokens(messages)
}

/// 预计算消息序列的两侧配对完整性。
///
/// `prefix_safe[i]` = `messages[..i]` 内 tool_call 与 ToolResult 按 id
/// 一一配对（无悬空调用、无孤儿结果）；`recent_safe[i]` = `messages[i..]`
/// 同理。O(n) 两次扫描：pending 集合遇到配对即互相抵消。
pub(crate) fn compute_split_safety(
  messages: &[Message],
) -> (Vec<bool>, Vec<bool>) {
  let len = messages.len();
  let mut prefix_safe = vec![false; len + 1];
  let mut pending_calls: HashSet<&str> = HashSet::new();
  let mut pending_results: HashSet<&str> = HashSet::new();
  prefix_safe[0] = true;
  for (index, message) in messages.iter().enumerate() {
    match message {
      Message::Assistant(assistant) => {
        for block in &assistant.content {
          if let Content::ToolCall(call) = block {
            // result 已先行出现（乱序畸形序列）时抵消其孤儿标记
            if !pending_results.remove(call.id.as_str()) {
              pending_calls.insert(call.id.as_str());
            }
          }
        }
      }
      Message::ToolResult(result) => {
        if !pending_calls.remove(result.tool_call_id.as_str()) {
          pending_results.insert(result.tool_call_id.as_str());
        }
      }
      _ => {}
    }
    prefix_safe[index + 1] =
      pending_calls.is_empty() && pending_results.is_empty();
  }

  let mut recent_safe = vec![false; len + 1];
  let mut pending_calls: HashSet<&str> = HashSet::new();
  let mut pending_results: HashSet<&str> = HashSet::new();
  recent_safe[len] = true;
  for index in (0..len).rev() {
    match &messages[index] {
      Message::Assistant(assistant) => {
        for block in &assistant.content {
          if let Content::ToolCall(call) = block
            && !pending_results.remove(call.id.as_str())
          {
            pending_calls.insert(call.id.as_str());
          }
        }
      }
      Message::ToolResult(result) => {
        if !pending_calls.remove(result.tool_call_id.as_str()) {
          pending_results.insert(result.tool_call_id.as_str());
        }
      }
      _ => {}
    }
    recent_safe[index] = pending_calls.is_empty() && pending_results.is_empty();
  }
  (prefix_safe, recent_safe)
}

/// 收集切分候选点（升序、排除 0）。
///
/// 安全边界：User 消息边界与 `ToolResult → Assistant` 边界；每个候选
/// 都要求切点两侧配对完整（由 safety 表过滤）。
pub(crate) fn interior_cut_candidates(
  messages: &[Message],
  prefix_safe: &[bool],
  recent_safe: &[bool],
) -> Vec<usize> {
  let mut cuts: Vec<usize> = (1..messages.len())
    .filter(|&cut| {
      let boundary = match (&messages[cut - 1], &messages[cut]) {
        // User 边界：以 User 消息起始
        (_, Message::User(_)) => true,
        // ToolResult → Assistant 边界
        (Message::ToolResult(_), Message::Assistant(_)) => true,
        _ => false,
      };
      boundary && prefix_safe[cut] && recent_safe[cut]
    })
    .collect();
  cuts.dedup();
  cuts
}

/// 按 token 预算选择切点（maximize-recent 语义）。
///
/// 在 recent 估算不超 `recent_budget` 的前提下保留尽可能多的近期内容：
/// 从尾部向前按安全边界段累计，预算内取最靠前的可行切点；首个超预算
/// 边界即终止。全部超预算时强制切最近的非空安全边界（recent 可能仍超
/// 预算，由调用方 warn 与最终门禁兜底）；没有任何非空安全边界时才允许
/// 空 recent 的末尾切点。返回 `None` 表示消息序列无法验证配对完整性。
///
/// `min_cut` 下限保证切点不早于该索引（滑窗回退用于保住当前任务 User）。
pub(crate) fn select_cut(
  messages: &[Message],
  recent_budget: usize,
  min_cut: usize,
) -> Option<usize> {
  let len = messages.len();
  if len == 0 {
    return None;
  }
  let (prefix_safe, recent_safe) = compute_split_safety(messages);
  let interior = interior_cut_candidates(messages, &prefix_safe, &recent_safe);
  let terminal = prefix_safe[len];
  // 过滤掉 min_cut 之前的候选（保留集必须包含 min_cut 起的内容）
  let interior: Vec<usize> =
    interior.into_iter().filter(|&cut| cut >= min_cut).collect();

  let mut chosen = None;
  let mut acc = 0;
  let mut cursor = len;
  for &cut in interior.iter().rev() {
    acc += estimate_tokens(&messages[cut..cursor]);
    cursor = cut;
    if acc <= recent_budget {
      chosen = Some(cut);
    } else {
      break;
    }
  }
  match chosen {
    Some(cut) => Some(cut),
    None => {
      if let Some(&last) = interior.last() {
        // 强制切最近非空边界：即使超预算也必须切，否则永远压不动
        Some(last)
      } else if terminal && min_cut <= len {
        // 无非空安全边界：末尾切点产生空 recent（摘要成功后补合成 User）
        Some(len)
      } else {
        None
      }
    }
  }
}

/// 按 token 预算切分消息序列（摘要路径切分入口）。
///
/// recent 预算需预留合成 User 消息的估算（轮内切分 / 空 recent 时补入），
/// 由调用方在预算中扣减。
pub(crate) fn split_prefix(
  messages: &[Message],
  recent_budget: usize,
) -> Option<(&[Message], &[Message])> {
  let cut = select_cut(messages, recent_budget, 1)?;
  Some(messages.split_at(cut))
}

/// 滑窗回退的保留集（任务目标保证）。
///
/// 保留集恒从最后一个 User 消息边界起（当前任务目标不丢），预算内
/// 尽量向前扩展；起点段自身超预算时只保留该起点段，超限由最终门禁
/// 裁决。被裁掉的旧交互按完整配对丢弃（`select_cut` 的安全边界保证）。
pub(crate) fn sliding_window_retain(
  messages: &[Message],
  budget: usize,
) -> Vec<Message> {
  let last_user = messages
    .iter()
    .rposition(|message| matches!(message, Message::User(_)))
    .unwrap_or(0);
  match select_cut(messages, budget, last_user) {
    Some(cut) => messages[cut..].to_vec(),
    // 无法验证配对完整性（畸形序列）：至少保住当前任务 User 之后的内容
    None => messages[last_user..].to_vec(),
  }
}

// 测试
