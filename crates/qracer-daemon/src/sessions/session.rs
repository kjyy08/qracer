//! Sessions owned by the daemon and the operations on them. Every adapter
//! call is recorded as one step in the session's evidence bundle.

mod act;
mod batch;
#[cfg(test)]
#[path = "batch_tests.rs"]
mod batch_tests;
#[cfg(test)]
#[path = "fingerprint_tests.rs"]
mod fingerprint_tests;
mod observe;
mod prepare;
#[cfg(test)]
#[path = "privacy_tests.rs"]
mod privacy_tests;
mod protect;
pub(crate) use protect::ProtectParams;
mod recording;
pub(crate) use recording::RecordParams;
pub use recording::{inspect_recording_video, remux_recording_video};
mod resume;
mod shot;
mod tab;
#[cfg(test)]
#[path = "tab_tests.rs"]
mod tab_tests;
mod table;
mod warnings;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use qracer_core::adapter::{
    ActRequest, ActTarget, ActionOp, Adapter, AdapterInfo, Bounds, Capabilities, CleanupRequest,
    Effect, FingerprintRequest, FocusPolicy, InputClass, InputMode, Node, PrepareRequest,
    ResumeRequest, Scope, SessionContext, ShotPointTarget, ShotRequest, SnapshotRequest, Support,
    TargetProfile, Verdict, Verification, WindowPoint, WindowRequest, check_action, check_outcome,
    check_point, effect_of_tree, fingerprint_changes,
};
use qracer_core::condition::{ConditionResult, ExpectState, Expectation};
use qracer_core::config::WaitForApp;
use qracer_core::diff::{TreeDiff, diff};
use qracer_core::evidence::{
    BundleMeta, ConditionRecord, EvidenceBundle, StepRecord, StepResult, TargetRecord, now,
    png_size,
};
use qracer_core::protocol::{
    ActParams, ActReply, CleanupEntry, CleanupParams, CleanupReply, ConditionReply, MAX_WITHIN_MS,
    PrepareParams, PrepareReply, ResumeParams, ResumeReply, SessionStatus, SettleReport, ShotMeta,
    ShotParams, ShotReply, SnapshotParams, SnapshotReply, WaitForAppReport, WaitParams, WaitReply,
    Warning, WarningCode, adapter_protocol_supported,
};
use qracer_core::session::{ElementRef, Observation, SessionId, ShotPoint};
use qracer_core::{Error, ErrorCode, Result};
use serde_json::{Value, json};
use tokio::sync::Mutex as AsyncMutex;

#[cfg(test)]
use qracer_adapter_macos::diagnostics::warnings_of;

use crate::lifecycle::PreviousDaemon;
use crate::owned::OwnedLedger;
use crate::registry::AdapterRegistry;

const WINDOW_TOLERANCE: f64 = 1.0;
const POLL_INTERVALS_MS: [u64; 4] = [100, 200, 400, 400];
const EFFECT_WINDOW_MS: u64 = 1_000;
const FINGERPRINT_WINDOW_MS: u64 = 500;
const FINGERPRINT_POLL_MS: [u64; 3] = [100, 150, 250];
const APP_POLL_MS: u64 = 250;

struct Session {
    adapter: Arc<dyn Adapter>,
    info: AdapterInfo,
    capabilities: Capabilities,
    profile: Option<TargetProfile>,
    context: SessionContext,
    state: Value,
    observation: Observation,
    last_tree: Option<(u64, Node)>,
    latest_shot: Option<ShotInfo>,
    bundle: EvidenceBundle,
    pending_action: Option<PendingAction>,
    submitted_requests: HashMap<String, u64>,
    action_expectations: HashMap<u64, Option<Expectation>>,
    pending_diagnostics: Option<Vec<Value>>,
    recording: Option<recording::Recording>,
    recording_summary: Option<Value>,
    private_window: protect::PrivateWindow,
    /// Privacy reasons of the actions recorded so far, by sequence, so a
    /// later reobservation keeps them (see `wait --after`).
    action_privacy: HashMap<u64, qracer_core::privacy::StepPrivacy>,
    closed: bool,
    warnings: Vec<Warning>,
}

#[derive(Debug, Clone)]
struct ShotInfo {
    capture: Option<qracer_core::adapter::CaptureInfo>,
    number: u64,
    width: u32,
    height: u32,
    scale: Option<f64>,
    window: Option<Bounds>,
    window_id: Option<u32>,
    region: Option<Bounds>,
    sha256: String,
    annotated: bool,
}

impl ShotInfo {
    fn id(&self) -> String {
        format!("s{}", self.number)
    }

    fn to_window(&self, point: &ShotPoint) -> Result<ShotPointTarget> {
        let (Some(scale), Some(window)) = (self.scale, self.window) else {
            return Err(Error::new(
                ErrorCode::Unsupported,
                format!(
                    "screenshot {} has no scale or window frame, so its points cannot be used",
                    self.id()
                ),
            )
            .with_details(json!({"reason": "shot_without_geometry", "shot": self.id()})));
        };
        if point.x >= f64::from(self.width) || point.y >= f64::from(self.height) {
            return Err(Error::invalid_args(format!(
                "{point} is outside screenshot {} ({}x{} pixels)",
                self.id(),
                self.width,
                self.height
            )));
        }
        let origin = self.region.map_or((0.0, 0.0), |r| (r.x, r.y));
        Ok(ShotPointTarget {
            x: origin.0 + point.x / scale,
            y: origin.1 + point.y / scale,
            window,
            window_id: self.window_id,
        })
    }
}

/// Fields of a step that differ per call.
#[derive(Clone, Default)]
struct StepFields {
    generation: Option<u64>,
    producer: Option<Value>,
    input_class: Option<InputClass>,
    input_path: Option<InputMode>,
    fallback_reason: Option<String>,
    foreground_switched: Option<bool>,
    focus_change_observed: Option<bool>,
    condition: Option<ConditionRecord>,
    artifacts: Vec<String>,
    verification: Option<Value>,
    shot: Option<Value>,
    target_profile: Option<Value>,
    restored: Option<Value>,
    detail: Option<Value>,
    privacy: Option<qracer_core::privacy::StepPrivacy>,
}

struct PendingAction {
    seq: u64,
    request: Value,
    ts_start: String,
    started: Instant,
    timing: act::ActTiming,
    fields: StepFields,
}

/// Inserts `timing_ms` into an object `detail`, wrapping non-object values
/// so `steps.jsonl` always preserves the exact same `timing_ms` object as the
/// CLI reply.
pub(super) fn attach_detail_timing(detail: Option<Value>, timing_ms: &Value) -> Value {
    match detail {
        Some(Value::Object(mut map)) => {
            map.insert("timing_ms".into(), timing_ms.clone());
            Value::Object(map)
        }
        Some(Value::Null) | None => json!({"timing_ms": timing_ms}),
        Some(other) => json!({"adapter_detail": other, "timing_ms": timing_ms}),
    }
}

/// Inserts `timing_ms` into `error.details` (wrapping non-object details)
/// before a step is recorded, guaranteeing CLI error replies and `steps.jsonl`
/// contain identical `timing_ms`.
pub(super) fn attach_error_timing(mut error: Error, timing_ms: &Value) -> Error {
    if !error.details.is_object() {
        error.details = match error.details {
            Value::Null => json!({}),
            other => json!({"adapter_details": other}),
        };
    }
    error.details["timing_ms"] = timing_ms.clone();
    error
}

impl Session {
    fn apply_state(&mut self, state: Value) {
        self.state = state;
    }
    fn invalidate_shot(&mut self) {
        self.latest_shot = None;
    }
    fn save_shot(&mut self, shot: ShotInfo) {
        self.latest_shot = Some(shot);
    }
    fn close(&mut self) {
        self.closed = true;
        self.invalidate_shot();
    }
    /// A person used the app: the window may show something else now, so
    /// no point of an earlier screenshot is used.
    fn person_used_app(&mut self) {
        self.invalidate_shot();
    }
    fn record(
        &mut self,
        op: &str,
        request: Value,
        ts_start: String,
        result: &Result<impl Sized>,
        fields: StepFields,
    ) {
        let step = self.step(op, request, ts_start, result, fields);
        self.write(step);
    }

    fn step(
        &mut self,
        op: &str,
        request: Value,
        ts_start: String,
        result: &Result<impl Sized>,
        fields: StepFields,
    ) -> StepRecord {
        // Every step, whichever path records it.
        if let Err(error) = result
            && matches!(
                error.details["reason"].as_str(),
                Some("user_intervention" | "user_intervention_paused" | "resume_needs_snapshot")
            )
        {
            self.person_used_app();
        }
        let seq = self
            .pending_action
            .as_ref()
            .filter(|_| op == "act")
            .map(|pending| pending.seq)
            .unwrap_or_else(|| self.bundle.next_seq());
        let meta = self.bundle.meta().clone();
        StepRecord {
            seq,
            ts_start,
            ts_end: now(),
            session: meta.session,
            feature_id: meta.feature_id,
            scene_id: meta.scene_id,
            target: meta.target,
            op: op.to_owned(),
            request,
            producer: fields.producer,
            generation: fields.generation,
            result: match result {
                Ok(_) => StepResult::ok(),
                Err(error) => StepResult::failed(error.clone()),
            },
            input_class: fields.input_class,
            input_path: fields.input_path,
            fallback_reason: fields.fallback_reason,
            foreground_switched: fields.foreground_switched,
            focus_change_observed: fields.focus_change_observed,
            condition: fields.condition,
            artifacts: fields.artifacts,
            diagnostics: self.recorded_diagnostics(),
            verification: fields.verification,
            shot: fields.shot,
            target_profile: fields.target_profile,
            restored: fields.restored,
            detail: fields.detail,
            privacy: fields.privacy,
        }
    }

    /// Stores a step. The recording timeline and `steps.jsonl` both get the
    /// step as the privacy rules leave it.
    fn write(&mut self, step: StepRecord) {
        let step = self.bundle.prepare_step(step);
        if let Some(recording) = &self.recording {
            recording.step(&step);
        }
        let seq = step.seq;
        if step.op == "act"
            && let Some(privacy) = step.privacy.as_ref().filter(|p| !p.is_empty())
        {
            self.action_privacy.insert(seq, privacy.clone());
        }
        if let Err(error) = self.bundle.append_step(&step) {
            tracing::error!(%error, seq, "cannot append step");
            self.bundle
                .record_missing(format!("steps.jsonl#{seq}"), error.to_string());
        }
    }

    fn evidence_dir(&self) -> String {
        self.bundle.dir().display().to_string()
    }

    fn take_warnings(&mut self) -> Vec<Warning> {
        std::mem::take(&mut self.warnings)
    }

    /// Records an action whose request went away before its result was
    /// stored, and ends a storage hold a reobservation left the same way.
    fn finish_interrupted_action(&mut self) {
        self.bundle.unhold();
        let Some(pending) = &self.pending_action else {
            return;
        };
        let mut fields = pending.fields.clone();
        let request = pending.request.clone();
        let ts_start = pending.ts_start.clone();
        let timing_ms = pending.timing.to_value(
            pending.started.elapsed().as_millis() as u64,
            fields
                .detail
                .as_ref()
                .and_then(|d| d.get("adapter_timing_ms")),
        );
        let delivery = fields.detail.as_ref().map(|detail| &detail["delivery"]);
        let dispatched = match delivery.and_then(|delivery| delivery["status"].as_str()) {
            Some("adapter_returned") => json!(true),
            Some("not_dispatched") => json!(false),
            _ => Value::Null,
        };
        let phase = if dispatched == true {
            "post_action_observation"
        } else {
            "adapter_dispatch_interrupted"
        };
        let result: Result<()> = Err(Error::new(
            ErrorCode::Timeout,
            "action interrupted before its result was recorded",
        )
        .with_details(json!({
            "action_dispatched": dispatched,
            "phase": phase,
            "retry": "observe_only",
            "seq": pending.seq,
            "request_id": request["request_id"],
            "session": self.context.id,
            "timing_ms": timing_ms,
        })));
        fields.verification = None;
        let detail = fields.detail.get_or_insert_with(|| json!({}));
        detail["delivery"]["completed_at"] = json!(now());
        detail["delivery"]["completed_mono_ms"] = json!(qracer_core::adapter::monotonic_ms());
        detail["timing_ms"] = timing_ms;
        self.record("act", request, ts_start, &result, fields);
        self.pending_action = None;
    }

