//! 调试回放：从会话 JSONL 重建循环事件序列。
//!
//! 纯只读诊断：解析记录 → 时间线 → 事件序列，供 `ribo replay` 子命令
//! 逐步推进。不重放模型调用、不写盘、不物化 Session。
//!
//! 重建口径：
//! - 事件由消息序列确定性推导，不依赖真实事件流；
//! - 工具配对键是 `tool_call_id`（并行批的结果完成序与源顺序解耦）；
//! - `compaction` 记录不带 `run_id`，界标按「位于该 run 消息区间内」
//!   近似归属并标注；`run_end` / `partial` 自带 run_id，归属精确；
//! - 旧会话（message 记录无 id）线性回放并标注 legacy。

use std::collections::HashMap;

use ra_agent::error::context_build_error;
use ra_core::{
  error::RiboResult,
  message::{Content, Message, UserContent},
};
use serde::Serialize;

use crate::session_store::JsonlSessionStore;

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
  fn line(&self) -> usize {
    match self {
      Landmark::Compaction { line, .. }
      | Landmark::RunEnd { line, .. }
      | Landmark::Partial { line, .. } => *line,
    }
  }

  /// 记录时间戳。
  fn ts(&self) -> i64 {
    match self {
      Landmark::Compaction { ts, .. }
      | Landmark::RunEnd { ts, .. }
      | Landmark::Partial { ts, .. } => *ts,
    }
  }

  /// `run_end` / `partial` 自带的 run_id；compaction 无。
  fn owned_run_id(&self) -> Option<&str> {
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
  /// 由调用方决定报错口径。同步实现：`ribo replay` 是一次性子命令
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
enum TimelineItem<'a> {
  Message(&'a TimelineMessage),
  Landmark(&'a Landmark),
}

impl ReplayTimeline {
  /// 列出全部 run（按文件序）。`closed` 按 run_end 闭合标记判定。
  pub fn list_runs(&self) -> Vec<RunSummary> {
    let mut order: Vec<String> = Vec::new();
    let mut index: HashMap<String, RunSummary> = HashMap::new();
    for message in &self.messages {
      match index.get_mut(&message.run_id) {
        Some(summary) => {
          summary.last_line = message.line;
          summary.message_count += 1;
        }
        None => {
          order.push(message.run_id.clone());
          index.insert(
            message.run_id.clone(),
            RunSummary {
              run_id: message.run_id.clone(),
              first_line: message.line,
              last_line: message.line,
              message_count: 1,
              closed: false,
            },
          );
        }
      }
    }
    for landmark in &self.landmarks {
      if let Landmark::RunEnd { run_id, .. } = landmark
        && let Some(summary) = index.get_mut(run_id)
      {
        summary.closed = true;
      }
    }
    order
      .into_iter()
      .filter_map(|run_id| index.remove(&run_id))
      .collect()
  }

  /// 选定回放的消息集：`leaf` 有值时取该节点路径；缺省沿活跃叶
  /// （最后一条 message 记录）路径。旧会话（无 id）按文件序线性
  /// 回放整个文件，返回的布尔值即 legacy 标注。
  ///
  /// parent 解析与 `collect_replay` 同语义：`parent_id` null / 缺失
  /// = 线性尾部（文件序前一条），显式 id = 分支挂接；悬空父节点
  /// 回溯止于该处（按根处理）。
  pub fn select_messages(
    &self,
    leaf: Option<&str>,
  ) -> (Vec<&TimelineMessage>, bool) {
    if self.legacy {
      return (self.messages.iter().collect(), true);
    }
    let by_index: HashMap<&str, usize> = self
      .messages
      .iter()
      .enumerate()
      .map(|(index, message)| (message.id.as_str(), index))
      .collect();
    let start_index = match leaf {
      Some(id) => by_index.get(id).copied().unwrap_or(self.messages.len() - 1),
      // 未知名按活跃叶兜底（与回滚解析同口径）
      None => self.messages.len() - 1,
    };
    let mut path = Vec::new();
    let mut cursor = Some(start_index);
    while let Some(index) = cursor {
      let message = &self.messages[index];
      path.push(message);
      cursor = match &message.parent_id {
        Some(parent) => by_index.get(parent.as_str()).copied(),
        None => {
          if index > 0 {
            Some(index - 1)
          } else {
            None
          }
        }
      };
    }
    path.reverse();
    (path, false)
  }

  /// 按行序合并消息与界标（回放事件的遍历序）。
  fn merged_items<'a>(
    &'a self,
    selected: &'a [&'a TimelineMessage],
  ) -> Vec<TimelineItem<'a>> {
    let mut items: Vec<TimelineItem<'a>> = selected
      .iter()
      .map(|message| TimelineItem::Message(message))
      .collect();
    for landmark in &self.landmarks {
      items.push(TimelineItem::Landmark(landmark));
    }
    items.sort_by_key(|item| match item {
      TimelineItem::Message(message) => message.line,
      TimelineItem::Landmark(landmark) => landmark.line(),
    });
    items
  }
}

