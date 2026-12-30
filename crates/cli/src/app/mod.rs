//! REPL 主循环：命令分派、在途回合管理与事件渲染。
//!
//! 核心不变式：
//! - **复位权威**在回合任务完成分支（`turn_done_rx` 能拿到 `prompt`
//!   的 `Result`）；`AgentEnd` 仅作渲染权威——它早于落盘完成
//!   （agent_loop 事件 emit 先于 `store.append`），若由它复位会在
//!   append 进行中放行下一轮并吞掉落盘失败；
//! - 在途回合与当前会话键解耦：`/sessions <name>` 只影响后续回合；
//! - stdout 只承载对话渲染与提示，tracing 日志由 logging 落文件。

use std::future::Future;

use ra_core::error::RiboResult;
use tokio::io::AsyncBufReadExt as _;
use tokio::sync::mpsc;

use crate::commands::{Command, parse_line};
use crate::config::ConfigMode;
use crate::config::assemble::CliSession;
use crate::render::Renderer;

mod repl_types;
pub(crate) use repl_types::*;
pub use repl_types::{LineSource, Repl};

mod repl_chat;
#[allow(unused_imports)]
pub(crate) use repl_chat::*;

mod repl_inspection;
#[allow(unused_imports)]
pub(crate) use repl_inspection::*;

mod repl_io;
pub use repl_io::StdinLineSource;
pub(crate) use repl_io::*;

#[cfg(test)]
mod tests {
  use ra_tools::approval::{ApprovalOutcome, CUSTOM_OPTION, HumanAnswer};

  use super::*;

  #[test]
  fn parse_question_reply_covers_choice_and_custom() {
    let options = vec!["方案 A".into(), "方案 B".into(), CUSTOM_OPTION.into()];
    assert!(matches!(
      parse_question_reply("2", &options),
      QuestionReply::Answer(ApprovalOutcome::Answer(HumanAnswer {
        selected: Some(option),
        ..
      })) if option == "方案 B"
    ));
    assert!(matches!(
      parse_question_reply("3", &options),
      QuestionReply::ChooseCustom
    ));
    assert!(matches!(
      parse_question_reply("保留旧接口", &options),
      QuestionReply::Answer(ApprovalOutcome::Answer(HumanAnswer {
        selected: None,
        text,
      })) if text == "保留旧接口"
    ));
    assert!(matches!(
      parse_question_reply("   ", &options),
      QuestionReply::Empty
    ));
    // 自由输入模式（无选项）：任意文本直接作为回答
    assert!(matches!(
      parse_question_reply("偏好简洁", &[]),
      QuestionReply::Answer(ApprovalOutcome::Answer(HumanAnswer {
        selected: None,
        text,
      })) if text == "偏好简洁"
    ));
  }
}
