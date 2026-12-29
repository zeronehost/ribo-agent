//! `AppState` 状态树。
//!
//! 集中式状态：所有键盘事件与 `AgentEvent` 的最终落点。`editor` 为
//! [`Mutex`]\[`TextArea`\]，使 `AppState` 满足 `Send + Sync + Unpin + 'static`，
//! 可直接挂入 ratatui-kit 的响应式 `State<AppState>` 由渲染循环与异步
//! 事件任务共享（写时唤醒重绘，读时渲染视图）。

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::Duration;

use ra_agent::turn_state::{TurnPhase, TurnProgress};
use ra_cli::config::assemble::TurnHandle;
use ra_config::ConfigMode;
use ratatui_textarea::TextArea;

/// 子代理会话轨迹的只读加载状态（按 `session_key` 缓存；键不存在即未请求）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TranscriptLoadState {
  /// 异步读取中（同 key 重复点击不重复发起）。
  Loading,
  /// 已格式化的只读轨迹文本（内联到折叠面板）。
  Ready(String),
  /// 读取失败文案。
  Error(String),
}

/// 全局可变状态树：所有事件与按键的最终落点。
pub struct AppState {
  /// 对话区状态（气泡队列 + 流式指针）。
  pub chat: ChatState,
  /// 状态行数据。
  pub status: StatusLine,
  /// 输入编辑器（`Mutex` 满足 `Sync`，内部可变性供渲染与输入共用）。
  pub editor: Mutex<TextArea<'static>>,
  /// `/help` 帮助浮层开关。
  pub help_open: bool,
  /// 通用浮层正文（`/skills` `/sessions` `/history` `/status` 输出）。
  pub overlay_text: Option<String>,
  /// 通用浮层（含审批卡片）的垂直滚动偏移（视觉行数）；
  /// 新浮层 / 新审批请求到达时归零，渲染时按实际折行行数 clamp。
  pub overlay_scroll: u16,
  /// 当前展示的待审批请求（`None` = 无挂起；非空时审批 Modal 接管按键）。
  pub pending_approval: Option<Box<ra_tools::approval::ApprovalRequest>>,
  /// 审批改参编辑态：浮层收起、编辑器可输入 `/approve-edit <json>`；
  /// Esc 收起编辑回浮层，决策送达或回合结束即复位。
  pub approval_editing: bool,
  /// 人类参与提问的自定义/自由输入态：Modal 保持打开，编辑器内容显示在
  /// 弹框内；选项模式下 Esc 退回选项，决策送达或回合结束即复位。
  pub question_editing: bool,
  /// 回合在途状态。
  pub turn: TurnState,
  /// 当前进行中阶段（`None` 表示空闲）。
  pub turn_phase: Option<TurnPhase>,
  /// 本轮工具进度（轮级累计）。
  pub turn_progress: TurnProgress,
  /// loading 动画帧计数（主循环 tick 驱动；空闲时不递增）。
  pub spinner_tick: u64,
  /// 对话区有效宽度（终端宽 - 侧栏宽；行数缓存/滚动上限共用）。
  pub dialog_width: u16,
  /// 终端高度（视口行数计算依赖；粘底态首次上滚定位用）。
  pub dialog_height: u16,
  /// 对话区屏幕区域（由 draw 按当前布局写入；滚动条鼠标命中检测共用）。
  pub dialog_area: ratatui_kit::ratatui::layout::Rect,
  /// 输入区屏幕区域（由 draw 按当前布局写入；输入框鼠标选区共用）。
  pub input_area: ratatui_kit::ratatui::layout::Rect,
  /// 滚动条悬停位置（滑块 / 轨道高亮）。
  pub scrollbar_hover: Option<ScrollbarHover>,
  /// 滚动条滑块拖拽状态（Some 为抓取点在滑块内的相对行）。
  pub scrollbar_drag: Option<ScrollbarDrag>,
  /// 对话区鼠标文本选区（滚动或内容变化后自动失效）。
  pub dialog_selection: Option<DialogSelection>,
  /// 输入框鼠标拖选进行中。
  pub input_dragging: bool,
  /// 已展开的 Collapse 折叠面板气泡 id（默认折叠）。
  pub expanded_collapses: HashSet<u64>,
  /// 折叠标题在对话内容中的绝对行区间 `(起始行, 标题行数, 气泡 id)`，
  /// 与行数缓存同步重建，供鼠标点击命中。
  pub collapse_headers: Vec<(usize, usize, u64)>,
  /// 按 `session_key` 缓存的子代理轨迹加载状态与文本（只读、内存态）。
  /// 展开态始终展示已缓存轨迹，不再按气泡单独折叠。
  pub subagent_transcripts: HashMap<String, TranscriptLoadState>,
  /// 实时跟随中的子会话：`session_key → 父气泡 id`（子代理 AgentEnd 后移除并自动折叠）。
  pub live_subagent_sessions: HashMap<String, u64>,
  /// 实时子会话的增量消息块：每块与 `format_transcript_message` 同口径，
  /// 拼接后写入 `subagent_transcripts` 的 `Ready` 文本。
  pub live_subagent_blocks: HashMap<String, Vec<String>>,
  /// 通知早于 `ToolExecutionStart` 到达时的暂存映射：`tool_call_id → session_key`。
  pub pending_subagent_starts: HashMap<String, String>,
  /// 已启动事件转发 listener 的子会话 key（幂等去重，避免重复订阅）。
  pub live_subagent_listeners: HashSet<String>,
  /// 父工具已结束、待异步只读校准并自动折叠的实时子会话 key。
  pub pending_finalize_subagents: HashSet<String>,
  /// `tool_call_id → 行数种子`：`ToolExecutionStart` 保存到对应工具结果到达，
  /// 避免把工具参数中的文件内容长期留在状态树里。
  pub pending_tool_lines: HashMap<String, ToolLinesSeed>,
  /// 对话区粘底滚动状态机（含行数缓存）。
  pub scroll: ChatScrollState,
  /// Ctrl-C 超时（进入「再按一次即强退」子状态的等待时长）。
  pub ctrl_c_timeout: Duration,
  /// 第一次 Ctrl-C 已触发，进入退出等待态。
  pub exiting: bool,
}