/// 从选定的消息集重建回放事件序列。
///
/// `selected` 是叶路径（未按 run 过滤）的消息；`run` 有值时只保留该
/// run 的消息，界标归属规则：
/// - `run_end` / `partial` 自带 run_id，仅保留匹配该 run 的；
/// - `compaction` 不带 run_id，按消息区间近似归属并标注 `approximate`；
/// - 区间末尾延伸到该 run 的 `run_end` 行（闭合标记在末条消息之后）。
///
/// 工具配对键是 `tool_call_id`：并行批的结果完成序与源顺序解耦，
/// 按 id 配对才能还原正确对应。
pub fn build_events(
  timeline: &ReplayTimeline,
  selected: &[&TimelineMessage],
  run: Option<&str>,
) -> Vec<ReplayEvent> {
  let mut events = Vec::new();
  // 待配对的发起调用：call_id → 工具名
  let mut pending: Vec<(String, String)> = Vec::new();
  // 界标归属区间：无 run 过滤 = 全路径首末行；按 run 过滤 = 该 run
  // 自己的消息行区间（末尾延伸到该 run 的闭合标记行）
  let (first_line, last_line) = match run {
    Some(run) => {
      let run_lines: Vec<usize> = selected
        .iter()
        .filter(|message| message.run_id == run)
        .map(|message| message.line)
        .collect();
      let first = run_lines.first().copied().unwrap_or(0);
      let mut last = run_lines.last().copied().unwrap_or(0);
      for landmark in &timeline.landmarks {
        if let Landmark::RunEnd { line, run_id, .. } = landmark
          && run_id == run
        {
          last = last.max(*line);
        }
      }
      (first, last)
    }
    None => (
      selected.first().map(|m| m.line).unwrap_or(0),
      selected.last().map(|m| m.line).unwrap_or(0),
    ),
  };

  for item in timeline.merged_items(selected) {
    match item {
      TimelineItem::Landmark(landmark) => {
        // 界标归属过滤：
        // - 无 run 过滤 → 全部界标（会话级分隔线）；
        // - 带 run_id 的界标（run_end / partial）→ run 匹配才收；
        // - compaction 无 run_id → 位于区间内，或紧邻该 run 首条消息
        //   之前（压缩记录写在上一个 run_end 与本次请求之间，
        //   标注 approximate）。
        let include = match run {
          None => true,
          Some(_) => match landmark.owned_run_id() {
            Some(owned) => run == Some(owned),
            None => {
              let line = landmark.line();
              let in_span = line >= first_line && line <= last_line;
              let directly_precedes = line < first_line
                && !timeline
                  .messages
                  .iter()
                  .any(|m| m.line > line && m.line < first_line);
              in_span || directly_precedes
            }
          },
        };
        if !include {
          continue;
        }
        let approximate = matches!(landmark, Landmark::Compaction { .. });
        events.push(ReplayEvent::Landmark {
          ts: landmark.ts(),
          kind: landmark_view(landmark),
          approximate,
        });
      }
      TimelineItem::Message(message) => {
        // run 过滤：非该 run 的消息跳过（界标归属区间仍覆盖全路径）
        if run.is_some_and(|run| run != message.run_id) {
          continue;
        }
        match &message.message {
          Message::User(user) => {
            events.push(ReplayEvent::UserInput {
              ts: message.ts,
              text: user_content_text(&user.content),
            });
          }
          Message::Assistant(assistant) => {
            let mut tool_calls = Vec::new();
            for block in &assistant.content {
              if let Content::ToolCall(call) = block {
                tool_calls.push(ToolCallView {
                  call_id: call.id.clone(),
                  tool: call.name.clone(),
                  args: call.arguments.to_string(),
                });
                pending.push((call.id.clone(), call.name.clone()));
              }
            }
            events.push(ReplayEvent::MessageEnd {
              ts: message.ts,
              model: assistant
                .response_model
                .clone()
                .unwrap_or_else(|| assistant.model.clone()),
              text: content_text(&assistant.content),
              tool_calls: tool_calls.clone(),
            });
            // ToolExecutionStart：每个调用一条（参数全文）
            for call in &tool_calls {
              events.push(ReplayEvent::ToolStart {
                ts: message.ts,
                call_id: call.call_id.clone(),
                tool: call.tool.clone(),
                args: call.args.clone(),
              });
            }
          }
          Message::ToolResult(result) => {
            let unpaired = !pending
              .iter()
              .any(|(call_id, _)| call_id == &result.tool_call_id);
            let tool = pending
              .iter()
              .find(|(call_id, _)| call_id == &result.tool_call_id)
              .map(|(_, name)| name.clone())
              .unwrap_or_else(|| result.tool_name.clone());
            if !unpaired {
              pending.retain(|(call_id, _)| call_id != &result.tool_call_id);
            }
            events.push(ReplayEvent::ToolEnd {
              ts: message.ts,
              call_id: result.tool_call_id.clone(),
              tool,
              // 全文入事件（渲染层截断）；`t` 键看完整内容
              summary: content_text(&result.content),
              is_error: result.is_error,
              unpaired,
            });
          }
        }
      }
    }
  }
  events
}

