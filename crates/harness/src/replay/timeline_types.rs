use super::*;

/// 会话时间线：按文件序解析出的全部记录投影。
///
/// `load_timeline` 的产物；事件重建与压缩对比视图都基于它。
#[derive(Debug, Clone, PartialEq)]
pub struct ReplayTimeline {
  /// 按文件序排列的全部 message 记录。
  pub messages: Vec<TimelineMessage>,
  /// 界标记录（compaction / run_end / partial），按文件序。
  pub landmarks: Vec<Landmark>,
  /// 会话含旧格式记录（message 无 `id` 字段）。
  pub legacy: bool,
}

/// 时间线上的单条消息记录。
#[derive(Debug, Clone, PartialEq)]
pub struct TimelineMessage {
  /// 记录 id；旧记录无 id 时按行号合成 `legacy-{line}`。
  pub id: String,
  /// 产出该消息的 run。
  pub run_id: String,
  /// 父节点 id；`None` = 线性尾部。
  pub parent_id: Option<String>,
  /// 记录所在行号（从 1 起始）。
  pub line: usize,
  /// 记录时间戳（Unix 毫秒）。
  pub ts: i64,
  /// 消息本体。
  pub message: Message,
}

/// 界标记录：run 的起止与摘要事件，回放视图的分隔线。
#[derive(Debug, Clone, PartialEq)]
pub enum Landmark {
  /// 摘要旁路记录。不带 run_id——归属按消息区间近似标注。
  Compaction {
    /// 记录所在 JSONL 行号。
    line: usize,
    /// 记录时间戳（Unix 秒）。
    ts: i64,
    /// 检查点指纹（十进制字符串原文）。
    checkpoint: String,
    /// 摘要模型。
    model: String,
    /// 摘要文本（对比视图展示用）。
    summary: String,
    /// 压缩时保留的近期消息节点 id；旧记录为 `None`（approximate 重建）。
    kept_message_ids: Option<Vec<String>>,
  },
  /// 回合闭合标记：该 run 的落盘已结束。
  RunEnd {
    /// 记录所在 JSONL 行号。
    line: usize,
    /// 回合 id。
    run_id: String,
    /// 记录时间戳（Unix 秒）。
    ts: i64,
  },
  /// 软阈值兜底快照。
  Partial {
    /// 记录所在 JSONL 行号。
    line: usize,
    /// 回合 id。
    run_id: String,
    /// 记录时间戳（Unix 秒）。
    ts: i64,
    /// 快照内的消息条数。
    message_count: usize,
  },
}

impl Landmark {
  /// 记录所在行号。
  pub(crate) fn line(&self) -> usize {
    match self {
      Landmark::Compaction { line, .. }
      | Landmark::RunEnd { line, .. }
      | Landmark::Partial { line, .. } => *line,
    }
  }

  /// 记录时间戳。
  pub(crate) fn ts(&self) -> i64 {
    match self {
      Landmark::Compaction { ts, .. }
      | Landmark::RunEnd { ts, .. }
      | Landmark::Partial { ts, .. } => *ts,
    }
  }

  /// `run_end` / `partial` 自带的 run_id；compaction 无。
  pub(crate) fn owned_run_id(&self) -> Option<&str> {
    match self {
      Landmark::Compaction { .. } => None,
      Landmark::RunEnd { run_id, .. } | Landmark::Partial { run_id, .. } => {
        Some(run_id.as_str())
      }
    }
  }
}

