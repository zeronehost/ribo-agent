//! `skill_read` 工具：按 name 从技能索引快照读取技能正文。
//!
//! 技能描述懒加载（42 号）的读取侧：系统提示只带清单，
//! 正文由模型按需经本工具获取。索引在装配期由 [`SkillIndex`]
//! 一次性构造（内存快照，运行期不重读盘），本 crate 不感知
//! `Skill` 类型与 harness 依赖方向。
//!
//! 沙箱：正文从内存快照返回，不落盘读取，天然无路径越界面；
//! `location` 仅作为只读信息出现在错误与展示层。

use std::sync::Arc;

use ra_core::{
  error::RiboResult,
  message::{Schema, TextContent, ToolSchema},
};

use crate::{
  context::ToolContext,
  error::{invalid_arguments, skill_not_found},
  traits::AgentTool,
  types::{ToolExecutionResult, ToolOutput},
};

/// 技能索引条目（装配期从 loader 结果投影）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillEntry {
  /// 技能名（索引键）。
  pub name: String,
  /// 来源文件路径（只读展示信息）。
  pub location: String,
  /// 技能正文。
  pub content: String,
}

impl SkillEntry {
  /// 从字段构造条目。
  pub fn new(
    name: impl Into<String>,
    location: impl Into<String>,
    content: impl Into<String>,
  ) -> Self {
    Self {
      name: name.into(),
      location: location.into(),
      content: content.into(),
    }
  }
}

/// 技能索引快照（name → 条目的只读映射）。
///
/// 装配层从 `SkillsLoader::load()` 的成功集合构造；诊断技能不进
/// 索引（诊断责任在 loader）。构造后不可变——技能正文更新不热
/// 加载，重启生效。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SkillIndex {
  entries: std::collections::BTreeMap<String, SkillEntry>,
}

impl SkillIndex {
  /// 创建空索引。
  pub fn new() -> Self {
    Self::default()
  }

  /// 插入一条技能（同名后写覆盖前写）。
  pub fn insert(&mut self, entry: SkillEntry) {
    self.entries.insert(entry.name.clone(), entry);
  }

  /// 从条目迭代构造索引。
  pub fn from_entries(entries: impl IntoIterator<Item = SkillEntry>) -> Self {
    let mut index = Self::new();
    for entry in entries {
      index.insert(entry);
    }
    index
  }

  /// 按名取条目。
  pub fn get(&self, name: &str) -> Option<&SkillEntry> {
    self.entries.get(name)
  }

  /// 索引内技能数。
  pub fn len(&self) -> usize {
    self.entries.len()
  }

  /// 索引是否为空。
  pub fn is_empty(&self) -> bool {
    self.entries.is_empty()
  }

  /// 全部技能名（name 升序）。
  pub fn names(&self) -> Vec<String> {
    self.entries.keys().cloned().collect()
  }
}

/// `skill_read` 工具：按 name 返回技能正文。
pub struct SkillReadTool {
  /// 构造期固化的工具声明。
  schema: ToolSchema,
  /// 装配期注入的只读快照。
  index: Arc<SkillIndex>,
}

impl SkillReadTool {
  fn new(index: Arc<SkillIndex>) -> Self {
    Self {
      schema: ToolSchema {
        name: "skill_read".to_string(),
        description: "Read the full instructions of a skill by name. \
          The system prompt lists available skills (name / description only); \
          call this tool with the skill's name when you need its detailed \
          instructions to perform a task."
          .to_string(),
        input_schema: Schema(serde_json::json!({
          "type": "object",
          "properties": {
            "name": {
              "type": "string",
              "description": "Skill name as listed in available-skills"
            }
          },
          "required": ["name"],
          "additionalProperties": false
        })),
        constrained_sampling: None,
      },
      index,
    }
  }
}

#[async_trait::async_trait]
impl AgentTool for SkillReadTool {
  /// 返回构造期固化的工具声明。
  fn schema(&self) -> &ToolSchema {
    &self.schema
  }

  /// 展示名。
  fn label(&self) -> &str {
    "SkillRead"
  }

  /// 执行模式：轻量内存读，串行执行（42 号设计约定）。
  fn execution_mode(&self) -> crate::types::ToolExecutionMode {
    crate::types::ToolExecutionMode::Sequential
  }

