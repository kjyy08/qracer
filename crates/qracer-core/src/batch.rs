//! Several inputs sent as one action (`qracer act --actions`).
//!
//! The core checks every entry and resolves every target before anything is
//! sent; the adapter then delivers the entries in order with no observation
//! between them, and the core compares the target once after the last one.
//! An entry that fails stops the rest: what went out before it is reported
//! as dispatched and is never sent again.

use std::fmt;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::adapter::{
    ActOutcome, ActRequest, ActTarget, ActionOp, FocusPolicy, InputClass, InputMode, ScrollBy,
    SessionContext, Verification, with_point_target_guidance,
};
use crate::protocol::{Error, Result};
use crate::session::ShotPoint;

/// Most entries one batch may hold.
pub const MAX_ACTIONS: usize = 32;
/// Shortest and longest `wait` entry.
pub const MIN_WAIT_MS: u64 = 50;
pub const MAX_WAIT_MS: u64 = 5_000;
/// Longest time all `wait` entries of one batch may add up to.
pub const MAX_TOTAL_WAIT_MS: u64 = 30_000;

/// Actions a batch may hold besides `wait`.
pub const OPS: [ActionOp; 8] = [
    ActionOp::Press,
    ActionOp::Click,
    ActionOp::DoubleClick,
    ActionOp::RightClick,
    ActionOp::Hover,
    ActionOp::Scroll,
    ActionOp::Key,
    ActionOp::TypeText,
];

/// What one entry does: pause, or send one action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BatchOp {
    Wait,
    Act(ActionOp),
}

impl BatchOp {
    pub fn as_str(self) -> &'static str {
        match self {
            BatchOp::Wait => "wait",
            BatchOp::Act(op) => op.as_str(),
        }
    }

    pub fn parse(text: &str) -> Result<Self> {
        if text == "wait" {
            return Ok(BatchOp::Wait);
        }
        let known = || {
            let mut names: Vec<&str> = OPS.iter().map(|op| op.as_str()).collect();
            names.push("wait");
            names.join(", ")
        };
        match ActionOp::parse(text) {
            Ok(op) if OPS.contains(&op) => Ok(BatchOp::Act(op)),
            Ok(op) => Err(Error::invalid_args(format!(
                "{} cannot be part of a batch; batch actions: {}",
                op.as_str(),
                known()
            ))
            .with_details(json!({"reason": "batch_op_unsupported", "op": op}))),
            Err(_) => {
                let hint = if text == "move" {
                    "; a pointer move is hover"
                } else {
                    ""
                };
                Err(Error::invalid_args(format!(
                    "unknown batch action{hint}; batch actions: {}",
                    known()
                ))
                .with_details(json!({"reason": "batch_op_unknown"})))
            }
        }
    }
}

impl fmt::Display for BatchOp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for BatchOp {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for BatchOp {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        BatchOp::parse(&text).map_err(|e| serde::de::Error::custom(e.message))
    }
}

/// One entry of `actions[]` as the agent writes it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BatchAction {
    pub op: BatchOp,
    #[serde(rename = "ref", default, skip_serializing_if = "Option::is_none")]
    pub element_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<ShotPoint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    /// `None`: the batch's `input`, else the adapter's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<InputMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scroll: Option<ScrollBy>,
    /// How long a `wait` entry pauses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ms: Option<u64>,
}

fn refused(index: usize, reason: &str, message: String) -> Error {
    Error::invalid_args(format!("actions[{index}]: {message}"))
        .with_details(json!({"reason": reason, "index": index}))
        .before_dispatch()
}

/// Reads `actions[]` entry by entry, so a refusal names its entry: an
/// action a batch cannot hold keeps its reason, a malformed entry is
/// `entry_malformed`. Quoted text of a parse message is withheld, since it
/// may be a value the entry carries.
pub fn parse_actions(actions: &Value) -> Result<Vec<BatchAction>> {
    let Some(entries) = actions.as_array() else {
        return Err(
            Error::invalid_args("--actions needs a JSON array of actions")
                .with_details(json!({"reason": "actions_not_array"}))
                .before_dispatch(),
        );
    };
    entries
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            if let Some(op) = entry.get("op").and_then(Value::as_str) {
                BatchOp::parse(op).map_err(|error| at_index(error, index))?;
            }
            serde_json::from_value(entry.clone()).map_err(|error| {
                refused(index, "entry_malformed", without_quoted(&error.to_string()))
            })
        })
        .collect()
}