    async fn fingerprint(&self, generation: u64, element: Option<u32>) -> Result<Option<Value>> {
        match self
            .adapter
            .fingerprint(FingerprintRequest {
                session: self.context.clone(),
                state: self.state.clone(),
                generation,
                element,
            })
            .await
        {
            Err(error) if error.details["reason"] == "window_minimized" => Err(error),
            Err(_) => Ok(None),
            Ok(value) => Ok(value),
        }
    }

    async fn fingerprint_effect(
        &self,
        before: &Value,
        generation: u64,
        element: Option<u32>,
        window: Duration,
    ) -> Result<(Effect, Vec<String>, u64)> {
        let started = Instant::now();
        let mut seen = false;
        let mut attempt = 0usize;
        loop {
            if let Some(after) = self.fingerprint(generation, element).await?
                && let Some(changes) = fingerprint_changes(before, &after)
            {
                seen = true;
                if !changes.is_empty() {
                    let basis = changes.iter().map(|c| format!("fingerprint:{c}")).collect();
                    return Ok((Effect::Changed, basis, started.elapsed().as_millis() as u64));
                }
            }
            let pause = Duration::from_millis(
                FINGERPRINT_POLL_MS[attempt.min(FINGERPRINT_POLL_MS.len() - 1)],
            );
            attempt += 1;
            if started.elapsed() + pause > window {
                let waited = started.elapsed().as_millis() as u64;
                return Ok(if seen {
                    (Effect::NoChange, vec!["fingerprint".to_owned()], waited)
                } else {
                    (Effect::Unknown, Vec::new(), waited)
                });
            }
            tokio::time::sleep(pause).await;
        }
    }

    async fn observe(
        &mut self,
        max_nodes: Option<u32>,
        depth: Option<u32>,
        scope: Option<Scope>,
        store: bool,
    ) -> (u64, Result<Observed>) {
        let generation = self.observation.begin_snapshot();
        let result = async {
            support_check(&self.capabilities, "snapshot", "snapshot")?;
            let snapshot = self
                .adapter
                .snapshot(SnapshotRequest {
                    session: self.context.clone(),
                    state: self.state.clone(),
                    generation,
                    max_nodes,
                    depth,
                    scope,
                })
                .await?;
            if let Some(element) = snapshot.root.duplicate_element() {
                return Err(Error::adapter_failed(format!(
                    "snapshot contains element e{element} more than once"
                )));
            }
            if let Some(state) = snapshot.state {
                self.state = state;
            }
            self.observation.snapshot_succeeded();
            Ok((snapshot.root, snapshot.truncated))
        }
        .await;
        let diagnostics = self.collect_diagnostics();
        let (root, adapter_truncated) = match result {
            Ok(observed) => observed,
            Err(error) => {
                self.bundle.record_missing(
                    format!("snapshot of generation {generation}"),
                    error.to_string(),
                );
                return (generation, Err(error));
            }
        };
        let (root, limited) = root.limited(max_nodes, depth);
        let truncated = limited || adapter_truncated;
        let counts = root.region_counts();
        let empty_container = counts.content_nodes <= 1
            && matches!(root.role.as_str(), "window" | "application" | "group");
        let usable = !truncated
            && counts.content_nodes > 0
            && !empty_container
            && !diagnostics.as_ref().is_some_and(observation_uncertain);
        let tree_available = root
            .platform
            .as_ref()
            .is_none_or(|platform| platform["accessibility_tree"] != false);
        self.check_private_window(&root);
        let mut tree = root.to_ref_value(generation);
        qracer_core::privacy::redact_sensitive_value(&mut tree);
        let mut observed = Observed {
            generation,
            root,
            tree,
            truncated,
            usable,
            tree_available,
            artifact: None,
        };
        if store {
            self.store(&mut observed);
        }
        self.last_tree = Some((generation, observed.root.clone()));
        (generation, Ok(observed))
    }

    fn store(&mut self, observed: &mut Observed) {
        if observed.artifact.is_some() {
            return;
        }
        let counts = observed.root.region_counts();
        let stored = json!({
            "generation": observed.generation,
            "truncated": observed.truncated,
            "taken_at": now(),
            "content_nodes": counts.content_nodes,
            "menubar_nodes": counts.menubar_nodes,
            "root": observed.tree,
        });
        observed.artifact = match self.bundle.write_snapshot(&stored) {
            Ok(rel) => Some(rel),
            Err(error) => {
                self.bundle.record_missing(
                    format!("snapshot of generation {}", observed.generation),
                    error.to_string(),
                );
                None
            }
        };
    }

    async fn settle(
        &mut self,
        within: Duration,
        done: impl Fn(&Observed) -> bool,
    ) -> (u64, Result<Observed>, SettleReport) {
        let started = Instant::now();
        let mut attempts = 0u32;
        let mut observation_time = Duration::ZERO;
        loop {
            attempts += 1;
            let observation_started = Instant::now();
            let (generation, observed) = self.observe(None, None, None, false).await;
            observation_time += observation_started.elapsed();
            let finished = match &observed {
                Ok(observed) => observed.usable && done(observed),
                Err(_) => false,
            };
            let elapsed = started.elapsed();
            let pause = Duration::from_millis(
                POLL_INTERVALS_MS[(attempts as usize - 1).min(POLL_INTERVALS_MS.len() - 1)],
            );
            if finished || elapsed >= within {
                let settle = SettleReport {
                    attempts,
                    elapsed_ms: elapsed.as_millis() as u64,
                    within_ms: within.as_millis() as u64,
                    limit_scope: Some(qracer_core::protocol::SettleLimitScope::ReobservationWindow),
                    observation_ms: Some(observation_time.as_millis() as u64),
                    overrun_ms: Some(elapsed.saturating_sub(within).as_millis() as u64),
                };
                let observed = observed.map(|mut observed| {
                    self.store(&mut observed);
                    observed
                });
                return (generation, observed, settle);
            }
            tokio::time::sleep(pause.min(within.saturating_sub(elapsed))).await;
        }
    }

    fn previous_tree(&self) -> Option<Node> {
        self.last_tree
            .as_ref()
            .filter(|(generation, _)| *generation == self.observation.generation())
            .map(|(_, root)| root.clone())
    }
}

/// Result of one observation.
struct Observed {
    generation: u64,
    root: Node,
    tree: Value,
    truncated: bool,
    usable: bool,
    tree_available: bool,
    artifact: Option<String>,
}

impl Observed {
    fn condition_readable(&self, expectation: &Expectation) -> bool {
        self.usable
            && (self.tree_available && !expectation.needs_unknown_value(&self.root)
                || (expectation.count.is_none()
                    && expectation.state != ExpectState::Absent
                    && expectation.evaluate(&self.root).met))
    }
}

/// Refuses `snapshot` or `screenshot` (`key`) when the table says so; a
/// `permission_denied` refusal carries the adapter's details for that entry.
fn support_check(capabilities: &Capabilities, key: &str, what: &str) -> Result<()> {
    let support = match key {
        "snapshot" => capabilities.snapshot,
        _ => capabilities.screenshot,
    };
    match support {
        Support::Supported | Support::Partial => Ok(()),
        Support::Unsupported => {
            Err(capabilities.unsupported(key, format!("this adapter does not support {what}")))
        }
        Support::PermissionDenied => Err(capabilities.permission_denied(
            key,
            format!("{what} needs a permission the adapter does not have"),
        )),
    }
}

fn within(ms: Option<u64>) -> Result<Option<Duration>> {
    match ms {
        Some(ms) if ms > MAX_WITHIN_MS => Err(Error::invalid_args(format!(
            "--within {ms} is longer than the limit of {MAX_WITHIN_MS} ms"
        ))),
        other => Ok(other.map(Duration::from_millis)),
    }
}

fn diff_value(diff: &TreeDiff, old: u64, new: u64) -> Value {
    let entries = |list: &[qracer_core::diff::DiffEntry], generation: u64| -> Vec<Value> {
        list.iter()
            .map(|e| {
                let mut value = json!({
                    "ref": ElementRef::new(generation, e.element).to_string(),
                    "role": e.role,
                    "path": e.path,
                });
                if let Some(name) = &e.name {
                    value["name"] = json!(name);
                }
                if let Some(before) = &e.before {
                    value["before"] = before.clone();
                }
                if let Some(after) = &e.after {
                    value["after"] = after.clone();
                }
                value
            })
            .collect()
    };
    json!({
        "previous_generation": old,
        "added": entries(&diff.added, new),
        "removed": entries(&diff.removed, old),
        "changed": entries(&diff.changed, new),
    })
}

fn condition_reply(
    condition: &ConditionResult,
    generation: u64,
    settle: SettleReport,
    seq: u64,
) -> ConditionReply {
    ConditionReply {
        diagnostics: None,
        observed_at: Some(now()),
        met: Some(condition.met),
        matched: Some(
            condition
                .matched
                .iter()
                .map(|e| ElementRef::new(generation, *e).to_string())
                .collect(),
        ),
        generation,
        settle,
        error: None,
        seq: Some(seq),
    }
}

/// All sessions of this daemon.
pub struct SessionTable {
    registry: AdapterRegistry,
    version: Option<String>,
    default_evidence_root: PathBuf,
    open: Mutex<HashMap<SessionId, Arc<AsyncMutex<Session>>>>,
    closed: Mutex<HashMap<SessionId, CleanupEntry>>,
    /// Where processes started by prepare are recorded for crash recovery.
    owned: Option<std::sync::Arc<OwnedLedger>>,
    previous_daemon: Option<PreviousDaemon>,
}

fn changed(before: Option<&Node>, after: Option<&Node>) -> Option<bool> {
    match (before, after) {
        (Some(before), Some(after)) => Some(!diff(before, after).is_empty()),
        _ => None,
    }
}

fn shot_point(session: &Session, point: &ShotPoint) -> Result<ShotPointTarget> {
    let Some(shot) = &session.latest_shot else {
        return Err(Error::new(
            ErrorCode::StaleRef,
            format!("{point} cannot be used: no screenshot has been taken in this session"),
        )
        .with_details(json!({"reason": "shot_stale", "point": point, "latest_shot": null})));
    };
    if point.shot != shot.number {
        return Err(Error::new(
            ErrorCode::StaleRef,
            format!(
                "{point} is from screenshot {}, the latest is {}; take a new screenshot",
                point.shot_id(),
                shot.id()
            ),
        )
        .with_details(json!({
            "reason": "shot_stale",
            "point": point,
            "latest_shot": shot.id(),
        })));
    }
    shot.to_window(point)
}

async fn resolve_target(
    session: &mut Session,
    element_ref: Option<&str>,
    at: Option<&ShotPoint>,
    op: ActionOp,
    declared: &qracer_core::adapter::ActionCapability,
) -> Result<ActTarget> {
    match (element_ref, at) {
        (Some(_), Some(_)) => Err(Error::invalid_args("give either --ref or --at, not both")),
        (None, None) => Err(Error::invalid_args(
            "act needs a target: --ref @<generation>:e<n> or --at s<shot>:<x>,<y>",
        )),
        (Some(text), None) => {
            let element_ref: ElementRef = text.parse()?;
            let element = session.observation.resolve(&element_ref)?;
            Ok(ActTarget::Element { element })
        }
        (None, Some(point)) => {
            check_point(declared, op, session.info.protocol)?;
            let target = shot_point(session, point)?;
            if target.window_id.is_some() && session.adapter.routes_shot_points_by_window_id() {
                return Ok(ActTarget::Point { point: target });
            }
            let current = session
                .adapter
                .window(WindowRequest {
                    session: session.context.clone(),
                    state: session.state.clone(),
                })
                .await?;
            if let Some(current) = current
                && current.moved_from(&target.window, WINDOW_TOLERANCE)
            {
                return Err(Error::new(
                    ErrorCode::StaleRef,
                    format!(
                        "the window moved or changed size since screenshot {}; take a new screenshot",
                        point.shot_id()
                    ),
                )
                .with_details(json!({
                    "reason": "window_moved",
                    "shot": point.shot_id(),
                    "shot_window": target.window,
                    "current_window": current,
                })));
            }
            Ok(ActTarget::Point { point: target })
        }
    }
}

