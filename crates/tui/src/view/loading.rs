//! 对话区底部固定 loading 行：在途时逐帧动画，空闲时静默提示。
//!
//! 动画由主循环的 tick 源递增 `AppState.spinner_tick` 驱动，视图只读
//! 帧计数——保持即时模式渲染纪律。

use ra_agent::turn_state::TurnPhase;
use ratatui_kit::ratatui::Frame;
use ratatui_kit::ratatui::layout::Rect;
use ratatui_kit::ratatui::style::{Color, Modifier, Style};
use ratatui_kit::ratatui::text::{Line, Span};
use ratatui_kit::ratatui::widgets::Paragraph;

use super::View;
use crate::state::AppState;

/// Braille 转轮帧（8 帧，约 100ms/帧 → 0.8s 一周）。
const FRAMES: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧"];

fn phase_label(phase: TurnPhase) -> &'static str {
  match phase {
    TurnPhase::BuildingRequest => "构建请求…",
    TurnPhase::StreamingResponse => "等待 LLM 响应…",
    TurnPhase::ProcessingAssistantMessage => "处理助手消息…",
    TurnPhase::GatheringToolCalls => "收集工具调用…",
    TurnPhase::ExecutingTools => "执行工具中…",
    TurnPhase::ProcessingToolResults => "处理工具结果…",
    TurnPhase::CheckingCancellation => "检查取消…",
    TurnPhase::FinalizingTurn => "收尾中…",
  }
}

/// loading 行视图（固定高度 1）。
pub struct LoadingView;

impl View for LoadingView {
  fn render(&self, frame: &mut Frame, area: Rect, state: &AppState) {
    // 压缩痕迹走对话区 Compaction 气泡（Compaction 与 AgentStart 同批
    // 到达，瞬时状态位在即时模式渲染下不可见——气泡才是用户可见载体）
    let line = if state.status.in_flight {
      let frame = FRAMES[(state.spinner_tick as usize) % FRAMES.len()];
      let phase = state.turn_phase.map(phase_label).unwrap_or("处理中…");
      let progress = if state.turn_phase == Some(TurnPhase::ExecutingTools)
        && state.turn_progress.tool_calls_total > 0
      {
        let done = state.turn_progress.tool_calls_completed
          + state.turn_progress.tool_calls_failed;
        format!(" · 已处理 {done}/{}", state.turn_progress.tool_calls_total)
      } else {
        String::new()
      };
      Line::from(vec![
        Span::styled(
          format!(" {frame} "),
          Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
          format!("{phase}{progress}（Ctrl-C 取消）"),
          Style::default().fg(Color::DarkGray),
        ),
      ])
    } else {
      Line::from(Span::styled(" 就绪", Style::default().fg(Color::DarkGray)))
    };
    frame.render_widget(Paragraph::new(line), area);
  }

  fn constraints(&self) -> ratatui_kit::ratatui::layout::Constraint {
    ratatui_kit::ratatui::layout::Constraint::Length(1)
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn frames_cycle_over_ticks() {
    assert_eq!(FRAMES.len(), 8);
    assert_ne!(FRAMES[0], FRAMES[1]);
    // 帧索引按 tick 取模，8 步后回到起点
    let first = FRAMES[0usize % FRAMES.len()];
    let after_cycle = FRAMES[8usize % FRAMES.len()];
    assert_eq!(first, after_cycle);
  }

  #[test]
  fn phase_label_covers_all_variants() {
    let phases = [
      TurnPhase::BuildingRequest,
      TurnPhase::StreamingResponse,
      TurnPhase::ProcessingAssistantMessage,
      TurnPhase::GatheringToolCalls,
      TurnPhase::ExecutingTools,
      TurnPhase::ProcessingToolResults,
      TurnPhase::CheckingCancellation,
      TurnPhase::FinalizingTurn,
    ];
    for phase in phases {
      assert!(!phase_label(phase).is_empty());
    }
  }
}
