//! SSE 传输层：字节 → 行 → 帧。
//!
//! 与具体服务商无关：只实现 text/event-stream 的传输层惯例——
//! 行切分（`\r\n` / `\n`）、注释跳过（`:` 前缀）、字段提取、帧边界（空行）。
//! `[DONE]` 哨兵与 JSON 语义属方言层，由各适配器的 `dispatch_frame` 处理。
//!
//! # 资源上限
//!
//! 行缓冲与帧 data 均有字节硬上限（[`MAX_LINE_BYTES`] / [`MAX_FRAME_DATA_BYTES`]）：
//! 超限即清空缓冲并置溢出标志，由调用方以 `INVALID_RESPONSE` 终结流。
//! 恶意提供方持续发送无换行字节时不会无界占用客户端内存。

/// 单行缓冲上限（1 MiB）：正常 SSE 行（JSON 增量）为 KB 量级，余量充足。
pub(crate) const MAX_LINE_BYTES: usize = 1024 * 1024;
/// 单帧 data 载荷上限（4 MiB）：与插件响应体上限同量级，防多行 data 累积无界。
pub(crate) const MAX_FRAME_DATA_BYTES: usize = 4 * 1024 * 1024;
/// 溢出后供调用方写日志 / 携带错误消息的固定文本。
pub(crate) const SSE_SIZE_LIMIT_EXCEEDED: &str =
  "sse line/frame exceeds size limit";

/// 一帧完整的 SSE 数据：事件名（可选）+ data 载荷。
#[derive(Debug)]
pub(crate) struct SseFrame {
  /// `event:` 行内容；多数服务商不发，缺省 `None`。
  pub(crate) event: Option<String>,
  /// `data:` 载荷（多行 data 以 `\n` 连接为一帧，SSE 规范）。
  pub(crate) data: String,
}

/// SSE 传输层解析：字节流 → 行 → 帧。
///
/// 批次式接口：每次 `feed` 返回本轮完成的帧，EOF 时 `finish` 冲刷残余。
#[derive(Debug, Default)]
pub(crate) struct SseParser {
  /// 未成行的字节缓冲（`scan` 之前的字节已消费）。
  buf: Vec<u8>,
  /// `buf` 中已扫描过的偏移：增量扫描游标，避免每轮从头全量扫描。
  scan: usize,
  /// 当前帧已收集的 data 载荷。
  data: String,
  /// 当前帧的事件名。
  event: Option<String>,
  /// 行 / 帧任一超限后置位；置位后解析器进入终态，不再产出帧。
  overflow: bool,
}

impl SseParser {
  /// 喂入新字节，返回随之完成的帧（空行触发，一次喂入可能完成多帧）。
  ///
  /// 行缓冲超过 [`MAX_LINE_BYTES`] 时清空内部状态并置溢出标志；
  /// 调用方应随后用 [`SseParser::overflowed`] 检查并以错误终结流。
  ///
  /// # 参数
  ///
  /// - `bytes`：本轮 `response.chunk()` 读到的原始字节。
  ///
  /// # 返回
  ///
  /// 本轮喂入期间完成的帧，按到达顺序排列。
  pub(crate) fn feed(&mut self, bytes: &[u8]) -> Vec<SseFrame> {
    if self.overflow {
      return Vec::new();
    }
    self.buf.extend_from_slice(bytes);

    // ===== 第一步：增量扫描行界，逐行消费 =====
    let mut frames = Vec::new();
    // 以 '\n' 为行界反复取行；'\r\n' 的 '\r' 在行处理时剥离。
    // 游标从上次停驻位置继续，长流下总扫描量为 O(n) 而非 O(n²)
    while let Some(pos) = self.buf[self.scan..].iter().position(|&b| b == b'\n')
    {
      let pos = self.scan + pos;
      // 先拷贝行字节再推进游标：lossy Cow 借用局部变量，避免与
      // push_line 的 &mut self 冲突；行内必为完整 UTF-8（续字节不含 '\n'）
      let line_bytes: Vec<u8> = self.buf[self.scan..pos].to_vec();
      self.scan = pos + 1;
      let line = String::from_utf8_lossy(&line_bytes);
      self.push_line(line.trim_end_matches('\r'), &mut frames);
      if self.overflow {
        return frames;
      }
    }

    // ===== 第二步：空间回收与行长度上限 =====
    // 已消费超过一半时一次性前移压缩，均摊成本 O(n)
    if self.scan * 2 > self.buf.len() {
      self.buf.drain(..self.scan);
      self.scan = 0;
    }
    // 无换行字节持续到达超过上限：清空缓冲，杜绝内存无界增长
    if self.buf.len() - self.scan > MAX_LINE_BYTES {
      self.enter_overflow(&mut frames);
    }
    frames
  }

  /// 流结束时冲刷残余字节成帧；部分服务商末帧不带空行（宽松解析）。
  ///
  /// # 返回
  ///
  /// 冲刷产生的帧（可能为空：流以空行正常收尾时无残余）。
  pub(crate) fn finish(&mut self) -> Vec<SseFrame> {
    let mut frames = Vec::new();
    if self.overflow {
      return frames;
    }

    // 第一步：残余未换行字节补作最后一行
    if self.buf.len() > self.scan {
      let bytes = self.buf[self.scan..].to_vec();
      let line = String::from_utf8_lossy(&bytes);
      self.buf.clear();
      self.scan = 0;
      self.push_line(line.trim_end_matches('\r'), &mut frames);
    }

    // 第二步：data 非空则无条件成帧
    // 末帧无空行触发的宽松兜底
    if !self.overflow && !self.data.is_empty() {
      frames.push(SseFrame {
        event: self.event.take(),
        data: std::mem::take(&mut self.data),
      });
    }
    frames
  }

