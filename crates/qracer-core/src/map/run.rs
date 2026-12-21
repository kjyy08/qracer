use crate::adapter::ScrollBy;
use crate::condition::Expectation;
use crate::map::judge::{self, RunJudgement};
use crate::map::resolve::{self, Resolution};
use crate::map::scene::{ActStep, Condition, SceneFile, Step, TargetSpec};
use crate::map::{FeatureMap, definition};
use crate::protocol::{
    ActParams, ActReply, SceneMark, ShotParams, ShotReply, SnapshotParams, SnapshotReply,
    WaitParams, WaitReply,
};
use crate::session::{SessionId, ShotPoint};
use crate::{Error, ErrorCode, Result};
use serde_json::{Value, json};

#[async_trait::async_trait]
pub trait SessionPort: Send + Sync {
    async fn snapshot(&self, params: SnapshotParams) -> Result<SnapshotReply>;
    async fn act(&self, params: ActParams) -> Result<ActReply>;
    async fn wait(&self, params: WaitParams) -> Result<WaitReply>;
    async fn shot(&self, params: ShotParams) -> Result<ShotReply>;
    async fn records(&self, session: &SessionId) -> Result<Vec<crate::evidence::StepRecord>>;
}

fn to_params<T: serde::Serialize>(params: &T) -> Value {
    serde_json::to_value(params).expect("serializable request")
}
fn str_of(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

pub const DEFAULT_SETTLE_MS: u64 = 1000;
pub const DEFAULT_WAIT_MS: u64 = 3000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FallbackDecision {
    Skip,
    Recheck,
    Send,
    Unsafe,
}

pub struct FallbackPolicy;
impl FallbackPolicy {
    pub fn decide(
        effect: &str,
        met: bool,
        settled: bool,
        idempotent: bool,
        _allow: bool,
    ) -> FallbackDecision {
        if met || effect != "no_change" {
            FallbackDecision::Skip
        } else if !settled {
            FallbackDecision::Recheck
        } else if idempotent {
            FallbackDecision::Send
        } else {
            FallbackDecision::Unsafe
        }
    }
}

pub struct RunOptions {
    pub session: SessionId,
    pub allow_foreground: bool,
    pub allow_fallback: bool,
    pub dry_run: bool,
}

/// Steps that need `--allow-foreground`: an act or its fallback marked
/// `allow_foreground = true`.
pub fn foreground_steps(scene: &SceneFile) -> Vec<u32> {
    scene
        .scene
        .steps
        .iter()
        .enumerate()
        .filter(|(_, step)| match step.get_ref() {
            Step::Act(act) => {
                act.allow_foreground || act.fallback.as_ref().is_some_and(|f| f.allow_foreground)
            }
            _ => false,
        })
        .map(|(index, _)| (index + 1) as u32)
        .collect()
}

/// `focus_required` before anything is sent, when the scene marks steps as
/// needing the foreground and the command line did not allow it.
pub fn preflight(scene: &SceneFile, allow_foreground: bool) -> Result<()> {
    let steps = foreground_steps(scene);
    if steps.is_empty() || allow_foreground {
        return Ok(());
    }
    Err(Error::new(
        ErrorCode::FocusRequired,
        format!(
            "scene {} marks step(s) {steps:?} with allow_foreground = true; that marks them, it does not permit them. Pass --allow-foreground to run them",
            scene.id()
        ),
    )
    .with_details(json!({
        "reason": "scene_requires_foreground",
        "scene": scene.id(),
        "steps": steps,
    })))
}

pub struct Runner<'a, P: SessionPort> {
    port: P,
    version: &'a str,
    map: &'a FeatureMap,
    scene: &'a SceneFile,
    options: &'a RunOptions,
    run: String,
}

/// Result of one step for the report.
#[derive(Default)]
struct StepReport {
    value: Value,
    passed: bool,
    stop: bool,
}

