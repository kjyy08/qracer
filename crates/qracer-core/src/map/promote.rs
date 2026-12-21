//! `qracer map promote`: turns the evidence of a `qracer map run` into
//! `status = "verified"` and `observed` / `last_run` entries of the map.
//! Nothing is promoted from a dry run, a changed bundle, another target or
//! a step whose condition was not met.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use serde::Serialize;
use serde_json::Value;

pub use super::judge::StepCheck;
use super::judge::{self, Entry, RunJudgement};
use super::resolve::{self, Resolution};
use super::scene::{SceneFile, Step, TargetSpec};
use super::validate::FeatureMap;
use crate::condition::Expectation;
use crate::evidence::{STEPS_FILE, SUMMARY_FILE, StepRecord, Summary, manifest, read_steps};

/// Why nothing can be promoted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Refusal {
    pub code: &'static str,
    pub message: String,
}

fn refuse(code: &'static str, message: impl Into<String>) -> Refusal {
    Refusal {
        code,
        message: message.into(),
    }
}

/// An element a passed step used, checked against the stored snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ElementCheck {
    pub id: String,
    pub step: u32,
    /// `verified` or why not: `not_found`, `ambiguous`, `no_snapshot`,
    /// `ref_mismatch`, `text_withheld` (the snapshot was taken while
    /// sensitive data was protected, so its names cannot be checked).
    pub result: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub generation: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
}

/// New text of one map file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Edit {
    pub file: String,
    #[serde(skip)]
    pub before: String,
    #[serde(skip)]
    pub after: String,
    pub diff: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Plan {
    pub scene: String,
    pub session: String,
    pub identity: String,
    pub passed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run: Option<String>,
    pub steps: Vec<StepCheck>,
    pub elements: Vec<ElementCheck>,
    pub edits: Vec<Edit>,
}

pub(crate) fn identity_matches(
    scene: &SceneFile,
    identity: &str,
    records: &[StepRecord],
) -> Result<(), Refusal> {
    let target = scene
        .scene
        .target
        .as_ref()
        .ok_or_else(|| refuse("identity_unknown", "the scene target is missing"))?;
    let pattern = records
        .iter()
        .find(|record| record.op == "prepare" && record.result.returned)
        .and_then(|record| {
            serde_json::from_value::<crate::adapter::IdentityPattern>(
                record.request["identity_pattern"].clone(),
            )
            .ok()
        });
    let matches = pattern
        .as_ref()
        .map(|pattern| pattern.matches(&serde_json::to_value(target).unwrap_or_default()))
        .or_else(|| {
            target
                .get("identity")
                .and_then(toml::Value::as_str)
                .map(|expected| expected == identity)
        })
        .ok_or_else(|| {
            refuse(
                "identity_unknown",
                "the evidence has no adapter identity pattern",
            )
        })?;
    if matches {
        Ok(())
    } else {
        Err(refuse(
            "identity_mismatch",
            format!("the evidence drove {identity:?}, not the scene's target"),
        ))
    }
}

