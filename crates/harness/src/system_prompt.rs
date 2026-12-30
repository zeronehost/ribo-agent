//! 系统提示组装器。
//!
//! 技能段只携带**清单**（name / description / origin，属性值与
//! 文本一律 XML 转义），正文由模型按需经 `skill_read` 工具读取
//!（懒加载）；清单段尾附使用指令。

#[cfg(test)]
use std::path::Path;

use ra_core::message::{Content, TextContent};

use crate::instructions::Instructions;
use crate::skills::Skill;

/// 默认系统提示模板（英文：与模型指令语言一致，避免中英混排）。
const DEFAULT_TEMPLATE: &str = "\
You are a capable AI agent operating in a terminal workspace. \
Use the available tools to inspect files and run commands; \
prefer minimal, verifiable changes and report what you did.";

/// `[session] planning = true` 时注入的规划指引段。
///
/// 只表达「按任务复杂度自主决定是否规划」，不强制每轮调用 `plan`；
/// 作为静态段注入系统提示，保证同一会话内逐字节稳定（不随回合变化）。
pub const PLANNING_INSTRUCTION: &str = "\
<planning-guidance>
根据任务复杂度自行决定是否使用 `plan` 工具进行规划：复杂、多步骤任务先提交目标与有序步骤，并在推进过程中按实际完成情况更新步骤状态；简单请求无需规划，直接完成即可。
</planning-guidance>";

/// 主会话恒注入的子代理委派指引段（无需配置开关）。
///
/// 与 [`PLANNING_INSTRUCTION`] 同规则：只表达「按任务复杂度自主决定是否
/// 委派」，不强制派生；作为静态段注入，保证同一会话内逐字节稳定。
pub const SUBAGENT_INSTRUCTION: &str = "\
<subagent-guidance>
根据任务复杂度自行决定是否使用 `subagent` 工具委派子代理：边界清晰、自包含、需要较多独立探索或多步骤执行的子任务适合委派，并给出完整背景、目标与产出要求；简单直接或强依赖当前对话上下文的任务直接完成即可，无需委派。子代理看不到当前对话，也不能再派生子代理。
</subagent-guidance>";

/// 系统提示组装器。
///
/// 段落顺序：模板 → 环境 → 技能清单 → 自定义段 → 会话摘要。
/// `Clone` 供 [`HarnessContext`](crate::context::HarnessContext) 在
/// build 阶段临时追加运行期段（长期记忆）而不改装配期状态。
#[derive(Clone)]
pub struct SystemPromptBuilder {
  template: String,
  include_env: bool,
  custom: Vec<String>,
  /// 域内 AGENTS.md 拼接内容；空集不产段。
  instructions: Option<Instructions>,
}

impl Default for SystemPromptBuilder {
  fn default() -> Self {
    Self::new()
  }
}

impl SystemPromptBuilder {
  /// 创建默认组装器（默认模板 + 环境段开 + 无自定义段）。
  pub fn new() -> Self {
    Self {
      template: DEFAULT_TEMPLATE.to_string(),
      include_env: true,
      custom: Vec::new(),
      instructions: None,
    }
  }

  /// 覆盖模板。
  pub fn with_template(mut self, template: impl Into<String>) -> Self {
    self.template = template.into();
    self
  }

  /// 开关环境段。
  pub fn with_environment(mut self, include: bool) -> Self {
    self.include_env = include;
    self
  }

  /// 追加自定义段（按添加顺序拼接）。
  pub fn with_custom_section(mut self, section: impl Into<String>) -> Self {
    self.custom.push(section.into());
    self
  }

  /// 按 `[session] planning` 开关注入规划指引段（关闭时不注入）。
  pub fn with_planning(mut self, enabled: bool) -> Self {
    if enabled {
      self.custom.push(PLANNING_INSTRUCTION.to_string());
    }
    self
  }

  /// 注入子代理委派指引段（主会话恒注入，按任务复杂度自主决定是否委派）。
  pub fn with_subagent_guidance(mut self) -> Self {
    self.custom.push(SUBAGENT_INSTRUCTION.to_string());
    self
  }

  /// 注入域内 `AGENTS.md` 拼接内容。
  /// 空集时 build 不产 `<agents-instructions>` 段。
  pub fn with_instructions(mut self, instructions: Instructions) -> Self {
    self.instructions = Some(instructions);
    self
  }

  /// 组装系统提示（返回单段 `Content::Text`）。
  ///
  /// 段落顺序：模板 → 环境 → 技能清单 → 自定义段 → 会话摘要。
  /// 不追加压缩提示段（兼容旧调用方）；需要提示时用 [`Self::build_compaction`]。
  pub fn build(&self, skills: &[Skill], summary: Option<&str>) -> Vec<Content> {
    self.build_compaction(skills, summary, false, None)
  }