/// 回放事件：由时间线确定性推导的循环事件序列。
///
/// `Serialize` 供 `--json` 输出 NDJSON（`type` 字段为判别键）。
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ReplayEvent {
  /// 用户输入。
  UserInput {
    /// 事件时间戳（Unix 秒）。
    ts: i64,
    /// 用户输入文本。
    text: String,
  },
  /// 助手消息完成（文本 + 工具调用清单）。
  MessageEnd {
    /// 事件时间戳（Unix 秒）。
    ts: i64,
    /// 产出该消息的模型。
    model: String,
    /// 消息正文文本。
    text: String,
    /// 本条助手消息发起的工具调用（按源顺序）。
    tool_calls: Vec<ToolCallView>,
  },
  /// 工具调用开始（参数全文）。
  ToolStart {
    /// 事件时间戳（Unix 秒）。
    ts: i64,
    /// 工具调用 id。
    call_id: String,
    /// 工具名。
    tool: String,
    /// 调用参数（JSON 全文）。
    args: String,
  },
  /// 工具调用结束（按 `tool_call_id` 与发起的调用配对）。
  ToolEnd {
    /// 事件时间戳（Unix 秒）。
    ts: i64,
    /// 工具调用 id。
    call_id: String,
    /// 工具名。
    tool: String,
    /// 结果文本摘要（首段文本截断，`t` 键看全文）。
    summary: String,
    /// 结果是否为错误。
    is_error: bool,
    /// 结果没有对应的发起调用（旧记录 / 跨 run 孤儿结果）。
    unpaired: bool,
  },
  /// 界标。`approximate` = 该界标不带 run_id，按消息区间近似归属。
  Landmark {
    /// 事件时间戳（Unix 秒）。
    ts: i64,
    /// 界标视图（序列化后与事件同级展开）。
    #[serde(flatten)]
    kind: LandmarkView,
    /// 界标是否按消息区间近似归属。
    approximate: bool,
  },
}

/// 工具调用视图（`MessageEnd` 事件内嵌）。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ToolCallView {
  /// 工具调用 id。
  pub call_id: String,
  /// 工具名。
  pub tool: String,
  /// 调用参数（JSON 全文）。
  pub args: String,
}

/// 界标视图（`Landmark` 事件内嵌，序列化后与事件同级展开）。
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "landmark", rename_all = "snake_case")]
pub enum LandmarkView {
  /// 摘要旁路记录视图。
  Compaction {
    /// 检查点指纹。
    checkpoint: String,
    /// 摘要模型。
    model: String,
    /// 保留集节点 id 数（`kept_message_ids` 有值时）。
    kept_count: Option<usize>,
  },
  /// 回合闭合标记视图。
  RunEnd {
    /// 回合 id。
    run_id: String,
  },
  /// 软阈值兜底快照视图。
  Partial {
    /// 回合 id。
    run_id: String,
    /// 快照内的消息条数。
    message_count: usize,
  },
}

/// 一次 run 的概要（`ribo replay --session <key>` 无 `--run` 时列出）。
#[derive(Debug, Clone, PartialEq)]
pub struct RunSummary {
  /// 回合 id。
  pub run_id: String,
  /// 首条消息行号。
  pub first_line: usize,
  /// 末条消息行号。
  pub last_line: usize,
  /// 本回合的消息条数。
  pub message_count: usize,
  /// 是否有对应的 run_end 闭合标记。
  pub closed: bool,
}

impl JsonlSessionStore {
  /// 解析会话文件的完整时间线。
  ///
  /// 只读：不改文件、不触发模型调用。会话不存在返回空时间线，
  /// 由调用方决定报错规则。同步实现：`ribo replay` 是一次性子命令
  /// （execute 同步执行），诊断读盘走 `std::fs` 即可。
  ///
  /// # Errors
  ///
  /// 键编码 / 读取文件失败 → `agent.context_build_error`。
  pub fn load_timeline(&self, key: &str) -> RiboResult<ReplayTimeline> {
    let path = self.session_file_path(key)?;
    if !path.exists() {
      return Ok(ReplayTimeline {
        messages: Vec::new(),
        landmarks: Vec::new(),
        legacy: false,
      });
    }
    let content = std::fs::read_to_string(&path).map_err(|err| {
      context_build_error(key, format!("read session file: {err}"))
    })?;
    let timeline = parse_timeline(&content);
    tracing::debug!(
      session_key = %key,
      messages = timeline.messages.len(),
      landmarks = timeline.landmarks.len(),
      legacy = timeline.legacy,
      "replay timeline loaded"
    );
    Ok(timeline)
  }
}