/// Reads and checks the bundle at `bundle`, and plans the edits for scene
/// `scene_id`. `qracer` is the version written into `observed.qracer`.
pub fn plan(
    map: &FeatureMap,
    scene_id: &str,
    bundle: &Path,
    qracer: &str,
) -> Result<Plan, Refusal> {
    let scene = map.scene(scene_id).ok_or_else(|| {
        refuse(
            "unknown_scene",
            format!("scene {scene_id:?} is not in the map"),
        )
    })?;
    if scene.schema_version() < 2 {
        return Err(refuse(
            "needs_schema_2",
            format!(
                "{} is schema_version 1; statuses and last_run need schema_version = 2",
                scene.file
            ),
        ));
    }
    let summary: Summary = fs::read(bundle.join(SUMMARY_FILE))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .ok_or_else(|| {
            refuse(
                "evidence_unfinished",
                "the bundle has no readable summary.json; run qracer cleanup on the session first",
            )
        })?;
    match manifest::verify(bundle) {
        Ok(mismatches) if mismatches.is_empty() => {}
        Ok(mismatches) => {
            return Err(refuse(
                "evidence_changed",
                format!("the bundle differs from its manifest: {mismatches:?}"),
            ));
        }
        Err(error) => {
            return Err(refuse(
                "evidence_changed",
                format!("the manifest cannot be checked: {error}"),
            ));
        }
    }
    let identity = summary.target.identity.clone().unwrap_or_default();
    let records = read_records(bundle)?;
    identity_matches(scene, &identity, &records)?;
    if !records.iter().any(|r| r.request["scene"]["id"] == scene_id) {
        return Err(refuse(
            "no_scene_records",
            format!("the bundle has no step of scene {scene_id:?}; run qracer map run first"),
        ));
    }
    let (run_id, run) = judge::last_run(&records, scene_id);
    if run.is_empty() {
        return Err(refuse(
            "dry_run_only",
            "the scene was only run with --dry-run, which is never evidence that it passed",
        ));
    }
    let session = summary.session.to_string();
    let RunJudgement {
        run: run_id,
        passed,
        reason,
        steps,
    } = judge::judge_run(map, scene, run_id, &run);
    if reason.is_some_and(|r| r != "expect_mismatch") {
        return Ok(Plan {
            scene: scene_id.to_owned(),
            session,
            identity,
            passed,
            reason,
            run: run_id,
            steps,
            elements: Vec::new(),
            edits: Vec::new(),
        });
    }
    let snapshots = snapshots_by_generation(bundle, &records);
    let mut elements: Vec<ElementCheck> = Vec::new();
    for check in steps.iter().filter(|s| s.result == "passed") {
        let step = scene.scene.steps[check.step as usize - 1].get_ref();
        let of_step = judge::of_step(&run, check.step);
        let expected = judge::expectation(map, step);
        for (target, record) in step_targets(step, &of_step, expected.as_ref()) {
            if let Some(id) = target.element
                && !elements
                    .iter()
                    .any(|e| e.id == id && e.result == "verified")
            {
                elements.retain(|e| e.id != id);
                elements.push(check_element(
                    map, id, check.step, target, record, &snapshots,
                ));
            }
        }
    }
    let input = judge::run_input(&run);
    let edits = edits(
        map, scene, &elements, passed, &session, &identity, qracer, &summary, input,
    )?;
    Ok(Plan {
        scene: scene_id.to_owned(),
        session,
        identity,
        passed,
        reason,
        run: run_id,
        steps,
        elements,
        edits,
    })
}

fn read_records(bundle: &Path) -> Result<Vec<StepRecord>, Refusal> {
    read_steps(bundle).map_err(|e| refuse("evidence_unreadable", format!("{STEPS_FILE}: {e}")))
}

/// Snapshot files the records name, keyed by their generation.
fn snapshots_by_generation(
    bundle: &Path,
    records: &[StepRecord],
) -> BTreeMap<u64, (String, Value)> {
    let mut found = BTreeMap::new();
    for rel in records.iter().flat_map(|r| r.artifacts.iter()) {
        if !rel.starts_with("snapshots/") {
            continue;
        }
        let Some(value) = fs::read(bundle.join(rel))
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        else {
            continue;
        };
        if let Some(generation) = value["generation"].as_u64() {
            found.insert(generation, (rel.clone(), value));
        }
    }
    found
}

fn holds(record: &StepRecord, expected: Option<&Expectation>) -> bool {
    Entry::from_record(record).is_some_and(|e| e.holds(expected))
}

fn is_fallback(record: &StepRecord) -> bool {
    record.request["scene"]["fallback_of"].is_u64()
}