  /// 是否发生过行 / 帧超限；置位后 [`SseParser`] 不再产出任何帧。
  pub(crate) fn overflowed(&self) -> bool {
    self.overflow
  }

  /// 进入溢出终态：清空全部缓冲与帧状态，释放内存并阻止后续产出。
  fn enter_overflow(&mut self, frames: &mut Vec<SseFrame>) {
    tracing::warn!(
      line_limit = MAX_LINE_BYTES,
      frame_limit = MAX_FRAME_DATA_BYTES,
      "sse parser size limit exceeded, dropping stream buffers"
    );
    self.buf.clear();
    self.buf.shrink_to_fit();
    self.scan = 0;
    self.data.clear();
    self.event = None;
    self.overflow = true;
    frames.clear();
  }

  /// 处理单行：帧边界 / 注释 / 字段提取（`feed` 与 `finish` 共用）。
  fn push_line(&mut self, line: &str, frames: &mut Vec<SseFrame>) {
    if line.is_empty() {
      // 帧边界：仅当收集到 data 才成帧
      // 纯 event 无 data 的帧对补全协议无意义（dispatch 只认 JSON 载荷），
      // 直接丢弃——否则心跳帧（连续空行、": ping" 后的空行）会被
      // 误判为 INVALID_RESPONSE 终结整条流。
      if !self.data.is_empty() {
        frames.push(SseFrame {
          event: self.event.take(),
          data: std::mem::take(&mut self.data),
        });
      }
      // 无 data 的 event 一并复位，避免泄漏到下一帧
      self.event = None;
    } else if line.starts_with(':') {
      // 注释行：SSE 规范忽略（服务商心跳 keep-alive 常用 ": ping"）
    } else {
      // 字段提取：冒号切分 + value 剥离单个前导空格（SSE 规范）
      let (field, value) = match line.split_once(':') {
        Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
        // 只有字段名没有冒号：规范规定视作空值
        None => (line, ""),
      };
      match field {
        "data" => {
          // 多行 data 以 '\n' 连接为单帧载荷（SSE 规范）；
          // 累积超上限即进入溢出终态（先追加再检查，行本身已受行上限约束）
          if self.data.len() + value.len() > MAX_FRAME_DATA_BYTES {
            self.enter_overflow(frames);
            return;
          }
          if !self.data.is_empty() {
            self.data.push('\n');
          }
          self.data.push_str(value);
        }
        "event" => {
          // 规范语义为覆盖；重复 event 行属提供方缺陷，取最新值（宽松）
          self.event = Some(value.to_string());
        }
        // id: / retry: 及未知字段与帧语义无关，一律忽略
        _ => {}
      }
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  /// 场景：标准帧 + 多行 data + 注释行 + 无空行末帧。
  ///
  /// 预期：注释被忽略，多行 data 以换行连接，EOF 冲刷出末帧。
  #[test]
  fn parser_handles_multiline_comments_and_final_frame() {
    let mut parser = SseParser::default();
    let frames = parser.feed(
      b": ping\r\nevent: delta\r\ndata: {\"a\":1}\r\ndata: {\"b\":2}\r\n\r\n",
    );
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].event.as_deref(), Some("delta"));
    assert_eq!(frames[0].data, "{\"a\":1}\n{\"b\":2}");

    // 末帧无空行：finish 兜底成帧
    parser.feed(b"event: stop\ndata: {}");
    let tail = parser.finish();
    assert_eq!(tail.len(), 1);
    assert_eq!(tail[0].event.as_deref(), Some("stop"));
    assert_eq!(tail[0].data, "{}");
  }

  /// 场景：纯 event 无 data 的心跳帧。
  ///
  /// 预期：不成帧，避免被当作空载荷误判。
  #[test]
  fn parser_drops_event_without_data() {
    let mut parser = SseParser::default();
    assert!(parser.feed(b"event: ping\n\n").is_empty());
    assert!(parser.finish().is_empty());
  }

  /// 场景：恶意提供方持续发送无换行超长行。
  ///
  /// 预期：行缓冲超过 [`MAX_LINE_BYTES`] 即置溢出标志、清空缓冲，
  /// 后续 feed / finish 不再产出任何帧。
  #[test]
  fn oversized_line_triggers_overflow() {
    let mut parser = SseParser::default();
    // 前半段合法数据先正常消费，随后单轮喂入超限的无换行字节
    assert_eq!(parser.feed(b"data: {\"ok\":1}\n\n").len(), 1);
    let huge = vec![b'a'; MAX_LINE_BYTES + 1];
    let frames = parser.feed(&huge);
    assert!(parser.overflowed());
    assert!(frames.is_empty());

    // 溢出为终态：缓冲已清空，继续喂入与 EOF 冲刷都无产出
    assert!(parser.feed(b"data: x\n\n").is_empty());
    assert!(parser.finish().is_empty());
    assert!(parser.buf.is_empty());
  }

  /// 场景：多行 data 累积超过单帧上限。
  ///
  /// 预期：data 载荷超过 [`MAX_FRAME_DATA_BYTES`] 即置溢出标志；
  /// 行本身未超上限时该场景由帧上限兜底。
  #[test]
  fn oversized_frame_data_triggers_overflow() {
    let mut parser = SseParser::default();
    // 每行均小于行上限，但累积超过帧上限
    let chunk = "x".repeat(MAX_LINE_BYTES - 16);
    for _ in 0..(MAX_FRAME_DATA_BYTES / chunk.len() + 2) {
      let line = format!("data: {chunk}\n");
      parser.feed(line.as_bytes());
      if parser.overflowed() {
        break;
      }
    }
    assert!(parser.overflowed());
    assert!(parser.finish().is_empty());
  }
}
