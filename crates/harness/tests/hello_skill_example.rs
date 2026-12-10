//! hello_skill 示例的静态样例校验。
//!
//! 保证 `examples/hello_skill/hello/SKILL.md` 始终能被 [`SkillsLoader`]
//! 解析出预期的 frontmatter——示例靠 CI 编译防「代码腐化」，这个测试
//! 防的是「样例内容腐化」（frontmatter 字段改动会让示例断言失效）。

use std::path::PathBuf;

use ra_harness::SkillsLoader;

#[test]
fn hello_skill_example_static_file_parses() {
  let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
    .join("examples")
    .join("hello_skill");
  let loader = SkillsLoader::new(vec![root]);
  let (skills, diagnostics) = loader.load();
  assert!(
    diagnostics.is_empty(),
    "static sample skill must load cleanly: {diagnostics:?}"
  );
  let skill = skills
    .iter()
    .find(|s| s.name == "hello")
    .expect("static sample skill 'hello' must be present");
  assert_eq!(
    skill.description,
    "Greet the user and explain where this instruction came from"
  );
  assert!(
    skill.content.contains("SKILL.md"),
    "skill body should explain its own origin"
  );
}