impl Session {
    async fn expect(
        &mut self,
        expectation: &Expectation,
        within: Duration,
        op: &str,
    ) -> (ConditionReply, Option<Node>, StepRecord) {
        let ts_start = now();
        if let Some(recording) = &self.recording {
            recording.event(json!({"kind":"wait_begin", "op":op, "within_ms":within.as_millis()}));
        }
        let (generation, observed, settle) = self
            .settle(within, |observed| {
                observed.condition_readable(expectation) && expectation.evaluate(&observed.root).met
            })
            .await;
        let mut fields = StepFields {
            generation: Some(generation),
            ..StepFields::default()
        };
        let mut last = None;
        let mut uncertain = false;
        let evaluated = observed.map(|observed| {
            uncertain = !observed.condition_readable(expectation);
            fields.artifacts.extend(observed.artifact);
            let condition = expectation.evaluate(&observed.root);
            last = Some(observed.root);
            condition
        });
        if let Ok(condition) = &evaluated {
            fields.condition = Some(ConditionRecord {
                expectation: json!(expectation),
                met: condition.met,
                generation: Some(generation),
            });
        }
        let mut step = self.step(
            op,
            json!({"expect": expectation, "settle": settle}),
            ts_start,
            &evaluated,
            fields,
        );
        match evaluated {
            Ok(condition) => {
                let diagnostics = last.as_ref().map(|root| expectation.diagnose(root));
                let mut reply = condition_reply(&condition, generation, settle, step.seq);
                reply.diagnostics = diagnostics;
                if uncertain {
                    reply.met = None;
                    if let Some(diagnostics) = &mut reply.diagnostics {
                        diagnostics.reason = "observation_uncertain".to_owned();
                    }
                    reply.error = Some(
                        Error::adapter_failed("condition observation is uncertain").with_details(
                            json!({"reason": "observation_uncertain", "retry": "observe_only", "condition_status": "unverified", "met": null, "settle": settle, "generation": generation}),
                        ),
                    );
                    step.condition = None;
                    step.result = StepResult::failed(reply.error.clone().unwrap());
                }
                step.detail = Some(
                    json!({"condition_diagnostics": reply.diagnostics, "observed_at": reply.observed_at}),
                );
                (reply, last, step)
            }
            Err(error) => (
                ConditionReply {
                    diagnostics: None,
                    observed_at: None,
                    met: None,
                    matched: None,
                    generation,
                    settle,
                    error: Some(error),
                    seq: Some(step.seq),
                },
                None,
                step,
            ),
        }
    }

    async fn effect(
        &mut self,
        before: Option<&Node>,
        within: Duration,
    ) -> (Option<Node>, StepRecord) {
        let ts_start = now();
        let (generation, observed, settle) = self
            .settle(within, |observed| {
                observed.tree_available
                    && before.is_none_or(|before| !diff(before, &observed.root).is_empty())
            })
            .await;
        let mut fields = StepFields {
            generation: Some(generation),
            ..StepFields::default()
        };
        let mut last = None;
        let result = observed.and_then(|observed| {
            fields.artifacts.extend(observed.artifact.clone());
            if !observed.usable || !observed.tree_available {
                return Err(Error::adapter_failed("effect observation is uncertain").with_details(json!({"reason": "observation_uncertain", "retry": "observe_only", "settle": settle, "generation": generation})));
            }
            last = Some(observed.root);
            Ok(())
        });
        let changed = changed(before, last.as_ref());
        fields.verification = Some(json!({"tree_changed": changed}));
        let step = self.step(
            "effect",
            json!({"settle": settle}),
            ts_start,
            &result,
            fields,
        );
        (last, step)
    }
}

fn observation_uncertain(diagnostics: &Value) -> bool {
    diagnostics["notes"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|note| {
            note["stale"] == true
                || note.get("tree_collapsed").is_some()
                || note.get("empty_tree").is_some()
        })
}

fn with_extra_fields(mut verification: Value, recorded: Option<Value>) -> Value {
    if let (Value::Object(target), Some(Value::Object(extra))) = (&mut verification, recorded) {
        for (key, value) in extra {
            target.entry(key).or_insert(value);
        }
    }
    verification
}

fn absolute(bundle: &EvidenceBundle, rels: &[String]) -> Vec<String> {
    rels.iter()
        .map(|rel| Path::new(bundle.dir()).join(rel).display().to_string())
        .collect()
}

fn ensure_open(session: &Session, id: &SessionId) -> Result<()> {
    if session.closed {
        Err(not_found(id))
    } else {
        Ok(())
    }
}

fn not_found(id: &SessionId) -> Error {
    Error::new(
        ErrorCode::SessionNotFound,
        format!("no open session {id}; it may have been cleaned up or the daemon restarted"),
    )
}

/// `not_found` for a session this daemon never had, naming the daemon before
/// it when that one ended without recording a stop.
fn not_found_after(id: &SessionId, previous: Option<&PreviousDaemon>) -> Error {
    match previous {
        Some(previous) => not_found(id).with_details(json!({"previous_daemon": previous})),
        None => not_found(id),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use qracer_core::protocol::AdapterSpec;

    use super::*;

    fn json_of<T: serde::Serialize>(data: T) -> Value {
        serde_json::to_value(data).unwrap()
    }

    fn table(evidence: &Path) -> SessionTable {
        let mut registry = AdapterRegistry::new();
        for (kind, adapter) in qracer_core::test_adapters() {
            registry.register_shared(kind, adapter);
        }
        SessionTable::new(registry, evidence.to_path_buf())
    }

    async fn prepare(table: &SessionTable) -> (SessionId, PathBuf) {
        let data = table
            .prepare(PrepareParams {
                checks: None,
                feature_map: None,
                adapter: AdapterSpec {
                    name: "fake".into(),
                    kind: "fake".into(),
                    config: json!({}),
                },
                target: json!("demo"),
                feature_id: None,
                scene_id: None,
                evidence_dir: None,
                wait_for_app_ms: None,
                defaults: None,
                link_session: None,
                sandbox: None,
                sandbox_up: None,
            })
            .await
            .map(json_of)
            .unwrap();
        (
            serde_json::from_value(data["session"].clone()).unwrap(),
            PathBuf::from(data["evidence_dir"].as_str().unwrap()),
        )
    }

    #[tokio::test]
    async fn failed_finalize_still_closes_the_session_and_cleanup_all_goes_on() {
        let temp = tempfile::tempdir().unwrap();
        let table = table(temp.path());
        let (broken, broken_dir) = prepare(&table).await;
        let (fine, _) = prepare(&table).await;
        // The bundle directory can no longer be written: finalize fails.
        std::fs::set_permissions(&broken_dir, std::fs::Permissions::from_mode(0o500)).unwrap();

        let result = table
            .cleanup(CleanupParams {
                session: None,
                all: true,
            })
            .await
            .map(json_of)
            .unwrap();
        std::fs::set_permissions(&broken_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

        let sessions = result["sessions"].as_array().unwrap();
        assert_eq!(sessions.len(), 2, "{result:#}");
        let entry = |id: &SessionId| {
            sessions
                .iter()
                .find(|s| s["session"] == json!(id))
                .unwrap()
                .clone()
        };
        let broken_entry = entry(&broken);
        assert_eq!(broken_entry["evidence_error"]["code"], "adapter_failed");
        assert!(broken_entry["summary"].is_null());
        let fine_entry = entry(&fine);
        assert!(fine_entry.get("evidence_error").is_none(), "{fine_entry:#}");
        assert_eq!(fine_entry["summary"]["returned"], "all");
        assert_eq!(table.len(), 0, "both sessions are closed");

        // A second cleanup reports the stored result instead of calling the adapter again.
        let again = table
            .cleanup(CleanupParams {
                session: Some(broken.clone()),
                all: false,
            })
            .await
            .map(json_of)
            .unwrap();
        assert_eq!(again["sessions"][0]["already_closed"], true);
        assert_eq!(
            again["sessions"][0]["evidence_error"]["code"],
            "adapter_failed"
        );
    }
}

#[cfg(test)]
mod permission_tests {
    use std::sync::Arc;

    use async_trait::async_trait;
    use qracer_core::adapter::{
        ActOutcome, ActRequest, Adapter, AdapterInfo, CleanupOutcome, CleanupRequest,
        PermissionDetail, PrepareOutcome, PrepareRequest, Shot, ShotRequest, Snapshot,
        SnapshotRequest,
    };
    use qracer_core::fake_adapter::FakeAdapter;
    use qracer_core::protocol::AdapterSpec;

    use super::*;

    fn json_of<T: serde::Serialize>(data: T) -> Value {
        serde_json::to_value(data).unwrap()
    }

    /// The fake adapter paused by a person's input: resuming is refused
    /// until a snapshot came after it.
    #[derive(Default)]
    pub(super) struct Pausing {
        observed: std::sync::atomic::AtomicBool,
        resumed: std::sync::atomic::AtomicBool,
    }

    #[async_trait]
    impl Adapter for Pausing {
        fn describe(&self) -> AdapterInfo {
            FakeAdapter.describe()
        }
        async fn prepare(&self, req: PrepareRequest) -> Result<PrepareOutcome> {
            FakeAdapter.prepare(req).await
        }
        async fn snapshot(&self, req: SnapshotRequest) -> Result<Snapshot> {
            self.observed
                .store(true, std::sync::atomic::Ordering::SeqCst);
            FakeAdapter.snapshot(req).await
        }
        async fn act(&self, req: ActRequest) -> Result<ActOutcome> {
            if !self.resumed.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(Error::adapter_failed("paused").with_details(
                    json!({"reason": "user_intervention_paused", "action_dispatched": false}),
                ));
            }
            FakeAdapter.act(req).await
        }
        async fn screenshot(&self, req: ShotRequest) -> Result<Shot> {
            FakeAdapter.screenshot(req).await
        }
        async fn cleanup(&self, req: CleanupRequest) -> Result<CleanupOutcome> {
            FakeAdapter.cleanup(req).await
        }
        async fn resume(&self, _req: ResumeRequest) -> Result<Option<Value>> {
            if self.observed.load(std::sync::atomic::Ordering::SeqCst) {
                self.resumed
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(Some(
                    json!({"resumed": true, "paused": false, "observed_generation": 1}),
                ))
            } else {
                Err(
                    Error::new(ErrorCode::StaleRef, "take a snapshot, then resume")
                        .with_details(json!({"reason": "resume_needs_snapshot"})),
                )
            }
        }
    }

    /// The fake adapter without the permission for screenshots, declared
    /// with details as the macOS adapter does.
    struct NoScreenRecording;

    #[async_trait]
    impl Adapter for NoScreenRecording {
        fn describe(&self) -> AdapterInfo {
            let mut info = FakeAdapter.describe();
            info.capabilities.screenshot = Support::PermissionDenied;
            info.capabilities.permission_details.insert(
                "screenshot".into(),
                PermissionDetail {
                    message: "turn on Screen Recording for the terminal".into(),
                    details: json!({
                        "permission": "screen_recording",
                        "executable": "/opt/qracer",
                        "settings": "Privacy & Security > Screen Recording",
                    }),
                },
            );
            info
        }
        async fn prepare(&self, req: PrepareRequest) -> Result<PrepareOutcome> {
            FakeAdapter.prepare(req).await
        }
        async fn snapshot(&self, req: SnapshotRequest) -> Result<Snapshot> {
            FakeAdapter.snapshot(req).await
        }
        async fn act(&self, req: ActRequest) -> Result<ActOutcome> {
            FakeAdapter.act(req).await
        }
        async fn screenshot(&self, _req: ShotRequest) -> Result<Shot> {
            panic!("the core must refuse before calling the adapter");
        }
        async fn cleanup(&self, req: CleanupRequest) -> Result<CleanupOutcome> {
            FakeAdapter.cleanup(req).await
        }
    }

    struct LateApp {
        misses: std::sync::atomic::AtomicU32,
        notes: Mutex<Option<Value>>,
    }

    #[async_trait]
    impl Adapter for LateApp {
        fn describe(&self) -> AdapterInfo {
            FakeAdapter.describe()
        }
        async fn prepare(&self, req: PrepareRequest) -> Result<PrepareOutcome> {
            use std::sync::atomic::Ordering;
            if self.misses.load(Ordering::SeqCst) > 0 {
                self.misses.fetch_sub(1, Ordering::SeqCst);
                return Err(Error::adapter_failed("no running app has bundle id")
                    .with_details(json!({"reason": "app_not_running"})));
            }
            FakeAdapter.prepare(req).await
        }
        async fn snapshot(&self, req: SnapshotRequest) -> Result<Snapshot> {
            *self.notes.lock().unwrap() = Some(json!({"notes": [
                {"tree_collapsed": "node_count_dropped", "nodes": 36, "baseline": 141},
                {"window_occluded": "flutter_frames_may_pause", "stale": true},
            ]}));
            FakeAdapter.snapshot(req).await
        }
        async fn act(&self, req: ActRequest) -> Result<ActOutcome> {
            FakeAdapter.act(req).await
        }
        async fn screenshot(&self, req: ShotRequest) -> Result<Shot> {
            FakeAdapter.screenshot(req).await
        }
        async fn cleanup(&self, req: CleanupRequest) -> Result<CleanupOutcome> {
            FakeAdapter.cleanup(req).await
        }
        fn take_diagnostics(&self) -> Option<Value> {
            self.notes.lock().unwrap().take()
        }
        fn diagnose(
            &self,
            value: &Value,
            session: &SessionId,
        ) -> Vec<qracer_core::adapter::Diagnostic> {
            warnings_of(value, session)
                .into_iter()
                .map(qracer_core::adapter::Diagnostic::Warning)
                .collect()
        }
    }

    fn table(evidence: &Path) -> SessionTable {
        let mut registry = AdapterRegistry::new();
        registry.register_shared("fake", Arc::new(FakeAdapter));
        registry.register_shared("no-shots", Arc::new(NoScreenRecording));
        registry.register_shared(
            "late",
            Arc::new(LateApp {
                misses: std::sync::atomic::AtomicU32::new(2),
                notes: Mutex::new(None),
            }),
        );
        SessionTable::new(registry, evidence.to_path_buf())
    }

    #[tokio::test]
    async fn wait_for_app_retries_until_the_app_runs() {
        let temp = tempfile::tempdir().unwrap();
        let table = table(temp.path());
        let mut params = prepare_params("late", json!("demo"));
        params.wait_for_app_ms = Some(MAX_WITHIN_MS + 1);
        let too_long = table.prepare(params.clone()).await.unwrap_err();
        assert_eq!(too_long.code, ErrorCode::InvalidArgs);
        params.wait_for_app_ms = None;
        let early = table.prepare(params.clone()).await.unwrap_err();
        assert_eq!(early.details["reason"], "app_not_running");
        assert!(early.details.get("wait_for_app").is_none());
        params.wait_for_app_ms = Some(3_000);
        let data = table.prepare(params).await.map(json_of).unwrap();
        assert_eq!(data["wait_for_app"]["attempts"], 2, "{data:#}");
        assert_eq!(data["wait_for_app"]["window_ready"], true);
        let session: SessionId = serde_json::from_value(data["session"].clone()).unwrap();
        let snapshot = table
            .snapshot(SnapshotParams {
                session: session.clone(),
                max_nodes: None,
                depth: None,
                diff: false,
                scope: None,
                scene: None,
            })
            .await
            .map(json_of)
            .unwrap();
        let warnings = snapshot["warnings"]
            .as_array()
            .expect("warnings at the top");
        assert_eq!(warnings[0]["code"], "tree_collapsed");
        assert_eq!(warnings[0]["reason"], "node_count_dropped");
        assert_eq!(warnings[0]["details"]["baseline"], 141);
        assert_eq!(warnings[1]["code"], "observation_stale");
        assert_eq!(
            warnings[1]["hint"],
            "see details.unproven; give the app's capture_endpoint rather than uncovering the window"
        );
        let shot = table
            .shot(ShotParams {
                allow_system_capture: false,
                session,
                element_ref: None,
                scene: None,
            })
            .await
            .map(json_of)
            .unwrap();
        assert!(shot.get("warnings").is_none(), "{shot:#}");
    }

    #[test]
    fn notes_without_trouble_raise_no_warning() {
        let session = SessionId::parse("S1").unwrap();
        let quiet =
            json!({"notes": [{"window_occluded": "flutter_frames_may_pause", "stale": false}]});
        assert!(warnings_of(&quiet, &session).is_empty());
        let covered = json!({"notes": [{"stale": true}]});
        let warnings = json_of(warnings_of(&covered, &session));
        assert_eq!(warnings[0]["code"], "observation_stale");
        assert!(
            !warnings[0]["hint"]
                .as_str()
                .unwrap()
                .contains("qracer wake")
        );
        let shrunk = json!({"notes": [{"tree_shrunk": "node_count_halved", "nodes": 93, "baseline": 203, "window_size_changed": false}]});
        let warnings = json_of(warnings_of(&shrunk, &session));
        assert_eq!(warnings.as_array().unwrap().len(), 1);
        assert_eq!(warnings[0]["code"], "tree_shrunk");
        assert_eq!(warnings[0]["details"]["baseline"], 203);
        assert_eq!(warnings[0]["window_size_changed"], false);
        let unobserved =
            json!({"notes": [{"tree_shrunk": "node_count_halved", "nodes": 93, "baseline": 203}]});
        assert_eq!(
            json_of(warnings_of(&unobserved, &session))[0]["window_size_changed"],
            Value::Null
        );
    }

    fn prepare_params(kind: &str, target: Value) -> PrepareParams {
        PrepareParams {
            checks: None,
            feature_map: None,
            adapter: AdapterSpec {
                name: kind.into(),
                kind: kind.into(),
                config: json!({}),
            },
            target,
            feature_id: None,
            scene_id: None,
            evidence_dir: None,
            wait_for_app_ms: None,
            defaults: None,
            link_session: None,
            sandbox: None,
            sandbox_up: None,
        }
    }

    #[tokio::test]
    async fn a_permission_refusal_by_the_core_carries_the_adapters_details() {
        let temp = tempfile::tempdir().unwrap();
        let table = table(temp.path());
        let data = table
            .prepare(prepare_params("no-shots", json!("demo")))
            .await
            .map(json_of)
            .unwrap();
        let session: SessionId = serde_json::from_value(data["session"].clone()).unwrap();
        let error = table
            .shot(ShotParams {
                allow_system_capture: false,
                session: session.clone(),
                element_ref: None,
                scene: None,
            })
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::PermissionDenied);
        assert_eq!(error.message, "turn on Screen Recording for the terminal");
        assert_eq!(error.details["permission"], "screen_recording");
        assert_eq!(error.details["executable"], "/opt/qracer");
        assert_eq!(
            error.details["settings"],
            "Privacy & Security > Screen Recording"
        );

        // An action refused by the table: the fake adapter's select.
        table
            .snapshot(SnapshotParams {
                session: session.clone(),
                max_nodes: None,
                depth: None,
                diff: false,
                scope: None,
                scene: None,
            })
            .await
            .map(json_of)
            .unwrap();
        let error = table
            .act(ActParams {
                element_ref: Some(format!("@1:e{}", qracer_core::fake_adapter::BUTTON_NEW)),
                op: qracer_core::adapter::ActionOp::Select,
                value: Some("x".into()),
                ..act_params(session)
            })
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::PermissionDenied);
        assert_eq!(error.details["permission"], "imaginary", "{error:?}");
        assert_eq!(error.details["settings"], "Fake Settings > Imaginary");
    }

    #[tokio::test]
    async fn a_failed_prepare_keeps_the_adapters_details_at_the_top() {
        let temp = tempfile::tempdir().unwrap();
        let table = table(temp.path());
        let error = table
            .prepare(prepare_params("fake", json!({"fail_prepare": true})))
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::AdapterFailed);
        assert_eq!(
            error.details["reason"], "fake_refused",
            "{:?}",
            error.details
        );
        assert!(error.details.get("adapter_details").is_none());
        assert!(error.details["session"].is_string());
        assert!(error.details["evidence_dir"].is_string());
        assert_eq!(error.details["summary"]["returned"], "none");
    }
}