fn at_index(mut error: Error, index: usize) -> Error {
    error.message = format!("actions[{index}]: {}", error.message);
    if !error.details.is_object() {
        error.details = json!({});
    }
    error.details["index"] = json!(index);
    error.before_dispatch()
}

/// `text` with every quoted part, escaped quotes inside it included,
/// replaced by `"[redacted]"`; an unclosed quote withholds the rest.
pub(crate) fn without_quoted(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '"' {
            out.push(c);
            continue;
        }
        out.push_str("\"[redacted]\"");
        while let Some(inner) = chars.next() {
            match inner {
                '\\' => {
                    chars.next();
                }
                '"' => break,
                _ => {}
            }
        }
    }
    out
}

/// Checks the shape of a batch before any target is resolved: its length,
/// the waits and their total, and the fields each entry needs.
pub fn validate(actions: &[BatchAction]) -> Result<()> {
    let whole = |reason: &str, message: String| {
        Error::invalid_args(message)
            .with_details(json!({"reason": reason, "count": actions.len()}))
            .before_dispatch()
    };
    if actions.is_empty() {
        return Err(whole(
            "batch_empty",
            "--actions needs at least one action".into(),
        ));
    }
    if actions.len() > MAX_ACTIONS {
        return Err(whole(
            "batch_too_long",
            format!(
                "--actions holds {} entries; the limit is {MAX_ACTIONS}",
                actions.len()
            ),
        ));
    }
    if actions.iter().all(|a| a.op == BatchOp::Wait) {
        return Err(whole(
            "batch_without_input",
            "--actions holds only waits; give at least one action".into(),
        ));
    }
    let mut waited = 0;
    for (index, action) in actions.iter().enumerate() {
        match action.op {
            BatchOp::Wait => {
                if action.element_ref.is_some()
                    || action.at.is_some()
                    || action.value.is_some()
                    || action.input.is_some()
                    || action.scroll.is_some()
                {
                    return Err(refused(
                        index,
                        "wait_with_target",
                        "wait takes only ms".into(),
                    ));
                }
                let ms = action
                    .ms
                    .ok_or_else(|| refused(index, "wait_without_ms", "wait needs ms".into()))?;
                if !(MIN_WAIT_MS..=MAX_WAIT_MS).contains(&ms) {
                    return Err(refused(
                        index,
                        "wait_out_of_range",
                        format!(
                            "wait ms must be between {MIN_WAIT_MS} and {MAX_WAIT_MS}, not {ms}"
                        ),
                    ));
                }
                waited += ms;
            }
            BatchOp::Act(op) => {
                if action.ms.is_some() {
                    return Err(refused(
                        index,
                        "ms_without_wait",
                        "ms applies to wait only".into(),
                    ));
                }
                match (&action.element_ref, &action.at) {
                    (Some(_), Some(_)) => {
                        return Err(refused(
                            index,
                            "two_targets",
                            "give either ref or at, not both".into(),
                        ));
                    }
                    (None, None) => {
                        return Err(refused(
                            index,
                            "no_target",
                            format!("{} needs ref or at", op.as_str()),
                        ));
                    }
                    (None, Some(_)) if !op.takes_point() => {
                        return Err(with_point_target_guidance(refused(
                            index,
                            "point_target_unsupported",
                            format!(
                                "{} needs an element ref, not a screenshot point",
                                op.as_str()
                            ),
                        )));
                    }
                    _ => {}
                }
                match (op, action.scroll.is_some()) {
                    (ActionOp::Scroll, false) => {
                        return Err(refused(
                            index,
                            "scroll_without_amount",
                            "scroll needs scroll: {\"delta\":{\"dx\":..,\"dy\":..}} or {\"pages\":n}"
                                .into(),
                        ));
                    }
                    (op, true) if op != ActionOp::Scroll => {
                        return Err(refused(
                            index,
                            "scroll_amount_without_scroll",
                            format!("scroll applies to scroll only, not to {}", op.as_str()),
                        ));
                    }
                    _ => {}
                }
                let needs_value = matches!(op, ActionOp::Key | ActionOp::TypeText);
                if needs_value && action.value.is_none() {
                    return Err(refused(
                        index,
                        "value_missing",
                        format!("{} needs value", op.as_str()),
                    ));
                }
                if !needs_value && action.value.is_some() {
                    return Err(refused(
                        index,
                        "value_unexpected",
                        format!("{} takes no value in a batch", op.as_str()),
                    ));
                }
            }
        }
    }
    if waited > MAX_TOTAL_WAIT_MS {
        return Err(whole(
            "batch_waits_too_long",
            format!("the waits add up to {waited} ms; the limit is {MAX_TOTAL_WAIT_MS} ms"),
        ));
    }
    Ok(())
}