/// The targets of a passed step with the record that used each one.
fn step_targets<'a>(
    step: &'a Step,
    records: &[&'a StepRecord],
    expected: Option<&Expectation>,
) -> Vec<(TargetSpec<'a>, &'a StepRecord)> {
    let mut out = Vec::new();
    let condition_target = |c: &'a super::scene::Condition| TargetSpec {
        find: c.find.as_ref(),
        element: c.element.as_deref(),
        within: None,
        nth: None,
    };
    let condition_record = || {
        records
            .iter()
            .rev()
            .copied()
            .find(|r| (r.op == "expect" || r.op == "wait") && holds(r, expected))
    };
    match step {
        Step::Act(act) => {
            let fallback = records
                .iter()
                .copied()
                .find(|r| r.op == "act" && is_fallback(r));
            let main = records
                .iter()
                .copied()
                .find(|r| r.op == "act" && !is_fallback(r));
            match (fallback, &act.fallback) {
                (Some(record), Some(f)) if record.result.returned => out.push((f.target(), record)),
                _ => {
                    if let Some(record) = main {
                        out.push((act.target(), record));
                    }
                }
            }
            if let (Some(c), Some(record)) = (&act.expect, condition_record())
                && c.state != crate::condition::ExpectState::Absent
            {
                out.push((condition_target(c), record));
            }
        }
        Step::Expect(c) | Step::Wait(c) => {
            if let Some(record) = condition_record()
                && c.state != crate::condition::ExpectState::Absent
            {
                out.push((condition_target(c), record));
            }
        }
        Step::Shot(_) | Step::Snapshot(_) => {}
    }
    out
}

fn check_element(
    map: &FeatureMap,
    id: &str,
    step: u32,
    target: TargetSpec<'_>,
    record: &StepRecord,
    snapshots: &BTreeMap<u64, (String, Value)>,
) -> ElementCheck {
    let used_ref = record.request["ref"].as_str();
    let generation = match used_ref {
        Some(r) => r
            .strip_prefix('@')
            .and_then(|r| r.split_once(':'))
            .and_then(|(g, _)| g.parse::<u64>().ok()),
        None => record
            .condition
            .as_ref()
            .and_then(|c| c.generation)
            .or(record.generation),
    };
    let mut check = ElementCheck {
        id: id.to_owned(),
        step,
        result: "no_snapshot",
        generation,
        snapshot: None,
        at: Some(record.ts_end.clone()),
    };
    let Some((rel, snapshot)) = generation.and_then(|g| snapshots.get(&g)) else {
        return check;
    };
    check.snapshot = Some(rel.clone());
    if crate::privacy::snapshot_text_withheld(snapshot) {
        check.result = "text_withheld";
        return check;
    }
    let Ok(selector) = resolve::selector(map, target) else {
        check.result = "not_found";
        return check;
    };
    let Ok(root) = crate::adapter::Node::from_ref_value(&snapshot["root"]) else {
        return check;
    };
    check.result = match resolve::resolve(&root, &selector, generation.unwrap_or_default()) {
        Resolution::Found(found) => match used_ref {
            Some(used) if used != found => "ref_mismatch",
            _ => "verified",
        },
        Resolution::Missing => "not_found",
        Resolution::Ambiguous(_) => "ambiguous",
    };
    check
}

fn quoted(text: &str) -> String {
    serde_json::to_string(text).unwrap_or_else(|_| "\"\"".into())
}