/// 界标 → 视图投影。
fn landmark_view(landmark: &Landmark) -> LandmarkView {
  match landmark {
    Landmark::Compaction {
      checkpoint,
      model,
      kept_message_ids,
      ..
    } => LandmarkView::Compaction {
      checkpoint: checkpoint.clone(),
      model: model.clone(),
      kept_count: kept_message_ids.as_ref().map(std::vec::Vec::len),
    },
    Landmark::RunEnd { run_id, .. } => LandmarkView::RunEnd {
      run_id: run_id.clone(),
    },
    Landmark::Partial {
      run_id,
      message_count,
      ..
    } => LandmarkView::Partial {
      run_id: run_id.clone(),
      message_count: *message_count,
    },
  }
}

/// 压缩前后对比视图。
///
/// 原始视图 = 界标之前的全部 message 记录（当时的完整历史）；
/// 压缩视图 = 摘要文本 + 保留的近期消息（当时实际送入模型的序列）。
/// `kept_message_ids` 有值时按记录精确重建；无该字段（旧记录）按
/// 「界标之后的消息」近似重建并标注——重建精度与压缩配置耦合，
/// 用户此后改过 `[compression]` 时近似视图可能偏离历史真实。
#[derive(Debug, Clone, PartialEq)]
pub struct CompactionDiff {
  /// 摘要文本。
  pub summary: String,
  /// 摘要模型。
  pub model: String,
  /// 保留的近期消息（原始视图的子序列）。
  pub kept: Vec<Message>,
  /// 重建是否精确（记录带 `kept_message_ids`）。
  pub exact: bool,
  /// 被移出的消息条数（原始视图 − 保留集）。
  pub removed: usize,
}

