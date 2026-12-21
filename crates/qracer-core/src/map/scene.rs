//! Scene files: explicit, machine-run steps for one feature. Steps live only
//! here; nothing is extracted from the prose of feature files.

use serde::{Deserialize, Serialize};
use toml::Spanned;

use super::element::{Delta, LastRun, Point, SceneStatus};
use super::{Report, line_of, toml_error_line};
use crate::adapter::{ActionOp, InputMode};
use crate::condition::{ExpectState, Find};

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Scene {
    pub schema_version: Spanned<u32>,
    pub id: Spanned<String>,
    pub feature: Spanned<String>,
    pub adapter: String,
    #[serde(default)]
    pub target: Option<toml::Table>,
    #[serde(default)]
    pub status: Option<Spanned<SceneStatus>>,
    #[serde(default)]
    pub last_run: Option<LastRun>,
    /// Preconditions the scene assumes (login, an open tab...), as tags.
    #[serde(default)]
    pub requires: Vec<String>,
    /// How every act step is sent unless the step says otherwise; unset
    /// uses the adapter's configured input.
    #[serde(default)]
    pub input: Option<InputMode>,
    pub steps: Vec<Spanned<Step>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Step {
    Snapshot(SnapshotStep),
    Act(Box<ActStep>),
    Expect(Condition),
    Wait(Condition),
    Shot(ShotStep),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SnapshotStep {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_nodes: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub depth: Option<u32>,
}

/// How a step names the element it works on. Exactly one of `find`,
/// `element` (and, for `act`, `point`) is given; `within` and `nth` narrow a
/// `find` or `element` down to one node.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TargetSpec<'a> {
    pub find: Option<&'a Find>,
    pub element: Option<&'a str>,
    pub within: Option<&'a Find>,
    pub nth: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActStep {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub find: Option<Find>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub element: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub within: Option<Find>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nth: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub point: Option<Point>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<Point>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delta: Option<Delta>,
    pub action: ActionOp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    /// Marks a step that needs the target in the foreground. It grants
    /// nothing: `qracer map run` sends it only with `--allow-foreground`.
    #[serde(default)]
    pub allow_foreground: bool,
    /// `human` or `semantic` for this step, over the scene's `input`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<InputMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expect: Option<Condition>,
    /// `false` for actions that must not happen twice (send, save, pay).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotent: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settle_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback: Option<Fallback>,
}

impl ActStep {
    pub fn target(&self) -> TargetSpec<'_> {
        TargetSpec {
            find: self.find.as_ref(),
            element: self.element.as_deref(),
            within: self.within.as_ref(),
            nth: self.nth,
        }
    }

    pub fn is_idempotent(&self) -> bool {
        self.idempotent == Some(true)
    }
}

/// Another way to the same result, tried at most once when the action
/// returned, its `expect` is not met and nothing changed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Fallback {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub find: Option<Find>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub element: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub within: Option<Find>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nth: Option<u32>,
    pub action: ActionOp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(default)]
    pub allow_foreground: bool,
}

impl Fallback {
    pub fn target(&self) -> TargetSpec<'_> {
        TargetSpec {
            find: self.find.as_ref(),
            element: self.element.as_deref(),
            within: self.within.as_ref(),
            nth: self.nth,
        }
    }
}

/// A condition on the tree: an `expect` or `wait` step, or `act.expect`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Condition {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub find: Option<Find>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub element: Option<String>,
    #[serde(default)]
    pub state: ExpectState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub within_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShotStep {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub find: Option<Find>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub element: Option<String>,
}