#[cfg(test)]
fn act_params(session: SessionId) -> ActParams {
    ActParams {
        request_id: None,
        session,
        element_ref: None,
        at: None,
        to: None,
        op: ActionOp::Press,
        value: None,
        allow_foreground: false,
        input: None,
        no_fallback: false,
        expect: None,
        within_ms: None,
        require_effect: false,
        scroll: None,
        scene: None,
    }
}

#[cfg(test)]
mod v2_tests {
    use std::sync::Arc;

    use qracer_core::adapter::ScrollBy;
    use qracer_core::fake_adapter::{BUTTON_NEW, FakeAdapter, TEXTBOX_TITLE};
    use qracer_core::protocol::AdapterSpec;

    use super::*;

    fn json_of<T: serde::Serialize>(data: T) -> Value {
        serde_json::to_value(data).unwrap()
    }

    struct Fixture {
        _temp: tempfile::TempDir,
        table: SessionTable,
        session: SessionId,
    }

    async fn fixture() -> Fixture {
        fixture_with(json!("demo")).await
    }

    async fn fixture_with(target: Value) -> Fixture {
        fixture_with_adapter(target, Arc::new(FakeAdapter)).await
    }

    async fn fixture_with_adapter(target: Value, adapter: Arc<dyn Adapter>) -> Fixture {
        fixture_with_checks(target, adapter, None).await
    }

    async fn fixture_with_checks(
        target: Value,
        adapter: Arc<dyn Adapter>,
        checks: Option<qracer_core::protocol::PrepareChecks>,
    ) -> Fixture {
        let temp = tempfile::tempdir().unwrap();
        let mut registry = AdapterRegistry::new();
        registry.register_shared("fake", adapter);
        let table = SessionTable::new(registry, temp.path().to_path_buf());
        let data = table
            .prepare(PrepareParams {
                checks,
                feature_map: None,
                adapter: AdapterSpec {
                    name: "fake".into(),
                    kind: "fake".into(),
                    config: json!({}),
                },
                target,
                feature_id: None,
                scene_id: None,
                evidence_dir: None,
                wait_for_app_ms: None,
                defaults: None,
                link_session: None,
                sandbox: None,
                sandbox_up: None,
            })
            .await
            .map(json_of)
            .unwrap();
        assert_eq!(data["target_profile"]["toolkit"], "fake");
        let session = serde_json::from_value(data["session"].clone()).unwrap();
        Fixture {
            _temp: temp,
            table,
            session,
        }
    }

    impl Fixture {
        async fn snapshot(&self, diff: bool, scope: Option<Scope>) -> Value {
            self.table
                .snapshot(SnapshotParams {
                    session: self.session.clone(),
                    max_nodes: None,
                    depth: None,
                    diff,
                    scope,
                    scene: None,
                })
                .await
                .map(json_of)
                .unwrap()
        }

        async fn shot(&self) -> Value {
            self.table
                .shot(ShotParams {
                    allow_system_capture: false,
                    session: self.session.clone(),
                    element_ref: None,
                    scene: None,
                })
                .await
                .map(json_of)
                .unwrap()
        }

        async fn act(&self, params: ActParams) -> Result<Value> {
            self.table.act(params).await.map(json_of)
        }

        fn params(&self) -> ActParams {
            act_params(self.session.clone())
        }
    }

    struct InterruptedAdapter {
        actions: std::sync::atomic::AtomicUsize,
        state: Mutex<Option<Value>>,
        lose_response: bool,
        stale: bool,
        reject_before_dispatch: std::sync::atomic::AtomicBool,
        block_response: bool,
    }

    struct ObservationAdapter {
        mode: &'static str,
        uncertain_reads: usize,
        read_delay_ms: u64,
        reads: std::sync::atomic::AtomicUsize,
        diagnostics: Mutex<Vec<Value>>,
    }

    impl ObservationAdapter {
        fn new(mode: &'static str, uncertain_reads: usize) -> Self {
            Self {
                mode,
                uncertain_reads,
                read_delay_ms: 0,
                reads: Default::default(),
                diagnostics: Mutex::new(vec![]),
            }
        }
    }