  /// 按名取正文；未知名返回 `tool.skill_not_found`。
  async fn execute(
    &self,
    _tool_call_id: &str,
    args: serde_json::Value,
    _ctx: &ToolContext,
  ) -> RiboResult<ToolExecutionResult> {
    let name = args.get("name").and_then(|v| v.as_str()).ok_or_else(|| {
      invalid_arguments("skill_read", "field 'name' must be a string")
    })?;

    let entry = self
      .index
      .get(name)
      .ok_or_else(|| skill_not_found(name, &self.index.names()))?;

    // 空正文照常返回，附一行提示（与 43 号空内容口径一致）
    let mut text = entry.content.clone();
    if text.trim().is_empty() {
      text.push_str("\n\n(This skill has an empty body.)");
    }

    Ok(ToolExecutionResult {
      content: vec![ToolOutput::Text(TextContent {
        content: text,
        signature: None,
      })],
      ..Default::default()
    })
  }
}

/// 工厂函数：从技能索引快照构造 `skill_read` 工具实例。
pub fn create_skill_read_tool(index: Arc<SkillIndex>) -> Arc<dyn AgentTool> {
  Arc::new(SkillReadTool::new(index))
}

#[cfg(test)]
mod tests {
  use serde_json::json;

  use super::*;
  use crate::error::{INVALID_ARGUMENTS, SKILL_NOT_FOUND};

  /// 取结果首个文本块内容。
  fn first_text(result: &ToolExecutionResult) -> &str {
    match &result.content[0] {
      ToolOutput::Text(t) => &t.content,
      ToolOutput::Image(_) => panic!("expected text output"),
    }
  }

  fn sample_index() -> Arc<SkillIndex> {
    Arc::new(SkillIndex::from_entries([
      SkillEntry::new("bash", "/skills/bash.md", "Run shell commands"),
      SkillEntry::new("empty", "/skills/empty.md", "   "),
    ]))
  }

  /// 场景：按 name 取正文成功。
  ///
  /// 预期：输出正文原样返回。
  #[tokio::test]
  async fn returns_content_by_name() {
    let tool = create_skill_read_tool(sample_index());
    let result = tool
      .execute("c1", json!({ "name": "bash" }), &ToolContext::detached())
      .await
      .expect("skill_read should succeed");
    assert_eq!(first_text(&result), "Run shell commands");
  }

  /// 场景：未知名。
  ///
  /// 预期：`tool.skill_not_found`，错误信息含可用技能名提示。
  #[tokio::test]
  async fn unknown_name_rejected() {
    let tool = create_skill_read_tool(sample_index());
    let err = tool
      .execute("c1", json!({ "name": "ghost" }), &ToolContext::detached())
      .await
      .unwrap_err();
    assert_eq!(err.code(), SKILL_NOT_FOUND);
    assert!(err.to_string().contains("bash"), "错误提示应列出可用技能名");
  }

  /// 场景：name 缺失或非字符串。
  ///
  /// 预期：`tool.invalid_arguments`。
  #[tokio::test]
  async fn rejects_missing_or_non_string_name() {
    let tool = create_skill_read_tool(sample_index());
    for args in [json!({}), json!({ "name": 42 })] {
      let err = tool
        .execute("c1", args, &ToolContext::detached())
        .await
        .unwrap_err();
      assert_eq!(err.code(), INVALID_ARGUMENTS);
    }
  }

  /// 场景：空正文技能返回附提示的空串，不报错。
  #[tokio::test]
  async fn empty_body_returns_with_hint() {
    let tool = create_skill_read_tool(sample_index());
    let result = tool
      .execute("c1", json!({ "name": "empty" }), &ToolContext::detached())
      .await
      .expect("empty-body skill should not error");
    assert!(first_text(&result).contains("empty body"));
  }

  /// 场景：执行模式为 Sequential。
  #[test]
  fn execution_mode_is_sequential() {
    let tool = create_skill_read_tool(sample_index());
    assert!(matches!(
      tool.execution_mode(),
      crate::types::ToolExecutionMode::Sequential
    ));
  }
}