impl ReplayTimeline {
  /// 计算选定消息集所覆盖范围内最后一次压缩的对比视图。
  ///
  /// 范围内没有 compaction 界标时尝试尾部兜底：压缩记录写在选定
  /// 范围之后且其后没有任何消息记录（即下一次请求装配时刚写入、
  /// 尚无 run 消费），它就是当前选定集的尾部压缩。都没有 → `None`。
  pub fn compaction_diff(
    &self,
    selected: &[&TimelineMessage],
  ) -> Option<CompactionDiff> {
    let last_line = selected.last()?.line;
    let in_range = self.landmarks.iter().rev().find(|landmark| {
      matches!(landmark, Landmark::Compaction { .. })
        && landmark.line() <= last_line
    });
    let tail = in_range.or_else(|| {
      let after = self.landmarks.iter().rev().find(|landmark| {
        matches!(landmark, Landmark::Compaction { .. })
          && landmark.line() > last_line
      })?;
      let line = after.line();
      if self.messages.iter().any(|message| message.line > line) {
        return None;
      }
      Some(after)
    });
    let Landmark::Compaction {
      line,
      model,
      summary,
      kept_message_ids,
      ..
    } = tail?
    else {
      return None;
    };

    let before = self
      .messages
      .iter()
      .filter(|message| message.line < *line)
      .count();
    let kept = match kept_message_ids {
      Some(ids) => {
        // 精确重建：按记录里的 id 取消息（保持文件序）
        self
          .messages
          .iter()
          .filter(|message| ids.contains(&message.id))
          .map(|message| message.message.clone())
          .collect::<Vec<_>>()
      }
      None => {
        // 近似重建：界标之后、选定范围之内的消息
        selected
          .iter()
          .filter(|message| message.line > *line)
          .map(|message| message.message.clone())
          .collect::<Vec<_>>()
      }
    };
    let kept_len = kept_message_ids
      .as_ref()
      .map_or(kept.len(), std::vec::Vec::len);
    Some(CompactionDiff {
      summary: summary.clone(),
      model: model.clone(),
      kept,
      exact: kept_message_ids.is_some(),
      removed: before.saturating_sub(kept_len),
    })
  }
}

/// 用户消息文本：纯文本形态直接取；块形态取全部文本块。
fn user_content_text(content: &UserContent) -> String {
  match content {
    UserContent::Text(text) => text.clone(),
    UserContent::Blocks(blocks) => content_text(blocks),
  }
}

/// 取内容块的文本（助手文本 / 工具结果摘要共用）。
fn content_text(content: &[Content]) -> String {
  content
    .iter()
    .filter_map(|block| match block {
      Content::Text(text) => Some(text.content.as_str()),
      _ => None,
    })
    .collect::<Vec<_>>()
    .join("\n")
}

