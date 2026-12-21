//! Secret inputs of a page. The accessibility tree shows a password field
//! as a plain `textbox` (with its masked value), so the DOM attributes of
//! each editable node are read and secret ones get the core's `protected`
//! state. The core then withholds their values from every reply and record.

use std::time::Duration;

use chromiumoxide::Page;
use qracer_core::adapter::Node;
use qracer_core::privacy::PROTECTED_STATE;
use serde_json::json;

use crate::cdp::call;
use crate::refs::{NodeKey, RefTable};

/// Editable roles whose DOM node is checked.
const EDITABLE: [&str; 4] = ["textbox", "searchbox", "combobox", "spinbutton"];

/// Editable nodes checked per snapshot; any beyond are treated as secret.
const MAX_CHECKED: usize = 64;

/// `autocomplete` tokens of secret fields.
const SECRET_AUTOCOMPLETE: [&str; 6] = [
    "current-password",
    "new-password",
    "one-time-code",
    "cc-number",
    "cc-csc",
    "cc-exp",
];

/// Whether the flat `[name, value, name, value, ...]` attribute list of a DOM
/// node describes a secret input.
pub(crate) fn is_secret_input(attributes: &[String]) -> bool {
    attributes.chunks(2).any(|pair| match pair {
        [name, value] => {
            let value = value.to_ascii_lowercase();
            match name.to_ascii_lowercase().as_str() {
                "type" => value.trim() == "password",
                "autocomplete" => value
                    .split_whitespace()
                    .any(|token| SECRET_AUTOCOMPLETE.contains(&token)),
                _ => false,
            }
        }
        _ => false,
    })
}

fn editable_elements(node: &Node, out: &mut Vec<u32>) {
    if EDITABLE.contains(&node.role.as_str()) {
        out.push(node.element);
    }
    for child in &node.children {
        editable_elements(child, out);
    }
}

fn mark_elements(node: &mut Node, secret: &[u32]) {
    if secret.contains(&node.element) && !node.states.iter().any(|s| s == PROTECTED_STATE) {
        node.states.push(PROTECTED_STATE.to_owned());
    }
    for child in &mut node.children {
        mark_elements(child, secret);
    }
}

/// Puts the `protected` state on every secret input of `root`. A node whose
/// attributes cannot be read, or one beyond the per-snapshot limit, is
/// marked too: when in doubt the value is withheld.
pub(crate) async fn mark(
    page: &Page,
    limit: Duration,
    refs: &RefTable,
    generation: u64,
    root: &mut Node,
) {
    let mut editable = Vec::new();
    editable_elements(root, &mut editable);
    let mut secret = Vec::new();
    for (index, element) in editable.into_iter().enumerate() {
        if index >= MAX_CHECKED {
            secret.push(element);
            continue;
        }
        let backend = match refs.resolve(generation, element).map(|t| &t.node) {
            Ok(NodeKey::Dom(backend)) => *backend,
            _ => {
                secret.push(element);
                continue;
            }
        };
        let described = call(
            page,
            limit,
            "DOM.describeNode",
            json!({"backendNodeId": backend}),
        )
        .await;
        let attributes: Option<Vec<String>> = described
            .ok()
            .and_then(|v| serde_json::from_value(v["node"]["attributes"].clone()).ok());
        match attributes {
            Some(attributes) if !is_secret_input(&attributes) => {}
            _ => secret.push(element),
        }
    }
    if !secret.is_empty() {
        mark_elements(root, &secret);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn attrs(pairs: &[(&str, &str)]) -> Vec<String> {
        pairs
            .iter()
            .flat_map(|(n, v)| [n.to_string(), v.to_string()])
            .collect()
    }

    #[test]
    fn password_types_and_secret_autocomplete_tokens_are_secret() {
        assert!(is_secret_input(&attrs(&[("type", "password")])));
        assert!(is_secret_input(&attrs(&[("TYPE", " Password ")])));
        assert!(is_secret_input(&attrs(&[
            ("type", "text"),
            ("autocomplete", "section-a one-time-code")
        ])));
        assert!(is_secret_input(&attrs(&[("autocomplete", "cc-number")])));
        assert!(!is_secret_input(&attrs(&[
            ("type", "text"),
            ("autocomplete", "username")
        ])));
        assert!(!is_secret_input(&attrs(&[
            ("name", "password"),
            ("type", "email")
        ])));
        assert!(!is_secret_input(&attrs(&[("value", "password")])));
        assert!(!is_secret_input(&[]));
    }

    #[test]
    fn marking_adds_the_state_once_and_only_to_named_elements() {
        let mut root = Node {
            element: 1,
            role: "RootWebArea".into(),
            children: vec![
                Node {
                    element: 2,
                    role: "textbox".into(),
                    ..Node::default()
                },
                Node {
                    element: 3,
                    role: "textbox".into(),
                    states: vec![PROTECTED_STATE.into()],
                    ..Node::default()
                },
            ],
            ..Node::default()
        };
        let mut editable = Vec::new();
        editable_elements(&root, &mut editable);
        assert_eq!(editable, [2, 3]);
        mark_elements(&mut root, &[3]);
        assert!(root.children[0].states.is_empty());
        assert_eq!(root.children[1].states, [PROTECTED_STATE]);
    }
}