// 编译期断言：AppState 必须满足 ratatui-kit `State<T>` 的
// `Unpin + Send + Sync + 'static` 约束（渲染循环与异步事件任务共享）。
const _: () = {
  fn assert_state_bounds<T: Unpin + Send + Sync + 'static>() {}
  fn check() {
    assert_state_bounds::<AppState>();
  }
  let _ = check;
};

impl AppState {
  /// 构造初始状态（编辑器为空、跟随滚动、Idle）。
  pub fn new(
    mode: ConfigMode,
    provider: String,
    model: String,
    warnings: Vec<String>,
    session_key: String,
  ) -> Self {
    Self {
      chat: ChatState::default(),
      status: StatusLine {
        mode,
        provider,
        model,
        warnings,
        session_key,
        total_input: 0,
        total_output: 0,
        in_flight: false,
        compaction: None,
        context_window: 0,
      },
      editor: Mutex::new(TextArea::new(vec![String::new()])),
      help_open: false,
      overlay_text: None,
      overlay_scroll: 0,
      pending_approval: None,
      approval_editing: false,
      question_editing: false,
      turn: TurnState::Idle,
      turn_phase: None,
      turn_progress: TurnProgress::default(),
      spinner_tick: 0,
      dialog_width: crate::render_helpers::FALLBACK_WIDTH,
      dialog_height: 24,
      dialog_area: ratatui_kit::ratatui::layout::Rect::ZERO,
      input_area: ratatui_kit::ratatui::layout::Rect::ZERO,
      scrollbar_hover: None,
      scrollbar_drag: None,
      dialog_selection: None,
      input_dragging: false,
      expanded_collapses: HashSet::new(),
      collapse_headers: Vec::new(),
      subagent_transcripts: HashMap::new(),
      live_subagent_sessions: HashMap::new(),
      live_subagent_blocks: HashMap::new(),
      pending_subagent_starts: HashMap::new(),
      live_subagent_listeners: HashSet::new(),
      pending_finalize_subagents: HashSet::new(),
      pending_tool_lines: HashMap::new(),
      scroll: ChatScrollState::default(),
      ctrl_c_timeout: Duration::from_secs(2),
      exiting: false,
    }
  }

  /// 取走在途回合（仅退出流程使用）：返回 `(key, TurnHandle)` 并把
  /// `turn` 置回 `Idle`。
  ///
  /// `TurnHandle` 含 `JoinHandle`（非 `Clone`），且 `State` 守卫不可跨
  /// `.await` 持有（future 需 `Send`），退出前必须整体移出状态树。
  pub fn take_running_turn(&mut self) -> Option<(String, TurnHandle)> {
    if let TurnState::Running { key, handle } =
      std::mem::replace(&mut self.turn, TurnState::Idle)
    {
      Some((key, handle))
    } else {
      None
    }
  }

