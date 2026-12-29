//! 技能索引快照：装配期从 loader 成功集合投影的只读内存表。
//!
//! 系统提示只带技能清单，正文由模型按需经 `skill_read` 工具读取；
//! 索引在装配期一次性构造，运行期不重读盘。本 crate 不感知
//! `Skill` 类型与 harness 依赖方向。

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
  ///
  /// # Examples
  ///
  /// ```
  /// use ra_tools::skill::{SkillEntry, SkillIndex};
  ///
  /// let index = SkillIndex::from_entries([SkillEntry::new(
  ///   "bash", "/skills/bash.md", "Run shell commands",
  /// )]);
  /// assert_eq!(index.len(), 1);
  /// assert_eq!(index.names(), vec!["bash".to_string()]);
  /// ```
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

#[cfg(test)]
mod tests {
  use super::*;

  /// 场景：从条目构造索引并按名读取。
  ///
  /// 预期：条目原样可取，names 按 name 升序返回。
  #[test]
  fn from_entries_indexes_by_name_in_order() {
    let index = SkillIndex::from_entries([
      SkillEntry::new("z", "/skills/z.md", "z body"),
      SkillEntry::new("a", "/skills/a.md", "a body"),
    ]);
    assert_eq!(index.len(), 2);
    assert!(!index.is_empty());
    assert_eq!(index.names(), vec!["a".to_string(), "z".to_string()]);
    assert_eq!(
      index.get("a"),
      Some(&SkillEntry::new("a", "/skills/a.md", "a body"))
    );
    assert_eq!(index.get("missing"), None);
  }

  /// 场景：同名条目后写覆盖前写。
  ///
  /// 预期：索引长度保持 1，正文取最后一次插入值。
  #[test]
  fn duplicate_name_overwrites_previous_entry() {
    let mut index = SkillIndex::new();
    assert!(index.is_empty());
    index.insert(SkillEntry::new("a", "/a.md", "old"));
    index.insert(SkillEntry::new("a", "/a-new.md", "new"));
    assert_eq!(index.len(), 1);
    assert_eq!(index.get("a").expect("entry").content, "new");
  }
}