impl Step {
    pub fn op_name(&self) -> &'static str {
        match self {
            Step::Snapshot(_) => "snapshot",
            Step::Act(_) => "act",
            Step::Expect(_) => "expect",
            Step::Wait(_) => "wait",
            Step::Shot(_) => "shot",
        }
    }

    /// Element ids the step refers to.
    pub fn element_ids(&self) -> Vec<&str> {
        let mut ids = Vec::new();
        match self {
            Step::Act(act) => {
                ids.extend(act.element.as_deref());
                ids.extend(act.expect.as_ref().and_then(|c| c.element.as_deref()));
                ids.extend(act.fallback.as_ref().and_then(|f| f.element.as_deref()));
            }
            Step::Expect(c) | Step::Wait(c) => ids.extend(c.element.as_deref()),
            Step::Shot(shot) => ids.extend(shot.element.as_deref()),
            Step::Snapshot(_) => {}
        }
        ids
    }

    /// Schema 2 keys the step uses.
    fn schema2_keys(&self) -> Vec<&'static str> {
        let mut keys = Vec::new();
        let condition = |c: &Condition, keys: &mut Vec<&'static str>| {
            if c.element.is_some() {
                keys.push("element");
            }
            if c.count.is_some() {
                keys.push("count");
            }
            if c.within_ms.is_some() {
                keys.push("within_ms");
            }
        };
        match self {
            Step::Snapshot(_) => {}
            Step::Wait(_) => keys.push("op = \"wait\""),
            Step::Expect(c) => condition(c, &mut keys),
            Step::Shot(shot) => {
                if shot.element.is_some() {
                    keys.push("element");
                }
            }
            Step::Act(act) => {
                for (present, key) in [
                    (act.element.is_some(), "element"),
                    (act.within.is_some(), "within"),
                    (act.nth.is_some(), "nth"),
                    (act.point.is_some(), "point"),
                    (act.to.is_some(), "to"),
                    (act.delta.is_some(), "delta"),
                    (act.expect.is_some(), "expect"),
                    (act.idempotent.is_some(), "idempotent"),
                    (act.settle_ms.is_some(), "settle_ms"),
                    (act.fallback.is_some(), "fallback"),
                ] {
                    if present {
                        keys.push(key);
                    }
                }
            }
        }
        keys
    }
}

/// A parsed scene file.
#[derive(Debug, Clone, PartialEq)]
pub struct SceneFile {
    /// Path relative to the map root, e.g. `scenes/create-note.basic.toml`.
    pub file: String,
    pub scene: Scene,
    pub source: String,
}

impl SceneFile {
    pub fn id(&self) -> &str {
        self.scene.id.get_ref()
    }

    pub fn feature_id(&self) -> &str {
        self.scene.feature.get_ref()
    }

    pub fn id_line(&self) -> usize {
        line_of(&self.source, self.scene.id.span().start, 1)
    }

    pub fn feature_line(&self) -> usize {
        line_of(&self.source, self.scene.feature.span().start, 1)
    }

    pub fn schema_version(&self) -> u32 {
        *self.scene.schema_version.get_ref()
    }

    /// 1-based line of the `schema_version` value.
    pub fn schema_version_line(&self) -> usize {
        line_of(&self.source, self.scene.schema_version.span().start, 1)
    }

    /// 1-based line of the `status` value.
    pub fn status_line(&self) -> Option<usize> {
        self.scene
            .status
            .as_ref()
            .map(|s| line_of(&self.source, s.span().start, 1))
    }

    /// 1-based line where step `index` starts, from the parser's span of
    /// that table (so comments, spacing and inline forms do not matter).
    pub fn step_line(&self, index: usize) -> Option<usize> {
        let step = self.scene.steps.get(index)?;
        Some(line_of(&self.source, step.span().start, 1))
    }
}

/// Parses one scene file and checks step contents, recording problems in `report`.
pub fn parse(file: &str, text: &str, report: &mut Report) -> Option<SceneFile> {
    let scene = match toml::from_str::<Scene>(text) {
        Ok(scene) => scene,
        Err(error) => {
            report.error(
                file,
                toml_error_line(text, &error, 1),
                "parse_error",
                error.message().to_owned(),
            );
            return None;
        }
    };
    let parsed = SceneFile {
        file: file.to_owned(),
        scene,
        source: text.to_owned(),
    };
    check_steps(&parsed, report);
    Some(parsed)
}