  /// 组装系统提示并追加压缩提示段。
  ///
  /// 段落顺序：模板 → 环境 → 技能清单 → 自定义段 → 会话摘要 →
  /// 过期提示 / 回退提示。
  ///
  /// - `fallback_hint == true` 且无摘要时追加 `<compaction-fallback>`；
  /// - `outdated_hint == Some(N)` 时追加 `<conversation-summary-outdated>`。
  ///
  /// 两个提示段只表达"前文缺失/摘要陈旧"，不暴露摘要文本或截断条数，
  /// 目的是避免模型"假装记得"导致幻觉。
  pub fn build_compaction(
    &self,
    skills: &[Skill],
    summary: Option<&str>,
    fallback_hint: bool,
    outdated_hint: Option<u32>,
  ) -> Vec<Content> {
    let mut sections: Vec<String> = Vec::new();

    // 1. 模板
    let t = self.template.trim();
    if !t.is_empty() {
      sections.push(t.to_string());
    }

    // 2. 环境段
    if self.include_env {
      let cwd = std::env::current_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "<unknown>".to_string());
      sections.push(format!(
        "<environment>\n<cwd>{cwd}</cwd>\n<platform>{}</platform>\n<arch>{}</arch>\n</environment>",
        escape_xml(std::env::consts::OS),
        escape_xml(std::env::consts::ARCH),
      ));
    }

    // 3. 技能清单（懒加载：只带元信息，正文经 skill_read 按需读取）
    if !skills.is_empty() {
      let mut list = "<available-skills>\n".to_string();
      for skill in skills {
        list.push_str(&format!(
          "  <skill name=\"{}\" description=\"{}\" origin=\"{}\"/>\n",
          escape_xml(&skill.name),
          escape_xml(&skill.description),
          escape_xml(&skill.origin),
        ));
      }
      list.push_str("</available-skills>\n\n");
      list.push_str(SKILL_READ_INSTRUCTION);
      sections.push(list);
    }

    // 3.5 域内 AGENTS.md 指令段（文档级资源，默认加载）
    if let Some(instructions) = &self.instructions
      && !instructions.is_empty()
    {
      sections.push(format!(
        "<agents-instructions>\n{}\n</agents-instructions>",
        instructions.content.trim()
      ));
    }

    // 4. 自定义段
    for c in &self.custom {
      let c = c.trim();
      if !c.is_empty() {
        sections.push(c.to_string());
      }
    }

    // 5. 摘要（模型生成文本，不转义）
    if let Some(s) = summary {
      let s = s.trim();
      if !s.is_empty() {
        sections.push(format!(
          "<conversation-summary>\n{s}\n</conversation-summary>"
        ));
      }
    }

    // 6. 摘要过期提示：冷却期复用旧摘要且已存在多轮
    if let Some(age) = outdated_hint {
      sections.push(format!(
        "<conversation-summary-outdated>\nThis summary is from {age} turns ago; some recent context may be missing.\n</conversation-summary-outdated>"
      ));
    }

    // 7. 回退提示：无摘要且发生截断——告知模型前文缺失
    if fallback_hint && summary.is_none() {
      sections.push(
        "<compaction-fallback>\nEarlier conversation turns were omitted; no summary is available for this request.\n</compaction-fallback>"
          .to_string(),
      );
    }

    if sections.is_empty() {
      return Vec::new();
    }

    let content = sections.join("\n\n");
    vec![Content::Text(TextContent {
      content,
      signature: None,
    })]
  }
}

/// 技能清单段尾的懒加载使用指令：
/// 说清用哪个工具、传什么参数、何时读。
const SKILL_READ_INSTRUCTION: &str = "\
To use a skill listed above, read its full instructions first with the \
`skill_read` tool (argument: {\"name\": \"<skill name>\"}). The listing \
carries only a one-line description; call `skill_read` whenever you need \
a skill's detailed steps. Reading a skill costs one extra tool call on \
first use.";