impl StepReport {
    fn new(step: u32, op: &str) -> Self {
        StepReport {
            value: json!({"step": step, "op": op}),
            ..StepReport::default()
        }
    }

    fn result(mut self, result: &str, passed: bool, stop: bool) -> Self {
        self.value["result"] = json!(result);
        self.passed = passed;
        self.stop = stop;
        self
    }

    fn reason(mut self, reason: &str) -> Self {
        self.value["reason"] = json!(reason);
        self
    }
}

fn condition_expectation(map: &FeatureMap, condition: &Condition) -> Result<Expectation> {
    definition::condition_expectation(map, condition).map_err(Error::invalid_args)
}

impl<'a, P: SessionPort> Runner<'a, P> {
    pub fn new(
        map: &'a FeatureMap,
        scene: &'a SceneFile,
        options: &'a RunOptions,
        port: P,
        version: &'a str,
    ) -> Self {
        Self {
            map,
            scene,
            options,
            port,
            version,
            run: definition::run_id(),
        }
    }

    async fn call(&self, op: &str, params: Value) -> Result<Value> {
        fn decode<T: serde::de::DeserializeOwned>(value: Value) -> Result<T> {
            serde_json::from_value(value).map_err(|e| Error::invalid_args(e.to_string()))
        }
        match op {
            "snapshot" => self
                .port
                .snapshot(decode(params)?)
                .await
                .map(|v| to_params(&v)),
            "act" => self.port.act(decode(params)?).await.map(|v| to_params(&v)),
            "wait" => self.port.wait(decode(params)?).await.map(|v| to_params(&v)),
            "shot" => self.port.shot(decode(params)?).await.map(|v| to_params(&v)),
            _ => Err(Error::invalid_args("unknown session operation")),
        }
    }

    fn mark(&self, step: u32, fallback_of: Option<u64>) -> SceneMark {
        SceneMark {
            id: self.scene.id().to_owned(),
            step,
            dry_run: self.options.dry_run,
            fallback_of,
            qracer: Some(self.version.to_owned()),
            run: Some(self.run.clone()),
            def: self
                .scene
                .scene
                .steps
                .get(step as usize - 1)
                .map(|s| definition::scene_step_digest(self.map, self.scene, s.get_ref())),
            steps: Some(self.scene.scene.steps.len() as u32),
        }
    }

    async fn snapshot(
        &self,
        step: u32,
        max_nodes: Option<u32>,
        depth: Option<u32>,
    ) -> Result<Value> {
        let params = SnapshotParams {
            session: self.options.session.clone(),
            max_nodes,
            depth,
            diff: false,
            scope: None,
            scene: Some(self.mark(step, None)),
        };
        self.call("snapshot", to_params(&params)).await
    }

    async fn resolve(&self, step: u32, target: TargetSpec<'_>) -> Result<(Resolution, u64)> {
        let selector = resolve::selector(self.map, target).map_err(Error::invalid_args)?;
        let snapshot = self.snapshot(step, None, None).await?;
        let generation = snapshot["generation"].as_u64().unwrap_or_default();
        Ok((
            resolve::resolve(
                &crate::adapter::Node::from_ref_value(&snapshot["root"])?,
                &selector,
                snapshot["generation"].as_u64().unwrap_or_default(),
            ),
            generation,
        ))
    }

    async fn wait(
        &self,
        step: u32,
        expectation: &Expectation,
        within_ms: u64,
        after: Option<u64>,
    ) -> Result<Value> {
        let params = WaitParams {
            after,
            session: self.options.session.clone(),
            expect: expectation.clone(),
            within_ms,
            scene: Some(self.mark(step, None)),
        };
        self.call("wait", to_params(&params)).await
    }