    #[async_trait::async_trait]
    impl Adapter for ObservationAdapter {
        fn describe(&self) -> AdapterInfo {
            FakeAdapter.describe()
        }
        async fn prepare(
            &self,
            req: PrepareRequest,
        ) -> Result<qracer_core::adapter::PrepareOutcome> {
            self.diagnostics
                .lock()
                .unwrap()
                .push(json!({"prepare_marker": "synthetic"}));
            FakeAdapter.prepare(req).await
        }
        async fn snapshot(&self, req: SnapshotRequest) -> Result<qracer_core::adapter::Snapshot> {
            let read = self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.read_delay_ms > 0 {
                tokio::time::sleep(Duration::from_millis(self.read_delay_ms)).await;
            }
            let mut snapshot = FakeAdapter.snapshot(req).await?;
            if self.mode == "pixels_only" {
                snapshot.root = Node {
                    element: 1,
                    role: "desktop".into(),
                    name: Some("Known desktop".into()),
                    platform: Some(json!({"accessibility_tree": false})),
                    ..Node::default()
                };
            }
            let mut note = json!({"snapshot_marker": "synthetic", "read": read});
            if read < self.uncertain_reads {
                match self.mode {
                    "empty" => {
                        snapshot.root = Node {
                            element: 1,
                            role: "window".into(),
                            ..Node::default()
                        }
                    }
                    "truncated" => snapshot.truncated = true,
                    "stale" => note["stale"] = json!(true),
                    "collapsed" => note["tree_collapsed"] = json!("synthetic"),
                    "unknown_value" => {
                        snapshot.root.platform = Some(json!({"value_reliable": false}));
                    }
                    "missing_field" => {
                        snapshot.root = Node {
                            element: 1,
                            role: "window".into(),
                            children: vec![Node {
                                element: 2,
                                role: "group".into(),
                                platform: Some(json!({"text_fields_missing": 1})),
                                children: vec![Node {
                                    element: 3,
                                    role: "checkbox".into(),
                                    ..Node::default()
                                }],
                                ..Node::default()
                            }],
                            ..Node::default()
                        };
                        note["text_values_unverified"] = json!(1);
                    }
                    _ => unreachable!(),
                }
            }
            self.diagnostics.lock().unwrap().push(note);
            Ok(snapshot)
        }
        async fn act(&self, req: ActRequest) -> Result<qracer_core::adapter::ActOutcome> {
            FakeAdapter.act(req).await
        }
        async fn screenshot(&self, req: ShotRequest) -> Result<qracer_core::adapter::Shot> {
            FakeAdapter.screenshot(req).await
        }
        async fn cleanup(
            &self,
            req: CleanupRequest,
        ) -> Result<qracer_core::adapter::CleanupOutcome> {
            FakeAdapter.cleanup(req).await
        }
        fn take_diagnostics(&self) -> Option<Value> {
            let notes = std::mem::take(&mut *self.diagnostics.lock().unwrap());
            (!notes.is_empty()).then(|| json!({"notes": notes}))
        }
    }