#[allow(clippy::too_many_arguments)]
fn edits(
    map: &FeatureMap,
    scene: &SceneFile,
    elements: &[ElementCheck],
    passed: bool,
    session: &str,
    identity: &str,
    qracer: &str,
    summary: &Summary,
    input: Option<&str>,
) -> Result<Vec<Edit>, Refusal> {
    let mut texts: BTreeMap<String, (String, String)> = BTreeMap::new();
    let read = |file: &str| {
        fs::read_to_string(map.root.join(file))
            .map_err(|e| refuse("map_unreadable", format!("{file}: {e}")))
    };
    let mut targets: Vec<(&super::feature::Feature, usize, &ElementCheck)> = elements
        .iter()
        .filter(|e| e.result == "verified")
        .filter_map(|check| {
            let (feature, _) = map.element(&check.id)?;
            let index = feature
                .front
                .elements
                .iter()
                .position(|e| e.get_ref().id == check.id)?;
            Some((feature, feature.element_line(index), check))
        })
        .collect();
    // Bottom up, so that the lines of the elements still to edit stay put.
    targets.sort_by(|a, b| (&a.0.file, b.1).cmp(&(&b.0.file, a.1)));
    for (feature, line, check) in targets {
        if !texts.contains_key(&feature.file) {
            let text = read(&feature.file)?;
            texts.insert(feature.file.clone(), (text.clone(), text));
        }
        let mut fields = vec![
            format!("session = {}", quoted(session)),
            format!("generation = {}", check.generation.unwrap_or_default()),
            format!("identity = {}", quoted(identity)),
        ];
        if let Some(snapshot) = &check.snapshot {
            fields.push(format!("snapshot = {}", quoted(snapshot)));
        }
        fields.push(format!("qracer = {}", quoted(qracer)));
        if let Some(at) = &check.at {
            fields.push(format!("at = {}", quoted(at)));
        }
        let entry = texts.get_mut(&feature.file).expect("inserted above");
        entry.1 = set_in_block(
            &entry.1,
            line,
            "[[elements]]",
            &[
                ("status", "\"verified\"".to_owned()),
                ("observed", format!("{{ {} }}", fields.join(", "))),
            ],
        )
        .ok_or_else(|| {
            refuse(
                "unsupported_layout",
                format!(
                    "{}:{line}: write the element as an [[elements]] table to promote it",
                    feature.file
                ),
            )
        })?;
    }
    if passed {
        let text = read(&scene.file)?;
        if text
            .lines()
            .any(|l| l.trim_start().starts_with("[last_run"))
        {
            return Err(refuse(
                "unsupported_layout",
                format!(
                    "{}: write last_run as an inline table to promote it",
                    scene.file
                ),
            ));
        }
        let input = input.map_or(String::new(), |i| format!(", input = {}", quoted(i)));
        let last_run = format!(
            "{{ session = {}, result = \"passed\", identity = {}, qracer = {}, at = {}{input} }}",
            quoted(session),
            quoted(identity),
            quoted(qracer),
            quoted(&summary.finished_at)
        );
        let after = set_top_level(
            &text,
            &[
                ("status", "\"verified\"".to_owned()),
                ("last_run", last_run),
            ],
        );
        texts.insert(scene.file.clone(), (text, after));
    }
    Ok(texts
        .into_iter()
        .filter(|(_, (before, after))| before != after)
        .map(|(file, (before, after))| Edit {
            diff: line_diff(&file, &before, &after),
            file,
            before,
            after,
        })
        .collect())
}

fn is_key(line: &str, key: &str) -> bool {
    line.trim_start()
        .strip_prefix(key)
        .is_some_and(|rest| rest.trim_start().starts_with('='))
}

fn replace_keys(lines: &mut Vec<String>, start: usize, end: usize, keys: &[(&str, String)]) {
    let mut end = end;
    let mut index = start;
    while index < end {
        if keys.iter().any(|(key, _)| is_key(&lines[index], key)) {
            lines.remove(index);
            end -= 1;
        } else {
            index += 1;
        }
    }
    let mut insert = end;
    while insert > start && lines[insert - 1].trim().is_empty() {
        insert -= 1;
    }
    for (offset, (key, value)) in keys.iter().enumerate() {
        lines.insert(insert + offset, format!("{key} = {value}"));
    }
}

fn split_lines(text: &str) -> (Vec<String>, bool) {
    (
        text.lines().map(str::to_owned).collect(),
        text.ends_with('\n'),
    )
}

fn join_lines(lines: &[String], newline: bool) -> String {
    let mut text = lines.join("\n");
    if newline {
        text.push('\n');
    }
    text
}