/// One entry as the adapter receives it, its target resolved.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BatchItem {
    Act {
        target: ActTarget,
        op: ActionOp,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scroll: Option<ScrollBy>,
        input: InputMode,
    },
    Wait {
        ms: u64,
    },
}

impl BatchItem {
    pub fn op(&self) -> BatchOp {
        match self {
            BatchItem::Act { op, .. } => BatchOp::Act(*op),
            BatchItem::Wait { .. } => BatchOp::Wait,
        }
    }
}

/// `act_batch`: the entries, in order, every target resolved against the
/// same generation and screenshot.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActBatchRequest {
    pub session: SessionContext,
    pub state: Value,
    pub generation: u64,
    pub items: Vec<BatchItem>,
    pub focus_policy: FocusPolicy,
    #[serde(default = "fallback_allowed")]
    pub fallback: bool,
}

fn fallback_allowed() -> bool {
    true
}

impl ActBatchRequest {
    /// The one-off request for an action entry against `state`; `None` for
    /// a pause.
    pub fn act_request(&self, item: &BatchItem, state: Value) -> Option<ActRequest> {
        let BatchItem::Act {
            target,
            op,
            value,
            scroll,
            input,
        } = item
        else {
            return None;
        };
        Some(ActRequest {
            session: self.session.clone(),
            state,
            generation: self.generation,
            target: *target,
            op: *op,
            value: value.clone(),
            focus_policy: self.focus_policy,
            to: None,
            scroll: *scroll,
            input: *input,
            fallback: self.fallback,
            observe_effect: false,
        })
    }
}

/// What happened to one entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    /// The action was handed to the target.
    Dispatched,
    /// The pause ran its full length.
    Waited,
}

/// One delivered entry, timed from the start of the batch.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BatchStep {
    pub index: usize,
    pub op: BatchOp,
    pub status: StepStatus,
    pub started_ms: u64,
    pub ended_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_class: Option<InputClass>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_path: Option<InputMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_reason: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub foreground_switched: bool,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub detail: Value,
}

impl BatchStep {
    /// The step without sensitive adapter detail, keeping only privacy-safe
    /// `window_order_samples` when present: what may stand in an error.
    pub fn facts(&self) -> Value {
        let mut step = json!(self);
        if let Some(fields) = step.as_object_mut() {
            let safe_detail = crate::privacy::keep_window_order_samples(&self.detail);
            if safe_detail.is_null() {
                fields.remove("detail");
            } else {
                fields.insert("detail".to_owned(), safe_detail);
            }
        }
        step
    }
}

/// What the adapter reports for a whole batch.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActBatchOutcome {
    pub steps: Vec<BatchStep>,
    pub foreground_switched: bool,
    #[serde(default)]
    pub focus_change_observed: Option<bool>,
    #[serde(default)]
    pub detail: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification: Option<Verification>,
}

/// How many entries reached the target as actions.
pub fn dispatched_count(steps: &[BatchStep]) -> usize {
    steps
        .iter()
        .filter(|s| s.status == StepStatus::Dispatched)
        .count()
}

