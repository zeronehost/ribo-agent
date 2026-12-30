/// 检测工具参数中是否混入上游 XML 工具调用模板标记。
///
/// 递归扫描所有字符串值，只有 `<tool_call>` 与 `<arg_key>` / `<arg_value>`
/// 同时出现才判为污染，避免误伤正常文档或代码里的单个标签文本。
pub(crate) fn has_upstream_tool_markup(value: &serde_json::Value) -> bool {
  let mut has_call = false;
  let mut has_arg = false;
  collect_markup(value, &mut has_call, &mut has_arg);
  has_call && has_arg
}

/// 递归收集模板标记出现情况（短电路：两者齐备即停止遍历）。
pub(crate) fn collect_markup(
  value: &serde_json::Value,
  has_call: &mut bool,
  has_arg: &mut bool,
) {
  if *has_call && *has_arg {
    return;
  }
  match value {
    serde_json::Value::String(text) => {
      *has_call |= text.contains("<tool_call>");
      *has_arg |= text.contains("<arg_key>") || text.contains("<arg_value>");
    }
    serde_json::Value::Array(items) => {
      for item in items {
        collect_markup(item, has_call, has_arg);
      }
    }
    serde_json::Value::Object(map) => {
      for item in map.values() {
        collect_markup(item, has_call, has_arg);
      }
    }
    _ => {}
  }
}