fn check_steps(parsed: &SceneFile, report: &mut Report) {
    let file = parsed.file.as_str();
    let scene = &parsed.scene;
    let version = parsed.schema_version();
    if scene.adapter.trim().is_empty() {
        report.error(file, None, "invalid_field", "adapter must not be empty");
    }
    if scene.steps.is_empty() {
        report.error(
            file,
            None,
            "invalid_field",
            "a scene needs at least one step",
        );
    }
    if version < 2 {
        let mut keys = Vec::new();
        if scene.status.is_some() {
            keys.push("status");
        }
        if scene.last_run.is_some() {
            keys.push("last_run");
        }
        if !scene.requires.is_empty() {
            keys.push("requires");
        }
        if !keys.is_empty() {
            report.error(
                file,
                None,
                "invalid_field",
                format!("{} need schema_version = 2", keys.join(", ")),
            );
        }
    }
    for (index, step) in scene.steps.iter().enumerate() {
        let step = step.get_ref();
        let line = parsed.step_line(index);
        let number = index + 1;
        let mut error = |code: &str, message: String| {
            report.error(file, line, code, format!("step {number}: {message}"));
        };
        if version < 2 {
            let keys = step.schema2_keys();
            if !keys.is_empty() {
                error(
                    "invalid_field",
                    format!("{} need schema_version = 2", keys.join(", ")),
                );
            }
        }
        match step {
            Step::Act(act) => {
                let given = [
                    act.find.is_some(),
                    act.element.is_some(),
                    act.point.is_some(),
                ]
                .into_iter()
                .filter(|g| *g)
                .count();
                if given != 1 {
                    error(
                        "invalid_find",
                        "act needs exactly one of find, element or point".into(),
                    );
                }
                if act.find.as_ref().is_some_and(Find::is_empty) {
                    error(
                        "invalid_find",
                        "find needs at least one of role, name or value".into(),
                    );
                }
                check_narrowing(act.target(), act.point.is_some(), &mut error);
                if act.action.takes_value() && act.value.is_none() {
                    error(
                        "invalid_step",
                        format!("action {} needs a value", act.action.as_str()),
                    );
                }
                match (act.action, act.to.is_some(), act.point.is_some()) {
                    (ActionOp::Drag, false, _) | (ActionOp::Drag, true, false) => {
                        error("invalid_step", "drag needs point and to".into())
                    }
                    (op, true, _) if op != ActionOp::Drag => error(
                        "invalid_step",
                        format!("to applies to drag only, not to {}", op.as_str()),
                    ),
                    _ => {}
                }
                match (act.action, act.delta.is_some()) {
                    (ActionOp::Scroll, false) => {
                        error("invalid_step", "scroll needs delta = { dx, dy }".into())
                    }
                    (op, true) if op != ActionOp::Scroll => error(
                        "invalid_step",
                        format!("delta applies to scroll only, not to {}", op.as_str()),
                    ),
                    _ => {}
                }
                if let Some(condition) = &act.expect {
                    check_condition(condition, "expect", &mut error);
                }
                if act
                    .settle_ms
                    .is_some_and(|ms| ms > crate::protocol::MAX_WITHIN_MS)
                {
                    error(
                        "invalid_step",
                        format!(
                            "settle_ms is longer than the limit of {} ms",
                            crate::protocol::MAX_WITHIN_MS
                        ),
                    );
                }
                if let Some(fallback) = &act.fallback {
                    if act.expect.is_none() {
                        error(
                            "invalid_step",
                            "a fallback needs expect on the same step: it is sent only when that condition is not met".into(),
                        );
                    }
                    if fallback.find.is_some() == fallback.element.is_some() {
                        error(
                            "invalid_find",
                            "fallback needs exactly one of find or element".into(),
                        );
                    }
                    if fallback.find.as_ref().is_some_and(Find::is_empty) {
                        error(
                            "invalid_find",
                            "fallback find needs at least one of role, name or value".into(),
                        );
                    }
                    check_narrowing(fallback.target(), false, &mut error);
                    if fallback.action.takes_value() && fallback.value.is_none() {
                        error(
                            "invalid_step",
                            format!("fallback action {} needs a value", fallback.action.as_str()),
                        );
                    }
                    if matches!(fallback.action, ActionOp::Drag | ActionOp::Scroll) {
                        error(
                            "invalid_step",
                            format!("fallback cannot be {}", fallback.action.as_str()),
                        );
                    }
                } else if act.settle_ms.is_some() && act.expect.is_none() {
                    error("invalid_step", "settle_ms requires an expectation".into());
                }
            }
            Step::Expect(condition) => check_condition(condition, "expect", &mut error),
            Step::Wait(condition) => check_condition(condition, "wait", &mut error),
            Step::Shot(shot) => {
                if shot.find.is_some() && shot.element.is_some() {
                    error("invalid_find", "give find or element, not both".into());
                }
                if shot.find.as_ref().is_some_and(Find::is_empty) {
                    error(
                        "invalid_find",
                        "find needs at least one of role, name or value".into(),
                    );
                }
            }
            Step::Snapshot(_) => {}
        }
    }
}