/// Sets `keys` in the table whose header is on 1-based `line`.
fn set_in_block(text: &str, line: usize, header: &str, keys: &[(&str, String)]) -> Option<String> {
    let (mut lines, newline) = split_lines(text);
    let start = line.checked_sub(1)?;
    if lines.get(start)?.trim() != header {
        return None;
    }
    let end = (start + 1..lines.len())
        .find(|&i| {
            let t = lines[i].trim_start();
            t.starts_with('[') || t.trim_end() == "+++"
        })
        .unwrap_or(lines.len());
    replace_keys(&mut lines, start + 1, end, keys);
    Some(join_lines(&lines, newline))
}

/// Sets `keys` among the top-level keys of a TOML file.
fn set_top_level(text: &str, keys: &[(&str, String)]) -> String {
    let (mut lines, newline) = split_lines(text);
    let end = lines
        .iter()
        .position(|l| l.trim_start().starts_with('['))
        .unwrap_or(lines.len());
    replace_keys(&mut lines, 0, end, keys);
    join_lines(&lines, newline)
}

/// A minimal line diff (`-`/`+` lines with their 1-based line numbers).
pub fn line_diff(file: &str, before: &str, after: &str) -> String {
    let a: Vec<&str> = before.lines().collect();
    let b: Vec<&str> = after.lines().collect();
    let mut lcs = vec![vec![0usize; b.len() + 1]; a.len() + 1];
    for i in (0..a.len()).rev() {
        for j in (0..b.len()).rev() {
            lcs[i][j] = if a[i] == b[j] {
                lcs[i + 1][j + 1] + 1
            } else {
                lcs[i + 1][j].max(lcs[i][j + 1])
            };
        }
    }
    let mut out = format!("--- {file}\n+++ {file}\n");
    let (mut i, mut j) = (0, 0);
    while i < a.len() || j < b.len() {
        if i < a.len() && j < b.len() && a[i] == b[j] {
            i += 1;
            j += 1;
        } else if i < a.len() && (j == b.len() || lcs[i + 1][j] >= lcs[i][j + 1]) {
            out.push_str(&format!("{:>4} -{}\n", i + 1, a[i]));
            i += 1;
        } else {
            out.push_str(&format!("{:>4} +{}\n", j + 1, b[j]));
            j += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_replaced_inside_one_block_only() {
        let text = "+++\nschema_version = 2\n\n[[elements]]\nid = \"a\"\nfind = { name = \"A\" }\nstatus = \"code-backed\"\n\n[[elements]]\nid = \"b\"\nfind = { name = \"B\" }\n+++\n# body\n";
        let after = set_in_block(
            text,
            4,
            "[[elements]]",
            &[
                ("status", "\"verified\"".into()),
                ("observed", "{ session = \"S1\" }".into()),
            ],
        )
        .unwrap();
        assert_eq!(
            after,
            "+++\nschema_version = 2\n\n[[elements]]\nid = \"a\"\nfind = { name = \"A\" }\nstatus = \"verified\"\nobserved = { session = \"S1\" }\n\n[[elements]]\nid = \"b\"\nfind = { name = \"B\" }\n+++\n# body\n"
        );
        assert!(set_in_block(text, 5, "[[elements]]", &[]).is_none());
    }

    #[test]
    fn top_level_keys_go_before_the_first_table() {
        let text = "schema_version = 2\nid = \"s\"\nstatus = \"code-backed\"\n\n[[steps]]\nop = \"snapshot\"\nstatus = \"x\"\n";
        let after = set_top_level(text, &[("status", "\"verified\"".into())]);
        assert_eq!(
            after,
            "schema_version = 2\nid = \"s\"\nstatus = \"verified\"\n\n[[steps]]\nop = \"snapshot\"\nstatus = \"x\"\n"
        );
    }

    #[test]
    fn line_diff_lists_changed_lines() {
        let diff = line_diff("f", "a\nb\nc\n", "a\nB\nc\nd\n");
        assert_eq!(diff, "--- f\n+++ f\n   2 -b\n   2 +B\n   4 +d\n");
    }
}