    #[tokio::test]
    async fn absent_wait_retries_uncertain_reads_before_accepting_a_fresh_result() {
        let mut failures = vec![];
        for mode in ["empty", "truncated", "stale", "collapsed"] {
            let adapter = Arc::new(ObservationAdapter::new(mode, 1));
            let f = fixture_with_adapter(json!("demo"), adapter.clone()).await;
            let waited = f
                .table
                .wait(WaitParams {
                    after: None,
                    session: f.session.clone(),
                    expect: Expectation::from_pairs(&["name=phantom", "state=absent"]).unwrap(),
                    within_ms: 300,
                    scene: None,
                })
                .await;
            if !waited
                .as_ref()
                .is_ok_and(|reply| reply.condition.is_met() && reply.condition.settle.attempts >= 2)
                || adapter.reads.load(std::sync::atomic::Ordering::SeqCst) < 2
            {
                failures.push(format!("{mode}: {waited:?}"));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[tokio::test]
    async fn absent_wait_exhausts_its_window_when_observation_stays_uncertain() {
        let mut failures = vec![];
        for mode in ["empty", "truncated", "stale", "collapsed"] {
            let adapter = Arc::new(ObservationAdapter::new(mode, usize::MAX));
            let f = fixture_with_adapter(json!("demo"), adapter.clone()).await;
            let result = f
                .table
                .wait(WaitParams {
                    after: None,
                    session: f.session.clone(),
                    expect: Expectation::from_pairs(&["name=phantom", "state=absent"]).unwrap(),
                    within_ms: 300,
                    scene: None,
                })
                .await;
            if !result.as_ref().is_err_and(|error| {
                error.details["reason"] == "observation_uncertain"
                    && error.details["condition_status"] == "unverified"
                    && error.details["settle"]["elapsed_ms"]
                        .as_u64()
                        .is_some_and(|ms| ms >= 300)
            }) || adapter.reads.load(std::sync::atomic::Ordering::SeqCst) < 2
            {
                failures.push(format!("{mode}: {result:?}"));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    /// Harm if it fails: a text that the screen still shows counts as gone
    /// because the adapter could not tell the field's value.
    #[tokio::test]
    async fn a_wait_on_a_value_the_adapter_could_not_tell_stays_unverified() {
        let adapter = Arc::new(ObservationAdapter::new("unknown_value", usize::MAX));
        let f = fixture_with_adapter(json!("demo"), adapter).await;
        let wait = |pair: &'static str| {
            f.table.wait(WaitParams {
                after: None,
                session: f.session.clone(),
                expect: Expectation::from_pairs(&[pair, "state=absent"]).unwrap(),
                within_ms: 300,
                scene: None,
            })
        };
        let unknown = wait("value=phantom").await.unwrap_err();
        assert_eq!(unknown.details["reason"], "observation_uncertain");
        assert_eq!(unknown.details["condition_status"], "unverified");
        assert!(wait("name=phantom").await.unwrap().condition.is_met());
    }

    /// Harm if it fails: a text field that the app still shows counts as gone
    /// because the accessibility tree lacks it.
    #[tokio::test]
    async fn a_wait_on_a_text_field_the_tree_lacks_stays_unverified() {
        let adapter = Arc::new(ObservationAdapter::new("missing_field", usize::MAX));
        let f = fixture_with_adapter(json!("demo"), adapter).await;
        let wait = |pairs: &'static [&'static str]| {
            f.table.wait(WaitParams {
                after: None,
                session: f.session.clone(),
                expect: Expectation::from_pairs(pairs).unwrap(),
                within_ms: 300,
                scene: None,
            })
        };
        for pairs in [
            &["role=textbox", "value=QA 입력", "state=absent"][..],
            &["role=textbox", "state=absent"],
            &["value=QA 입력", "state=absent"],
        ] {
            let unknown = wait(pairs).await.unwrap_err();
            assert_eq!(unknown.details["reason"], "observation_uncertain");
            assert_eq!(unknown.details["condition_status"], "unverified");
        }
        for pairs in [
            &["name=phantom", "state=absent"][..],
            &["role=button", "value=QA 입력", "state=absent"],
            &["role=checkbox"],
        ] {
            assert!(wait(pairs).await.unwrap().condition.is_met(), "{pairs:?}");
        }
    }

    #[tokio::test]
    async fn prepare_keeps_prepare_and_observation_diagnostics_in_the_same_record() {
        let adapter = Arc::new(ObservationAdapter::new("stale", 1));
        let f = fixture_with_checks(
            json!("demo"),
            adapter,
            Some(qracer_core::protocol::PrepareChecks {
                observation: true,
                ..Default::default()
            }),
        )
        .await;
        let handle = f.table.get(&f.session).unwrap();
        let dir = handle.lock().await.evidence_dir();
        let records = qracer_core::evidence::read_steps(Path::new(&dir)).unwrap();
        let prepared = records.iter().find(|step| step.op == "prepare").unwrap();
        assert_eq!(
            prepared.diagnostics.as_ref().unwrap()["notes"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        let diagnostics = prepared
            .diagnostics
            .as_ref()
            .expect("prepare diagnostics were consumed before recording")
            .to_string();
        assert!(diagnostics.contains("prepare_marker"));
        assert!(diagnostics.contains("snapshot_marker"));
        assert_eq!(
            prepared.detail.as_ref().unwrap()["preflight"]["status"],
            "unverified"
        );
        assert!(
            !prepared
                .detail
                .as_ref()
                .unwrap()
                .to_string()
                .contains("prepare_marker")
        );
        let closed = f
            .table
            .cleanup(CleanupParams {
                session: Some(f.session),
                all: false,
            })
            .await
            .unwrap();
        assert!(!closed.sessions[0].has_error());
    }

    #[tokio::test]
    async fn pixels_only_observation_does_not_verify_absence_but_keeps_known_metadata() {
        let adapter = Arc::new(ObservationAdapter::new("pixels_only", 0));
        let expected =
            Expectation::from_pairs(&["name=Absent application", "state=absent"]).unwrap();
        let f = fixture_with_checks(
            json!({"app": "pixels"}),
            adapter,
            Some(qracer_core::protocol::PrepareChecks {
                observation: true,
                expect: Some(expected.clone()),
                target_identity: Some("pixels".into()),
                ..Default::default()
            }),
        )
        .await;
        let handle = f.table.get(&f.session).unwrap();
        let dir = PathBuf::from(handle.lock().await.evidence_dir());
        let prepared = qracer_core::evidence::read_steps(&dir).unwrap();
        assert_eq!(
            prepared[0].detail.as_ref().unwrap()["preflight"]["status"],
            "unverified"
        );
        assert_eq!(
            prepared[0].detail.as_ref().unwrap()["preflight"]["target"]["match"],
            "passed"
        );
        let known = f
            .table
            .wait(WaitParams {
                after: None,
                session: f.session.clone(),
                expect: Expectation::from_pairs(&["role=desktop"]).unwrap(),
                within_ms: 0,
                scene: None,
            })
            .await
            .unwrap();
        assert!(known.condition.is_met());
        assert!(
            f.table
                .wait(WaitParams {
                    after: None,
                    session: f.session.clone(),
                    expect: Expectation::from_pairs(&["role=desktop", "count=1"]).unwrap(),
                    within_ms: 0,
                    scene: None
                })
                .await
                .is_err()
        );
        let missing = f
            .table
            .wait(WaitParams {
                after: None,
                session: f.session.clone(),
                expect: expected.clone(),
                within_ms: 0,
                scene: None,
            })
            .await
            .unwrap_err();
        assert_eq!(missing.details["condition_status"], "unverified");
        let generation = handle.lock().await.observation.generation();
        let acted = f
            .act(ActParams {
                element_ref: Some(format!("@{generation}:e1")),
                op: ActionOp::Focus,
                expect: Some(expected),
                within_ms: Some(0),
                ..f.params()
            })
            .await
            .unwrap();
        assert_eq!(acted["verification"]["verdict"], "unknown");
        assert!(acted["expect"]["met"].is_null());
        let normal = fixture().await;
        let confirmed = normal
            .table
            .wait(WaitParams {
                after: None,
                session: normal.session.clone(),
                expect: Expectation::from_pairs(&["name=Absent application", "state=absent"])
                    .unwrap(),
                within_ms: 0,
                scene: None,
            })
            .await
            .unwrap();
        assert!(confirmed.condition.is_met());
    }

    #[tokio::test]
    async fn pixels_only_absence_cannot_promote_a_scene() {
        let adapter = Arc::new(ObservationAdapter::new("pixels_only", 0));
        let f = fixture_with_adapter(json!({"app": "pixels"}), adapter).await;
        let root = f._temp.path().join("map");
        std::fs::create_dir_all(root.join("features")).unwrap();
        std::fs::create_dir(root.join("scenes")).unwrap();
        std::fs::write(root.join("features/README.md"), "# Synthetic map\n").unwrap();
        std::fs::write(root.join("features/probe.md"), "+++\nschema_version = 2\nid = \"probe\"\ntitle = \"Probe\"\nsurfaces = [\"fake\"]\nscenes = [\"probe.absence\"]\nstatus = \"code-backed\"\n+++\n# Probe\n## 하위 기능\n## 진입 경로\n## 조작 방법\n## 함정\n").unwrap();
        std::fs::write(root.join("scenes/probe.absence.toml"), "schema_version = 2\nid = \"probe.absence\"\nfeature = \"probe\"\nadapter = \"fake\"\ntarget = { app = \"pixels\" }\n\n[[steps]]\nop = \"expect\"\nfind = { name = \"Absent application\" }\nstate = \"absent\"\n").unwrap();
        let (map, errors) = qracer_core::map::load(&root);
        assert!(errors.errors.is_empty(), "{errors:?}");
        let scene = map.scene("probe.absence").unwrap();
        let mark = qracer_core::protocol::SceneMark {
            id: "probe.absence".into(),
            step: 1,
            dry_run: false,
            fallback_of: None,
            qracer: Some("test".into()),
            run: Some("one-run".into()),
            def: Some(qracer_core::map::definition::step_digest(
                &map,
                scene.scene.steps[0].get_ref(),
            )),
            steps: Some(1),
        };
        let result = f
            .table
            .wait(WaitParams {
                after: None,
                session: f.session.clone(),
                expect: Expectation::from_pairs(&["name=Absent application", "state=absent"])
                    .unwrap(),
                within_ms: 0,
                scene: Some(mark),
            })
            .await;
        assert!(result.is_err());
        let closed = f
            .table
            .cleanup(CleanupParams {
                session: Some(f.session.clone()),
                all: false,
            })
            .await
            .unwrap();
        let plan = qracer_core::map::promote::plan(
            &map,
            "probe.absence",
            Path::new(closed.sessions[0].evidence_dir.as_ref().unwrap()),
            "test",
        )
        .unwrap();
        assert!(!plan.passed);
        assert!(plan.edits.is_empty());
    }

    #[tokio::test]
    async fn observation_window_reports_slow_initial_reads_without_changing_the_verdict() {
        for within_ms in [0, 10] {
            let mut adapter = ObservationAdapter::new("stale", 0);
            adapter.read_delay_ms = 40;
            let f = fixture_with_adapter(json!("demo"), Arc::new(adapter)).await;
            let reply = f
                .table
                .wait(WaitParams {
                    after: None,
                    session: f.session.clone(),
                    expect: Expectation::from_pairs(&["name=새 메모"]).unwrap(),
                    within_ms,
                    scene: None,
                })
                .await
                .unwrap();
            assert!(reply.condition.is_met());
            let timing = reply.condition.settle;
            assert_eq!(timing.attempts, 1);
            assert_eq!(
                timing.limit_scope,
                Some(qracer_core::protocol::SettleLimitScope::ReobservationWindow)
            );
            assert!(timing.observation_ms.unwrap() >= 40);
            assert_eq!(
                timing.overrun_ms,
                Some(timing.elapsed_ms.saturating_sub(within_ms))
            );
            assert!(timing.overrun_ms.unwrap() >= 30);
        }
    }

    #[tokio::test]
    async fn observation_window_reports_multiple_reads_and_zero_overrun_when_within_the_window() {
        for uncertain_reads in [0, 1] {
            let mut adapter = ObservationAdapter::new("stale", uncertain_reads);
            adapter.read_delay_ms = 10;
            let f = fixture_with_adapter(json!("demo"), Arc::new(adapter)).await;
            let reply = f
                .table
                .wait(WaitParams {
                    after: None,
                    session: f.session.clone(),
                    expect: Expectation::from_pairs(&["name=새 메모"]).unwrap(),
                    within_ms: 1000,
                    scene: None,
                })
                .await
                .unwrap();
            assert!(reply.condition.is_met());
            let timing = reply.condition.settle;
            assert_eq!(timing.attempts, uncertain_reads as u32 + 1);
            assert!(timing.observation_ms.unwrap() >= (uncertain_reads as u64 + 1) * 10);
            assert_eq!(timing.overrun_ms, Some(0));
            assert!(timing.elapsed_ms >= timing.observation_ms.unwrap());
        }
    }

    #[async_trait::async_trait]
    impl Adapter for InterruptedAdapter {
        fn describe(&self) -> AdapterInfo {
            FakeAdapter.describe()
        }
        async fn prepare(
            &self,
            req: PrepareRequest,
        ) -> Result<qracer_core::adapter::PrepareOutcome> {
            FakeAdapter.prepare(req).await
        }
        async fn snapshot(
            &self,
            mut req: SnapshotRequest,
        ) -> Result<qracer_core::adapter::Snapshot> {
            if let Some(state) = self.state.lock().unwrap().clone() {
                req.state = state;
            }
            FakeAdapter.snapshot(req).await
        }
        async fn act(&self, req: ActRequest) -> Result<qracer_core::adapter::ActOutcome> {
            if self
                .reject_before_dispatch
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                return Err(Error::adapter_failed("refused before sending input")
                    .with_details(json!({"action_dispatched": false})));
            }
            self.actions
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            tokio::task::yield_now().await;
            let outcome = FakeAdapter.act(req).await?;
            *self.state.lock().unwrap() = outcome.state.clone();
            if self.block_response {
                std::future::pending::<()>().await;
            }
            if self.lose_response {
                Err(Error::adapter_failed("response lost after dispatch")
                    .with_details(json!({"reason": "response_lost", "action_dispatched": true})))
            } else {
                Ok(outcome)
            }
        }
        async fn screenshot(&self, req: ShotRequest) -> Result<qracer_core::adapter::Shot> {
            FakeAdapter.screenshot(req).await
        }
        async fn cleanup(
            &self,
            req: CleanupRequest,
        ) -> Result<qracer_core::adapter::CleanupOutcome> {
            FakeAdapter.cleanup(req).await
        }
        fn take_diagnostics(&self) -> Option<Value> {
            (self.stale && self.actions.load(std::sync::atomic::Ordering::SeqCst) > 0)
                .then(|| json!({"notes": [{"stale": true}]}))
        }
    }

    #[tokio::test]
    async fn a_lost_response_can_be_reobserved_but_the_request_is_never_dispatched_twice() {
        let adapter = Arc::new(InterruptedAdapter {
            actions: Default::default(),
            state: Mutex::new(None),
            lose_response: true,
            stale: false,
            reject_before_dispatch: Default::default(),
            block_response: false,
        });
        let f = fixture_with_adapter(json!("demo"), adapter.clone()).await;
        f.snapshot(false, None).await;
        let expected = Expectation::from_pairs(&["name=메모 1"]).unwrap();
        let params = ActParams {
            request_id: Some("once".into()),
            element_ref: Some(format!("@1:e{BUTTON_NEW}")),
            expect: Some(expected.clone()),
            ..f.params()
        };
        let error = f.act(params.clone()).await.unwrap_err();
        assert_eq!(error.details["action_dispatched"], true);
        assert_eq!(error.details["retry"], "observe_only");
        let duplicate = f.act(params).await.unwrap_err();
        assert_eq!(duplicate.details["reason"], "duplicate_request");
        let observed = f
            .table
            .wait(WaitParams {
                after: error.details["seq"].as_u64(),
                session: f.session.clone(),
                expect: expected,
                within_ms: 0,
                scene: None,
            })
            .await
            .unwrap();
        assert!(observed.condition.is_met());
        assert_eq!(adapter.actions.load(std::sync::atomic::Ordering::SeqCst), 1);
        let dir = f.table.get(&f.session).unwrap().lock().await.evidence_dir();
        let records = qracer_core::evidence::read_steps(Path::new(&dir)).unwrap();
        let action = records.iter().find(|step| step.op == "act").unwrap();
        assert!(!action.result.returned);
        assert!(action.verification.is_none());
        assert_eq!(records.iter().filter(|step| step.op == "act").count(), 1);
    }

    #[tokio::test]
    async fn stale_observation_does_not_verify_even_when_the_condition_matches() {
        let adapter = Arc::new(InterruptedAdapter {
            actions: Default::default(),
            state: Mutex::new(None),
            lose_response: false,
            stale: true,
            reject_before_dispatch: Default::default(),
            block_response: false,
        });
        let f = fixture_with_adapter(json!("demo"), adapter).await;
        f.snapshot(false, None).await;
        let reply = f
            .act(ActParams {
                element_ref: Some(format!("@1:e{BUTTON_NEW}")),
                expect: Some(Expectation::from_pairs(&["name=메모 1"]).unwrap()),
                ..f.params()
            })
            .await
            .unwrap();
        assert!(reply["expect"]["met"].is_null());
        assert_eq!(reply["verification"]["verdict"], "unknown");
        assert_eq!(reply["verification"]["effect"], "unknown");
    }

    #[tokio::test]
    async fn uncertain_effect_is_neither_changed_nor_no_change() {
        let adapter = Arc::new(InterruptedAdapter {
            actions: Default::default(),
            state: Mutex::new(None),
            lose_response: false,
            stale: true,
            reject_before_dispatch: Default::default(),
            block_response: false,
        });
        let f = fixture_with_adapter(json!("demo"), adapter).await;
        f.snapshot(false, None).await;
        let reply = f
            .act(ActParams {
                element_ref: Some(format!("@1:e{BUTTON_NEW}")),
                require_effect: true,
                within_ms: Some(100),
                ..f.params()
            })
            .await
            .unwrap();
        assert_eq!(reply["verification"]["effect"], "unknown");
        assert_ne!(reply["verification"]["verdict"], "verified");
    }

    #[tokio::test]
    async fn an_adapter_confirmed_predispatch_refusal_does_not_consume_the_request_id() {
        let adapter = Arc::new(InterruptedAdapter {
            actions: Default::default(),
            state: Mutex::new(None),
            lose_response: false,
            stale: false,
            reject_before_dispatch: std::sync::atomic::AtomicBool::new(true),
            block_response: false,
        });
        let f = fixture_with_adapter(json!("demo"), adapter.clone()).await;
        f.snapshot(false, None).await;
        let params = ActParams {
            request_id: Some("correctable".into()),
            element_ref: Some(format!("@1:e{BUTTON_NEW}")),
            ..f.params()
        };
        let error = f.act(params.clone()).await.unwrap_err();
        assert_eq!(error.details["action_dispatched"], false);
        assert_eq!(error.details["retry"], "correct_request_before_dispatch");
        adapter
            .reject_before_dispatch
            .store(false, std::sync::atomic::Ordering::SeqCst);
        f.act(params).await.unwrap();
        assert_eq!(adapter.actions.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_shot_carries_its_id_size_scale_and_window_into_the_bundle() {
        let f = fixture().await;
        let shot = f.shot().await;
        assert_eq!(shot["id"], "s1");
        assert_eq!(
            (shot["width"].as_u64(), shot["height"].as_u64()),
            (Some(400), Some(300))
        );
        assert_eq!(shot["scale"], 2.0);
        assert_eq!(shot["window"]["x"], 100.0);
        assert!(shot["taken_at"].is_string());
        assert_eq!(shot["generation"], 0);
        let meta_path = PathBuf::from(shot["path"].as_str().unwrap()).with_extension("json");
        let meta: Value = serde_json::from_slice(&std::fs::read(meta_path).unwrap()).unwrap();
        assert_eq!(meta["id"], "s1");
        assert_eq!(f.shot().await["id"], "s2");
    }

    async fn cancelled_fixture() -> (Fixture, Arc<InterruptedAdapter>, ActParams, u64) {
        let adapter = Arc::new(InterruptedAdapter {
            actions: Default::default(),
            state: Mutex::new(None),
            lose_response: false,
            stale: false,
            reject_before_dispatch: Default::default(),
            block_response: true,
        });
        let f = fixture_with_adapter(json!("demo"), adapter.clone()).await;
        f.snapshot(false, None).await;
        let params = ActParams {
            request_id: Some("cancelled".into()),
            element_ref: Some(format!("@1:e{BUTTON_NEW}")),
            expect: Some(Expectation::from_pairs(&["name=메모 1"]).unwrap()),
            ..f.params()
        };
        assert!(
            tokio::time::timeout(Duration::from_millis(20), f.act(params.clone()))
                .await
                .is_err()
        );
        let handle = f.table.get(&f.session).unwrap();
        let seq = handle.lock().await.submitted_requests["cancelled"];
        (f, adapter, params, seq)
    }

    #[tokio::test]
    async fn cancelled_dispatch_cleanup_does_not_claim_confirmed_delivery() {
        let (f, adapter, _, _) = cancelled_fixture().await;
        let closed = f
            .table
            .cleanup(CleanupParams {
                session: Some(f.session.clone()),
                all: false,
            })
            .await
            .unwrap();
        let records = qracer_core::evidence::read_steps(Path::new(
            closed.sessions[0].evidence_dir.as_ref().unwrap(),
        ))
        .unwrap();
        let act = records.iter().find(|record| record.op == "act").unwrap();
        assert!(act.result.error.as_ref().unwrap().details["action_dispatched"].is_null());
        assert_eq!(adapter.actions.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn cancelled_dispatch_can_be_reobserved_without_resending_the_reserved_id() {
        let (f, adapter, params, seq) = cancelled_fixture().await;
        let duplicate = f.act(params.clone()).await.unwrap_err();
        assert_eq!(duplicate.details["reason"], "duplicate_request");
        let waited = f
            .table
            .wait(WaitParams {
                after: Some(seq),
                session: f.session.clone(),
                expect: params.expect.unwrap(),
                within_ms: 100,
                scene: None,
            })
            .await
            .unwrap();
        assert!(waited.condition.is_met());
        assert_eq!(adapter.actions.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn resume_is_recorded_and_refused_until_the_adapter_saw_a_snapshot() {
        let f = fixture_with_adapter(
            json!("demo"),
            Arc::new(super::permission_tests::Pausing::default()),
        )
        .await;
        let params = ResumeParams {
            session: f.session.clone(),
        };
        let refused = f.table.resume(params.clone()).await.unwrap_err();
        assert_eq!(refused.code, ErrorCode::StaleRef);
        assert_eq!(refused.details["reason"], "resume_needs_snapshot");
        f.snapshot(false, None).await;
        let resumed = f.table.resume(params).await.unwrap();
        assert!(resumed.supported && resumed.resumed && !resumed.paused);
        assert_eq!(resumed.detail["observed_generation"], 1);
        let handle = f.table.get(&f.session).unwrap();
        let dir = handle.lock().await.evidence_dir();
        let records = qracer_core::evidence::read_steps(Path::new(&dir)).unwrap();
        let resumes: Vec<_> = records.iter().filter(|step| step.op == "resume").collect();
        assert_eq!(resumes.len(), 2);
        assert!(resumes[0].result.error.is_some());
        assert_eq!(resumes[1].detail.as_ref().unwrap()["resumed"], true);
    }

    #[tokio::test]
    async fn no_point_of_a_screenshot_from_before_a_persons_input_or_a_resume_is_used() {
        let f = fixture_with_adapter(
            json!("demo"),
            Arc::new(super::permission_tests::Pausing::default()),
        )
        .await;
        let at = |text: &str| ActParams {
            at: Some(text.parse().unwrap()),
            op: ActionOp::DoubleClick,
            ..f.params()
        };
        f.snapshot(false, None).await;
        f.shot().await;
        let paused = f.act(at("s1:10,10")).await.unwrap_err();
        assert_eq!(paused.details["reason"], "user_intervention_paused");
        let stale = f.act(at("s1:10,10")).await.unwrap_err();
        assert_eq!(stale.details["reason"], "shot_stale", "{stale:?}");

        f.shot().await;
        f.table
            .resume(ResumeParams {
                session: f.session.clone(),
            })
            .await
            .unwrap();
        let during = f.act(at("s2:10,10")).await.unwrap_err();
        assert_eq!(during.details["reason"], "shot_stale", "{during:?}");

        f.shot().await;
        f.act(at("s3:10,10")).await.unwrap();
    }

    #[tokio::test]
    async fn resume_on_an_adapter_that_never_pauses_says_so() {
        let f = fixture().await;
        let reply = f
            .table
            .resume(ResumeParams {
                session: f.session.clone(),
            })
            .await
            .unwrap();
        assert!(!reply.supported && !reply.resumed && !reply.paused);
    }

    #[tokio::test]
    async fn steps_write_failure_keeps_duplicate_protection_and_read_only_reobservation() {
        let f = fixture().await;
        f.snapshot(false, None).await;
        let handle = f.table.get(&f.session).unwrap();
        let dir = PathBuf::from(handle.lock().await.evidence_dir());
        std::fs::rename(dir.join("steps.jsonl"), dir.join("saved-steps.jsonl")).unwrap();
        std::fs::create_dir(dir.join("steps.jsonl")).unwrap();
        let expected = Expectation::from_pairs(&["name=메모 1"]).unwrap();
        let params = ActParams {
            request_id: Some("write-failed".into()),
            element_ref: Some(format!("@1:e{BUTTON_NEW}")),
            expect: Some(expected.clone()),
            ..f.params()
        };
        let reply = f.act(params.clone()).await.unwrap();
        assert_eq!(
            f.act(params).await.unwrap_err().details["reason"],
            "duplicate_request"
        );
        std::fs::remove_dir(dir.join("steps.jsonl")).unwrap();
        std::fs::rename(dir.join("saved-steps.jsonl"), dir.join("steps.jsonl")).unwrap();
        let waited = f
            .table
            .wait(WaitParams {
                after: reply["seq"].as_u64(),
                session: f.session.clone(),
                expect: expected,
                within_ms: 100,
                scene: None,
            })
            .await
            .unwrap();
        assert!(waited.condition.is_met());
        assert_eq!(waited.reobservation.as_ref().unwrap()["action_sent"], false);
    }

    #[tokio::test]
    async fn concurrent_requests_with_the_same_id_dispatch_once() {
        let adapter = Arc::new(InterruptedAdapter {
            actions: Default::default(),
            state: Mutex::new(None),
            lose_response: false,
            stale: false,
            reject_before_dispatch: Default::default(),
            block_response: false,
        });
        let f = fixture_with_adapter(json!("demo"), adapter.clone()).await;
        f.snapshot(false, None).await;
        let params = ActParams {
            request_id: Some("concurrent".into()),
            element_ref: Some(format!("@1:e{BUTTON_NEW}")),
            ..f.params()
        };
        let (first, second) = tokio::join!(f.act(params.clone()), f.act(params));
        assert_eq!(usize::from(first.is_ok()) + usize::from(second.is_ok()), 1);
        let refusal = first.err().or_else(|| second.err()).unwrap();
        assert_eq!(refusal.details["reason"], "duplicate_request");
        assert_eq!(adapter.actions.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_screenshot_point_becomes_a_window_point_and_clicks_there() {
        let f = fixture().await;
        f.snapshot(false, None).await;
        f.shot().await;
        let data = f
            .act(ActParams {
                at: Some("s1:100,84".parse().unwrap()),
                op: ActionOp::Click,
                allow_foreground: true,
                expect: Some(Expectation::from_pairs(&["role=listitem", "count=1"]).unwrap()),
                within_ms: Some(500),
                ..f.params()
            })
            .await
            .map(json_of)
            .unwrap();
        assert_eq!(data["resolved"]["at_window"]["x"], 50.0);
        assert_eq!(data["resolved"]["at_window"]["y"], 42.0);
        assert_eq!(data["detail"]["element"], BUTTON_NEW);
        assert_eq!(data["expect"]["met"], true, "{data:#}");
        assert_eq!(data["verification"]["verdict"], "verified");
    }

    #[tokio::test]
    async fn an_old_or_missing_shot_or_a_moved_window_is_refused_before_input() {
        let f = fixture().await;
        f.snapshot(false, None).await;
        let point = |text: &str| Some(text.parse().unwrap());
        let none = f
            .act(ActParams {
                at: point("s1:10,10"),
                op: ActionOp::DoubleClick,
                ..f.params()
            })
            .await
            .unwrap_err();
        assert_eq!(none.code, ErrorCode::StaleRef);
        assert_eq!(none.details["reason"], "shot_stale");

        f.shot().await;
        f.shot().await;
        let old = f
            .act(ActParams {
                at: point("s1:10,10"),
                op: ActionOp::DoubleClick,
                ..f.params()
            })
            .await
            .unwrap_err();
        assert_eq!(old.details["reason"], "shot_stale");
        assert_eq!(old.details["latest_shot"], "s2");

        let outside = f
            .act(ActParams {
                at: point("s2:400,10"),
                op: ActionOp::DoubleClick,
                ..f.params()
            })
            .await
            .unwrap_err();
        assert_eq!(outside.code, ErrorCode::InvalidArgs);

        f.act(ActParams {
            element_ref: Some("@1:e1".into()),
            op: ActionOp::Raise,
            allow_foreground: true,
            ..f.params()
        })
        .await
        .map(json_of)
        .unwrap();
        let moved = f
            .act(ActParams {
                at: point("s2:100,84"),
                op: ActionOp::DoubleClick,
                ..f.params()
            })
            .await
            .unwrap_err();
        assert_eq!(moved.code, ErrorCode::StaleRef);
        assert_eq!(moved.details["reason"], "window_moved");
        assert_eq!(moved.details["current_window"]["x"], 140.0);
        let snapshot = f.snapshot(false, None).await;
        let items = snapshot["root"]["children"][1]["children"]
            .as_array()
            .map_or(0, Vec::len);
        assert_eq!(items, 0, "nothing was clicked");
    }

    #[tokio::test]
    async fn new_actions_check_their_arguments_and_reach_the_adapter() {
        let f = fixture().await;
        f.snapshot(false, None).await;
        f.shot().await;
        let point = |text: &str| Some(text.parse().unwrap());
        let no_delta = f
            .act(ActParams {
                at: point("s1:40,200"),
                op: ActionOp::Scroll,
                ..f.params()
            })
            .await
            .unwrap_err();
        assert_eq!(no_delta.code, ErrorCode::InvalidArgs);
        let scrolled = f
            .act(ActParams {
                at: point("s1:40,200"),
                op: ActionOp::Scroll,
                scroll: Some(ScrollBy::Delta { dx: 0.0, dy: -40.0 }),
                require_effect: true,
                ..f.params()
            })
            .await
            .map(json_of)
            .unwrap();
        assert_eq!(
            scrolled["verification"]["verdict"], "unknown",
            "{scrolled:#}"
        );
        assert_eq!(scrolled["verification"]["effect"], "changed");
        assert_eq!(scrolled["verification"]["effect_basis"], json!(["tree"]));
        assert_eq!(scrolled["verification"]["tree_changed"], true);
        assert!(scrolled["verification"].get("basis").is_none());

        let no_to = f
            .act(ActParams {
                at: point("s1:40,200"),
                op: ActionOp::Drag,
                ..f.params()
            })
            .await
            .unwrap_err();
        assert_eq!(no_to.code, ErrorCode::InvalidArgs);
        let generation = f.snapshot(false, None).await["generation"]
            .as_u64()
            .unwrap();
        f.shot().await;
        let dragged = f
            .act(ActParams {
                at: point("s2:40,200"),
                to: point("s2:300,200"),
                op: ActionOp::Drag,
                ..f.params()
            })
            .await
            .map(json_of)
            .unwrap();
        assert_eq!(dragged["resolved"]["to_window"]["x"], 150.0);
        assert_eq!(dragged["generation"], generation);
        assert_eq!(dragged["verification"]["verdict"], "unknown");

        let hover = f
            .act(ActParams {
                at: point("s2:40,200"),
                op: ActionOp::Hover,
                ..f.params()
            })
            .await
            .unwrap_err();
        assert_eq!(hover.code, ErrorCode::Unsupported);
        assert_eq!(hover.details["reason"], "background");

        let press_at = f
            .act(ActParams {
                at: point("s2:40,200"),
                op: ActionOp::Press,
                ..f.params()
            })
            .await
            .unwrap_err();
        assert_eq!(press_at.code, ErrorCode::Unsupported);
        assert_eq!(press_at.details["reason"], "point_target_unsupported");

        let both = f
            .act(ActParams {
                element_ref: Some(format!("@{generation}:e{BUTTON_NEW}")),
                at: point("s2:40,200"),
                op: ActionOp::Click,
                allow_foreground: true,
                ..f.params()
            })
            .await
            .unwrap_err();
        assert_eq!(both.code, ErrorCode::InvalidArgs);
    }

    #[tokio::test]
    async fn require_effect_reports_an_unchanged_tree_honestly() {
        let f = fixture().await;
        let generation = f.snapshot(false, None).await["generation"]
            .as_u64()
            .unwrap();
        let data = f
            .act(ActParams {
                element_ref: Some(format!("@{generation}:e1")),
                op: ActionOp::Focus,
                require_effect: true,
                within_ms: Some(250),
                ..f.params()
            })
            .await
            .map(json_of)
            .unwrap();
        assert_eq!(data["verification"]["verdict"], "unchanged", "{data:#}");
        assert_eq!(data["verification"]["effect"], "no_change");
        assert_eq!(data["verification"]["effect_basis"], json!(["tree"]));
        assert_eq!(data["verification"]["tree_changed"], false);
        assert!(data["generation"].as_u64().unwrap() > generation);
    }

    #[tokio::test]
    async fn the_adapters_own_verdict_needs_no_observation() {
        let f = fixture().await;
        let generation = f.snapshot(false, None).await["generation"]
            .as_u64()
            .unwrap();
        f.act(ActParams {
            element_ref: Some(format!("@{generation}:e{BUTTON_NEW}")),
            ..f.params()
        })
        .await
        .map(json_of)
        .unwrap();
        let generation = f.snapshot(false, None).await["generation"]
            .as_u64()
            .unwrap();
        let data = f
            .act(ActParams {
                element_ref: Some(format!("@{generation}:e{TEXTBOX_TITLE}")),
                op: ActionOp::SetValue,
                value: Some("장보기".into()),
                require_effect: true,
                ..f.params()
            })
            .await
            .map(json_of)
            .unwrap();
        assert_eq!(data["verification"]["verdict"], "verified");
        assert_eq!(data["verification"]["value_after"], "장보기");
        assert_eq!(data["generation"], generation, "no extra observation");
    }

    #[tokio::test]
    async fn snapshot_diff_and_scope_report_changes_and_regions() {
        let f = fixture().await;
        let first = f.snapshot(false, None).await;
        assert_eq!(first["menubar_nodes"], 0);
        assert!(first["root"].is_object());
        let all = f.snapshot(false, Some(Scope::All)).await;
        assert_eq!(all["menubar_nodes"], 2);
        let generation = all["generation"].as_u64().unwrap();
        f.act(ActParams {
            element_ref: Some(format!("@{generation}:e{BUTTON_NEW}")),
            ..f.params()
        })
        .await
        .map(json_of)
        .unwrap();
        let diff = f.snapshot(true, Some(Scope::All)).await;
        assert!(diff.get("root").is_none());
        let added: Vec<&str> = diff["diff"]["added"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|e| e["name"].as_str())
            .collect();
        assert!(
            added.contains(&"제목") && added.contains(&"메모 1"),
            "{diff:#}"
        );
        assert_eq!(diff["diff"]["previous_generation"], generation);
    }

    #[tokio::test]
    async fn wait_polls_until_the_condition_holds_or_time_is_up() {
        let f = fixture().await;
        let met = f
            .table
            .wait(WaitParams {
                after: None,
                session: f.session.clone(),
                expect: Expectation::from_pairs(&["name~=새"]).unwrap(),
                within_ms: 300,
                scene: None,
            })
            .await
            .map(json_of)
            .unwrap();
        assert_eq!(met["met"], true);
        assert_eq!(met["settle"]["attempts"], 1);
        let unmet = f
            .table
            .wait(WaitParams {
                after: None,
                session: f.session.clone(),
                expect: Expectation::from_pairs(&["name=없음"]).unwrap(),
                within_ms: 350,
                scene: None,
            })
            .await
            .map(json_of)
            .unwrap();
        assert_eq!(unmet["met"], false);
        assert!(
            unmet["settle"]["attempts"].as_u64().unwrap() >= 2,
            "{unmet:#}"
        );
        let too_long = f
            .table
            .wait(WaitParams {
                after: None,
                session: f.session.clone(),
                expect: Expectation::from_pairs(&["name=없음"]).unwrap(),
                within_ms: MAX_WITHIN_MS + 1,
                scene: None,
            })
            .await
            .unwrap_err();
        assert_eq!(too_long.code, ErrorCode::InvalidArgs);
    }

    #[tokio::test]
    async fn cleanup_reports_what_the_adapter_restored() {
        let f = fixture().await;
        let generation = f.snapshot(false, None).await["generation"]
            .as_u64()
            .unwrap();
        f.act(ActParams {
            element_ref: Some(format!("@{generation}:e1")),
            op: ActionOp::Raise,
            allow_foreground: true,
            ..f.params()
        })
        .await
        .map(json_of)
        .unwrap();
        let done = f
            .table
            .cleanup(CleanupParams {
                session: Some(f.session.clone()),
                all: false,
            })
            .await
            .map(json_of)
            .unwrap();
        assert_eq!(done["sessions"][0]["restored"][0]["restored"], true);
        let steps = std::fs::read_to_string(
            Path::new(done["sessions"][0]["evidence_dir"].as_str().unwrap()).join("steps.jsonl"),
        )
        .unwrap();
        assert!(steps.contains("\"restored\""), "{steps}");
        assert!(steps.contains("\"target_profile\""), "{steps}");
    }
    #[tokio::test]
    async fn an_action_without_expect_reports_changed_or_no_change() {
        let f = fixture().await;
        let generation = f.snapshot(false, None).await["generation"]
            .as_u64()
            .unwrap();
        let pressed = f
            .act(ActParams {
                element_ref: Some(format!("@{generation}:e{BUTTON_NEW}")),
                ..f.params()
            })
            .await
            .map(json_of)
            .unwrap();
        let verification = &pressed["verification"];
        assert_eq!(
            verification["verdict"], "unknown",
            "changed is not verified"
        );
        assert_eq!(verification["effect"], "changed", "{pressed:#}");
        assert!(
            verification["effect_basis"]
                .as_array()
                .unwrap()
                .iter()
                .any(|b| b.as_str().unwrap().starts_with("fingerprint:")),
            "{pressed:#}"
        );
        assert_eq!(pressed["generation"], generation, "no new generation");
        let focused = f
            .act(ActParams {
                element_ref: Some(format!("@{generation}:e1")),
                op: ActionOp::Focus,
                within_ms: Some(200),
                ..f.params()
            })
            .await
            .map(json_of)
            .unwrap();
        assert_eq!(
            focused["verification"]["effect"], "no_change",
            "{focused:#}"
        );
        assert_eq!(focused["verification"]["verdict"], "unknown");
        let steps = std::fs::read_to_string(
            Path::new(
                &f.table
                    .status()
                    .await
                    .iter()
                    .map(json_of)
                    .collect::<Vec<_>>()[0]["evidence_dir"]
                    .as_str()
                    .unwrap()
                    .to_owned(),
            )
            .join("steps.jsonl"),
        )
        .unwrap();
        assert!(steps.contains("\"effect\":\"changed\""), "{steps}");
    }

    #[tokio::test]
    async fn without_a_fingerprint_the_effect_stays_unknown() {
        let f = fixture_with(json!({"app": "demo", "no_fingerprint": true})).await;
        let generation = f.snapshot(false, None).await["generation"]
            .as_u64()
            .unwrap();
        let pressed = f
            .act(ActParams {
                element_ref: Some(format!("@{generation}:e{BUTTON_NEW}")),
                ..f.params()
            })
            .await
            .map(json_of)
            .unwrap();
        assert_eq!(pressed["verification"]["effect"], "unknown");
        assert_eq!(pressed["verification"]["verdict"], "unknown");
    }

    #[tokio::test]
    async fn interrupted_action_observation_is_recorded_on_cleanup() {
        check_interrupted_action_observation(true, false).await;
    }

    #[tokio::test]
    async fn interrupted_required_effect_is_recorded_on_cleanup() {
        check_interrupted_action_observation(false, true).await;
    }

    #[tokio::test]
    async fn interrupted_plain_fingerprint_is_recorded_on_cleanup() {
        check_interrupted_action_observation(false, false).await;
    }

    async fn check_interrupted_action_observation(expect: bool, require_effect: bool) {
        let f = fixture().await;
        f.snapshot(false, None).await;
        let result = tokio::time::timeout(
            Duration::from_millis(100),
            f.act(ActParams {
                element_ref: Some(format!("@1:e{BUTTON_NEW}")),
                op: ActionOp::Focus,
                expect: expect.then(|| Expectation::from_pairs(&["name=never-present"]).unwrap()),
                require_effect,
                within_ms: Some(120_000),
                ..f.params()
            }),
        )
        .await;
        assert!(result.is_err());
        let params = CleanupParams {
            session: Some(f.session.clone()),
            all: false,
        };
        let done = f.table.cleanup(params.clone()).await.unwrap();
        assert!(f.table.cleanup(params).await.unwrap().sessions[0].already_closed);
        let dir = done.sessions[0].evidence_dir.as_ref().unwrap();
        let steps = qracer_core::evidence::read_steps(Path::new(dir)).unwrap();
        let actions: Vec<_> = steps.iter().filter(|step| step.op == "act").collect();
        assert_eq!(
            actions.len(),
            1,
            "expect={expect}, require_effect={require_effect}"
        );
        let act = actions[0];
        assert_eq!(act.seq, 3);
        assert_eq!(steps.last().unwrap().seq, 4);
        assert!(!act.result.returned);
        let error = act.result.error.as_ref().unwrap();
        assert_eq!(error.code, ErrorCode::Timeout);
        assert_eq!(error.details["action_dispatched"], true);
        assert_eq!(error.details["phase"], "post_action_observation");
        assert_eq!(act.input_class, Some(InputClass::Semantic));
        assert!(act.verification.is_none());
        assert_eq!(steps.last().unwrap().op, "cleanup");
    }

    #[tokio::test]
    async fn an_unmet_expectation_is_not_met_even_if_the_tree_changed() {
        let f = fixture().await;
        let generation = f.snapshot(false, None).await["generation"]
            .as_u64()
            .unwrap();
        let data = f
            .act(ActParams {
                element_ref: Some(format!("@{generation}:e{BUTTON_NEW}")),
                expect: Some(Expectation::from_pairs(&["name=없는 메모"]).unwrap()),
                within_ms: Some(200),
                ..f.params()
            })
            .await
            .map(json_of)
            .unwrap();
        assert_eq!(data["expect"]["met"], false);
        assert_eq!(data["verification"]["verdict"], "not_met", "{data:#}");
        assert_eq!(data["verification"]["effect"], "changed");
        assert_eq!(data["verification"]["tree_changed"], true);
        let generation = data["generation"].as_u64().unwrap();
        let met = f
            .act(ActParams {
                element_ref: Some(format!("@{generation}:e{BUTTON_NEW}")),
                expect: Some(Expectation::from_pairs(&["name=메모 2"]).unwrap()),
                within_ms: Some(200),
                ..f.params()
            })
            .await
            .map(json_of)
            .unwrap();
        assert_eq!(met["verification"]["verdict"], "verified");
        assert_eq!(met["verification"]["basis"][0], "expect_met");
    }

    #[tokio::test]
    async fn the_recorded_act_step_carries_the_verdict_of_the_reply() {
        let f = fixture().await;
        let generation = f.snapshot(false, None).await["generation"]
            .as_u64()
            .unwrap();
        let expected = f
            .act(ActParams {
                element_ref: Some(format!("@{generation}:e{BUTTON_NEW}")),
                expect: Some(Expectation::from_pairs(&["name=메모 1"]).unwrap()),
                within_ms: Some(200),
                ..f.params()
            })
            .await
            .map(json_of)
            .unwrap();
        let generation = expected["generation"].as_u64().unwrap();
        let unchanged = f
            .act(ActParams {
                element_ref: Some(format!("@{generation}:e1")),
                op: ActionOp::Focus,
                require_effect: true,
                within_ms: Some(200),
                ..f.params()
            })
            .await
            .map(json_of)
            .unwrap();
        let generation = unchanged["generation"].as_u64().unwrap();
        let changed = f
            .act(ActParams {
                element_ref: Some(format!("@{generation}:e{BUTTON_NEW}")),
                require_effect: true,
                within_ms: Some(200),
                ..f.params()
            })
            .await
            .map(json_of)
            .unwrap();
        let generation = changed["generation"].as_u64().unwrap();
        let plain = f
            .act(ActParams {
                element_ref: Some(format!("@{generation}:e{BUTTON_NEW}")),
                ..f.params()
            })
            .await
            .map(json_of)
            .unwrap();
        let replies = [&expected, &unchanged, &changed, &plain];
        assert_eq!(expected["verification"]["verdict"], "verified");
        assert_eq!(unchanged["verification"]["verdict"], "unchanged");
        assert_eq!(changed["verification"]["verdict"], "unknown");
        assert_eq!(changed["verification"]["effect"], "changed");
        assert_eq!(plain["verification"]["effect"], "changed");

        let dir = f
            .table
            .status()
            .await
            .iter()
            .map(json_of)
            .collect::<Vec<_>>()[0]["evidence_dir"]
            .as_str()
            .unwrap()
            .to_owned();
        let steps: Vec<Value> = std::fs::read_to_string(Path::new(&dir).join("steps.jsonl"))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let seqs: Vec<u64> = steps.iter().map(|s| s["seq"].as_u64().unwrap()).collect();
        assert!(seqs.windows(2).all(|w| w[0] < w[1]), "{seqs:?}");
        let acts: Vec<usize> = (0..steps.len())
            .filter(|&i| steps[i]["op"] == "act")
            .collect();
        assert_eq!(acts.len(), replies.len());
        for (&i, reply) in acts.iter().zip(replies) {
            assert_eq!(steps[i]["verification"], reply["verification"]);
            assert_eq!(steps[i]["seq"], reply["seq"]);
            assert_eq!(steps[i]["detail"], reply["detail"]);
            assert!(reply["detail"].is_object(), "{reply:#}");
        }
        assert_eq!(steps[acts[0] + 1]["op"], "expect");
        assert_eq!(steps[acts[1] + 1]["op"], "effect");
        assert_eq!(steps[acts[2] + 1]["op"], "effect");
        assert!(plain["verification"]["effect_window_ms"].is_u64());
        let timing = &plain["detail"]["effect_timing"];
        assert!(timing["dispatch_requested_at"].is_string());
        assert!(timing["first_confirmation_at"].is_string());
        assert!(timing["latency_upper_bound_ms"].is_u64());
    }
}