/// 从文件内容解析时间线。破损行跳过（计入 `skipped`，debug 日志汇总），不中断。
pub fn parse_timeline(content: &str) -> ReplayTimeline {
  let mut messages = Vec::new();
  let mut landmarks = Vec::new();
  let mut skipped = 0usize;
  let mut legacy = false;

  for (index, raw) in content.lines().enumerate() {
    let line = index + 1;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
      continue;
    }
    let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed) else {
      skipped += 1;
      continue;
    };
    let record_type = value.get("type").and_then(serde_json::Value::as_str);
    match record_type {
      Some("message") => {
        let ts = value.get("ts").and_then(serde_json::Value::as_i64);
        let run_id = value.get("run_id").and_then(serde_json::Value::as_str);
        let parent_id = value
          .get("parent_id")
          .and_then(serde_json::Value::as_str)
          .map(str::to_string);
        let record_id = value.get("id").and_then(serde_json::Value::as_str);
        let message = value
          .get("message")
          .cloned()
          .and_then(|m| serde_json::from_value::<Message>(m).ok());
        let (Some(ts), Some(run_id), Some(message)) = (ts, run_id, message)
        else {
          skipped += 1;
          continue;
        };
        let (id, _) = match record_id {
          Some(id) => (id.to_string(), false),
          None => {
            legacy = true;
            (format!("legacy-{line}"), true)
          }
        };
        messages.push(TimelineMessage {
          id,
          run_id: run_id.to_string(),
          parent_id,
          line,
          ts,
          message,
        });
      }
      Some("compaction") => {
        let ts = value
          .get("ts")
          .and_then(serde_json::Value::as_i64)
          .unwrap_or(0);
        let checkpoint = value
          .get("checkpoint")
          .and_then(serde_json::Value::as_str)
          .unwrap_or_default()
          .to_string();
        let model = value
          .get("model")
          .and_then(serde_json::Value::as_str)
          .unwrap_or_default()
          .to_string();
        let summary = value
          .get("summary")
          .and_then(serde_json::Value::as_str)
          .unwrap_or_default()
          .to_string();
        let kept_message_ids = value
          .get("kept_message_ids")
          .and_then(serde_json::Value::as_array)
          .map(|array| {
            array
              .iter()
              .filter_map(serde_json::Value::as_str)
              .map(str::to_string)
              .collect::<Vec<_>>()
          });
        landmarks.push(Landmark::Compaction {
          line,
          ts,
          checkpoint,
          model,
          summary,
          kept_message_ids,
        });
      }
      Some("run_end") => {
        let run_id = value
          .get("run_id")
          .and_then(serde_json::Value::as_str)
          .unwrap_or_default()
          .to_string();
        let ts = value
          .get("ts")
          .and_then(serde_json::Value::as_i64)
          .unwrap_or(0);
        landmarks.push(Landmark::RunEnd { line, run_id, ts });
      }
      Some("partial") => {
        let run_id = value
          .get("run_id")
          .and_then(serde_json::Value::as_str)
          .unwrap_or_default()
          .to_string();
        let ts = value
          .get("ts")
          .and_then(serde_json::Value::as_i64)
          .unwrap_or(0);
        let message_count = value
          .get("messages")
          .and_then(serde_json::Value::as_array)
          .map_or(0, std::vec::Vec::len);
        landmarks.push(Landmark::Partial {
          line,
          run_id,
          ts,
          message_count,
        });
      }
      // meta / snapshot / 未知类型：不是回放素材，静默跳过。
      _ => {}
    }
  }

  if skipped > 0 {
    tracing::debug!(skipped, "timeline parse skipped some lines");
  }
  ReplayTimeline {
    messages,
    landmarks,
    legacy,
  }
}

/// 时间线上待回放的条目（消息或界标，按行序合并遍历）。
pub(crate) enum TimelineItem<'a> {
  Message(&'a TimelineMessage),
  Landmark(&'a Landmark),
}
