//! `Accessibility.getFullAXTree` nodes → qracer snapshot nodes.
//!
//! The raw tree is parsed leniently (unknown roles and properties are kept as
//! strings) so a newer Chrome does not break snapshots. Ignored nodes and
//! anonymous `generic`/`none` containers are dropped and their children
//! promoted; inline text boxes are dropped; a static text that only repeats
//! its parent's name is dropped.

use std::collections::{HashMap, HashSet};

use qracer_core::adapter::Node;
use serde::Deserialize;
use serde_json::Value;

use crate::refs::{DocKey, RefTable};

/// Deepest level converted; deeper nodes are cut and the snapshot is marked truncated.
const MAX_DEPTH: usize = 256;
/// Deepest level of the raw tree walked, counting dropped (ignored or
/// anonymous) nodes too, so that a deep chain of dropped nodes cannot
/// overflow the stack; deeper raw nodes are cut and the snapshot is marked
/// truncated.
const MAX_RAW_DEPTH: usize = 512;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AxNodeRaw {
    pub node_id: String,
    #[serde(default)]
    pub ignored: bool,
    #[serde(default)]
    pub role: Option<AxValueRaw>,
    #[serde(default)]
    pub name: Option<AxValueRaw>,
    #[serde(default)]
    pub value: Option<AxValueRaw>,
    #[serde(default)]
    pub properties: Vec<AxPropertyRaw>,
    #[serde(default)]
    pub child_ids: Vec<String>,
    #[serde(default)]
    pub parent_id: Option<String>,
    #[serde(default, rename = "backendDOMNodeId")]
    pub backend_dom_node_id: Option<i64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AxValueRaw {
    #[serde(default)]
    pub value: Option<Value>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AxPropertyRaw {
    pub name: String,
    pub value: AxValueRaw,
}

impl AxValueRaw {
    fn text(&self) -> Option<String> {
        match self.value.as_ref()? {
            Value::String(s) => Some(s.clone()),
            Value::Null => None,
            Value::Bool(b) => Some(b.to_string()),
            Value::Number(n) => Some(n.to_string()),
            other => Some(other.to_string()),
        }
    }
}

fn non_empty(text: Option<String>) -> Option<String> {
    text.map(|t| t.trim().to_owned()).filter(|t| !t.is_empty())
}

/// qracer state words from accessibility properties.
pub fn states(properties: &[AxPropertyRaw]) -> Vec<String> {
    let mut states = Vec::new();
    for property in properties {
        let value = property.value.value.as_ref();
        let truthy = matches!(value, Some(Value::Bool(true)))
            || matches!(value, Some(Value::String(s)) if s == "true");
        let text = value.and_then(Value::as_str).unwrap_or_default();
        let word = match property.name.as_str() {
            "disabled" | "focused" | "selected" | "readonly" | "required" | "modal" | "busy"
                if truthy =>
            {
                Some(property.name.clone())
            }
            "checked" if truthy => Some("checked".to_owned()),
            "checked" | "pressed" if text == "mixed" => Some("mixed".to_owned()),
            "pressed" if truthy => Some("pressed".to_owned()),
            "expanded" => Some(if truthy { "expanded" } else { "collapsed" }.to_owned()),
            "invalid" if !text.is_empty() && text != "false" => Some("invalid".to_owned()),
            _ => None,
        };
        if let Some(word) = word
            && !states.contains(&word)
        {
            states.push(word);
        }
    }
    states
}

/// Result of converting one document's tree.
#[derive(Debug)]
pub struct Converted {
    pub root: Option<Node>,
    pub truncated: bool,
}

struct Converter<'a> {
    nodes: HashMap<&'a str, &'a AxNodeRaw>,
    /// Raw nodes already walked: a node listed twice (a cycle or a shared
    /// child in a malformed tree) is converted once.
    visited: HashSet<&'a str>,
    doc: &'a DocKey,
    refs: &'a mut RefTable,
    budget: &'a mut usize,
    truncated: bool,
}

impl<'a> Converter<'a> {
    /// `depth` counts kept nodes, `raw_depth` every raw node on the path.
    /// `parent_name` is the name of the nearest kept ancestor's node when
    /// this is its direct child.
    fn convert(
        &mut self,
        id: &str,
        depth: usize,
        raw_depth: usize,
        parent_name: Option<&str>,
    ) -> Vec<Node> {
        let Some(raw) = self.nodes.get(id).copied() else {
            return Vec::new();
        };
        if raw_depth >= MAX_RAW_DEPTH {
            self.truncated = true;
            return Vec::new();
        }
        if !self.visited.insert(raw.node_id.as_str()) {
            return Vec::new();
        }
        let role = raw
            .role
            .as_ref()
            .and_then(AxValueRaw::text)
            .unwrap_or_else(|| "unknown".to_owned());
        if role == "InlineTextBox" {
            return Vec::new();
        }
        let name = non_empty(raw.name.as_ref().and_then(AxValueRaw::text));
        // Text that only repeats its parent's name is dropped before it is
        // counted, so it neither uses the node limit nor marks a snapshot
        // that fits exactly as truncated.
        if role == "StaticText"
            && name.is_some()
            && name.as_deref() == parent_name
            && self.only_text_boxes(raw)
        {
            return Vec::new();
        }
        let anonymous = matches!(role.as_str(), "generic" | "none") && name.is_none();
        if raw.ignored || anonymous {
            return self.children(raw, depth, raw_depth + 1, parent_name);
        }
        if *self.budget == 0 || depth >= MAX_DEPTH {
            self.truncated = true;
            return Vec::new();
        }
        *self.budget -= 1;
        let element = self
            .refs
            .assign(self.doc, raw.backend_dom_node_id, &raw.node_id);
        let mut children = self.children(raw, depth + 1, raw_depth + 1, name.as_deref());
        if let Some(name) = &name {
            let before = children.len();
            children.retain(|child| {
                !(child.role == "StaticText"
                    && child.children.is_empty()
                    && child.name.as_deref() == Some(name.as_str()))
            });
            // Dropped nodes do not count against the node limit.
            *self.budget += before - children.len();
        }
        vec![Node {
            element,
            role,
            name,
            value: non_empty(raw.value.as_ref().and_then(AxValueRaw::text)),
            states: states(&raw.properties),
            children,
            ..Node::default()
        }]
    }

    fn children(
        &mut self,
        raw: &'a AxNodeRaw,
        depth: usize,
        raw_depth: usize,
        parent_name: Option<&str>,
    ) -> Vec<Node> {
        let mut out = Vec::new();
        for child in &raw.child_ids {
            out.extend(self.convert(child, depth, raw_depth, parent_name));
        }
        out
    }

    /// Whether every child of `raw` is an `InlineTextBox` (never kept).
    fn only_text_boxes(&self, raw: &AxNodeRaw) -> bool {
        raw.child_ids.iter().all(|id| {
            self.nodes.get(id.as_str()).is_none_or(|child| {
                child.role.as_ref().and_then(AxValueRaw::text).as_deref() == Some("InlineTextBox")
            })
        })
    }
}

/// Converts the tree of one document. `budget` is the number of nodes the
/// whole snapshot may still keep; it is shared by all frames.
pub fn convert(
    nodes: &[AxNodeRaw],
    doc: &DocKey,
    refs: &mut RefTable,
    budget: &mut usize,
) -> Converted {
    let Some(root) = nodes
        .iter()
        .find(|n| n.parent_id.is_none())
        .or_else(|| nodes.first())
    else {
        return Converted {
            root: None,
            truncated: false,
        };
    };
    let mut converter = Converter {
        nodes: nodes.iter().map(|n| (n.node_id.as_str(), n)).collect(),
        visited: HashSet::new(),
        doc,
        refs,
        budget,
        truncated: false,
    };
    let mut top = converter.convert(&root.node_id, 0, 0, None);
    let truncated = converter.truncated;
    let root = match top.len() {
        0 => None,
        1 => top.pop(),
        // The root itself was dropped and several children were promoted:
        // keep them under a document node.
        _ => Some(Node {
            element: converter
                .refs
                .assign(doc, root.backend_dom_node_id, &root.node_id),
            role: "RootWebArea".to_owned(),
            name: None,
            value: None,
            states: Vec::new(),
            children: top,
            ..Node::default()
        }),
    };
    Converted { root, truncated }
}

/// Appends `child` (a frame's document) under the node `owner` (its iframe
/// element). Returns false (and drops `child`) when `owner` is not in the tree.
pub fn attach(tree: &mut Node, owner: u32, child: Node) -> bool {
    fn find(node: &mut Node, owner: u32) -> Option<&mut Node> {
        if node.element == owner {
            return Some(node);
        }
        node.children.iter_mut().find_map(|c| find(c, owner))
    }
    match find(tree, owner) {
        Some(node) => {
            node.children.push(child);
            true
        }
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::refs::NodeKey;
    use serde_json::json;
    use std::collections::HashSet;

    fn doc() -> DocKey {
        DocKey {
            frame_id: "F".into(),
            loader_id: "L".into(),
        }
    }

    fn parse(value: Value) -> Vec<AxNodeRaw> {
        serde_json::from_value(value).unwrap()
    }

    fn sample() -> Vec<AxNodeRaw> {
        parse(json!([
            {"nodeId": "1", "ignored": false, "role": {"type": "internalRole", "value": "RootWebArea"},
             "name": {"type": "computedString", "value": "Notes"}, "childIds": ["2"], "backendDOMNodeId": 1},
            {"nodeId": "2", "ignored": true, "role": {"type": "role", "value": "none"},
             "childIds": ["3", "6", "8", "9"], "parentId": "1", "backendDOMNodeId": 2},
            {"nodeId": "3", "ignored": false, "role": {"type": "role", "value": "button"},
             "name": {"type": "computedString", "value": "Save"},
             "properties": [{"name": "focusable", "value": {"type": "booleanOrUndefined", "value": true}},
                            {"name": "disabled", "value": {"type": "boolean", "value": true}}],
             "childIds": ["4"], "parentId": "2", "backendDOMNodeId": 30},
            {"nodeId": "4", "ignored": false, "role": {"type": "internalRole", "value": "StaticText"},
             "name": {"type": "computedString", "value": "Save"}, "childIds": ["5"], "parentId": "3", "backendDOMNodeId": 31},
            {"nodeId": "5", "ignored": false, "role": {"type": "internalRole", "value": "InlineTextBox"},
             "name": {"type": "computedString", "value": "Save"}, "parentId": "4"},
            {"nodeId": "6", "ignored": false, "role": {"type": "role", "value": "generic"},
             "childIds": ["7"], "parentId": "2", "backendDOMNodeId": 60},
            {"nodeId": "7", "ignored": false, "role": {"type": "role", "value": "textbox"},
             "name": {"type": "computedString", "value": "Title"}, "value": {"type": "string", "value": "draft"},
             "properties": [{"name": "focused", "value": {"type": "booleanOrUndefined", "value": true}},
                            {"name": "invalid", "value": {"type": "token", "value": "false"}},
                            {"name": "brandNewProperty", "value": {"type": "string", "value": "x"}}],
             "parentId": "6", "backendDOMNodeId": 70},
            {"nodeId": "8", "ignored": false, "role": {"type": "role", "value": "checkbox"},
             "name": {"type": "computedString", "value": "Done"},
             "properties": [{"name": "checked", "value": {"type": "tristate", "value": "mixed"}}],
             "parentId": "2", "backendDOMNodeId": 80},
            {"nodeId": "9", "ignored": false, "role": {"type": "role", "value": "futureRole"},
             "properties": [{"name": "expanded", "value": {"type": "booleanOrUndefined", "value": false}}],
             "parentId": "2", "backendDOMNodeId": 90}
        ]))
    }

    /// `count` raw nodes in a chain, each the only child of the one before.
    fn chain(count: usize, role: &str) -> Vec<AxNodeRaw> {
        (0..count)
            .map(|i| {
                let mut node = json!({
                    "nodeId": i.to_string(),
                    "role": {"type": "role", "value": role},
                    "backendDOMNodeId": i,
                });
                if i + 1 < count {
                    node["childIds"] = json!([(i + 1).to_string()]);
                }
                if i > 0 {
                    node["parentId"] = json!((i - 1).to_string());
                }
                serde_json::from_value(node).unwrap()
            })
            .collect()
    }

    #[test]
    fn deep_chains_of_dropped_nodes_are_cut_without_overflowing() {
        // Run on a small stack: without the raw depth limit the walk through
        // 200 000 anonymous nodes recurses once per node.
        let handle = std::thread::Builder::new()
            .stack_size(1 << 20)
            .spawn(|| {
                for role in ["generic", "button"] {
                    let mut nodes = chain(200_000, role);
                    nodes.last_mut().unwrap().role = Some(AxValueRaw {
                        value: Some(json!("button")),
                    });
                    let mut refs = RefTable::default();
                    refs.begin(1, &HashSet::from([doc()]));
                    let mut budget = 1_000_000;
                    let converted = convert(&nodes, &doc(), &mut refs, &mut budget);
                    assert!(converted.truncated, "{role}");
                    let kept = converted.root.map_or(0, |r| r.count());
                    assert!(kept <= MAX_DEPTH, "{role}: kept {kept}");
                }
            })
            .unwrap();
        handle.join().expect("no stack overflow");
    }

    #[test]
    fn cycles_in_child_ids_are_walked_once() {
        let nodes = parse(json!([
            {"nodeId": "1", "role": {"value": "RootWebArea"}, "childIds": ["2"], "backendDOMNodeId": 1},
            {"nodeId": "2", "role": {"value": "generic"}, "childIds": ["3"], "parentId": "1", "backendDOMNodeId": 2},
            {"nodeId": "3", "role": {"value": "button"}, "name": {"value": "Go"},
             "childIds": ["2", "1", "3"], "parentId": "2", "backendDOMNodeId": 3}
        ]));
        let mut refs = RefTable::default();
        refs.begin(1, &HashSet::from([doc()]));
        let mut budget = 100;
        let converted = convert(&nodes, &doc(), &mut refs, &mut budget);
        let root = converted.root.unwrap();
        assert_eq!(root.count(), 2, "{root:#?}");
        assert_eq!(root.children[0].name.as_deref(), Some("Go"));
        assert!(root.children[0].children.is_empty());
    }

    #[test]
    fn converts_and_flattens_the_tree() {
        let mut refs = RefTable::default();
        refs.begin(1, &HashSet::from([doc()]));
        let mut budget = 100;
        let converted = convert(&sample(), &doc(), &mut refs, &mut budget);
        assert!(!converted.truncated);
        let root = converted.root.unwrap();
        assert_eq!(root.role, "RootWebArea");
        assert_eq!(root.name.as_deref(), Some("Notes"));
        let roles: Vec<&str> = root.children.iter().map(|c| c.role.as_str()).collect();
        assert_eq!(roles, ["button", "textbox", "checkbox", "futureRole"]);

        let button = &root.children[0];
        assert_eq!(button.states, ["disabled"]);
        assert!(
            button.children.is_empty(),
            "text repeating the name is dropped"
        );

        let textbox = &root.children[1];
        assert_eq!(textbox.value.as_deref(), Some("draft"));
        assert_eq!(textbox.states, ["focused"]);
        assert_eq!(root.children[2].states, ["mixed"]);
        assert_eq!(root.children[3].states, ["collapsed"]);

        // Refs point at backend DOM nodes.
        assert_eq!(
            refs.resolve(1, textbox.element).unwrap().node,
            NodeKey::Dom(70)
        );
        assert_eq!(root.count(), 5);
        assert_eq!(budget, 95);
        assert_eq!(root.duplicate_element(), None);
    }

    #[test]
    fn budget_cuts_the_tree_and_marks_it_truncated() {
        let mut refs = RefTable::default();
        refs.begin(1, &HashSet::from([doc()]));
        let mut budget = 2;
        let converted = convert(&sample(), &doc(), &mut refs, &mut budget);
        assert!(converted.truncated);
        assert_eq!(converted.root.unwrap().count(), 2);
        assert_eq!(budget, 0);
    }

    #[test]
    fn a_budget_that_fits_exactly_is_not_truncated_by_repeated_text() {
        // The button's text repeats its name and is dropped; it must not
        // need a node of the budget on the way.
        let nodes = parse(json!([
            {"nodeId": "1", "role": {"value": "RootWebArea"}, "childIds": ["2"], "backendDOMNodeId": 1},
            {"nodeId": "2", "role": {"value": "button"}, "name": {"value": "Go"},
             "childIds": ["3"], "parentId": "1", "backendDOMNodeId": 2},
            {"nodeId": "3", "role": {"value": "StaticText"}, "name": {"value": "Go"},
             "childIds": ["4"], "parentId": "2", "backendDOMNodeId": 3},
            {"nodeId": "4", "role": {"value": "InlineTextBox"}, "name": {"value": "Go"}, "parentId": "3"}
        ]));
        let mut refs = RefTable::default();
        refs.begin(1, &HashSet::from([doc()]));
        let mut budget = 2;
        let converted = convert(&nodes, &doc(), &mut refs, &mut budget);
        assert!(!converted.truncated);
        let root = converted.root.unwrap();
        assert_eq!(root.count(), 2);
        assert!(root.children[0].children.is_empty());
        assert_eq!(budget, 0);
    }

    #[test]
    fn frames_are_attached_under_their_iframe() {
        let mut refs = RefTable::default();
        let child_doc = DocKey {
            frame_id: "C".into(),
            loader_id: "L2".into(),
        };
        refs.begin(1, &HashSet::from([doc(), child_doc.clone()]));
        let mut budget = 100;
        let mut root = convert(&sample(), &doc(), &mut refs, &mut budget)
            .root
            .unwrap();
        let owner = refs.element_of(&doc(), 80).unwrap();
        let child = convert(
            &parse(
                json!([{"nodeId": "1", "role": {"value": "RootWebArea"}, "backendDOMNodeId": 1}]),
            ),
            &child_doc,
            &mut refs,
            &mut budget,
        )
        .root
        .unwrap();
        let child_element = child.element;
        assert!(attach(&mut root, owner, child));
        assert_eq!(root.children[2].children[0].element, child_element);
        assert_eq!(
            root.duplicate_element(),
            None,
            "backend id 1 exists in both documents"
        );
        let copy = root.clone();
        assert!(!attach(&mut root, 9999, copy));
    }
}