/// XML 文本 / 属性转义：`&` `<` `>` `"` `'` 分别替换为实体。
pub fn escape_xml(raw: &str) -> String {
  raw
    .replace('&', "&amp;")
    .replace('<', "&lt;")
    .replace('>', "&gt;")
    .replace('"', "&quot;")
    .replace('\'', "&apos;")
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::skills::Skill;

  fn skill(name: &str, desc: &str, content: &str) -> Skill {
    Skill {
      name: name.to_string(),
      description: desc.to_string(),
      content: content.to_string(),
      location: Path::new("/skills").join(format!("{name}.md")),
      origin: "project".to_string(),
    }
  }

  /// build 含环境段 + 2 技能 → 输出含 `<environment>` 与两条 `<skill .../>`。
  #[test]
  fn build_includes_env_and_skills() {
    let skills = vec![
      skill("bash", "Run shell", "# bash\nrun things"),
      skill("write-file", "Write file", "# write\nwrite things"),
    ];

    let prompt = SystemPromptBuilder::new()
      .with_template("TPL")
      .with_environment(true)
      .build(&skills, None);

    assert_eq!(prompt.len(), 1);
    let text = match &prompt[0] {
      Content::Text(t) => &t.content,
      _ => panic!("expected Text"),
    };

    assert!(text.contains("<environment>"));
    assert!(text.contains("<platform>"));
    assert!(text.contains("<arch>"));
    assert!(text.contains("<available-skills>"));
    assert!(text.contains("name=\"bash\""));
    assert!(text.contains("name=\"write-file\""));
  }

  /// 技能正文含 `<xml>` 与特征 marker；清单条目只转义 description、
  /// 不携带正文；段尾附 skill_read 使用指令。
  #[test]
  fn listing_escapes_and_excludes_body() {
    let s = skill(
      "xml-skill",
      "Desc with <xml> & \"quotes\"",
      "SKILL_BODY_MARKER Body with <xml> & &amp;",
    );

    let listing = SystemPromptBuilder::new()
      .with_environment(false)
      .build(std::slice::from_ref(&s), None);
    let listing_text = match &listing[0] {
      Content::Text(t) => &t.content,
      _ => panic!("expected Text"),
    };

    // description 属性值被转义（< / & / " 全部实体化），结构不破坏
    assert!(
      listing_text.contains(
        "description=\"Desc with &lt;xml&gt; &amp; &quot;quotes&quot;\""
      ),
      "description 应转义: {listing_text}"
    );
    // 正文特征串不得出现在清单段
    assert!(
      !listing_text.contains("SKILL_BODY_MARKER"),
      "正文不应进系统提示"
    );
    // 懒加载指令：工具名 + 参数名
    assert!(listing_text.contains("skill_read"));
    assert!(listing_text.contains("\"name\""));
  }

  /// description 含 `"` 与 `<` 时 `<skill .../>` 属性结构不被破坏。
  #[test]
  fn skill_descriptions_are_xml_escaped() {
    let s = skill("evil", "says \"hi\" and <b>bold</b>", "body");
    let listing = SystemPromptBuilder::new()
      .with_environment(false)
      .build(std::slice::from_ref(&s), None);
    let text = match &listing[0] {
      Content::Text(t) => &t.content,
      _ => panic!("expected Text"),
    };
    // 每个 <skill 条目仍是自闭合单行结构
    let skill_line = text
      .lines()
      .find(|l| l.contains("<skill name=\"evil\""))
      .expect("skill line exists");
    assert!(
      skill_line.trim_end().ends_with("/>"),
      "属性破坏会吞掉自闭合结尾: {skill_line}"
    );
    assert!(skill_line.contains("&quot;hi&quot;"));
    assert!(skill_line.contains("&lt;b&gt;bold&lt;/b&gt;"));
  }

  /// 补充：无 template 无 skills 无 env → 返回空 Vec。
  #[test]
  fn empty_build_returns_empty_vec() {
    let prompt = SystemPromptBuilder::new()
      .with_template("")
      .with_environment(false)
      .build(&[], None);
    assert!(prompt.is_empty());
  }

  /// 补充：summary 非空 → 追加 `<conversation-summary>` 段。
  #[test]
  fn summary_append_as_xml_block() {
    let prompt = SystemPromptBuilder::new()
      .with_template("TPL")
      .with_environment(false)
      .build(&[], Some("This is summary"));
    let text = match &prompt[0] {
      Content::Text(t) => &t.content,
      _ => panic!("expected Text"),
    };
    assert!(text.contains("<conversation-summary>"));
    assert!(text.contains("This is summary"));
  }

  /// 无摘要 + fallback_hint → 追加 `<compaction-fallback>` 段。
  #[test]
  fn fallback_hint_appends_compaction_fallback() {
    let prompt = SystemPromptBuilder::new()
      .with_template("TPL")
      .with_environment(false)
      .build_compaction(&[], None, true, None);
    let text = match &prompt[0] {
      Content::Text(t) => &t.content,
      _ => panic!("expected Text"),
    };
    assert!(text.contains("<compaction-fallback>"));
    assert!(text.contains("no summary is available"));
  }

  /// 有摘要时即使 fallback_hint=true 也不追加回退段。
  #[test]
  fn fallback_hint_ignored_when_summary_present() {
    let prompt = SystemPromptBuilder::new()
      .with_template("TPL")
      .with_environment(false)
      .build_compaction(&[], Some("kept"), true, None);
    let text = match &prompt[0] {
      Content::Text(t) => &t.content,
      _ => panic!("expected Text"),
    };
    assert!(!text.contains("<compaction-fallback>"));
  }

  /// outdated_hint=Some(N) → 追加过期提示段且含 N。
  #[test]
  fn outdated_hint_appends_outdated_section_with_age() {
    let prompt = SystemPromptBuilder::new()
      .with_template("TPL")
      .with_environment(false)
      .build_compaction(&[], Some("kept"), false, Some(5));
    let text = match &prompt[0] {
      Content::Text(t) => &t.content,
      _ => panic!("expected Text"),
    };
    assert!(text.contains("<conversation-summary-outdated>"));
    assert!(text.contains("from 5 turns ago"));
  }

  /// 技能清单带 origin 属性（来源域标签）。
  #[test]
  fn skill_list_includes_origin_attribute() {
    let mut s = skill("review", "desc", "body");
    s.origin = "plugin:company".to_string();
    let prompt = SystemPromptBuilder::new()
      .with_template("TPL")
      .with_environment(false)
      .build(&[s], None);
    let text = match &prompt[0] {
      Content::Text(t) => &t.content,
      _ => panic!("expected Text"),
    };
    assert!(text.contains("origin=\"plugin:company\""));
  }

  /// Instructions 非空 → 产 <agents-instructions> 段；空 → 不产。
  #[test]
  fn agents_instructions_section_conditional() {
    let instr = Instructions {
      content: "<!-- source: project (x) -->\nBe concise".to_string(),
      sources: vec![crate::instructions::InstructionSource {
        origin: "project".to_string(),
        path: std::path::PathBuf::from("x/AGENTS.md"),
        truncated: false,
      }],
    };
    let with = SystemPromptBuilder::new()
      .with_template("TPL")
      .with_environment(false)
      .with_instructions(instr)
      .build(&[], None);
    let text = match &with[0] {
      Content::Text(t) => &t.content,
      _ => panic!("expected Text"),
    };
    assert!(text.contains("<agents-instructions>"));
    assert!(text.contains("Be concise"));

    let without = SystemPromptBuilder::new()
      .with_template("TPL")
      .with_environment(false)
      .build(&[], None);
    let text2 = match &without[0] {
      Content::Text(t) => &t.content,
      _ => panic!("expected Text"),
    };
    assert!(!text2.contains("<agents-instructions>"));
  }

  /// 补充：custom section 非空 → 追加。
  #[test]
  fn custom_section_appended_in_order() {
    let prompt = SystemPromptBuilder::new()
      .with_template("TPL")
      .with_environment(false)
      .with_custom_section("C1")
      .with_custom_section("C2")
      .build(&[], None);
    let text = match &prompt[0] {
      Content::Text(t) => &t.content,
      _ => panic!("expected Text"),
    };
    assert!(text.contains("TPL\n\nC1\n\nC2"));
  }

  /// planning 开启时注入按任务复杂度使用 plan 的指引；关闭时完全不注入。
  #[test]
  fn planning_flag_injects_stable_guidance_section() {
    let builder = SystemPromptBuilder::new()
      .with_template("TPL")
      .with_environment(false)
      .with_planning(true);
    let first = builder.build(&[], None);
    let second = builder.build(&[], None);
    assert_eq!(first, second, "系统提示逐字节稳定");
    let text = match &first[0] {
      Content::Text(t) => &t.content,
      _ => panic!("expected Text"),
    };
    assert!(text.contains("<planning-guidance>"));
    assert!(text.contains("plan"));
    assert!(text.contains("复杂"));
    assert!(text.contains("简单请求无需规划"));

    let without = SystemPromptBuilder::new()
      .with_template("TPL")
      .with_environment(false)
      .with_planning(false)
      .build(&[], None);
    let text = match &without[0] {
      Content::Text(t) => &t.content,
      _ => panic!("expected Text"),
    };
    assert!(!text.contains("<planning-guidance>"));
    assert!(!text.contains("PLANNING_INSTRUCTION"));
  }

  /// 子代理委派指引为静态段：逐字节稳定，且只随调用注入。
  #[test]
  fn subagent_guidance_is_stable_and_opt_in() {
    let builder = SystemPromptBuilder::new()
      .with_template("TPL")
      .with_environment(false)
      .with_subagent_guidance();
    let first = builder.build(&[], None);
    let second = builder.build(&[], None);
    assert_eq!(first, second, "系统提示逐字节稳定");
    let text = match &first[0] {
      Content::Text(t) => &t.content,
      _ => panic!("expected Text"),
    };
    assert!(text.contains(SUBAGENT_INSTRUCTION));
    assert!(text.contains("根据任务复杂度"));
    assert!(text.contains("简单直接或强依赖当前对话上下文"));

    let without = SystemPromptBuilder::new()
      .with_template("TPL")
      .with_environment(false)
      .build(&[], None);
    let text = match &without[0] {
      Content::Text(t) => &t.content,
      _ => panic!("expected Text"),
    };
    assert!(!text.contains("<subagent-guidance>"));
  }
}
