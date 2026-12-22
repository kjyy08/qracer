//! Conditions checked against a snapshot: `expect` steps in scene files and
//! `qracer act --expect`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::adapter::Node;
use crate::protocol::{Error, Result};

/// Selects nodes by role, accessible name and value. Every given field must
/// match exactly; at least one field must be given.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Find {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name_contains: Option<String>,
}

impl Find {
    pub fn is_empty(&self) -> bool {
        self.role.is_none()
            && self.name.is_none()
            && self.value.is_none()
            && self.name_contains.is_none()
    }

    pub fn matches(&self, node: &Node) -> bool {
        self.role.as_ref().is_none_or(|role| *role == node.role)
            && self
                .name
                .as_ref()
                .is_none_or(|name| node.name.as_ref() == Some(name))
            && self
                .value
                .as_ref()
                .is_none_or(|value| node.value.as_ref() == Some(value))
            && self.name_contains.as_ref().is_none_or(|part| {
                node.name
                    .as_ref()
                    .is_some_and(|name| name.contains(part.as_str()))
            })
    }
}

/// State a found node must be in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExpectState {
    #[default]
    Exists,
    Absent,
    Enabled,
    Disabled,
    Focused,
    Checked,
    Selected,
    Expanded,
}

impl ExpectState {
    fn matches(self, node: &Node) -> bool {
        let has = |s: &str| node.states.iter().any(|state| state == s);
        match self {
            Self::Exists => true,
            Self::Absent => false,
            Self::Enabled => !has("disabled"),
            Self::Disabled => has("disabled"),
            Self::Focused => has("focused"),
            Self::Checked => has("checked"),
            Self::Selected => has("selected"),
            Self::Expanded => has("expanded"),
        }
    }

    fn parse(text: &str) -> Result<Self> {
        Ok(match text {
            "exists" => ExpectState::Exists,
            "absent" => ExpectState::Absent,
            "enabled" => ExpectState::Enabled,
            "disabled" => ExpectState::Disabled,
            "focused" => ExpectState::Focused,
            "checked" => ExpectState::Checked,
            "selected" => ExpectState::Selected,
            "expanded" => ExpectState::Expanded,
            other => {
                return Err(Error::invalid_args(format!(
                    "unknown expected state {other:?}; use exists, absent, enabled, disabled, focused, checked, selected or expanded"
                )));
            }
        })
    }
}

/// A condition: nodes selected by `find` must be in `state`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Expectation {
    pub find: Find,
    pub state: ExpectState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count: Option<u32>,
}

impl Expectation {
    pub fn diagnose(&self, root: &Node) -> ConditionDiagnostic {
        let result = self.evaluate(root);
        let mut fields = BTreeMap::new();
        let mut roles = BTreeMap::new();
        let mut satisfying = 0;
        root.walk(&mut |node| {
            for (field, present, matches) in [
                (
                    "role",
                    self.find.role.is_some(),
                    self.find.role.as_ref().is_none_or(|v| *v == node.role),
                ),
                (
                    "name",
                    self.find.name.is_some(),
                    self.find
                        .name
                        .as_ref()
                        .is_none_or(|v| node.name.as_ref() == Some(v)),
                ),
                (
                    "name_contains",
                    self.find.name_contains.is_some(),
                    self.find.name_contains.as_ref().is_none_or(|v| {
                        node.name
                            .as_ref()
                            .is_some_and(|name| name.contains(v.as_str()))
                    }),
                ),
                (
                    "value",
                    self.find.value.is_some(),
                    self.find
                        .value
                        .as_ref()
                        .is_none_or(|v| node.value.as_ref() == Some(v)),
                ),
            ] {
                if present {
                    *fields.entry(field.to_owned()).or_insert(0u32) += u32::from(matches);
                }
            }
            if self.find.matches(node) {
                *roles.entry(node.role.clone()).or_insert(0u32) += 1;
                satisfying += u32::from(self.state.matches(node));
            }
        });
        ConditionDiagnostic {
            candidate_count: result.matched.len() as u32,
            satisfying_count: satisfying,
            unique: result.matched.len() == 1,
            expected_count: self.count,
            field_match_counts: fields,
            candidate_roles: roles,
            reason: if result.met {
                "condition_met"
            } else if result.matched.is_empty() {
                "selector_missing"
            } else if self.state == ExpectState::Absent {
                "still_present"
            } else if self.count.is_some() {
                "count_mismatch"
            } else {
                "state_mismatch"
            }
            .to_owned(),
        }
    }

