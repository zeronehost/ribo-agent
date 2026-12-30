use super::*;

impl DialogSelection {
  /// 上下文一致时返回归一化的 (起行, 起列, 止行, 止列含端点)；
  /// 滚动、折行宽度或内容行数变化后自动失效。
  pub fn range(
    &self,
    width: u16,
    total: usize,
    offset: usize,
  ) -> Option<(usize, usize, usize, usize)> {
    if self.width != width || self.total != total || self.offset != offset {
      return None;
    }
    let ((c1, r1), (c2, r2)) =
      if (self.start.1, self.start.0) <= (self.end.1, self.end.0) {
        (self.start, self.end)
      } else {
        (self.end, self.start)
      };
    Some((
      usize::from(r1),
      usize::from(c1),
      usize::from(r2),
      usize::from(c2) + 1,
    ))
  }
}

/// 对话区粘底滚动状态机：用户上滚脱离粘底，滚到底部后自动恢复跟随新消息。
///
/// `line_cache` 为「气泡 id → (上次计算宽度, 折行行数)」缓存：Resize 时
/// 仅宽度变化的气泡才重算。
pub struct ChatScrollState {
  /// 视口顶部偏移（视觉行数）。
  pub offset: u16,
  /// 跟随底部：新消息到达时锁底；上滚置 false，触底恢复 true。
  pub follow_end: bool,
  /// 气泡折行行数缓存（id → (last_width, line_count)）。
  pub line_cache: HashMap<u64, (u16, usize)>,
}

impl Default for ChatScrollState {
  fn default() -> Self {
    Self {
      offset: 0,
      follow_end: true, // 默认粘底：新消息自动可见（上滚才解除）
      line_cache: HashMap::new(),
    }
  }
}

impl ChatScrollState {
  /// 取缓存行数（宽度一致才命中）。
  pub fn cached_lines(&self, id: u64, width: u16) -> Option<usize> {
    self
      .line_cache
      .get(&id)
      .filter(|(w, _)| *w == width)
      .map(|(_, count)| *count)
  }

  /// 写入缓存。
  pub fn store_lines(&mut self, id: u64, width: u16, count: usize) {
    self.line_cache.insert(id, (width, count));
  }

  /// 丢弃全部缓存（宽度变化 / Lagged 重置）。
  pub fn clear_cache(&mut self) {
    self.line_cache.clear();
  }
}