  /// 取单个折叠气泡的子会话轨迹上下文（渲染与估算共用）。
  pub fn collapse_session_state(
    &self,
    bubble: &ChatBubble,
  ) -> crate::collapse::CollapseSessionState<'_> {
    crate::collapse::collapse_session_state(
      bubble,
      self.expanded_collapses.contains(&bubble.id),
      &self.subagent_transcripts,
    )
  }
}
#[derive(Default)]
pub struct ChatState {
  /// 气泡队列（prompt / thinking 折叠 / assistant 流式 / tool_result）。
  pub messages: Vec<ChatBubble>,
  /// 当前正在流式渲染的助手气泡 id（`MessageUpdate` 直写此气泡）。
  pub streaming_id: Option<u64>,
  /// 当前正在流式推理的气泡 id（Thinking 首次出现时建立，完成即复位）。
  pub streaming_thinking_id: Option<u64>,
  /// 气泡 id 发生器（单调递增，作行数缓存键）。
  next_id: u64,
  /// 待失效气泡 id 暂存（`invalidate_cache` 写入，缓存刷新前消费）。
  invalidated: Vec<u64>,
}

impl ChatState {
  /// 追加气泡并返回其 id（行数缓存键）。
  pub fn push(&mut self, body: ChatBubbleBody) -> u64 {
    let id = self.next_id;
    self.next_id += 1;
    self.messages.push(ChatBubble { id, body });
    id
  }

  /// 在指定气泡之前插入新气泡并返回其 id（thinking 气泡须排在 assistant 正文之前）。
  pub fn insert_before(&mut self, before_id: u64, body: ChatBubbleBody) -> u64 {
    let id = self.next_id;
    self.next_id += 1;
    let pos = self
      .messages
      .iter()
      .position(|b| b.id == before_id)
      .unwrap_or(self.messages.len());
    self.messages.insert(pos, ChatBubble { id, body });
    id
  }

  /// 按 id 移除气泡（空白推理占位兜底）；同步复位指向它的流式指针。
  pub fn remove(&mut self, id: u64) -> bool {
    let Some(pos) = self.messages.iter().position(|b| b.id == id) else {
      return false;
    };
    self.messages.remove(pos);
    self.invalidate_cache(id);
    if self.streaming_id == Some(id) {
      self.streaming_id = None;
    }
    if self.streaming_thinking_id == Some(id) {
      self.streaming_thinking_id = None;
    }
    true
  }

  /// 清空气泡队列（切换会话时重建历史用）；保留 `next_id` 递增
  /// 以免与行数缓存的旧条目 id 冲突。
  pub fn clear(&mut self) {
    self.messages.clear();
    self.streaming_id = None;
    self.streaming_thinking_id = None;
    self.invalidated.clear();
  }

  /// 按 id 取可变气泡（流式直写用）。
  pub fn bubble_mut(&mut self, id: u64) -> Option<&mut ChatBubble> {
    self.messages.iter_mut().find(|b| b.id == id)
  }

  /// 按 id 使行数缓存失效（流式直写后调用）。
  pub fn invalidate_cache(&mut self, id: u64) {
    self.invalidated.push(id);
  }

  /// 按工具调用 id 找气泡位置（Start/End/回灌去重关联；id 为空返回 None）。
  pub fn tool_bubble_index(&self, call_id: &str) -> Option<usize> {
    if call_id.is_empty() {
      return None;
    }
    self.messages.iter().position(|b| {
      matches!(&b.body, ChatBubbleBody::ToolResult { call_id: Some(id), .. } if id == call_id)
    })
  }

  /// 本轮被直写、行数缓存待失效的气泡 id（主循环刷新缓存前消费）。
  pub(crate) fn take_invalidated(&mut self) -> Vec<u64> {
    std::mem::take(&mut self.invalidated)
  }
}

/// 对话气泡。
pub struct ChatBubble {
  /// 气泡 id（行数缓存键，单调递增）。
  pub id: u64,
  /// 气泡内容。
  pub body: ChatBubbleBody,
}

/// 气泡内容五型（用户 / 推理折叠面板 / 助手流式 / 工具结果 / 系统操作痕迹）。
pub enum ChatBubbleBody {
  /// 用户消息。
  User(String),
  /// 助手推理过程（独立气泡，接入 Collapse 折叠面板）。
  Thinking {
    /// 推理文本（Thinking 块聚合，暗色展示）。
    text: String,
    /// 是否仍在推理中（开始即展开，完成即自动折叠）。
    running: bool,
  },
  /// 助手消息（流式直写 text；终态填 error）。
  Assistant {
    /// 可见文本（Text 块聚合）。
    text: String,
    /// 终端错误原因（`error_message`）。
    error: Option<String>,
  },
  /// 工具调用气泡（在对话流中按发生序内联显示）。
  ToolResult {
    /// 工具调用 id（`ToolExecutionStart` 携带；用于 Start/End/回灌去重关联）。
    call_id: Option<String>,
    /// 工具名。
    tool: String,
    /// 结果文本（content Text 聚合；执行中为占位说明）。
    text: String,
    /// 是否失败。
    is_error: bool,
    /// 是否仍在执行中（Start 后、End 前为真）。
    running: bool,
    /// 子代理折叠元数据：仅 `subagent` 工具结果填充；`None` 为普通工具结果。
    subagent: Option<SubagentMeta>,
    /// 文件读写工具的行数摘要（如「读取 120 行（共 450 行，第 1-120 行）」）。
    /// 仅保存计数文案，不保存文件内容；用于折叠面板展开态脱敏展示。
    lines_summary: Option<String>,
  },
  /// 上下文压缩痕迹：对话流中的持久提示，不显示摘要内容与条数。
  /// `failed == true` 表示摘要失败、本轮已回退滑窗。
  Compaction {
    /// 是否失败回退。
    failed: bool,
  },
}