fn check_narrowing(target: TargetSpec<'_>, point: bool, error: &mut impl FnMut(&str, String)) {
    if (target.within.is_some() || target.nth.is_some()) && point {
        error(
            "invalid_step",
            "within and nth narrow a find or element, not a point".into(),
        );
    }
    if target.within.is_some_and(Find::is_empty) {
        error(
            "invalid_find",
            "within needs at least one of role, name or value".into(),
        );
    }
    if target.nth == Some(0) {
        error("invalid_step", "nth counts from 1".into());
    }
}

fn check_condition(condition: &Condition, what: &str, error: &mut impl FnMut(&str, String)) {
    if condition.find.is_some() == condition.element.is_some() {
        error(
            "invalid_find",
            format!("{what} needs exactly one of find or element"),
        );
    }
    if condition.find.as_ref().is_some_and(Find::is_empty) {
        error(
            "invalid_find",
            "find needs at least one of role, name or value".into(),
        );
    }
    if condition.count.is_some() && condition.state == ExpectState::Absent {
        error(
            "invalid_step",
            "count cannot be combined with state = \"absent\"; use count = 0".into(),
        );
    }
    if condition
        .within_ms
        .is_some_and(|ms| ms > crate::protocol::MAX_WITHIN_MS)
    {
        error(
            "invalid_step",
            format!(
                "within_ms is longer than the limit of {} ms",
                crate::protocol::MAX_WITHIN_MS
            ),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"schema_version = 1
id = "create-note.basic"
feature = "create-note"
adapter = "web"
target = { url = "http://localhost:3000" }

[[steps]]
op = "snapshot"

[[steps]]
op = "act"
find = { role = "button", name = "새 메모" }
action = "press"

[[steps]]
op = "expect"
find = { role = "textbox", name = "제목" }
state = "exists"
"#;

    #[test]
    fn parses_sample_scene() {
        let mut report = Report::default();
        let parsed = parse("scenes/create-note.basic.toml", SAMPLE, &mut report).unwrap();
        assert!(report.errors.is_empty(), "{report:?}");
        assert_eq!(parsed.id(), "create-note.basic");
        assert_eq!(parsed.feature_line(), 3);
        assert_eq!(parsed.scene.steps.len(), 3);
        assert!(matches!(
            parsed.scene.steps[1].get_ref(),
            Step::Act(act) if act.action == ActionOp::Press
        ));
        assert_eq!(parsed.step_line(2), Some(15));
    }

    #[test]
    fn rejects_unknown_op_and_unknown_step_field() {
        let mut report = Report::default();
        let text = SAMPLE.replace("op = \"snapshot\"", "op = \"run-shell\"");
        assert!(parse("s.toml", &text, &mut report).is_none());
        assert_eq!(report.errors[0].code, "parse_error");
        assert!(report.errors[0].line.is_some());

        let mut report = Report::default();
        let text = SAMPLE.replace(
            "state = \"exists\"",
            "state = \"exists\"\ncommand = \"rm -rf /\"",
        );
        assert!(parse("s.toml", &text, &mut report).is_none());
        assert!(report.errors[0].message.contains("command"), "{report:?}");
    }

    #[test]
    fn rejects_unknown_find_key_and_empty_find() {
        let mut report = Report::default();
        let text = SAMPLE.replace(
            "{ role = \"button\", name = \"새 메모\" }",
            "{ css = \".x\" }",
        );
        assert!(parse("s.toml", &text, &mut report).is_none());

        let mut report = Report::default();
        let text = SAMPLE.replace("{ role = \"button\", name = \"새 메모\" }", "{}");
        let parsed = parse("s.toml", &text, &mut report);
        assert!(parsed.is_some());
        assert_eq!(report.errors[0].code, "invalid_find");
        assert_eq!(report.errors[0].line, Some(10));
    }

    #[test]
    fn step_lines_come_from_the_parser() {
        // Header comments, spaces inside the brackets, blank lines and
        // comments between steps must not shift the lines.
        let text = "schema_version = 1\nid = \"s\"\nfeature = \"f\"\nadapter = \"web\"\n\n[[steps]] # look first\nop = \"snapshot\"\n\n[[ steps ]]\nop = \"act\"\nfind = {}\naction = \"press\"\n\n# the last step\n[[steps]]\nop = \"shot\"\nfind = {}\n";
        let mut report = Report::default();
        let parsed = parse("s.toml", text, &mut report).unwrap();
        let lines: Vec<Option<usize>> = (0..3).map(|i| parsed.step_line(i)).collect();
        assert_eq!(lines, [Some(6), Some(9), Some(15)]);
        assert_eq!(parsed.step_line(3), None);
        let found: Vec<(&str, Option<usize>)> = report
            .errors
            .iter()
            .map(|e| (e.code.as_str(), e.line))
            .collect();
        assert_eq!(
            found,
            [("invalid_find", Some(9)), ("invalid_find", Some(15))]
        );
    }

    fn codes(text: &str) -> Vec<String> {
        let mut report = Report::default();
        parse("s.toml", text, &mut report).expect("parses");
        report.errors.into_iter().map(|e| e.code).collect()
    }

    #[test]
    fn schema_2_keys_need_schema_2() {
        let v1 = SAMPLE.replace(
            "find = { role = \"button\", name = \"새 메모\" }",
            "element = \"notes.new\"",
        );
        assert_eq!(codes(&v1), ["invalid_field"]);
        let v2 = v1.replace("schema_version = 1", "schema_version = 2");
        assert!(codes(&v2).is_empty());
        assert!(codes(SAMPLE).is_empty(), "v1 files read as before");
    }

    #[test]
    fn targets_and_fallbacks_are_checked() {
        let v2 = SAMPLE.replace("schema_version = 1", "schema_version = 2");
        let both = v2.replace("action = \"press\"", "element = \"x\"\naction = \"press\"");
        assert_eq!(codes(&both), ["invalid_find"]);
        let no_expect = v2.replace(
            "action = \"press\"",
            "action = \"press\"\nfallback = { element = \"y\", action = \"press\" }",
        );
        assert_eq!(codes(&no_expect), ["invalid_step"]);
        let settle_alone = v2.replace("action = \"press\"", "action = \"press\"\nsettle_ms = 10");
        assert_eq!(codes(&settle_alone), ["invalid_step"]);
        let settle_expect = settle_alone.replace(
            "settle_ms = 10",
            "settle_ms = 10\nexpect = { find = { name = \"done\" } }",
        );
        assert!(codes(&settle_expect).is_empty());
        let point = v2.replace(
            "find = { role = \"button\", name = \"새 메모\" }",
            "point = { x = 1, y = 2 }\nnth = 1",
        );
        assert_eq!(codes(&point), ["invalid_step"]);
        let nth0 = v2.replace("action = \"press\"", "action = \"press\"\nnth = 0");
        assert_eq!(codes(&nth0), ["invalid_step"]);
        let wait = v2.replace("op = \"expect\"", "op = \"wait\"\nwithin_ms = 500");
        assert!(codes(&wait).is_empty());
        let counted_absent = v2.replace("state = \"exists\"", "state = \"absent\"\ncount = 1");
        assert_eq!(codes(&counted_absent), ["invalid_step"]);
    }

    #[test]
    fn act_needing_value_without_value_is_an_error() {
        let mut report = Report::default();
        let text = SAMPLE.replace("action = \"press\"", "action = \"set-value\"");
        parse("s.toml", &text, &mut report).unwrap();
        assert_eq!(report.errors[0].code, "invalid_step");
    }
}
