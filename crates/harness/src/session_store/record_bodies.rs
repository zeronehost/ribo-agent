use super::*;

/// 从会话 JSONL 文本中提取投影记录（半行容错，见 `load_projection`）。
pub(crate) fn collect_projection(
  key: &str,
  content: &str,
) -> Vec<ProjectionRecord> {
  let mut out = Vec::new();
  for (index, raw) in content.lines().enumerate() {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
      continue;
    }
    let line = index + 1;
    let value: serde_json::Value = match serde_json::from_str(trimmed) {
      Ok(value) => value,
      Err(err) => {
        tracing::warn!(
          session_key = %key,
          line,
          error = %err,
          "skip torn/corrupt session line during projection"
        );
        continue;
      }
    };
    let Some(run_id) = value.get("run_id").and_then(serde_json::Value::as_str)
    else {
      // meta / compaction / 旧版无 run_id 的消息：不参与投影
      continue;
    };
    let ts = value
      .get("ts")
      .or_else(|| value.get("created_at"))
      .and_then(serde_json::Value::as_i64)
      .unwrap_or(0);
    let body = match value.get("type").and_then(serde_json::Value::as_str) {
      Some("message") => {
        let Some(message_value) = value.get("message") else {
          continue;
        };
        match serde_json::from_value::<Message>(message_value.clone()) {
          Ok(message) => ProjectionBody::Message {
            ts,
            message: Box::new(message),
          },
          Err(err) => {
            tracing::warn!(
              session_key = %key,
              line,
              error = %err,
              "corrupt message skipped during projection"
            );
            continue;
          }
        }
      }
      Some("partial") => {
        let Some(messages_value) = value.get("messages") else {
          continue;
        };
        match serde_json::from_value::<Vec<Message>>(messages_value.clone()) {
          Ok(messages) => ProjectionBody::Partial { ts, messages },
          Err(err) => {
            tracing::warn!(
              session_key = %key,
              line,
              error = %err,
              "corrupt partial skipped during projection"
            );
            continue;
          }
        }
      }
      Some("run_end") => ProjectionBody::RunEnd { ts },
      _ => continue,
    };
    out.push(ProjectionRecord {
      line,
      run_id: run_id.to_string(),
      body,
    });
  }
  out
}

/// 判断字符串是否为指定长度的小写十六进制串。
pub(crate) fn is_lower_hex(text: &str, len: usize) -> bool {
  text.len() == len
    && text
      .bytes()
      .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// 写侧记录：版本在前，载荷经 `flatten` 平铺。
#[derive(Serialize)]
pub(crate) struct WriteRecord<'a> {
  pub(crate) v: u32,
  #[serde(flatten)]
  pub(crate) body: WriteBody<'a>,
}

/// 写侧载荷：`type` 为内部标签。
#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum WriteBody<'a> {
  Meta {
    key: &'a str,
    kind: SessionKind,
    parent_session_key: Option<&'a str>,
    created_at: i64,
  },
  Message {
    ts: i64,
    /// 消息唯一标识；回放据此构建分支拓扑索引，
    /// 也是 `parent_id` 的指向目标。
    id: String,
    /// 产出该消息的回合唯一标识；同一回合的
    /// 成功落盘与失败补写共用 ID。旧文件无此字段，回放按线性
    /// 顺序照常处理（serde 缺字段不影响手写 Value 解析路径）。
    run_id: &'a str,
    /// 父节点指向；`null` = 追加到线性尾部（回放按文件序解析为前一条），
    /// `Some(id)` = 从历史节点分支。
    parent_id: Option<&'a str>,
    message: &'a Message,
  },
  /// 软阈值兜底快照：写「截至当前的全部回合产出」。
  /// 回放以 `message` 记录为权威，仅当回合中断且无任何 `message` 记录时
  /// 以此恢复；因此同一回合的多次快照不会造成重复。
  Partial {
    run_id: &'a str,
    messages: &'a [Message],
    created_at: i64,
  },
  /// 回合闭合标记：出现即表示该 `run_id` 的落盘
  /// 已结束（成功全量落盘或失败补写完成），其 `partial` 记录可安全忽略。
  RunEnd { run_id: &'a str, created_at: i64 },
  /// 摘要旁路记录：纯缓存，不截断 / 不删除任何 message，
  /// 也不决定模型读取起点。`v` 保持 1（硬切换不靠版本号区分）。
  Compaction {
    summary: &'a str,
    /// 指纹以十进制字符串写入，避免 JSON 数字精度问题。
    checkpoint: String,
    model: &'a str,
    ts: i64,
    /// 结构化摘要原始 JSON（新增可选字段）；`None` 时不写入，
    /// 旧程序读新记录按 serde 默认忽略未知字段，两侧兼容。
    #[serde(skip_serializing_if = "Option::is_none")]
    summary_json: Option<&'a serde_json::Value>,
    /// 压缩时保留的近期消息节点 id（新增可选字段）：压缩对比视图
    /// 据此精确重建「当时送入模型的序列」。仅新会话（message 记录带
    /// id）写入；旧会话传 `None`——不得对旧记录写出引用不存在 id 的
    /// 字段。`None` 时不写入，读取兼容同 `summary_json`。
    #[serde(skip_serializing_if = "Option::is_none")]
    kept_message_ids: Option<&'a [String]>,
  },
  /// 命名快照记录：给节点起名字的标签，不进转录。
  /// 旧程序遇到该类型按 `UnknownRecordType` 诊断跳过，不中断回放。
  Snapshot {
    name: &'a str,
    node_id: &'a str,
    ts: i64,
    /// 固定 `snapshot`（不参与回合语义，仅溯源）。
    run_id: &'a str,
  },
}

/// 读侧摘要记录载荷：与 `WriteBody::Compaction` 字段一一对应。
///
/// 未启用 `deny_unknown_fields`：旧程序读新记录（含 `summary_json`）
/// 按 serde 默认忽略未知字段；本程序读旧记录（无 `summary_json`）取
/// `None`，新旧格式两侧兼容。
#[derive(Deserialize)]
pub(crate) struct CompactionRecord {
  pub(crate) summary: String,
  pub(crate) checkpoint: String,
  pub(crate) model: String,
  pub(crate) ts: i64,
  /// 结构化摘要原始 JSON；旧记录无此字段时为 `None`。
  pub(crate) summary_json: Option<serde_json::Value>,
  // `kept_message_ids`（可选字段）不由本结构读出：回放模块
  // 自行按行解析原始 JSON（含摘要全文与保留集），这里只消费缓存
  // 恢复所需的四字段 + summary_json。
}

/// 读侧兜底快照载荷：与 `WriteBody::Partial` 字段一一对应。
#[derive(Deserialize)]
pub(crate) struct PartialRecord {
  pub(crate) run_id: String,
  pub(crate) messages: Vec<Message>,
}

/// 读侧回合闭合标记载荷：与 `WriteBody::RunEnd` 字段一一对应。
#[derive(Deserialize)]
pub(crate) struct RunEndRecord {
  pub(crate) run_id: String,
}

/// 读侧命名快照载荷：与 `WriteBody::Snapshot` 字段一一对应。
/// `ts` / `run_id` 带默认值：手写或半成品的快照行仍可解析出核心字段。
#[derive(Deserialize)]
pub(crate) struct SnapshotRecord {
  pub(crate) name: String,
  pub(crate) node_id: String,
  #[serde(default)]
  pub(crate) ts: i64,
  #[serde(default)]
  pub(crate) run_id: String,
}