/// 按字符截断（超长加省略号标注）；渲染层用，事件本体存全文。
pub fn truncate_chars(text: &str, max: usize) -> String {
  if text.chars().count() <= max {
    return text.to_string();
  }
  let mut out: String = text.chars().take(max).collect();
  out.push('…');
  out
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::session_store::SessionKeyCodec;
  use ra_core::message::{
    AssistantMessage, StopReason, TextContent, ToolCall, ToolResultMessage,
    UserMessage,
  };

  fn test_dir(name: &str) -> std::path::PathBuf {
    crate::test_util::test_dir(name)
  }

  fn user(text: &str) -> Message {
    Message::User(UserMessage {
      visibility: None,
      content: UserContent::Text(text.to_string()),
      timestamp: 0,
    })
  }

  fn assistant_calls(calls: &[(&str, &str)]) -> Message {
    let mut msg = AssistantMessage::empty("mock", "mock-model", 0);
    msg.content = calls
      .iter()
      .map(|(id, tool)| {
        Content::ToolCall(ToolCall {
          id: (*id).to_string(),
          name: (*tool).to_string(),
          arguments: serde_json::json!({ "p": 1 }),
          signature: None,
          namespace: None,
        })
      })
      .collect();
    msg.stop_reason = StopReason::ToolUse;
    Message::Assistant(msg)
  }

  fn tool_result(id: &str, tool: &str, text: &str, is_error: bool) -> Message {
    Message::ToolResult(ToolResultMessage {
      visibility: None,
      tool_call_id: id.to_string(),
      tool_name: tool.to_string(),
      is_error,
      timestamp: 0,
      content: vec![Content::Text(TextContent {
        content: text.to_string(),
        signature: None,
      })],
      details: None,
      usage: None,
      added_tool_names: Vec::new(),
    })
  }

  /// 场景：事件重建与写入顺序一致、工具配对完整。
  #[tokio::test]
  async fn replay_reconstructs_run_events() {
    let store =
      JsonlSessionStore::new(test_dir("replay_reconstructs_run_events"));
    store
      .append(
        "s1",
        "r1",
        &[
          user("q1"),
          assistant_calls(&[("c1", "echo")]),
          tool_result("c1", "echo", "ok", false),
        ],
      )
      .await
      .unwrap();
    store.append_run_end("s1", "r1").await.unwrap();

    let timeline = store.load_timeline("s1").unwrap();
    let (selected, legacy) = timeline.select_messages(None);
    assert!(!legacy);
    let events = build_events(&timeline, &selected, Some("r1"));

    let kinds: Vec<&str> = events
      .iter()
      .map(|event| match event {
        ReplayEvent::UserInput { .. } => "user",
        ReplayEvent::MessageEnd { .. } => "message_end",
        ReplayEvent::ToolStart { .. } => "tool_start",
        ReplayEvent::ToolEnd { .. } => "tool_end",
        ReplayEvent::Landmark { .. } => "landmark",
      })
      .collect();
    assert_eq!(
      kinds,
      vec!["user", "message_end", "tool_start", "tool_end", "landmark"],
      "事件顺序与写入顺序一致，run_end 界标收尾"
    );
    // 配对完整：每个 call id 恰有一个 start 与一个 end，无孤儿
    assert!(matches!(
      &events[3],
      ReplayEvent::ToolEnd { call_id, tool, unpaired, is_error, .. }
        if call_id == "c1" && tool == "echo" && !unpaired && !is_error
    ));
  }

  /// 场景：并行批结果顺序打乱，仍按 `tool_call_id` 正确配对。
  #[tokio::test]
  async fn parallel_tool_results_paired_by_call_id() {
    let store = JsonlSessionStore::new(test_dir(
      "parallel_tool_results_paired_by_call_id",
    ));
    store
      .append(
        "s1",
        "r1",
        &[
          user("q1"),
          assistant_calls(&[("c1", "alpha"), ("c2", "beta")]),
          // 完成序与源顺序解耦：c2 先落盘
          tool_result("c2", "beta", "b-ok", false),
          tool_result("c1", "alpha", "a-ok", false),
        ],
      )
      .await
      .unwrap();

    let timeline = store.load_timeline("s1").unwrap();
    let (selected, _) = timeline.select_messages(None);
    let events = build_events(&timeline, &selected, None);

    let ends: Vec<(&str, &str, bool)> = events
      .iter()
      .filter_map(|event| match event {
        ReplayEvent::ToolEnd {
          call_id,
          tool,
          unpaired,
          ..
        } => Some((call_id.as_str(), tool.as_str(), *unpaired)),
        _ => None,
      })
      .collect();
    assert_eq!(
      ends,
      vec![("c2", "beta", false), ("c1", "alpha", false)],
      "按 id 配对还原正确对应，不按消息顺序"
    );
  }

  /// 场景：多 run 会话按 run 过滤，互不串。
  #[tokio::test]
  async fn replay_filters_by_run_id() {
    let store = JsonlSessionStore::new(test_dir("replay_filters_by_run_id"));
    store.append("s1", "r1", &[user("u1")]).await.unwrap();
    store.append_run_end("s1", "r1").await.unwrap();
    store.append("s1", "r2", &[user("u2")]).await.unwrap();
    store.append_run_end("s1", "r2").await.unwrap();

    let timeline = store.load_timeline("s1").unwrap();
    let runs = timeline.list_runs();
    assert_eq!(runs.len(), 2);
    assert!(runs.iter().all(|run| run.closed));

    let (selected, _) = timeline.select_messages(None);
    let events_r1 = build_events(&timeline, &selected, Some("r1"));
    let texts_r1: Vec<&str> = events_r1
      .iter()
      .filter_map(|event| match event {
        ReplayEvent::UserInput { text, .. } => Some(text.as_str()),
        _ => None,
      })
      .collect();
    assert_eq!(texts_r1, vec!["u1"], "r1 只含自己的消息");
    assert!(
      !events_r1.iter().any(|event| matches!(
        event,
        ReplayEvent::Landmark {
          kind: LandmarkView::RunEnd { run_id },
          ..
        } if run_id == "r2"
      )),
      "r1 不串 r2 的闭合标记"
    );
    let events_r2 = build_events(&timeline, &selected, Some("r2"));
    assert!(
      events_r2.iter().any(|event| matches!(
        event,
        ReplayEvent::Landmark {
          kind: LandmarkView::RunEnd { run_id },
          approximate: false,
          ..
        } if run_id == "r2"
      )),
      "r2 的 run_end 精确归属（approximate=false）"
    );
  }

  /// 场景：compaction 界标无 run_id，紧邻 run 首条消息之前时归属到该
  /// run 并标注 approximate。
  #[tokio::test]
  async fn replay_boundary_landmarks_attributed() {
    let store =
      JsonlSessionStore::new(test_dir("replay_boundary_landmarks_attributed"));
    store
      .append("s1", "r1", &[user("u1"), assistant_calls(&[])])
      .await
      .unwrap();
    store.append_run_end("s1", "r1").await.unwrap();
    // compaction 写在 r1 结束之后、r2 请求之前（真实落盘顺序）
    let cache = crate::compaction_state::CompactionCache {
      last_summary: "s".to_string(),
      checkpoint_fingerprint: 7,
      summarizer_model: "m".to_string(),
      generated_at: 99,
      summary_json: None,
    };
    store.append_compaction("s1", &cache, None).await.unwrap();
    store.append("s1", "r2", &[user("u2")]).await.unwrap();

    let timeline = store.load_timeline("s1").unwrap();
    let (selected, _) = timeline.select_messages(None);
    let events_r2 = build_events(&timeline, &selected, Some("r2"));
    let compaction_attributed = events_r2.iter().any(|event| {
      matches!(
        event,
        ReplayEvent::Landmark {
          kind: LandmarkView::Compaction { .. },
          approximate: true,
          ..
        }
      )
    });
    assert!(
      compaction_attributed,
      "compaction 紧邻 r2 之前 → 归属 r2 且标注 approximate"
    );
    let events_r1 = build_events(&timeline, &selected, Some("r1"));
    assert!(
      !events_r1.iter().any(|event| matches!(
        event,
        ReplayEvent::Landmark {
          kind: LandmarkView::Compaction { .. },
          ..
        }
      )),
      "compaction 不归属 r1（它服务于 r2 的请求装配）"
    );
  }

  /// 场景：旧格式（无 id）会话线性回放并标注 legacy，不报错。
  #[test]
  fn replay_legacy_session_is_linear() {
    let content = concat!(
      r#"{"type":"meta","key":"legacy","created_at":0}"#,
      "\n",
      r#"{"type":"message","ts":1,"run_id":"r1","message":{"role":"user","content":"old","timestamp":0}}"#,
      "\n",
      r#"{"type":"message","ts":2,"run_id":"r1","message":{"role":"user","content":"old2","timestamp":0}}"#,
      "\n",
      r#"{"type":"run_end","run_id":"r1","created_at":3}"#,
      "\n",
    );
    let timeline = parse_timeline(content);
    assert!(timeline.legacy);
    let (selected, linear) = timeline.select_messages(None);
    assert!(linear, "旧会话按文件序线性处理");
    assert_eq!(selected.len(), 2);
    assert_eq!(selected[0].id, "legacy-2");
    let events = build_events(&timeline, &selected, None);
    assert_eq!(events.len(), 3, "两条 user + run_end 界标");
  }

  /// 场景：有 `kept_message_ids` 的记录精确重建对比视图；无该字段的
  /// 旧记录标注 approximate。
  #[tokio::test]
  async fn compaction_view_matches_summary_record() {
    let store = JsonlSessionStore::new(test_dir(
      "compaction_view_matches_summary_record",
    ));
    store
      .append("s1", "r1", &[user("old-1"), user("old-2")])
      .await
      .unwrap();
    store.append("s1", "r2", &[user("recent")]).await.unwrap();

    let timeline = store.load_timeline("s1").unwrap();
    // 精确视图：保留集 = 近期那条消息的节点 id
    let recent_id = timeline.messages.last().unwrap().id.clone();
    let cache = crate::compaction_state::CompactionCache {
      last_summary: "summary text".to_string(),
      checkpoint_fingerprint: 3,
      summarizer_model: "m".to_string(),
      generated_at: 10,
      summary_json: None,
    };
    let (selected, _) = timeline.select_messages(None);
    store
      .append_compaction("s1", &cache, Some(&[recent_id]))
      .await
      .unwrap();
    let timeline2 = store.load_timeline("s1").unwrap();
    let diff = timeline2.compaction_diff(&selected).unwrap();
    assert!(diff.exact, "记录带 kept_message_ids → 精确重建");
    assert_eq!(diff.summary, "summary text");
    assert_eq!(diff.kept.len(), 1);
    assert_eq!(diff.removed, 2, "界标之前 2 条被移出");

    // 近似视图：旧记录无 kept_message_ids → 界标之后的消息近似重建
    let store2 = JsonlSessionStore::new(test_dir(
      "compaction_view_matches_summary_record_approx",
    ));
    store2
      .append("s2", "r1", &[user("old-1"), user("old-2")])
      .await
      .unwrap();
    store2.append_compaction("s2", &cache, None).await.unwrap();
    store2.append("s2", "r2", &[user("recent")]).await.unwrap();
    let timeline3 = store2.load_timeline("s2").unwrap();
    let (selected3, _) = timeline3.select_messages(None);
    let diff3 = timeline3.compaction_diff(&selected3).unwrap();
    assert!(!diff3.exact, "无 kept_message_ids → approximate");
    assert_eq!(diff3.kept.len(), 1, "界标之后的消息近似为保留集");
  }

  /// 场景：回放全程只读——解析 / 重建 / 对比后文件内容逐字节不变
  /// 。
  #[tokio::test]
  async fn replay_is_read_only() {
    let dir = test_dir("replay_is_read_only");
    let store = JsonlSessionStore::new(dir.clone());
    store
      .append("s1", "r1", &[user("q"), assistant_calls(&[("c1", "echo")])])
      .await
      .unwrap();
    store
      .append("s1", "r1", &[tool_result("c1", "echo", "ok", false)])
      .await
      .unwrap();
    store.append_run_end("s1", "r1").await.unwrap();

    let path =
      dir.join(format!("{}.jsonl", SessionKeyCodec::encode("s1").unwrap()));
    let before = std::fs::read_to_string(&path).unwrap();

    let timeline = store.load_timeline("s1").unwrap();
    let (selected, _) = timeline.select_messages(None);
    let _events = build_events(&timeline, &selected, None);
    let _diff = timeline.compaction_diff(&selected);

    let after = std::fs::read_to_string(&path).unwrap();
    assert_eq!(before, after, "回放前后文件内容不变");
  }

  /// 会话不存在时返回空时间线（调用方决定报错口径）。
  #[tokio::test]
  async fn missing_session_yields_empty_timeline() {
    let store =
      JsonlSessionStore::new(test_dir("missing_session_yields_empty_timeline"));
    let timeline = store.load_timeline("nope").unwrap();
    assert!(timeline.messages.is_empty());
    assert!(timeline.landmarks.is_empty());
    assert!(!timeline.legacy);
  }
}