    pub async fn run(&self) -> Result<Value> {
        if self.map.environment.is_some() {
            let records = self.port.records(&self.options.session).await?;
            let identity = records
                .iter()
                .find_map(|r| r.target.identity.as_deref())
                .unwrap_or_default();
            super::promote::identity_matches(self.scene, identity, &records).map_err(
                |refusal| {
                    Error::invalid_args(refusal.message)
                        .with_details(json!({"reason": refusal.code}))
                },
            )?;
        }
        let mut steps = Vec::new();
        let mut passed = true;
        let mut reached_act = false;
        let mut dry_snapshot = None;
        for (index, step) in self.scene.scene.steps.iter().enumerate() {
            let number = (index + 1) as u32;
            let step = step.get_ref();
            if self.options.dry_run && reached_act {
                steps.push(
                    StepReport::new(number, step.op_name())
                        .result("not_reached", false, false)
                        .value,
                );
                continue;
            }
            let report = if self.options.dry_run {
                if dry_snapshot.is_none() {
                    dry_snapshot = Some(self.snapshot(number, None, None).await?);
                }
                reached_act |= matches!(step, Step::Act(_));
                self.dry_step(number, step, dry_snapshot.as_ref().expect("taken above"))?
            } else {
                self.judge_report(number, step, self.step(number, step).await?)
                    .await?
            };
            passed &= report.passed;
            let stop = report.stop;
            steps.push(report.value);
            if stop {
                for (rest, step) in self.scene.scene.steps.iter().enumerate().skip(index + 1) {
                    steps.push(json!({"step": rest + 1, "op": step.get_ref().op_name(), "result": "not_run"}));
                }
                break;
            }
        }
        let passed = passed && !self.options.dry_run;
        let mut warnings = Vec::new();
        let promotable = if self.options.dry_run {
            false
        } else {
            let judged = self.judged().await?;
            if judged.passed != passed {
                warnings.push(
                    crate::protocol::Warning::new(
                        crate::protocol::WarningCode::JudgeDisagreement,
                        "the recorded run cannot be promoted as reported",
                    )
                    .with_details(json!({"steps": judged.steps, "reason": judged.reason})),
                );
            }
            judged.passed
        };
        if !self.scene.scene.requires.is_empty() {
            warnings.push(
                crate::protocol::Warning::new(
                    crate::protocol::WarningCode::RequiresUnchecked,
                    format!(
                        "the scene assumes {:?}; qracer does not check preconditions",
                        self.scene.scene.requires
                    ),
                )
                .with_hint("make sure the target is in that state before the run")
                .with_details(json!({"requires": self.scene.scene.requires})),
            );
        }
        let mut data = json!({
            "scene": self.scene.id(),
            "session": self.options.session,
            "dry_run": self.options.dry_run,
            "passed": passed,
            "promotable": promotable,
            "steps": steps,
        });
        if !warnings.is_empty() {
            data["warnings"] = json!(warnings);
        }
        Ok(data)
    }

    async fn judge_report(
        &self,
        number: u32,
        step: &Step,
        mut report: StepReport,
    ) -> Result<StepReport> {
        let records = self.port.records(&self.options.session).await?;
        let entries: Vec<_> = records
            .iter()
            .filter(|record| {
                record.request["scene"]["run"].as_str() == Some(self.run.as_str())
                    && record.request["scene"]["step"].as_u64() == Some(number as u64)
            })
            .filter_map(judge::Entry::from_record)
            .collect();
        let expected = judge::expectation(self.map, step);
        let verdict = judge::judge_step(step, &entries, expected.as_ref()).verdict;
        report.passed = verdict.passed();
        report.stop |= verdict.stops_the_run();
        report.value["judged"] = json!(verdict.as_str());
        if report.value["reason"].is_null() {
            report.value["result"] = json!(verdict.as_str());
            if let Some(reason) = verdict.reason() {
                report.value["reason"] = json!(reason);
            }
        }
        Ok(report)
    }