    /// Builds an expectation from `key=value` pairs (`role`, `name`, `value`,
    /// `state`), as given by repeated `--expect` options.
    pub fn from_pairs<S: AsRef<str>>(pairs: &[S]) -> Result<Self> {
        let mut find = Find::default();
        let mut state = ExpectState::Exists;
        let mut count = None;
        for pair in pairs {
            let pair = pair.as_ref();
            let (key, value) = pair.split_once('=').ok_or_else(|| {
                Error::invalid_args(format!(
                    "--expect {pair:?} must be key=value with key role, name, name~, value, count or state"
                ))
            })?;
            match key {
                "role" => find.role = Some(value.to_owned()),
                "name" => find.name = Some(value.to_owned()),
                "name~" => find.name_contains = Some(value.to_owned()),
                "value" => find.value = Some(value.to_owned()),
                "state" => state = ExpectState::parse(value)?,
                "count" => {
                    count = Some(value.parse::<u32>().map_err(|_| {
                        Error::invalid_args(format!(
                            "--expect count={value:?} must be a whole number"
                        ))
                    })?);
                }
                other => {
                    return Err(Error::invalid_args(format!(
                        "unknown --expect key {other:?}; use role, name, name~, value, count or state"
                    )));
                }
            }
        }
        if find.is_empty() {
            return Err(Error::invalid_args(
                "--expect needs at least one of role=, name=, name~= or value=",
            ));
        }
        if count.is_some() && state == ExpectState::Absent {
            return Err(Error::invalid_args(
                "--expect count= cannot be combined with state=absent; use count=0",
            ));
        }
        Ok(Expectation { find, state, count })
    }

    /// Evaluates the condition against a snapshot tree.
    /// Whether the condition looks for a value on a node whose adapter could
    /// not tell its value (`platform.value_reliable: false`), or for a text
    /// field while the tree lacks one that the app holds
    /// (`platform.text_fields_missing`).
    pub fn needs_unknown_value(&self, root: &Node) -> bool {
        let seeks_value = self.find.value.is_some();
        let seeks_text_field = match self.find.role.as_deref() {
            Some(role) => role == "textbox",
            None => seeks_value,
        };
        if !seeks_value && !seeks_text_field {
            return false;
        }
        let any_value = Find {
            value: None,
            ..self.find.clone()
        };
        let mut unknown = false;
        root.walk(&mut |node| {
            let Some(platform) = &node.platform else {
                return;
            };
            unknown |=
                seeks_value && platform["value_reliable"] == false && any_value.matches(node);
            unknown |= seeks_text_field && platform["text_fields_missing"].as_u64() > Some(0);
        });
        unknown
    }

