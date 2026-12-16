//! 分支拓扑辅助：祖先链回溯与最近公共祖先（LCA）。
//!
//! harness 内私有模块：[`rollback`](crate::Harness::rollback) 与
//! `prompt_messages_from` 的叶切换共用同一套祖先链逻辑，避免两处
//! 各写一套遍历。节点图直接来自 `list_nodes` 的文件序快照。

use std::collections::{HashMap, HashSet};

use crate::session_store::MessageNode;

/// 从 `leaf_id` 沿 `parent_id` 回溯祖先链（根 → 叶顺序）。
///
/// 叶不存在返回 `None`；环以 visited 集合防死循环（与回放口径一致：
/// 回放侧以文件序防环，此处以 id 集合兜底）。
pub(crate) fn ancestor_path<'a>(
  nodes: &'a [MessageNode],
  leaf_id: &str,
) -> Option<Vec<&'a MessageNode>> {
  let index_by_id: HashMap<&str, usize> = nodes
    .iter()
    .enumerate()
    .map(|(index, node)| (node.id.as_str(), index))
    .collect();
  let mut cursor = *index_by_id.get(leaf_id)?;
  let mut visited = HashSet::new();
  let mut path = Vec::new();
  while let Some(node) = nodes.get(cursor) {
    if !visited.insert(cursor) {
      break;
    }
    path.push(node);
    match node
      .parent_id
      .as_deref()
      .and_then(|parent| index_by_id.get(parent))
    {
      Some(&index) => cursor = index,
      None => break,
    }
  }
  path.reverse();
  Some(path)
}

/// 两条根 → 叶路径的最近公共祖先 id（最深公共节点）。
///
/// 两条路径都自根回溯而来，逐位比对取最后一个相同节点；任一路径
/// 为空返回 `None`（正常输入不会发生——路径至少含叶自身）。
pub(crate) fn lca_of_paths<'a>(
  a: &[&'a MessageNode],
  b: &[&'a MessageNode],
) -> Option<&'a str> {
  let mut lca = None;
  for (x, y) in a.iter().zip(b.iter()) {
    if x.id != y.id {
      break;
    }
    lca = Some(x.id.as_str());
  }
  lca
}

#[cfg(test)]
mod tests {
  use super::*;
  use ra_core::message::{Message, UserContent, UserMessage};

  fn node(id: &str, parent: Option<&str>) -> MessageNode {
    MessageNode {
      id: id.to_string(),
      parent_id: parent.map(str::to_string),
      line: 0,
      message: Message::User(UserMessage {
        visibility: None,
        content: UserContent::Text(id.to_string()),
        timestamp: 0,
      }),
    }
  }

  /// 线性链：LCA 就是浅侧节点本身。
  #[test]
  fn lca_on_linear_chain_is_shallower_node() {
    let nodes = vec![node("a", None), node("b", Some("a"))];
    let pa = ancestor_path(&nodes, "a").unwrap();
    let pb = ancestor_path(&nodes, "b").unwrap();
    assert_eq!(pa.len(), 1);
    assert_eq!(pb.len(), 2);
    assert_eq!(lca_of_paths(&pa, &pb), Some("a"));
    // 同一叶自身：LCA 是叶
    assert_eq!(lca_of_paths(&pb, &pb), Some("b"));
  }

  /// 分叉树：LCA 是分叉点，两路径在 LCA 之后各走各的。
  #[test]
  fn lca_on_forked_tree_is_fork_point() {
    let nodes = vec![
      node("root", None),
      node("u1", Some("root")),
      node("a1", Some("u1")),
      node("a2", Some("a1")),
      node("b1", Some("u1")),
    ];
    let pa = ancestor_path(&nodes, "a2").unwrap();
    let pb = ancestor_path(&nodes, "b1").unwrap();
    assert_eq!(lca_of_paths(&pa, &pb), Some("u1"));
    // 分叉段 = 当前叶路径上 LCA 之后的部分
    let start = pa.iter().position(|n| n.id == "u1").unwrap() + 1;
    let divergence: Vec<&str> =
      pa[start..].iter().map(|n| n.id.as_str()).collect();
    assert_eq!(divergence, vec!["a1", "a2"]);
  }

  /// 未知叶返回 `None`；环不死循环（visited 兜底）。
  #[test]
  fn unknown_leaf_returns_none_and_cycle_terminates() {
    let nodes = vec![node("a", None), node("b", Some("a"))];
    assert!(ancestor_path(&nodes, "ghost").is_none());

    // 构造环：c → d → c（手工覆盖 parent 模拟脏数据）
    let mut cyclic = vec![node("c", None), node("d", Some("c"))];
    cyclic[0].parent_id = Some("d".to_string());
    let path = ancestor_path(&cyclic, "d").unwrap();
    assert!(path.len() <= cyclic.len(), "环必须在 visited 处收敛");
  }
}
