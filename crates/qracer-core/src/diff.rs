use std::collections::BTreeMap;

use serde::Serialize;
use serde_json::{Value, json};

use crate::adapter::Node;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DiffEntry {
    pub path: String,
    pub element: u32,
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after: Option<Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct TreeDiff {
    pub added: Vec<DiffEntry>,
    pub removed: Vec<DiffEntry>,
    pub changed: Vec<DiffEntry>,
}

impl TreeDiff {
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty() && self.changed.is_empty()
    }
}

struct Flat<'a> {
    node: &'a Node,
    signature: Value,
}

fn signature(node: &Node) -> Value {
    let bounds = node.bounds.map(|b| {
        json!([
            b.x.round() as i64,
            b.y.round() as i64,
            b.w.round() as i64,
            b.h.round() as i64
        ])
    });
    json!({
        "value": node.value,
        "states": node.states,
        "bounds": bounds,
        "actions": node.actions,
    })
}

fn flatten<'a>(node: &'a Node, prefix: &str, out: &mut BTreeMap<String, Flat<'a>>) {
    let mut seen: BTreeMap<(String, Option<String>), usize> = BTreeMap::new();
    for child in &node.children {
        let key = (child.role.clone(), child.name.clone());
        let index = seen.entry(key).or_default();
        let segment = match &child.name {
            Some(name) => format!("{}[{name:?}]#{index}", child.role),
            None => format!("{}#{index}", child.role),
        };
        *index += 1;
        let path = format!("{prefix}/{segment}");
        flatten(child, &path, out);
        out.insert(
            path,
            Flat {
                node: child,
                signature: signature(child),
            },
        );
    }
}

fn entry(path: &str, node: &Node, before: Option<Value>, after: Option<Value>) -> DiffEntry {
    DiffEntry {
        path: path.to_owned(),
        element: node.element,
        role: node.role.clone(),
        name: node.name.clone(),
        before,
        after,
    }
}

pub fn diff(old: &Node, new: &Node) -> TreeDiff {
    let root = |node: &Node| match &node.name {
        Some(name) => format!("{}[{name:?}]", node.role),
        None => node.role.clone(),
    };
    let mut before = BTreeMap::new();
    let mut after = BTreeMap::new();
    let (old_root, new_root) = (root(old), root(new));
    flatten(old, &old_root, &mut before);
    flatten(new, &new_root, &mut after);
    before.insert(
        old_root.clone(),
        Flat {
            node: old,
            signature: signature(old),
        },
    );
    after.insert(
        new_root.clone(),
        Flat {
            node: new,
            signature: signature(new),
        },
    );
    let mut result = TreeDiff::default();
    for (path, now) in &after {
        match before.get(path) {
            None => result.added.push(entry(path, now.node, None, None)),
            Some(was) if was.signature != now.signature => result.changed.push(entry(
                path,
                now.node,
                Some(was.signature.clone()),
                Some(now.signature.clone()),
            )),
            Some(_) => {}
        }
    }
    for (path, was) in &before {
        if !after.contains_key(path) {
            result.removed.push(entry(path, was.node, None, None));
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::Bounds;

    fn node(element: u32, role: &str, name: &str) -> Node {
        Node {
            element,
            role: role.into(),
            name: Some(name.into()),
            ..Node::default()
        }
    }

    fn window(children: Vec<Node>) -> Node {
        Node {
            children,
            ..node(1, "window", "Demo")
        }
    }

    #[test]
    fn identical_trees_have_no_difference_even_with_other_numbers() {
        let a = window(vec![node(2, "button", "OK"), node(3, "button", "OK")]);
        let b = window(vec![node(7, "button", "OK"), node(8, "button", "OK")]);
        assert!(diff(&a, &b).is_empty());
    }

    #[test]
    fn reports_added_removed_and_changed_nodes() {
        let a = window(vec![
            node(2, "button", "새 메모"),
            node(3, "text", "비어 있음"),
        ]);
        let mut title = node(4, "textbox", "제목");
        title.value = Some("장보기".into());
        let mut moved = node(2, "button", "새 메모");
        moved.bounds = Some(Bounds {
            x: 1.0,
            y: 2.0,
            w: 3.0,
            h: 4.0,
        });
        let b = window(vec![moved, title]);
        let d = diff(&a, &b);
        assert_eq!(d.added.len(), 1);
        assert_eq!(d.added[0].name.as_deref(), Some("제목"));
        assert_eq!(d.added[0].element, 4);
        assert_eq!(d.removed.len(), 1);
        assert_eq!(d.removed[0].role, "text");
        assert_eq!(d.changed.len(), 1);
        assert_eq!(d.changed[0].after.as_ref().unwrap()["bounds"][2], 3);
        assert!(!d.is_empty());
    }

    #[test]
    fn a_changed_state_is_a_change() {
        let a = window(vec![node(2, "checkbox", "저장")]);
        let mut checked = node(2, "checkbox", "저장");
        checked.states = vec!["checked".into()];
        let b = window(vec![checked]);
        let d = diff(&a, &b);
        assert_eq!((d.added.len(), d.removed.len(), d.changed.len()), (0, 0, 1));
    }
}