    pub fn evaluate(&self, root: &Node) -> ConditionResult {
        let mut matched = Vec::new();
        let mut satisfying = 0u32;
        root.walk(&mut |node| {
            if self.find.matches(node) {
                matched.push(node.element);
                satisfying += u32::from(self.state.matches(node));
            }
        });
        let met = match (self.state, self.count) {
            (ExpectState::Absent, _) => matched.is_empty(),
            (_, Some(count)) => satisfying == count,
            (_, None) => satisfying > 0,
        };
        ConditionResult { met, matched }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConditionResult {
    pub met: bool,
    /// Element numbers that matched `find`.
    pub matched: Vec<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConditionDiagnostic {
    pub candidate_count: u32,
    pub satisfying_count: u32,
    pub unique: bool,
    pub expected_count: Option<u32>,
    pub field_match_counts: BTreeMap<String, u32>,
    pub candidate_roles: BTreeMap<String, u32>,
    pub reason: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::ErrorCode;

    fn node(element: u32, role: &str, name: &str, states: &[&str]) -> Node {
        Node {
            element,
            role: role.into(),
            name: Some(name.into()),
            value: None,
            states: states.iter().map(|s| s.to_string()).collect(),
            children: vec![],
            ..Node::default()
        }
    }

    /// Harm if it fails: `wait` for the absence of a text succeeds because
    /// the adapter could not read the field that still holds it.
    #[test]
    fn a_condition_on_a_value_the_adapter_could_not_tell_is_unknown() {
        let mut root = tree();
        let field = root.children.last_mut().unwrap();
        field.platform = Some(serde_json::json!({"value_reliable": false}));
        let condition = |value: Option<&str>, role: &str| Expectation {
            find: Find {
                role: Some(role.into()),
                value: value.map(str::to_owned),
                ..Find::default()
            },
            state: ExpectState::Absent,
            count: None,
        };
        assert!(condition(Some("QA"), "textbox").needs_unknown_value(&root));
        assert!(!condition(Some("QA"), "button").needs_unknown_value(&root));
        assert!(!condition(None, "textbox").needs_unknown_value(&root));
    }

    fn tree() -> Node {
        let mut root = node(1, "window", "Demo", &[]);
        root.children = vec![
            node(2, "button", "새 메모", &[]),
            node(3, "button", "삭제", &["disabled"]),
            node(4, "textbox", "제목", &["focused"]),
        ];
        root
    }

    fn expect(pairs: &[&str]) -> Expectation {
        Expectation::from_pairs(pairs).unwrap()
    }

    #[test]
    fn evaluates_each_state() {
        let root = tree();
        let exists = expect(&["role=button", "name=새 메모"]).evaluate(&root);
        assert_eq!(
            exists,
            ConditionResult {
                met: true,
                matched: vec![2]
            }
        );
        assert!(!expect(&["name=없음"]).evaluate(&root).met);
        assert!(expect(&["name=없음", "state=absent"]).evaluate(&root).met);
        assert!(!expect(&["name=제목", "state=absent"]).evaluate(&root).met);
        assert!(expect(&["name=삭제", "state=disabled"]).evaluate(&root).met);
        assert!(!expect(&["name=삭제", "state=enabled"]).evaluate(&root).met);
        assert!(
            expect(&["name=새 메모", "state=enabled"])
                .evaluate(&root)
                .met
        );
        assert!(
            expect(&["role=textbox", "state=focused"])
                .evaluate(&root)
                .met
        );
        assert!(
            !expect(&["name=새 메모", "state=focused"])
                .evaluate(&root)
                .met
        );
    }

    #[test]
    fn rejects_bad_pairs() {
        for pairs in [
            &["state=exists"][..],
            &["role"][..],
            &["colour=red"][..],
            &["name=x", "state=visible"][..],
        ] {
            assert_eq!(
                Expectation::from_pairs(pairs).unwrap_err().code,
                ErrorCode::InvalidArgs,
                "{pairs:?}"
            );
        }
    }

    #[test]
    fn contains_count_and_more_states() {
        let mut root = tree();
        root.children
            .push(node(5, "checkbox", "자동 저장 켜기", &["checked"]));
        root.children
            .push(node(6, "row", "메모 1", &["selected", "expanded"]));
        assert!(expect(&["name~=메모"]).evaluate(&root).met);
        assert!(!expect(&["name~=없는"]).evaluate(&root).met);
        assert!(expect(&["role=button", "count=2"]).evaluate(&root).met);
        assert!(!expect(&["role=button", "count=1"]).evaluate(&root).met);
        assert!(
            expect(&["role=button", "state=disabled", "count=1"])
                .evaluate(&root)
                .met
        );
        assert!(expect(&["name~=없는", "count=0"]).evaluate(&root).met);
        assert!(expect(&["name~=자동", "state=checked"]).evaluate(&root).met);
        assert!(expect(&["role=row", "state=selected"]).evaluate(&root).met);
        assert!(expect(&["role=row", "state=expanded"]).evaluate(&root).met);
        assert!(
            !expect(&["role=button", "state=checked"])
                .evaluate(&root)
                .met
        );
        for bad in [
            &["name=x", "count=two"][..],
            &["name=x", "count=1", "state=absent"][..],
        ] {
            assert_eq!(
                Expectation::from_pairs(bad).unwrap_err().code,
                ErrorCode::InvalidArgs
            );
        }
    }

    #[test]
    fn value_may_contain_equals_sign() {
        let e = expect(&["value=a=b"]);
        assert_eq!(e.find.value.as_deref(), Some("a=b"));
    }

    #[test]
    fn diagnostics_distinguish_selector_state_count_and_unique_without_values() {
        let mut root = tree();
        root.children
            .push(node(7, "textbox", "secret-name", &["disabled"]));
        root.children.last_mut().unwrap().value = Some("secret-value".into());
        let missing = expect(&["role=button", "name=secret-name"]).diagnose(&root);
        assert_eq!(missing.reason, "selector_missing");
        assert_eq!(missing.field_match_counts["name"], 1);
        assert_eq!(missing.field_match_counts["role"], 2);
        let state = expect(&["name=secret-name", "state=enabled"]).diagnose(&root);
        assert_eq!(state.reason, "state_mismatch");
        assert_eq!(state.candidate_count, 1);
        assert_eq!(state.satisfying_count, 0);
        assert!(state.unique);
        assert_eq!(state.candidate_roles["textbox"], 1);
        let duplicates = expect(&["role=button", "count=1"]).diagnose(&root);
        assert_eq!(duplicates.reason, "count_mismatch");
        assert!(!duplicates.unique);
        let serialized = serde_json::to_string(&state).unwrap();
        assert!(!serialized.contains("secret-name"));
        assert!(!serialized.contains("secret-value"));
    }
}