    async fn judged(&self) -> Result<RunJudgement> {
        let records = self.port.records(&self.options.session).await?;
        let run: Vec<_> = records
            .iter()
            .filter(|record| {
                record.request["scene"]["id"].as_str() == Some(self.scene.id())
                    && record.request["scene"]["run"].as_str() == Some(self.run.as_str())
                    && record.request["scene"]["dry_run"] != true
            })
            .collect();
        let mut judgement = judge::judge_run(self.map, self.scene, Some(self.run.clone()), &run);
        let identity = records
            .iter()
            .find_map(|record| record.target.identity.as_deref())
            .unwrap_or_default();
        if let Err(refusal) = super::promote::identity_matches(self.scene, identity, &records) {
            judgement.passed = false;
            judgement.reason = Some(refusal.code);
        }
        Ok(judgement)
    }

    /// `--dry-run`: what each step up to the first act would work on, in
    /// one snapshot taken before anything is sent.
    fn dry_step(&self, number: u32, step: &Step, snapshot: &Value) -> Result<StepReport> {
        let report = StepReport::new(number, step.op_name());
        let resolve = |target: TargetSpec<'_>| -> Result<Resolution> {
            let selector = resolve::selector(self.map, target).map_err(Error::invalid_args)?;
            Ok(resolve::resolve(
                &crate::adapter::Node::from_ref_value(&snapshot["root"])?,
                &selector,
                snapshot["generation"].as_u64().unwrap_or_default(),
            ))
        };
        let with = |mut report: StepReport, resolution: Resolution| {
            if let Resolution::Found(r) = &resolution {
                report.value["ref"] = json!(r);
            }
            if let Resolution::Ambiguous(n) = &resolution {
                report.value["matches"] = json!(n);
            }
            report.result(resolution.status(), false, false)
        };
        Ok(match step {
            Step::Act(act) if act.point.is_some() => report.result("point", false, false),
            Step::Act(act) => with(report, resolve(act.target())?),
            Step::Expect(c) | Step::Wait(c) => with(report, resolve(condition_target(c))?),
            Step::Shot(shot) if shot.find.is_some() || shot.element.is_some() => with(
                report,
                resolve(TargetSpec {
                    find: shot.find.as_ref(),
                    element: shot.element.as_deref(),
                    within: None,
                    nth: None,
                })?,
            ),
            Step::Shot(_) | Step::Snapshot(_) => report.result("observed", false, false),
        })
    }

    async fn step(&self, number: u32, step: &Step) -> Result<StepReport> {
        let report = StepReport::new(number, step.op_name());
        match step {
            Step::Snapshot(s) => {
                let data = self.snapshot(number, s.max_nodes, s.depth).await;
                Ok(match data {
                    Ok(data) => {
                        let mut report = report.result("passed", true, false);
                        report.value["generation"] = data["generation"].clone();
                        report
                    }
                    Err(error) => failed(report, &error),
                })
            }
            Step::Expect(c) | Step::Wait(c) => {
                let default = if matches!(step, Step::Wait(_)) {
                    DEFAULT_WAIT_MS
                } else {
                    0
                };
                let expectation = condition_expectation(self.map, c)?;
                Ok(
                    match self
                        .wait(number, &expectation, c.within_ms.unwrap_or(default), None)
                        .await
                    {
                        Ok(data) => {
                            let met = data["met"] == true;
                            let mut report =
                                report.result(if met { "passed" } else { "failed" }, met, !met);
                            if !met {
                                report = report.reason("condition_not_met");
                            }
                            report.value["seq"] = data["seq"].clone();
                            report
                        }
                        Err(error) => failed(report, &error),
                    },
                )
            }
            Step::Shot(shot) => {
                let element_ref = if shot.find.is_some() || shot.element.is_some() {
                    let target = TargetSpec {
                        find: shot.find.as_ref(),
                        element: shot.element.as_deref(),
                        within: None,
                        nth: None,
                    };
                    match self.resolve(number, target).await? {
                        (Resolution::Found(r), _) => Some(r),
                        (other, _) => {
                            return Ok(unresolved(report, &other, "target"));
                        }
                    }
                } else {
                    None
                };
                let params = ShotParams {
                    allow_system_capture: false,
                    session: self.options.session.clone(),
                    element_ref,
                    scene: Some(self.mark(number, None)),
                };
                Ok(match self.call("shot", to_params(&params)).await {
                    Ok(data) => {
                        let mut report = report.result("passed", true, false);
                        report.value["path"] = data["path"].clone();
                        report
                    }
                    Err(error) => failed(report, &error),
                })
            }
            Step::Act(act) => self.act(number, act, report).await,
        }
    }

    async fn act(&self, number: u32, act: &ActStep, report: StepReport) -> Result<StepReport> {
        let expectation = act
            .expect
            .as_ref()
            .map(|c| condition_expectation(self.map, c))
            .transpose()?;
        let within_ms = act.expect.as_ref().and_then(|c| c.within_ms);
        let mut report = report;
        let (element_ref, at, to) = if let Some(point) = act.point {
            let shot = self
                .call(
                    "shot",
                    to_params(&ShotParams {
                        allow_system_capture: false,
                        session: self.options.session.clone(),
                        element_ref: None,
                        scene: Some(self.mark(number, None)),
                    }),
                )
                .await;
            let shot = match shot {
                Ok(shot) => shot,
                Err(error) => return Ok(failed(report, &error)),
            };
            let id = str_of(&shot["id"]).to_owned();
            let point_of = |p: crate::map::element::Point| -> Result<ShotPoint> {
                format!("{id}:{},{}", p.x, p.y).parse()
            };
            report.value["at"] = json!(format!("{id}:{},{}", point.x, point.y));
            (
                None,
                Some(point_of(point)?),
                act.to.map(point_of).transpose()?,
            )
        } else {
            match self.resolve(number, act.target()).await? {
                (Resolution::Found(r), _) => {
                    report.value["ref"] = json!(r);
                    report.value["target_unique"] = json!(true);
                    (Some(r), None, None)
                }
                (other, _) => return Ok(unresolved(report, &other, "target")),
            }
        };
        let params = ActParams {
            request_id: Some(format!("{}.{}.primary", self.run, number)),
            session: self.options.session.clone(),
            element_ref,
            at,
            to,
            op: act.action,
            value: act.value.clone(),
            allow_foreground: act.allow_foreground && self.options.allow_foreground,
            input: act.input.or(self.scene.scene.input),
            no_fallback: false,
            expect: expectation.clone(),
            within_ms,
            require_effect: false,
            scroll: act.delta.map(|d| ScrollBy::Delta { dx: d.dx, dy: d.dy }),
            scene: Some(self.mark(number, None)),
        };
        let data = match self.call("act", to_params(&params)).await {
            Ok(data) => data,
            Err(error) => {
                let mut report = failed(report, &error);
                if let Some(expected) = &expectation
                    && error.details["retry"] == "observe_only"
                    && error.details["action_dispatched"] != false
                {
                    report.value["reobservation"] = match self
                        .wait(
                            number,
                            expected,
                            act.settle_ms.unwrap_or(DEFAULT_SETTLE_MS),
                            error.details["seq"].as_u64(),
                        )
                        .await
                    {
                        Ok(observation) => json!({"action_sent": false, "condition": observation}),
                        Err(error) => json!({"action_sent": false, "error": error}),
                    };
                }
                return Ok(report);
            }
        };
        copy_act(&mut report.value, &data);
        let verification = &data["verification"];
        let effect = verification["effect"].as_str().unwrap_or("unknown");
        let Some(expectation) = expectation else {
            return Ok(report);
        };
        if data["expect"]["met"] == true {
            return Ok(report.result("passed", true, false));
        }
        let settle = act.settle_ms.unwrap_or(DEFAULT_SETTLE_MS);
        match self
            .wait(number, &expectation, settle, data["seq"].as_u64())
            .await
        {
            Ok(late) if late["met"] == true => {
                report.value["reobservation"] = json!({"action_sent": false, "condition": late});
                report.value["fallback"] = json!({"sent": false, "reason": "late_effect", "settle_ms": settle, "seq": late["seq"]});
                return Ok(report.result("passed", true, false));
            }
            Ok(late) => {
                report.value["reobservation"] = json!({"action_sent": false, "condition": late})
            }
            Err(error) => return Ok(failed(report, &error)),
        }
        let Some(fallback) = &act.fallback else {
            return Ok(report
                .result("failed", false, true)
                .reason("condition_not_met"));
        };
        if FallbackPolicy::decide(
            effect,
            false,
            false,
            act.is_idempotent(),
            self.options.allow_fallback,
        ) == FallbackDecision::Skip
        {
            report.value["fallback"] =
                json!({"sent": false, "reason": "effect_not_no_change", "effect": effect});
            return Ok(report
                .result("failed", false, true)
                .reason("condition_not_met"));
        }
        if FallbackPolicy::decide(
            effect,
            false,
            true,
            act.is_idempotent(),
            self.options.allow_fallback,
        ) == FallbackDecision::Unsafe
        {
            report.value["fallback"] = json!({"sent": false, "reason": "repeat_safety_unverified"});
            return Ok(report
                .result("failed", false, true)
                .reason("fallback_repeat_unsafe"));
        }
        let original = data["seq"].as_u64();
        let element_ref = match self.resolve(number, fallback.target()).await? {
            (Resolution::Found(r), _) => r,
            (other, _) => {
                report.value["fallback"] =
                    json!({"sent": false, "reason": format!("target_{}", other.status())});
                return Ok(report
                    .result("failed", false, true)
                    .reason("fallback_unresolved"));
            }
        };
        let params = ActParams {
            request_id: Some(format!("{}.{}.fallback", self.run, number)),
            session: self.options.session.clone(),
            element_ref: Some(element_ref.clone()),
            at: None,
            to: None,
            op: fallback.action,
            value: fallback.value.clone(),
            allow_foreground: fallback.allow_foreground && self.options.allow_foreground,
            input: act.input.or(self.scene.scene.input),
            no_fallback: false,
            expect: Some(expectation),
            within_ms,
            require_effect: false,
            scroll: None,
            scene: Some(self.mark(number, original)),
        };
        let data = match self.call("act", to_params(&params)).await {
            Ok(data) => data,
            Err(error) => {
                report.value["fallback"] = json!({"sent": true, "error": error});
                return Ok(report
                    .result("failed", false, true)
                    .reason("fallback_failed"));
            }
        };
        let mut sent = json!({"sent": true, "ref": element_ref, "fallback_of": original});
        copy_act(&mut sent, &data);
        report.value["fallback"] = sent;
        Ok(if data["expect"]["met"] == true {
            report.result("passed", true, false)
        } else {
            report
                .result("failed", false, true)
                .reason("condition_not_met")
        })
    }
}

fn condition_target(c: &Condition) -> TargetSpec<'_> {
    TargetSpec {
        find: c.find.as_ref(),
        element: c.element.as_deref(),
        within: None,
        nth: None,
    }
}

fn copy_act(into: &mut Value, data: &Value) {
    for key in [
        "seq",
        "foreground_switched",
        "input_class",
        "input_path",
        "fallback_reason",
        "verification",
        "expect",
        "detail",
    ] {
        if let Some(value) = data.get(key) {
            into[key] = value.clone();
        }
    }
}

fn failed(report: StepReport, error: &Error) -> StepReport {
    let mut report = report.result("failed", false, true).reason("error");
    report.value["error"] = json!(error);
    report
}

fn unresolved(report: StepReport, resolution: &Resolution, what: &str) -> StepReport {
    let mut report = report
        .result("failed", false, true)
        .reason(&format!("{what}_{}", resolution.status()));
    report.value["target_unique"] = json!(false);
    if let Resolution::Ambiguous(n) = resolution {
        report.value["matches"] = json!(n);
    }
    report
}
