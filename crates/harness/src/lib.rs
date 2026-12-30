//! ra-harness：Agent 会话容器。
//!
//! 在 `ra-agent` 外部组合三类能力，不侵入主循环：
//! JSONL 会话持久化、上下文压缩、系统提示词与技能注入。

use std::collections::HashSet;
use std::sync::Arc;

use dashmap::DashMap;

use ra_agent::{
  agent::BaseAgent,
  error::{SESSION_BUSY, context_build_error, model_not_found, session_busy},
  session::SessionKind,
  traits::{RunPersister, SessionProvider, user_text_message},
  types::{CheckpointPolicy, CheckpointSink, RunAttribution},
};
use ra_core::{
  error::RiboResult,
  message::{Message, UserContent, UserMessage},
  utils::time::now_ms,
};
use ra_provider::ids::{ModelId, ModelRef, ProviderId};

pub mod compaction;
pub mod compaction_state;
pub mod config;
pub mod context;
pub mod input_check;
pub mod instructions;
pub mod memory;
pub mod replay;
pub mod session_provider;
pub mod session_store;
pub mod skills;
pub mod system_prompt;
pub mod test_util;

/// 私有模块：分支拓扑辅助（LCA / 祖先链）。
pub(crate) mod branch;

pub use self::compaction::{
  CompactionOutcome, CompactionReason, Compactor, estimate_context_tokens,
};
pub use self::compaction_state::{
  CompactionCache, CompactionState, CompactionStateSnapshot,
  fingerprint_message, locate_checkpoint,
};
pub use self::config::{CompactionConfig, ContextConfig, HarnessConfig};
pub use self::context::HarnessContext;
pub use self::instructions::{
  InstructionRoot, Instructions, MAX_AGENTS_BYTES, load_instructions,
};
pub use self::memory::{
  FileMemoryStore, LlmExtractor, MAX_QUERY_CHARS, MAX_RECORDS_PER_MESSAGE,
  MemoryConfig, MemoryCursor, MemoryExtractor, MemoryHit, MemoryKind,
  MemoryQuery, MemoryRecord, MemoryScope, MemoryStore, RuleExtractor,
  format_memory_section, memory_ordinal, memory_record_id, project_run,
  truncate_query,
};
pub use self::replay::{
  CompactionDiff, Landmark, LandmarkView, ReplayEvent, ReplayTimeline,
  RunSummary, TimelineMessage, ToolCallView, build_events, parse_timeline,
  truncate_chars,
};
pub use self::session_provider::PersistentSessionProvider;
pub use self::session_store::{
  JsonlSessionStore, MessageNode, ProjectionBody, ProjectionRecord,
  ReplayDiagnostic, ReplayDiagnosticCode, SessionReplay, SessionSnapshot,
};
pub use self::skills::{
  Skill, SkillDiagnostic, SkillDiagnosticCode, SkillRoot, SkillsLoader,
};
pub use self::system_prompt::{
  PLANNING_INSTRUCTION, SUBAGENT_INSTRUCTION, SystemPromptBuilder, escape_xml,
};

mod persistence_types;
pub(crate) use persistence_types::*;
pub use persistence_types::{Harness, RollbackOutcome};

mod harness_session;
#[allow(unused_imports)]
pub(crate) use harness_session::*;

mod harness_inspection;
#[allow(unused_imports)]
pub(crate) use harness_inspection::*;

mod harness_control;
#[allow(unused_imports)]
pub(crate) use harness_control::*;