/// The error of a batch stopped at entry `failed_index` after `steps`
/// went out: how many actions reached the target, and, once any input did
/// (an earlier entry or part of the failed one), a partial action that must
/// not be sent again. A stop found by the check after the last entry has
/// `failed_index` equal to `count`.
pub fn interrupted(
    mut error: Error,
    steps: &[BatchStep],
    failed_index: usize,
    count: usize,
) -> Error {
    if !error.details.is_object() {
        error.details = json!({"adapter_details": error.details});
    }
    let dispatched = dispatched_count(steps);
    error.details["count"] = json!(count);
    error.details["dispatched_count"] = json!(dispatched);
    error.details["failed_index"] = json!(failed_index);
    error.details["steps"] = Value::Array(steps.iter().map(BatchStep::facts).collect());
    if dispatched > 0 || error.details["action_dispatched"] == true {
        error.details["action_dispatched"] = json!(true);
        let is_post_guard = error.details["phase"] == "post_action_guard";
        if is_post_guard {
            error.details["batch_state"] = json!(if failed_index >= count {
                "complete"
            } else {
                "partial"
            });
        } else {
            error.details["phase"] = json!("partial_action");
        }
        error.details["retry"] = json!("observe_only");
    }
    error
}

/// Milliseconds since the batch started.
pub struct BatchClock(Instant);

impl BatchClock {
    pub fn start() -> Self {
        BatchClock(Instant::now())
    }

    pub fn offset_ms(&self) -> u64 {
        self.0.elapsed().as_millis() as u64
    }
}

/// One entry handed to an adapter's delivery: an action as a one-off
/// request, or a pause.
pub enum Delivery {
    Act(Box<ActRequest>),
    Wait(Duration),
}

/// How an adapter sends one entry of a batch: an action returns its
/// outcome, a pause `None`.
#[async_trait::async_trait]
pub trait Deliver: Send {
    async fn deliver(&mut self, delivery: Delivery) -> Result<Option<ActOutcome>>;
}

/// Delivers the entries of `req` one after the other through `deliver`,
/// with nothing in between but the requested pauses. The state an action
/// returns is the state of the next. Stops at the first failure, which it
/// reports with [`interrupted`].
pub async fn run_sequence(
    req: &ActBatchRequest,
    deliver: &mut (impl Deliver + ?Sized),
) -> Result<ActBatchOutcome> {
    let clock = BatchClock::start();
    let mut state = req.state.clone();
    let mut changed_state = false;
    let mut steps = Vec::with_capacity(req.items.len());
    let mut foreground_switched = false;
    let mut focus_change_observed = None;
    for (index, item) in req.items.iter().enumerate() {
        let started_ms = clock.offset_ms();
        let delivery = match (item, req.act_request(item, state.clone())) {
            (BatchItem::Wait { ms }, _) => Delivery::Wait(Duration::from_millis(*ms)),
            (_, Some(act)) => Delivery::Act(Box::new(act)),
            (BatchItem::Act { .. }, None) => unreachable!("an action entry has a request"),
        };
        let outcome = match deliver.deliver(delivery).await {
            Ok(outcome) => outcome,
            Err(error) => return Err(interrupted(error, &steps, index, req.items.len())),
        };
        let mut step = BatchStep {
            index,
            op: item.op(),
            status: StepStatus::Waited,
            started_ms,
            ended_ms: clock.offset_ms(),
            input_class: None,
            input_path: None,
            fallback_reason: None,
            foreground_switched: false,
            detail: Value::Null,
        };
        if let Some(outcome) = outcome {
            step.status = StepStatus::Dispatched;
            step.input_class = Some(outcome.input_class);
            step.input_path = outcome.input_path;
            step.fallback_reason = outcome.fallback_reason;
            step.foreground_switched = outcome.foreground_switched;
            step.detail = outcome.detail;
            foreground_switched |= outcome.foreground_switched;
            focus_change_observed = match (focus_change_observed, outcome.focus_change_observed) {
                (Some(true), _) | (_, Some(true)) => Some(true),
                (Some(false), _) | (_, Some(false)) => Some(false),
                (None, None) => None,
            };
            if let Some(next) = outcome.state {
                state = next;
                changed_state = true;
            }
        }
        steps.push(step);
    }
    Ok(ActBatchOutcome {
        steps,
        foreground_switched,
        focus_change_observed,
        detail: json!({}),
        state: changed_state.then_some(state),
        verification: None,
    })
}

#[cfg(test)]
#[path = "batch_tests.rs"]
mod tests;
