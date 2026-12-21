//! Whether a scene step passed: the one rule `qracer map run` applies while
//! it runs and `qracer map promote` applies to the recorded run.

use std::collections::BTreeSet;

use serde::Serialize;

use super::definition;
use super::scene::{SceneFile, Step};
use super::validate::FeatureMap;
use crate::adapter::{Effect, Verdict};
use crate::condition::Expectation;
use crate::evidence::StepRecord;
use crate::protocol::SceneMark;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryOp {
    Snapshot,
    Shot,
    Act,
    Expect,
    Wait,
}

impl EntryOp {
    pub fn parse(op: &str) -> Option<EntryOp> {
        Some(match op {
            "snapshot" => EntryOp::Snapshot,
            "shot" => EntryOp::Shot,
            "act" => EntryOp::Act,
            "expect" => EntryOp::Expect,
            "wait" => EntryOp::Wait,
            _ => return None,
        })
    }

    fn is_check(self) -> bool {
        matches!(self, EntryOp::Expect | EntryOp::Wait)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct CheckOutcome {
    pub met: bool,
    pub expectation: Option<Expectation>,
    /// The stored expectation was withheld by the privacy rules. The record
    /// is still bound to its scene step by the step definition digest that
    /// the run recorded, so it stands for that step's expectation.
    pub withheld: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub op: EntryOp,
    pub seq: u64,
    pub returned: bool,
    pub fallback_of: Option<u64>,
    pub check: Option<CheckOutcome>,
    pub verdict: Option<Verdict>,
    pub effect: Option<Effect>,
}

impl Entry {
    pub fn from_record(record: &StepRecord) -> Option<Entry> {
        let op = EntryOp::parse(&record.op)?;
        fn field<T: serde::de::DeserializeOwned>(record: &StepRecord, key: &str) -> Option<T> {
            serde_json::from_value(record.verification.as_ref()?.get(key)?.clone()).ok()
        }
        Some(Entry {
            op,
            seq: record.seq,
            returned: record.result.returned,
            fallback_of: record.request["scene"]["fallback_of"].as_u64(),
            check: record.condition.as_ref().map(|c| CheckOutcome {
                met: c.met,
                expectation: serde_json::from_value(c.expectation.clone()).ok(),
                withheld: crate::privacy::is_redacted(&c.expectation)
                    && record.request["scene"]["def"].is_string(),
            }),
            verdict: field(record, "verdict"),
            effect: field(record, "effect"),
        })
    }

    fn expects(&self, expected: Option<&Expectation>) -> bool {
        match (expected, &self.check) {
            (Some(expected), Some(check)) => {
                check.withheld || check.expectation.as_ref() == Some(expected)
            }
            _ => false,
        }
    }

    pub fn holds(&self, expected: Option<&Expectation>) -> bool {
        self.returned && self.check.as_ref().is_some_and(|c| c.met) && self.expects(expected)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailReason {
    Error,
    ConditionNotMet,
    NoEffect,
}

impl FailReason {
    pub fn as_str(self) -> &'static str {
        match self {
            FailReason::Error => "error",
            FailReason::ConditionNotMet => "condition_not_met",
            FailReason::NoEffect => "no_effect",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepVerdict {
    Passed,
    Failed(FailReason),
    Unconfirmed,
    NotRun,
    ExpectMismatch,
}

impl StepVerdict {
    pub fn as_str(self) -> &'static str {
        match self {
            StepVerdict::Passed => "passed",
            StepVerdict::Failed(_) => "failed",
            StepVerdict::Unconfirmed => "unconfirmed",
            StepVerdict::NotRun => "not_run",
            StepVerdict::ExpectMismatch => "expect_mismatch",
        }
    }

    pub fn reason(self) -> Option<&'static str> {
        match self {
            StepVerdict::Failed(reason) => Some(reason.as_str()),
            StepVerdict::ExpectMismatch => Some("expect_mismatch"),
            _ => None,
        }
    }

    pub fn passed(self) -> bool {
        self == StepVerdict::Passed
    }

    pub fn stops_the_run(self) -> bool {
        !matches!(self, StepVerdict::Passed | StepVerdict::Unconfirmed)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Judgement {
    pub verdict: StepVerdict,
    pub seq: Option<u64>,
}

impl Judgement {
    fn of(verdict: StepVerdict, seq: u64) -> Self {
        Judgement {
            verdict,
            seq: Some(seq),
        }
    }
}

pub fn expectation(map: &FeatureMap, step: &Step) -> Option<Expectation> {
    let condition = match step {
        Step::Act(act) => act.expect.as_ref()?,
        Step::Expect(c) | Step::Wait(c) => c,
        Step::Snapshot(_) | Step::Shot(_) => return None,
    };
    definition::condition_expectation(map, condition).ok()
}

fn act_without_expect(entry: &Entry) -> StepVerdict {
    if entry.verdict == Some(Verdict::Verified) || entry.effect == Some(Effect::Changed) {
        StepVerdict::Passed
    } else if entry.effect == Some(Effect::NoChange) {
        StepVerdict::Failed(FailReason::NoEffect)
    } else {
        StepVerdict::Unconfirmed
    }
}

/// The verdict of one step from the entries of that step, in `seq` order.
pub fn judge_step(step: &Step, entries: &[Entry], expected: Option<&Expectation>) -> Judgement {
    let first = |op: EntryOp| {
        entries
            .iter()
            .find(|e| e.op == op && e.fallback_of.is_none())
    };
    let not_run = Judgement {
        verdict: StepVerdict::NotRun,
        seq: None,
    };
    match step {
        Step::Snapshot(_) | Step::Shot(_) => {
            let op = if matches!(step, Step::Shot(_)) {
                EntryOp::Shot
            } else {
                EntryOp::Snapshot
            };
            match first(op) {
                Some(e) if e.returned => Judgement::of(StepVerdict::Passed, e.seq),
                Some(e) => Judgement::of(StepVerdict::Failed(FailReason::Error), e.seq),
                None => not_run,
            }
        }
        Step::Expect(_) | Step::Wait(_) => match entries.iter().find(|e| e.op.is_check()) {
            Some(e) if !e.returned => Judgement::of(StepVerdict::Failed(FailReason::Error), e.seq),
            Some(e) if !e.expects(expected) => Judgement::of(StepVerdict::ExpectMismatch, e.seq),
            Some(e) if e.holds(expected) => Judgement::of(StepVerdict::Passed, e.seq),
            Some(e) => Judgement::of(StepVerdict::Failed(FailReason::ConditionNotMet), e.seq),
            None => not_run,
        },
        Step::Act(act) => {
            let Some(main) = first(EntryOp::Act) else {
                return not_run;
            };
            if !main.returned {
                return Judgement::of(StepVerdict::Failed(FailReason::Error), main.seq);
            }
            if act.expect.is_none() {
                return Judgement::of(act_without_expect(main), main.seq);
            }
            let checks: Vec<&Entry> = entries
                .iter()
                .filter(|e| e.op.is_check() && e.seq > main.seq && e.returned)
                .collect();
            if checks.iter().any(|e| !e.expects(expected)) {
                return Judgement::of(StepVerdict::ExpectMismatch, main.seq);
            }
            let direct = checks
                .iter()
                .any(|e| e.fallback_of.is_none() && e.holds(expected));
            let fallback = entries
                .iter()
                .find(|e| e.op == EntryOp::Act && e.fallback_of == Some(main.seq));
            let rescued = fallback.is_some_and(|f| {
                f.returned
                    && checks.iter().any(|e| {
                        e.op == EntryOp::Expect
                            && e.fallback_of == Some(main.seq)
                            && e.seq > f.seq
                            && e.holds(expected)
                    })
            });
            let verdict = if direct || rescued {
                StepVerdict::Passed
            } else {
                StepVerdict::Failed(FailReason::ConditionNotMet)
            };
            Judgement::of(verdict, main.seq)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StepCheck {
    pub step: u32,
    pub op: &'static str,
    pub result: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunJudgement {
    pub run: Option<String>,
    pub passed: bool,
    pub reason: Option<&'static str>,
    pub steps: Vec<StepCheck>,
}

fn mark(record: &StepRecord) -> Option<SceneMark> {
    serde_json::from_value(record.request.get("scene")?.clone()).ok()
}

/// The records of the scene's last real run, in `seq` order: those of the
/// last `run` id, or for records without one, those after the last restart
/// at an earlier step.
pub fn last_run<'a>(
    records: &'a [StepRecord],
    scene_id: &str,
) -> (Option<String>, Vec<&'a StepRecord>) {
    let real: Vec<&StepRecord> = records
        .iter()
        .filter(|r| mark(r).is_some_and(|m| m.id == scene_id && !m.dry_run))
        .collect();
    let run_of = |r: &StepRecord| mark(r).and_then(|m| m.run);
    if let Some(id) = real.iter().rev().find_map(|r| run_of(r)) {
        let run = real
            .iter()
            .copied()
            .filter(|r| run_of(r).as_deref() == Some(id.as_str()))
            .collect();
        return (Some(id), run);
    }
    let mut start = 0;
    let mut previous = 0;
    for (index, record) in real.iter().enumerate() {
        let step = mark(record).map_or(0, |m| m.step);
        if step < previous {
            start = index;
        }
        previous = step;
    }
    (None, real[start..].to_vec())
}

/// `human`, `semantic` or `mixed` from the input paths of the run's act
/// records; `None` when no act record says how it was sent.
pub fn run_input(run: &[&StepRecord]) -> Option<&'static str> {
    let paths: BTreeSet<&'static str> = run
        .iter()
        .filter(|r| r.op == "act")
        .filter_map(|r| r.input_path.map(|p| p.as_str()))
        .collect();
    match paths.len() {
        0 => None,
        1 => paths.into_iter().next(),
        _ => Some("mixed"),
    }
}

fn changed_steps(map: &FeatureMap, scene: &SceneFile, run: &[&StepRecord]) -> Vec<u32> {
    let current = scene.scene.steps.len() as u32;
    let marks: Vec<SceneMark> = run.iter().filter_map(|r| mark(r)).collect();
    if marks.iter().any(|m| m.steps != Some(current)) {
        return (1..=current).collect();
    }
    let mut changed = BTreeSet::new();
    for mark in &marks {
        let digest = mark
            .step
            .checked_sub(1)
            .and_then(|i| scene.scene.steps.get(i as usize))
            .map(|s| definition::scene_step_digest(map, scene, s.get_ref()));
        match digest {
            Some(digest) if mark.def.as_deref() == Some(digest.as_str()) => {}
            Some(_) => {
                changed.insert(mark.step);
            }
            None => return (1..=current).collect(),
        }
    }
    changed.into_iter().collect()
}

/// The records of one step of a run.
pub fn of_step<'a>(run: &[&'a StepRecord], step: u32) -> Vec<&'a StepRecord> {
    run.iter()
        .copied()
        .filter(|r| mark(r).is_some_and(|m| m.step == step))
        .collect()
}

/// Every step of `scene` judged from the records of `run`.
pub fn judge_run(
    map: &FeatureMap,
    scene: &SceneFile,
    run_id: Option<String>,
    run: &[&StepRecord],
) -> RunJudgement {
    let changed = changed_steps(map, scene, run);
    if !changed.is_empty() {
        let unrecorded = run.iter().any(|r| mark(r).is_none_or(|m| m.def.is_none()));
        let reason = if unrecorded {
            "definition_unrecorded"
        } else {
            "scene_changed"
        };
        let steps = scene
            .scene
            .steps
            .iter()
            .enumerate()
            .map(|(index, step)| {
                let number = (index + 1) as u32;
                StepCheck {
                    step: number,
                    op: step.get_ref().op_name(),
                    result: if unrecorded {
                        "definition_unrecorded"
                    } else if changed.contains(&number) {
                        "scene_changed"
                    } else {
                        "not_checked"
                    },
                    reason: None,
                    seq: None,
                }
            })
            .collect();
        return RunJudgement {
            run: run_id,
            passed: false,
            reason: Some(reason),
            steps,
        };
    }
    let steps: Vec<StepCheck> = scene
        .scene
        .steps
        .iter()
        .enumerate()
        .map(|(index, step)| {
            let number = (index + 1) as u32;
            let step = step.get_ref();
            let entries: Vec<Entry> = of_step(run, number)
                .into_iter()
                .filter_map(Entry::from_record)
                .collect();
            let expected = expectation(map, step);
            let judged = judge_step(step, &entries, expected.as_ref());
            StepCheck {
                step: number,
                op: step.op_name(),
                result: judged.verdict.as_str(),
                reason: judged.verdict.reason(),
                seq: judged.seq,
            }
        })
        .collect();
    let passed = steps
        .iter()
        .all(|s| s.result == StepVerdict::Passed.as_str());
    let reason = steps
        .iter()
        .find(|s| s.result == StepVerdict::ExpectMismatch.as_str())
        .map(|_| "expect_mismatch");
    RunJudgement {
        run: run_id,
        passed,
        reason,
        steps,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::condition::Find;
    use crate::map::scene::{ActStep, Condition};

    fn entry(op: EntryOp, seq: u64) -> Entry {
        Entry {
            op,
            seq,
            returned: true,
            fallback_of: None,
            check: None,
            verdict: None,
            effect: None,
        }
    }

    fn expectation_of(name: &str) -> Expectation {
        Expectation {
            find: Find {
                name: Some(name.into()),
                ..Find::default()
            },
            state: Default::default(),
            count: None,
        }
    }

    fn check(op: EntryOp, seq: u64, met: bool, expected: &Expectation) -> Entry {
        Entry {
            check: Some(CheckOutcome {
                met,
                expectation: Some(expected.clone()),
                withheld: false,
            }),
            ..entry(op, seq)
        }
    }

    fn act(expect: bool) -> Step {
        let mut text = String::from("action = \"press\"\nfind = { name = \"go\" }\n");
        if expect {
            text.push_str("expect = { find = { name = \"done\" } }\n");
        }
        Step::Act(Box::new(toml::from_str::<ActStep>(&text).unwrap()))
    }

    #[test]
    fn an_act_without_expect_follows_its_verdict_and_effect() {
        let step = act(false);
        let cases = [
            (Some(Verdict::Verified), None, StepVerdict::Passed),
            (None, Some(Effect::Changed), StepVerdict::Passed),
            (
                None,
                Some(Effect::NoChange),
                StepVerdict::Failed(FailReason::NoEffect),
            ),
            (
                Some(Verdict::Unknown),
                Some(Effect::Unknown),
                StepVerdict::Unconfirmed,
            ),
        ];
        for (verdict, effect, want) in cases {
            let entries = [Entry {
                verdict,
                effect,
                ..entry(EntryOp::Act, 1)
            }];
            assert_eq!(judge_step(&step, &entries, None).verdict, want);
        }
    }

    #[test]
    fn a_withheld_expectation_stands_for_its_scene_step_only_with_a_recorded_definition() {
        let record = |scene: serde_json::Value| -> StepRecord {
            serde_json::from_value(serde_json::json!({
                "seq": 4, "ts_start": "t0", "ts_end": "t1", "session": "S1",
                "target": {"adapter": "fake"}, "op": "expect",
                "request": {"session": "S1", "expect": crate::privacy::REDACTED, "scene": scene},
                "result": {"returned": true},
                "condition": {"expectation": crate::privacy::REDACTED, "met": true, "generation": 3},
                "privacy": {"reasons": ["explicit"], "withheld": ["condition.expectation"]},
            }))
            .unwrap()
        };
        let step =
            Step::Expect(toml::from_str::<Condition>("find = { name = \"done\" }\n").unwrap());
        let expected = expectation_of("done");
        let bound = Entry::from_record(&record(
            serde_json::json!({"id": "login.basic", "step": 1, "def": "sha256:abc"}),
        ))
        .unwrap();
        assert_eq!(
            judge_step(&step, &[bound], Some(&expected)).verdict,
            StepVerdict::Passed
        );
        let unbound =
            Entry::from_record(&record(serde_json::json!({"id": "login.basic", "step": 1})))
                .unwrap();
        assert_ne!(
            judge_step(&step, &[unbound], Some(&expected)).verdict,
            StepVerdict::Passed
        );
    }

    #[test]
    fn an_act_with_expect_passes_directly_late_or_by_its_fallback() {
        let step = act(true);
        let done = expectation_of("done");
        let direct = [
            entry(EntryOp::Act, 1),
            check(EntryOp::Expect, 2, true, &done),
        ];
        assert!(judge_step(&step, &direct, Some(&done)).verdict.passed());
        let late = [
            entry(EntryOp::Act, 1),
            check(EntryOp::Expect, 2, false, &done),
            check(EntryOp::Wait, 4, true, &done),
        ];
        assert!(judge_step(&step, &late, Some(&done)).verdict.passed());
        let fallback = |met| {
            [
                entry(EntryOp::Act, 1),
                check(EntryOp::Expect, 2, false, &done),
                check(EntryOp::Wait, 3, false, &done),
                Entry {
                    fallback_of: Some(1),
                    ..entry(EntryOp::Act, 5)
                },
                Entry {
                    fallback_of: Some(1),
                    ..check(EntryOp::Expect, 6, met, &done)
                },
            ]
        };
        assert!(
            judge_step(&step, &fallback(true), Some(&done))
                .verdict
                .passed()
        );
        assert_eq!(
            judge_step(&step, &fallback(false), Some(&done)).verdict,
            StepVerdict::Failed(FailReason::ConditionNotMet)
        );
        let other = expectation_of("other");
        let mismatch = [
            entry(EntryOp::Act, 1),
            check(EntryOp::Expect, 2, true, &other),
        ];
        assert_eq!(
            judge_step(&step, &mismatch, Some(&done)).verdict,
            StepVerdict::ExpectMismatch
        );
    }

    #[test]
    fn conditions_and_observations_need_a_returned_entry() {
        let done = expectation_of("done");
        let wait = Step::Wait(Condition {
            find: Some(done.find.clone()),
            element: None,
            state: Default::default(),
            count: None,
            within_ms: None,
        });
        assert_eq!(
            judge_step(&wait, &[], Some(&done)).verdict,
            StepVerdict::NotRun
        );
        let unmet = [check(EntryOp::Wait, 3, false, &done)];
        assert_eq!(
            judge_step(&wait, &unmet, Some(&done)).verdict,
            StepVerdict::Failed(FailReason::ConditionNotMet)
        );
        let failed = [Entry {
            returned: false,
            ..entry(EntryOp::Act, 1)
        }];
        assert_eq!(
            judge_step(&act(false), &failed, None).verdict,
            StepVerdict::Failed(FailReason::Error)
        );
    }
}