/// 文件读写工具调用参数中提取的行数种子（只保存计数，不保存文件内容）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolLinesSeed {
  /// `write`：写入行数。
  Write(usize),
  /// `edit`：单次替换的变更行数。
  Edit(usize),
}

/// 子代理工具结果的折叠元数据。
///
/// `session_key` 为完整子会话轨迹的预留入口，后续接入轨迹读取时
/// 直接据此定位子会话转录，无需再改气泡结构。
#[derive(Clone, Debug, Default)]
pub struct SubagentMeta {
  /// 子任务描述（来自 `ToolExecutionStart.args.task` 或转录中 tool_use 参数）。
  pub task: Option<String>,
  /// 子任务结局（来自 `details.outcome`：completed / aborted / failed）。
  pub outcome: Option<String>,
  /// 子会话 key（来自 `details.subagent_session_key`）。
  pub session_key: Option<String>,
}

impl ChatBubbleBody {
  /// 压缩气泡前缀（渲染与行数缓存共用，防漂移）。
  pub const COMPACTION_PREFIX: &'static str = "sys › ";
  /// 压缩成功气泡正文（渲染与行数缓存共用，防漂移）。
  pub const COMPACTION_TEXT: &'static str = "已压缩上下文（早期对话已摘要）";
  /// 压缩失败气泡正文（渲染与行数缓存共用，防漂移）。
  pub const COMPACTION_FAILED_TEXT: &'static str =
    "上下文压缩失败，本轮已回退滑窗";
}

/// 状态面板数据（左侧栏 + `/status` 共用）。
pub struct StatusLine {
  /// 运行模式。
  pub mode: ConfigMode,
  /// 当前主模型归属的 provider（装配期确定）。
  pub provider: String,
  /// 当前主模型名。
  pub model: String,
  /// 装配期降级原因（横幅曾经内容，压缩为计数 + 悬浮展示）。
  pub warnings: Vec<String>,
  /// 当前会话键。
  pub session_key: String,
  /// 累计输入 token（真实 `Usage` 累加）。
  pub total_input: u64,
  /// 累计输出 token。
  pub total_output: u64,
  /// 是否有在途回合。
  pub in_flight: bool,
  /// 上下文压缩三态统计（压缩前 / 已压缩 / 当前）。
  /// `None` 仅在未绑定估算器 / 未回放时出现；冷启动回放后由
  /// `SessionStatsEstimator` 写入三态（当前量为 0，尚未发起请求），
  /// 侧栏显示数值而非「—」。
  pub compaction: Option<ra_agent::session::CompactionStats>,
  /// 主模型上下文窗口（token；0 = 未知，占比显示「—」）。
  pub context_window: u32,
}

/// 回合在途状态。
pub enum TurnState {
  /// 空闲。
  Idle,
  /// 在途（`key` 为在途会话键；`handle` 为回合句柄）。
  Running { key: String, handle: TurnHandle },
}

/// 对话区滚动条滑块拖拽状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScrollbarDrag {
  /// 鼠标按下时指针相对滑块顶部的行偏移。
  pub grab_offset: usize,
}

/// 指针悬停在滚动条上的位置（用于滑块与轨道高亮）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrollbarHover {
  /// 指针在轨道上，未命中滑块。
  Track,
  /// 指针在滑块上。
  Thumb,
}

/// 对话区鼠标文本选区（坐标为相对 Block 内区的视口行列，显示列）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DialogSelection {
  /// 选区起点（列, 行）。
  pub start: (u16, u16),
  /// 选区终点（列, 行；拖动中可小于起点）。
  pub end: (u16, u16),
  /// 是否仍在拖动。
  pub dragging: bool,
  /// 选区创建时的折行宽度。
  pub width: u16,
  /// 选区创建时的折行总行数。
  pub total: usize,
  /// 选区创建时的视口偏移。
  pub offset: usize,
}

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
