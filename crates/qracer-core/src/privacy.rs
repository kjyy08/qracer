//! Sensitive data in evidence.
//!
//! Two things decide what of a step may be stored:
//!
//! - the session is *protected* (an explicit protection interval, or a
//!   private browsing window was seen): every free text of the step is
//!   withheld and only the fields of an allow list are kept;
//! - the action's element is a password or other secret field, or could not
//!   be classified before a value was sent to it: the typed value and every
//!   string that repeats it are withheld, and the adapter's detail is cut to
//!   the allow list.
//!
//! Nothing that is withheld leaves a trace of its content: no length, hash,
//! prefix or count of characters is stored, only the name of the field that
//! was withheld.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::adapter::Node;
use crate::evidence::StepRecord;

/// What stands in for a withheld value.
pub const REDACTED: &str = "[redacted]";

/// State word adapters put on a node that holds a secret (a password field).
pub const PROTECTED_STATE: &str = "protected";

/// State word the core puts on a node whose text it withheld.
pub const REDACTED_STATE: &str = "redacted";

const WITHHELD_MESSAGE: &str = "message withheld while sensitive data was protected";

/// Why privacy rules applied to a step or a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    /// `protect start` or `record mark --kind sensitive-start`.
    Explicit,
    /// A private browsing window was seen in the target.
    PrivateWindow,
    /// The action's element is a password or other secret field.
    SensitiveTarget,
    /// A value was sent to an element that could not be classified.
    TargetUnverified,
}

impl Reason {
    /// Whether the reason protects the whole session, not one field.
    pub fn is_interval(self) -> bool {
        matches!(self, Reason::Explicit | Reason::PrivateWindow)
    }
}

/// Privacy record of one step: why rules applied and which fields were
/// withheld. Never carries any part of the withheld content.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepPrivacy {
    pub reasons: BTreeSet<Reason>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub withheld: BTreeSet<String>,
}

impl StepPrivacy {
    pub fn of(reason: Reason) -> Self {
        StepPrivacy {
            reasons: BTreeSet::from([reason]),
            withheld: BTreeSet::new(),
        }
    }

    pub fn protected(&self) -> bool {
        self.reasons.iter().any(|r| r.is_interval())
    }

    /// Whether the step's element is a secret field or could not be
    /// classified, whatever interval it falls in.
    pub fn secret_target(&self) -> bool {
        self.reasons.iter().any(|r| !r.is_interval())
    }

    pub fn is_empty(&self) -> bool {
        self.reasons.is_empty()
    }
}

/// Whether a stored value is the stand-in for withheld content.
pub fn is_redacted(value: &Value) -> bool {
    value.as_str() == Some(REDACTED)
}

// ---------------------------------------------------------------------------
// Which nodes hold secrets

const EDITABLE_ROLES: [&str; 9] = [
    "textbox",
    "searchbox",
    "combobox",
    "textfield",
    "text_field",
    "textarea",
    "edit",
    "spinbutton",
    "securetextfield",
];

const SECURE_ROLES: [&str; 5] = [
    "securetextfield",
    "secure_text_field",
    "passwordfield",
    "password_field",
    "password",
];

/// Characters platforms use to mask a password field's value.
const MASK_CHARS: [char; 6] = ['•', '●', '∙', '⦁', '*', '·'];

/// Words that mark a field as a secret when they appear in its label. Short
/// words are matched as whole words only.
const SECRET_WORDS: [&str; 20] = [
    "password",
    "passwd",
    "passcode",
    "passphrase",
    "pass phrase",
    "one-time",
    "one time code",
    "verification code",
    "security code",
    "secret",
    "api key",
    "apikey",
    "access token",
    "card number",
    "credit card",
    "비밀번호",
    "패스워드",
    "인증번호",
    "보안코드",
    "주민등록번호",
];

const SECRET_WORDS_SPACED: [&str; 5] = ["인증 번호", "보안 코드", "카드번호", "카드 번호", "암호"];

const SECRET_TOKENS: [&str; 6] = ["pin", "otp", "cvv", "cvc", "ssn", "token"];

/// Platform identifiers that mark a secret field (`autocomplete` tokens of a
/// web input, the subrole of a macOS field, the type of an input).
const SECRET_PLATFORM: [&str; 10] = [
    "password",
    "current-password",
    "new-password",
    "one-time-code",
    "cc-number",
    "cc-csc",
    "cc-exp",
    "axsecuretextfield",
    "securetextfield",
    "secure",
];

struct Parts<'a> {
    role: &'a str,
    name: Option<&'a str>,
    value: Option<&'a str>,
    states: Vec<&'a str>,
    platform: Option<&'a Value>,
}

fn label_is_secret(label: &str) -> bool {
    let lower = label.to_lowercase();
    if SECRET_WORDS.iter().any(|w| lower.contains(w))
        || SECRET_WORDS_SPACED.iter().any(|w| lower.contains(w))
    {
        return true;
    }
    lower
        .split(|c: char| !c.is_alphanumeric())
        .any(|token| SECRET_TOKENS.contains(&token))
}

fn masked(value: &str) -> bool {
    let trimmed = value.trim();
    !trimmed.is_empty() && trimmed.chars().all(|c| MASK_CHARS.contains(&c))
}

fn platform_is_secret(platform: &Value) -> bool {
    let Some(map) = platform.as_object() else {
        return false;
    };
    map.iter().any(|(key, value)| match value {
        Value::Bool(true) => matches!(key.as_str(), "is_password" | "password" | "secure"),
        Value::String(text) => {
            let lower = text.to_lowercase();
            matches!(
                key.as_str(),
                "subrole" | "role" | "type" | "input_type" | "autocomplete" | "control_type"
            ) && lower
                .split_whitespace()
                .any(|token| SECRET_PLATFORM.contains(&token))
        }
        _ => false,
    })
}

fn parts_are_secret(parts: &Parts<'_>) -> bool {
    if parts.states.contains(&PROTECTED_STATE) {
        return true;
    }
    let role = parts.role.to_ascii_lowercase();
    if SECURE_ROLES.contains(&role.as_str()) {
        return true;
    }
    if parts.platform.is_some_and(platform_is_secret) {
        return true;
    }
    if !EDITABLE_ROLES.contains(&role.as_str()) {
        return false;
    }
    parts.value.is_some_and(masked) || parts.name.is_some_and(label_is_secret)
}

/// Whether `node` holds a secret: a password or secure field, a field whose
/// value is masked, or an editable field labelled as a password, PIN,
/// one-time code, card number or similar. When in doubt the answer is yes.
pub fn is_sensitive(node: &Node) -> bool {
    parts_are_secret(&Parts {
        role: &node.role,
        name: node.name.as_deref(),
        value: node.value.as_deref(),
        states: node.states.iter().map(String::as_str).collect(),
        platform: node.platform.as_ref(),
    })
}

fn value_parts(node: &Value) -> Parts<'_> {
    Parts {
        role: node["role"].as_str().unwrap_or_default(),
        name: node["name"].as_str(),
        value: node["value"].as_str(),
        states: node["states"]
            .as_array()
            .map(|s| s.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default(),
        platform: node.get("platform"),
    }
}

/// Window titles and labels that mark a private browsing window.
const PRIVATE_TITLES: [&str; 8] = [
    "private browsing",
    "private window",
    "incognito",
    "inprivate",
    "시크릿 모드",
    "시크릿",
    "개인 정보 보호 브라우징",
    "비공개 브라우징",
];

const PRIVATE_LABEL_ROLES: [&str; 4] = ["button", "image", "text", "statictext"];

/// Whether a native window tree shows a private browsing window: its title
/// or a toolbar label names private browsing. Only window trees are
/// checked; a web page's own text never counts.
pub fn shows_private_window(root: &Node) -> bool {
    if !matches!(root.role.as_str(), "window" | "application" | "dialog") {
        return false;
    }
    let title_says = |node: &Node| {
        node.name.as_deref().is_some_and(|name| {
            let lower = name.to_lowercase();
            PRIVATE_TITLES.iter().any(|t| lower.contains(t))
        })
    };
    if title_says(root) {
        return true;
    }
    let mut found = false;
    visit_depth(root, 0, &mut |node, depth| {
        if found {
            return;
        }
        if depth <= 1 && matches!(node.role.as_str(), "window" | "dialog") && title_says(node) {
            found = true;
        }
        if depth <= 6
            && PRIVATE_LABEL_ROLES.contains(&node.role.as_str())
            && node.name.as_deref().is_some_and(|name| {
                let lower = name.trim().to_lowercase();
                PRIVATE_TITLES.contains(&lower.as_str())
            })
        {
            found = true;
        }
    });
    found
}

fn visit_depth(node: &Node, depth: usize, visit: &mut impl FnMut(&Node, usize)) {
    visit(node, depth);
    for child in &node.children {
        visit_depth(child, depth + 1, visit);
    }
}

// ---------------------------------------------------------------------------
// Trees

fn redact_subtree_text(node: &mut Node) {
    if node.name.is_some() {
        node.name = Some(REDACTED.to_owned());
    }
    if node.value.is_some() {
        node.value = Some(REDACTED.to_owned());
    }
    for child in &mut node.children {
        redact_subtree_text(child);
    }
}

fn mark_redacted(states: &mut Vec<String>) {
    if !states.iter().any(|s| s == REDACTED_STATE) {
        states.push(REDACTED_STATE.to_owned());
    }
}

/// Withholds the value of every sensitive node and all text below it. The
/// sensitive node keeps its own label. Its value is replaced whether it was
/// empty or not, so not even emptiness is kept. Returns whether anything was
/// sensitive.
pub fn redact_sensitive(node: &mut Node) -> bool {
    if is_sensitive(node) {
        node.value = Some(REDACTED.to_owned());
        mark_redacted(&mut node.states);
        for child in &mut node.children {
            redact_subtree_text(child);
        }
        return true;
    }
    let mut any = false;
    for child in &mut node.children {
        any |= redact_sensitive(child);
    }
    any
}

/// Withholds all text of a tree: names, values and platform identifiers.
/// Roles, states, bounds, actions and regions stay, so the structure can
/// still be read.
pub fn strip_text(node: &mut Node) {
    redact_subtree_text(node);
    node.platform = None;
    for child in &mut node.children {
        strip_text(child);
    }
}

fn redact_value_subtree(node: &mut Value) {
    for key in ["name", "value"] {
        if node.get(key).is_some_and(|v| !v.is_null()) {
            node[key] = Value::from(REDACTED);
        }
    }
    if let Some(children) = node.get_mut("children").and_then(Value::as_array_mut) {
        for child in children {
            redact_value_subtree(child);
        }
    }
}

fn mark_value_redacted(node: &mut Value) {
    let states = node.as_object_mut().map(|o| {
        o.entry("states")
            .or_insert_with(|| Value::Array(Vec::new()))
    });
    if let Some(Value::Array(states)) = states
        && !states.iter().any(|s| s == REDACTED_STATE)
    {
        states.push(Value::from(REDACTED_STATE));
    }
}

/// [`redact_sensitive`] on the JSON form of a tree (nodes with `ref`).
/// Returns the number of sensitive nodes.
pub fn redact_sensitive_value(node: &mut Value) -> usize {
    if !node.is_object() {
        return 0;
    }
    if parts_are_secret(&value_parts(node)) {
        node["value"] = Value::from(REDACTED);
        mark_value_redacted(node);
        if let Some(children) = node.get_mut("children").and_then(Value::as_array_mut) {
            for child in children {
                redact_value_subtree(child);
            }
        }
        return 1;
    }
    node.get_mut("children")
        .and_then(Value::as_array_mut)
        .map_or(0, |children| {
            children.iter_mut().map(redact_sensitive_value).sum()
        })
}

/// [`strip_text`] on the JSON form of a tree.
pub fn strip_text_value(node: &mut Value) {
    redact_value_subtree(node);
    strip_platform(node);
}

fn strip_platform(node: &mut Value) {
    if let Some(object) = node.as_object_mut() {
        object.remove("platform");
    }
    if let Some(children) = node.get_mut("children").and_then(Value::as_array_mut) {
        for child in children {
            strip_platform(child);
        }
    }
}

/// Applies the rules to a stored snapshot (`{"root": <tree>, ...}`): the
/// values of sensitive nodes are always withheld, and while the session is
/// protected all text is. The snapshot then names why, never what.
pub fn sanitize_snapshot(snapshot: &mut Value, protection: &BTreeSet<Reason>) {
    let Some(root) = snapshot.get_mut("root") else {
        return;
    };
    let sensitive = redact_sensitive_value(root);
    let protected = protection.iter().any(|r| r.is_interval());
    if protected {
        strip_text_value(root);
    }
    if sensitive > 0 || protected {
        let mut reasons: BTreeSet<Reason> = protection
            .iter()
            .copied()
            .filter(|r| r.is_interval())
            .collect();
        if sensitive > 0 {
            reasons.insert(Reason::SensitiveTarget);
        }
        snapshot["privacy"] = serde_json::json!({
            "reasons": reasons,
            "text_withheld": protected,
            "sensitive_nodes": sensitive,
        });
    }
}

/// Whether a stored snapshot had its text withheld.
pub fn snapshot_text_withheld(snapshot: &Value) -> bool {
    snapshot["privacy"]["text_withheld"] == true
}

// ---------------------------------------------------------------------------
// Steps

/// Request fields kept while the session is protected. Everything else
/// (values, expectations, screenshot points) is withheld.
const PROTECTED_REQUEST: &[&str] = &[
    "session",
    "request_id",
    "ref",
    "op",
    "input",
    "within_ms",
    "require_effect",
    "no_fallback",
    "allow_foreground",
    "scroll",
    "actions[].op",
    "actions[].ref",
    "actions[].input",
    "actions[].ms",
    "actions[].scroll",
    "scene.id",
    "scene.step",
    "scene.steps",
    "scene.def",
    "scene.dry_run",
    "scene.fallback_of",
    "scene.qracer",
    "scene.run",
    "after",
    "max_nodes",
    "depth",
    "scope",
    "diff",
    "allow_system_capture",
    "settle.attempts",
    "settle.elapsed_ms",
    "settle.within_ms",
    "settle.limit_scope",
    "settle.observation_ms",
    "settle.overrun_ms",
    "action",
    "label",
    "via",
    "kind",
    "switch",
    "link_session.session",
    "link_session.pid",
    "link_session.evidence_dir",
];

/// Request fields withheld when the action's element is a secret field.
const SECRET_REQUEST: &[&str] = &["value"];

/// Fields of each `actions[]` entry withheld when an element of the batch
/// is a secret field or could not be classified.
const SECRET_ENTRY: &[&str] = &["value"];

/// Adapter and daemon detail kept whenever privacy rules apply. They are
/// delivery and outcome facts; none carries typed text, screen text or
/// pointer positions.
const DETAIL: &[&str] = &[
    "delivery.request_id",
    "delivery.dispatch_invoked",
    "delivery.status",
    "delivery.retry",
    "delivery.requested_at",
    "delivery.requested_mono_ms",
    "delivery.dispatch_requested_at",
    "delivery.dispatch_requested_mono_ms",
    "delivery.adapter_returned_at",
    "delivery.adapter_returned_mono_ms",
    "delivery.completed_at",
    "delivery.completed_mono_ms",
    "delivery.condition_status",
    "delivery.condition_observed_at",
    "delivery.condition_observed_mono_ms",
    "reobservation.after",
    "reobservation.action_sent",
    "reobservation.history_source",
    "reobservation.status",
    "effect_timing.dispatch_requested_at",
    "effect_timing.first_confirmation_at",
    "effect_timing.latency_upper_bound_ms",
    "effect_timing.basis",
    "observed_at",
    "phase",
    "retry",
    "action_dispatched",
    "reason",
    "next",
    "interventions[].kind",
    "interventions[].basis",
    "interventions[].seq",
    "interventions[].events",
    "interventions[].unix_ms",
    "interventions[].input_watch",
    "observed_generation",
    "resumed",
    "paused",
    "intervention.kind",
    "intervention.basis",
    "intervention.seq",
    "intervention.events",
    "intervention.unix_ms",
    "intervention.input_watch",
    "ax_cache",
    "active",
    "activated",
    "tabs[].tab",
    "tabs[].opener",
    "tabs[].closed",
    "session",
    "pid",
    "evidence_dir",
    "tab_closed",
    "opened_tabs[].tab",
    "opened_tabs[].opener",
    "text_delivery",
    "selection",
    "read_back",
    "verified",
    "value_unchanged",
    "timing_ms",
    "ax_error",
    "input_source",
    "synthetic_activation",
    "matches",
    "protection",
    "mouse_entered_sent",
    "hover_observation.dispatched_moves",
    "hover_observation.mouse_entered_sent",
    "hover_observation.ax_changed",
    "hover_observation.tooltip_or_help_observed",
    "hover_observation.real_pointer_moved",
    "batch.count",
    "batch.dispatched_count",
    "batch.steps[].index",
    "batch.steps[].op",
    "batch.steps[].status",
    "batch.steps[].started_ms",
    "batch.steps[].ended_ms",
    "batch.steps[].input_class",
    "batch.steps[].input_path",
    "batch.steps[].fallback_reason",
    "batch.steps[].foreground_switched",
    "batch.steps[].detail.window_order_samples[].stage",
    "batch.steps[].detail.window_order_samples[].index",
    "batch.steps[].detail.window_order_samples[].t_ms",
    "batch.steps[].detail.window_order_samples[].window_raised",
    "batch.steps[].detail.window_order_samples[].overtaken_frontmost_windows",
    "batch.steps[].detail.window_order_samples[].raised_target_windows",
    "guard.window_raised",
    "guard.frontmost.before",
    "guard.frontmost.after",
    "guard.key_focus.before",
    "guard.key_focus.after",
    "guard.pointer_moved_px",
    "guard.owner_pointer_events",
    "guard.global_input_events",
    "guard.input_watch",
    "guard.input_watch_covers_op",
    "guard.window_order.overtaken_frontmost_windows",
    "guard.window_order.raised_target_windows",
    "set_focus_guard.window_raised",
    "set_focus_guard.front_switched",
    "set_focus_guard.focus_taken",
    "set_focus_guard.overtaken_frontmost_windows",
    "set_focus_guard.raised_target_windows",
    "window_order_samples[].stage",
    "window_order_samples[].index",
    "window_order_samples[].t_ms",
    "window_order_samples[].window_raised",
    "window_order_samples[].overtaken_frontmost_windows",
    "window_order_samples[].raised_target_windows",
];

/// Error details kept whenever privacy rules apply.
const ERROR_DETAILS: &[&str] = &[
    "action_dispatched",
    "index",
    "phase",
    "retry",
    "condition_status",
    "met",
    "settle.attempts",
    "settle.elapsed_ms",
    "settle.within_ms",
    "settle.limit_scope",
    "settle.observation_ms",
    "settle.overrun_ms",
    "generation",
    "seq",
    "session",
    "request_id",
    "reason",
    "delivery.request_id",
    "delivery.dispatch_invoked",
    "delivery.status",
    "delivery.retry",
    "delivery.requested_at",
    "delivery.requested_mono_ms",
    "delivery.dispatch_requested_at",
    "delivery.dispatch_requested_mono_ms",
    "delivery.adapter_returned_at",
    "delivery.adapter_returned_mono_ms",
    "delivery.completed_at",
    "delivery.completed_mono_ms",
    "delivery.condition_status",
    "delivery.condition_observed_at",
    "delivery.condition_observed_mono_ms",
    "previous_seq",
    "after",
    "next",
    "interventions[].kind",
    "interventions[].basis",
    "interventions[].seq",
    "interventions[].events",
    "interventions[].unix_ms",
    "interventions[].input_watch",
    "observed_generation",
    "resumed",
    "paused",
    "intervention.kind",
    "intervention.basis",
    "intervention.seq",
    "intervention.events",
    "intervention.unix_ms",
    "intervention.input_watch",
    "text_delivery",
    "selection",
    "read_back",
    "verified",
    "value_unchanged",
    "timing_ms",
    "ax_error",
    "input_source",
    "synthetic_activation",
    "matches",
    "protection",
    "tab",
    "open_tabs[].tab",
    "open_tabs[].opener",
    "tabs[].tab",
    "tabs[].opener",
    "tabs[].closed",
    "count",
    "dispatched_count",
    "failed_index",
    "batch_state",
    "steps[].index",
    "steps[].op",
    "steps[].status",
    "steps[].started_ms",
    "steps[].ended_ms",
    "steps[].input_class",
    "steps[].input_path",
    "steps[].fallback_reason",
    "steps[].foreground_switched",
    "steps[].detail.window_order_samples[].stage",
    "steps[].detail.window_order_samples[].index",
    "steps[].detail.window_order_samples[].t_ms",
    "steps[].detail.window_order_samples[].window_raised",
    "steps[].detail.window_order_samples[].overtaken_frontmost_windows",
    "steps[].detail.window_order_samples[].raised_target_windows",
    "guard.window_raised",
    "guard.frontmost.before",
    "guard.frontmost.after",
    "guard.key_focus.before",
    "guard.key_focus.after",
    "guard.pointer_moved_px",
    "guard.owner_pointer_events",
    "guard.global_input_events",
    "guard.input_watch",
    "guard.input_watch_covers_op",
    "guard.window_order.overtaken_frontmost_windows",
    "guard.window_order.raised_target_windows",
    "set_focus_guard.window_raised",
    "set_focus_guard.front_switched",
    "set_focus_guard.focus_taken",
    "set_focus_guard.overtaken_frontmost_windows",
    "set_focus_guard.raised_target_windows",
    "window_order_samples[].stage",
    "window_order_samples[].index",
    "window_order_samples[].t_ms",
    "window_order_samples[].window_raised",
    "window_order_samples[].overtaken_frontmost_windows",
    "window_order_samples[].raised_target_windows",
    "prior_error.code",
    "prior_error.reason",
    "prior_error.phase",
    "detail.cleared_by",
    "detail.verified",
    "detail.stale",
    "detail.guard.window_raised",
    "detail.guard.frontmost.before",
    "detail.guard.frontmost.after",
    "detail.guard.key_focus.before",
    "detail.guard.key_focus.after",
    "detail.guard.pointer_moved_px",
    "detail.guard.owner_pointer_events",
    "detail.guard.global_input_events",
    "detail.guard.input_watch",
    "detail.guard.input_watch_covers_op",
    "detail.guard.window_order.overtaken_frontmost_windows",
    "detail.guard.window_order.raised_target_windows",
    "detail.steps[].index",
    "detail.steps[].op",
    "detail.steps[].status",
    "detail.steps[].started_ms",
    "detail.steps[].ended_ms",
    "detail.steps[].input_class",
    "detail.steps[].input_path",
    "detail.steps[].fallback_reason",
    "detail.steps[].foreground_switched",
    "detail.steps[].detail.window_order_samples[].stage",
    "detail.steps[].detail.window_order_samples[].index",
    "detail.steps[].detail.window_order_samples[].t_ms",
    "detail.steps[].detail.window_order_samples[].window_raised",
    "detail.steps[].detail.window_order_samples[].overtaken_frontmost_windows",
    "detail.steps[].detail.window_order_samples[].raised_target_windows",
    "detail.partial_detail.cleared_by",
    "detail.partial_detail.verified",
    "detail.partial_detail.stale",
    "detail.partial_detail.set_focus_guard.window_raised",
    "detail.partial_detail.set_focus_guard.front_switched",
    "detail.partial_detail.set_focus_guard.focus_taken",
    "detail.partial_detail.set_focus_guard.overtaken_frontmost_windows",
    "detail.partial_detail.set_focus_guard.raised_target_windows",
    "detail.partial_detail.window_order_samples[].stage",
    "detail.partial_detail.window_order_samples[].index",
    "detail.partial_detail.window_order_samples[].t_ms",
    "detail.partial_detail.window_order_samples[].window_raised",
    "detail.partial_detail.window_order_samples[].overtaken_frontmost_windows",
    "detail.partial_detail.window_order_samples[].raised_target_windows",
    "detail.set_focus_guard.window_raised",
    "detail.set_focus_guard.front_switched",
    "detail.set_focus_guard.focus_taken",
    "detail.set_focus_guard.overtaken_frontmost_windows",
    "detail.set_focus_guard.raised_target_windows",
    "detail.window_order_samples[].stage",
    "detail.window_order_samples[].index",
    "detail.window_order_samples[].t_ms",
    "detail.window_order_samples[].window_raised",
    "detail.window_order_samples[].overtaken_frontmost_windows",
    "detail.window_order_samples[].raised_target_windows",
];

/// Verification fields kept whenever privacy rules apply (`value_after`
/// is screen text and is withheld).
const VERIFICATION: &[&str] = &[
    "verdict",
    "basis",
    "tree_changed",
    "focus_changed",
    "global_input_events",
    "effect",
    "effect_basis",
    "effect_window_ms",
    "settle.attempts",
    "settle.elapsed_ms",
    "settle.within_ms",
    "settle.limit_scope",
    "settle.observation_ms",
    "settle.overrun_ms",
];

/// Safe non-text sample paths extracted from a step's `detail` when building
/// batch error facts or filtering evidence.
const WINDOW_ORDER_SAMPLE_PATHS: &[&str] = &[
    "window_order_samples[].stage",
    "window_order_samples[].index",
    "window_order_samples[].t_ms",
    "window_order_samples[].window_raised",
    "window_order_samples[].overtaken_frontmost_windows",
    "window_order_samples[].raised_target_windows",
];

/// Returns only the privacy-safe `window_order_samples` fields from `detail`,
/// or `Value::Null` when none are present.
pub(crate) fn keep_window_order_samples(detail: &Value) -> Value {
    keep_paths(detail, WINDOW_ORDER_SAMPLE_PATHS)
}

/// Returns a copy of `value` with only the fields `paths` name. A path is
/// `key`, `key.sub` or `list[].sub` (the field of every item of a list).
/// A field a path names keeps only facts ([`facts_only`]), at any depth;
/// a field with parts of other kinds is named part by part. A number,
/// boolean or null where a path expects an object or list carries no text
/// and is kept.
fn keep_paths(value: &Value, paths: &[&str]) -> Value {
    let Some(object) = value.as_object() else {
        return Value::Null;
    };
    let mut out = Map::new();
    for path in paths {
        let (head, rest) = match path.split_once('.') {
            Some((head, rest)) => (head, Some(rest)),
            None => (*path, None),
        };
        let (key, list) = match head.strip_suffix("[]") {
            Some(key) => (key, true),
            None => (head, false),
        };
        let Some(field) = object.get(key) else {
            continue;
        };
        let kept = match (rest, list) {
            (Some(_), _) if field.is_number() || field.is_boolean() || field.is_null() => {
                out.insert(key.to_owned(), field.clone());
                continue;
            }
            (None, _) => {
                out.insert(key.to_owned(), facts_only(field));
                continue;
            }
            (Some(rest), false) => {
                let sub = keep_paths(field, &[rest]);
                merge(out.get(key), sub)
            }
            (Some(rest), true) => {
                let Some(items) = field.as_array() else {
                    continue;
                };
                let previous = out.get(key).and_then(Value::as_array);
                Value::Array(
                    items
                        .iter()
                        .enumerate()
                        .map(|(i, item)| {
                            merge(previous.and_then(|p| p.get(i)), keep_paths(item, &[rest]))
                        })
                        .collect(),
                )
            }
        };
        if !kept.is_null() {
            out.insert(key.to_owned(), kept);
        }
    }
    if out.is_empty() {
        Value::Null
    } else {
        Value::Object(out)
    }
}

/// Longest string kept as a code.
const MAX_CODE: usize = 128;

/// Whether `text` is a code, an identifier, a time or a local path rather
/// than free text: no whitespace (paths aside), ASCII only, short.
fn is_code(text: &str) -> bool {
    let path = text.starts_with('/')
        || (text.as_bytes().get(1) == Some(&b':')
            && matches!(text.as_bytes().get(2), Some(b'\\' | b'/')));
    let limit = if path { 4096 } else { MAX_CODE };
    !text.is_empty()
        && text.len() <= limit
        && text.chars().all(|c| {
            c.is_ascii_alphanumeric()
                || matches!(c, '_' | '-' | '.' | ':' | '+' | '/' | '@' | '#')
                || (path && (c == ' ' || c == '\\'))
        })
}

/// `value` with every string that is not a code ([`is_code`]) replaced by
/// [`REDACTED`]; numbers, booleans and null are kept, objects and lists
/// part by part.
fn facts_only(value: &Value) -> Value {
    match value {
        Value::String(text) if is_code(text) || text == REDACTED => value.clone(),
        Value::String(_) => Value::from(REDACTED),
        Value::Array(items) => Value::Array(items.iter().map(facts_only).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, item)| (key.clone(), facts_only(item)))
                .collect(),
        ),
        _ => value.clone(),
    }
}

fn merge(previous: Option<&Value>, next: Value) -> Value {
    match (previous, next) {
        (Some(Value::Object(a)), Value::Object(b)) => {
            let mut a = a.clone();
            for (key, value) in b {
                let merged = merge(a.get(&key), value);
                a.insert(key, merged);
            }
            Value::Object(a)
        }
        (Some(Value::Array(a)), Value::Array(b)) if a.len() == b.len() => Value::Array(
            a.iter()
                .zip(b)
                .map(|(previous, next)| merge(Some(previous), next))
                .collect(),
        ),
        (Some(previous), Value::Null) => previous.clone(),
        (_, next) => next,
    }
}

/// Strings a step must not repeat: the typed value, the strings inside it
/// when it is a JSON object (text actions send their parts that way), and a
/// `ref` that is not an element ref (an address given there). Every length
/// counts, a single character included.
fn secrets_of(request: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let entries = request["actions"].as_array().into_iter().flatten();
    for value in std::iter::once(request)
        .chain(entries)
        .filter_map(|v| v["value"].as_str())
    {
        out.push(value.to_owned());
        if let Ok(Value::Object(parts)) = serde_json::from_str::<Value>(value) {
            collect_strings(&Value::Object(parts), &mut out);
        }
    }
    let refs = std::iter::once(request)
        .chain(request["actions"].as_array().into_iter().flatten())
        .filter_map(|v| v["ref"].as_str())
        .filter(|text| text.parse::<crate::session::ElementRef>().is_err());
    out.extend(refs.map(str::to_owned));
    out.retain(|s| s != REDACTED && !s.is_empty());
    out.sort();
    out.dedup();
    out
}

/// `secrets` and the parts of each between `+` signs: an error about a key
/// such as `SECRET+A` names its modifier part alone.
fn with_parts(mut secrets: Vec<String>) -> Vec<String> {
    let parts: Vec<String> = secrets
        .iter()
        .filter(|secret| secret.contains('+'))
        .flat_map(|secret| secret.split('+'))
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(str::to_owned)
        .collect();
    secrets.extend(parts);
    secrets.sort();
    secrets.dedup();
    secrets
}

/// Secrets shorter than this are looked for as whole strings in recorded
/// facts (a status such as `"adapter_returned"` contains most single
/// letters), and as parts of any free text, expectation or reason.
const SHORT_SECRET: usize = 3;

/// How a string is compared with the secrets.
#[derive(Clone, Copy)]
enum Match {
    /// Free text, expectations and selectors: a secret of any length
    /// anywhere in the string.
    Anywhere,
    /// Recorded facts: a secret of [`SHORT_SECRET`] or more characters
    /// anywhere in the string, a shorter one as the whole (trimmed) string.
    Facts,
}

fn leaks(text: &str, secrets: &[String], how: Match) -> bool {
    text != REDACTED
        && secrets.iter().any(|secret| match how {
            Match::Facts if secret.chars().count() < SHORT_SECRET => {
                text == secret || text.trim() == secret.trim()
            }
            _ => text.contains(secret.as_str()),
        })
}

/// Whether any string in `value` repeats a secret.
fn repeats(value: &Value, secrets: &[String], how: Match) -> bool {
    match value {
        Value::String(text) => leaks(text, secrets, how),
        Value::Array(items) => items.iter().any(|item| repeats(item, secrets, how)),
        Value::Object(map) => map.values().any(|item| repeats(item, secrets, how)),
        _ => false,
    }
}

fn collect_strings(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::String(s) => out.push(s.clone()),
        Value::Array(items) => items.iter().for_each(|v| collect_strings(v, out)),
        Value::Object(map) => map.values().for_each(|v| collect_strings(v, out)),
        _ => {}
    }
}

/// Replaces every string that repeats one of `secrets` as recorded facts
/// do ([`Match::Facts`]). Returns whether anything was replaced.
fn scrub(value: &mut Value, secrets: &[String]) -> bool {
    match value {
        Value::String(text) if leaks(text, secrets, Match::Facts) => {
            *text = REDACTED.to_owned();
            true
        }
        Value::Array(items) => items
            .iter_mut()
            .fold(false, |any, item| scrub(item, secrets) | any),
        Value::Object(map) => map
            .values_mut()
            .fold(false, |any, item| scrub(item, secrets) | any),
        _ => false,
    }
}

fn withhold_fields(request: &mut Value, fields: &[&str], withheld: &mut BTreeSet<String>) {
    let Some(object) = request.as_object_mut() else {
        return;
    };
    for field in fields {
        if let Some(value) = object.get_mut(*field)
            && !is_redacted(value)
        {
            *value = Value::from(REDACTED);
            withheld.insert(format!("request.{field}"));
        }
    }
}

fn withhold_entry_fields(request: &mut Value, fields: &[&str], withheld: &mut BTreeSet<String>) {
    let Some(entries) = request.get_mut("actions").and_then(Value::as_array_mut) else {
        return;
    };
    for entry in entries.iter_mut().filter_map(Value::as_object_mut) {
        for field in fields {
            if let Some(value) = entry.get_mut(*field)
                && !is_redacted(value)
            {
                *value = Value::from(REDACTED);
                withheld.insert(format!("request.actions[].{field}"));
            }
        }
    }
}

fn withhold_all_but(request: &mut Value, keep: &[&str], withheld: &mut BTreeSet<String>) {
    let kept = keep_paths(request, keep);
    let Some(object) = request.as_object_mut() else {
        return;
    };
    let kept = kept.as_object().cloned().unwrap_or_default();
    for (key, value) in object.iter_mut() {
        match kept.get(key) {
            Some(k) if k == value => {}
            Some(k) => {
                *value = k.clone();
                withheld.insert(format!("request.{key}"));
            }
            None if !is_redacted(value) => {
                *value = Value::from(REDACTED);
                withheld.insert(format!("request.{key}"));
            }
            None => {}
        }
    }
}

fn cut(slot: &mut Option<Value>, keep: &[&str], name: &str, withheld: &mut BTreeSet<String>) {
    let Some(value) = slot.as_ref() else {
        return;
    };
    let kept = keep_paths(value, keep);
    if kept != *value {
        withheld.insert(name.to_owned());
    }
    *slot = Some(kept).filter(|v| !v.is_null());
}

/// Applies the privacy rules of `step.privacy` to the step. Idempotent:
/// applying it to a sanitized step changes nothing. A step without privacy
/// reasons is left as it is.
pub fn sanitize_step(step: &mut StepRecord) {
    sanitize_step_with(step, Vec::new());
}

/// Applies the privacy rules of the action whose request is `action` to a
/// step that follows it (its condition check or effect observation): the
/// step gets the action's reasons, and nothing in it may repeat the value
/// the action sent.
pub fn follow_action(step: &mut StepRecord, action: &Value, privacy: &StepPrivacy) {
    if privacy.is_empty() {
        return;
    }
    step.privacy
        .get_or_insert_with(StepPrivacy::default)
        .reasons
        .extend(privacy.reasons.iter().copied());
    sanitize_step_with(step, secrets_of(action));
}

/// What a reply to the agent may show of an action on a secret field (or
/// one that could not be classified): the adapter's detail and the
/// verification are cut to the allow list, and nothing may repeat the
/// value the action sent. A protected interval does not change replies,
/// since the agent still has to read the screen.
pub fn withhold_from_reply(action: &Value, detail: &mut Value, verification: &mut Value) {
    let secrets = secrets_of(action);
    *detail = keep_paths(detail, DETAIL);
    *verification = keep_paths(verification, VERIFICATION);
    scrub(detail, &secrets);
    scrub(verification, &secrets);
}

/// The error returned to the agent for such an action keeps the same error
/// details as the record ([`ERROR_DETAILS`]) and repeats no part of the
/// value it sent; a message that contains the value at all is replaced.
pub fn withhold_from_error(action: &Value, error: &mut crate::Error) {
    let secrets = with_parts(secrets_of(action));
    if leaks(&error.message, &secrets, Match::Anywhere) {
        error.message = WITHHELD_MESSAGE.to_owned();
    }
    let mut details = keep_paths(&error.details, ERROR_DETAILS);
    keep_static_guidance(&error.details, &mut details);
    error.details = details;
    scrub(&mut error.details, &secrets);
}

/// Copies from `original` into `kept` the error details that are qracer's
/// own fixed guidance rather than data: an action name, the actions that
/// take a screenshot point and the static point hint. Any other value under
/// these keys stays withheld.
fn keep_static_guidance(original: &Value, kept: &mut Value) {
    let Some(source) = original.as_object() else {
        return;
    };
    let point_ops = Value::from(crate::adapter::ActionOp::point_ops());
    let fixed = [
        (
            "op",
            source.get("op").filter(|op| {
                op.as_str()
                    .is_some_and(|text| crate::adapter::ActionOp::parse(text).is_ok())
            }),
        ),
        (
            "point_ops",
            source.get("point_ops").filter(|ops| **ops == point_ops),
        ),
        (
            "hint",
            source
                .get("hint")
                .filter(|hint| hint.as_str() == Some(crate::adapter::POINT_TARGET_HINT)),
        ),
    ];
    for (key, value) in fixed {
        let Some(value) = value else {
            continue;
        };
        if !kept.is_object() {
            *kept = Value::Object(Map::new());
        }
        kept[key] = value.clone();
    }
}

/// The error returned to the agent for an action stored under `privacy`.
/// Under any privacy rule the details keep the allow list; while the
/// session is protected the message is withheld too, as in the record.
pub fn withhold_from_action_error(action: &Value, privacy: &StepPrivacy, error: &mut crate::Error) {
    if privacy.is_empty() {
        return;
    }
    withhold_from_error(action, error);
    if privacy.protected() {
        error.message = WITHHELD_MESSAGE.to_owned();
    }
}

/// Gives a step that reobserves an earlier action (`wait --after`) that
/// action's privacy reasons, so a protected action keeps its protection
/// when it is reobserved after the interval ended. When the action's
/// expectation was withheld from its record, the reobservation withholds
/// it too, whatever the reasons.
pub fn inherit(step: &mut StepRecord, action: &StepPrivacy, expectation_withheld: bool) {
    if action.is_empty() && !expectation_withheld {
        return;
    }
    let privacy = step.privacy.get_or_insert_with(StepPrivacy::default);
    privacy.reasons.extend(action.reasons.iter().copied());
    if privacy.reasons.is_empty() {
        privacy.reasons.insert(Reason::TargetUnverified);
    }
    if !expectation_withheld {
        return;
    }
    if let Some(expect) = step.request.get_mut("expect")
        && !is_redacted(expect)
    {
        *expect = Value::from(REDACTED);
        privacy.withheld.insert("request.expect".to_owned());
    }
    if let Some(condition) = step.condition.as_mut()
        && !is_redacted(&condition.expectation)
    {
        condition.expectation = Value::from(REDACTED);
        privacy.withheld.insert("condition.expectation".to_owned());
    }
}

/// Fields that name a tab (`t1`, `t2`, …) wherever privacy rules apply. A
/// URL or title given where a label belongs has no spaces and would pass as
/// a code, so only a label is kept there.
const TAB_LABEL_FIELDS: &[&str] = &["switch", "tab", "opener", "active"];

/// Whether `text` is a tab label as the adapters number them (`t1`, `t2`, …).
fn is_tab_label(text: &str) -> bool {
    text.strip_prefix('t').is_some_and(|number| {
        !number.is_empty() && number.len() <= 9 && number.bytes().all(|b| b.is_ascii_digit())
    })
}

/// Withholds every string in a [`TAB_LABEL_FIELDS`] field of `value`, at any
/// depth, that is not a tab label. Returns whether anything was withheld.
fn withhold_non_labels(value: Option<&mut Value>) -> bool {
    match value {
        Some(Value::Object(map)) => map.iter_mut().fold(false, |any, (key, item)| {
            let changed = match item {
                Value::String(text)
                    if TAB_LABEL_FIELDS.contains(&key.as_str())
                        && text != REDACTED
                        && !is_tab_label(text) =>
                {
                    *item = Value::from(REDACTED);
                    true
                }
                other => withhold_non_labels(Some(other)),
            };
            any | changed
        }),
        Some(Value::Array(items)) => items
            .iter_mut()
            .fold(false, |any, item| withhold_non_labels(Some(item)) | any),
        _ => false,
    }
}

/// Withholds a request's `ref` and the `ref` of its `actions[]` entries
/// unless they are element refs (`@<generation>:e<n>`): an address or other
/// text given there would pass as a code.
fn withhold_non_refs(request: &mut Value, withheld: &mut BTreeSet<String>) {
    let is_ref = |value: &Value| {
        value.as_str().is_none_or(|text| {
            text == REDACTED || text.parse::<crate::session::ElementRef>().is_ok()
        })
    };
    if let Some(value) = request.get_mut("ref")
        && !is_ref(value)
    {
        *value = Value::from(REDACTED);
        withheld.insert("request.ref".to_owned());
    }
    let entries = request.get_mut("actions").and_then(Value::as_array_mut);
    for entry in entries.into_iter().flatten() {
        if let Some(value) = entry.get_mut("ref")
            && !is_ref(value)
        {
            *value = Value::from(REDACTED);
            withheld.insert("request.actions[].ref".to_owned());
        }
    }
}

/// The request part of the privacy rules: under protection only the allow
/// list is kept (a tab is named by its label only); for a secret field the
/// value is withheld, and nothing may repeat `secrets`.
fn withhold_from_request(
    request: &mut Value,
    protected: bool,
    secrets: &[String],
    withheld: &mut BTreeSet<String>,
) {
    if protected {
        withhold_all_but(request, PROTECTED_REQUEST, withheld);
        if let Some(object) = request.as_object_mut() {
            for (key, value) in object.iter_mut() {
                let changed = match value {
                    Value::String(text)
                        if TAB_LABEL_FIELDS.contains(&key.as_str())
                            && text != REDACTED
                            && !is_tab_label(text) =>
                    {
                        *value = Value::from(REDACTED);
                        true
                    }
                    other => withhold_non_labels(Some(other)),
                };
                if changed {
                    withheld.insert(format!("request.{key}"));
                }
            }
        }
    } else {
        withhold_fields(request, SECRET_REQUEST, withheld);
        withhold_entry_fields(request, SECRET_ENTRY, withheld);
    }
    withhold_non_refs(request, withheld);
    if let Some(expect) = request.get_mut("expect")
        && !is_redacted(expect)
        && repeats(expect, secrets, Match::Anywhere)
    {
        *expect = Value::from(REDACTED);
        withheld.insert("request.expect".to_owned());
    }
    if !secrets.is_empty() && scrub(request, secrets) {
        withheld.insert("request".to_owned());
    }
}

/// The request of an action as its step will store it under `privacy`, for
/// a record written before the step itself (a recording's `dispatch`
/// event). The same rules as [`sanitize_step`], so neither record keeps
/// what the other withholds.
pub fn sanitize_request(request: &Value, privacy: &StepPrivacy) -> Value {
    let mut request = request.clone();
    if privacy.is_empty() {
        return request;
    }
    let secrets = secrets_of(&request);
    withhold_from_request(
        &mut request,
        privacy.protected(),
        &secrets,
        &mut BTreeSet::new(),
    );
    request
}

fn sanitize_step_with(step: &mut StepRecord, extra_secrets: Vec<String>) {
    let Some(privacy) = step.privacy.as_mut() else {
        return;
    };
    if privacy.reasons.is_empty() {
        step.privacy = None;
        return;
    }
    let protected = privacy.protected();
    let mut withheld = std::mem::take(&mut privacy.withheld);
    let mut secrets = secrets_of(&step.request);
    secrets.extend(extra_secrets);

    withhold_from_request(&mut step.request, protected, &secrets, &mut withheld);
    cut(&mut step.detail, DETAIL, "detail", &mut withheld);
    if withhold_non_labels(step.detail.as_mut()) {
        withheld.insert("detail".to_owned());
    }
    cut(
        &mut step.verification,
        VERIFICATION,
        "verification",
        &mut withheld,
    );
    if step.diagnostics.take().is_some() {
        withheld.insert("diagnostics".to_owned());
    }
    if protected && step.target_profile.take().is_some() {
        withheld.insert("target_profile".to_owned());
    }
    if let Some(error) = step.result.error.as_mut() {
        let leaks = leaks(
            &error.message,
            &with_parts(secrets.clone()),
            Match::Anywhere,
        );
        if (protected || leaks) && error.message != WITHHELD_MESSAGE {
            error.message = WITHHELD_MESSAGE.to_owned();
            withheld.insert("result.error.message".to_owned());
        }
        let original = error.details.clone();
        let mut details = Some(original.clone());
        cut(
            &mut details,
            ERROR_DETAILS,
            "result.error.details",
            &mut withheld,
        );
        error.details = details.unwrap_or(Value::Null);
        if withhold_non_labels(Some(&mut error.details)) {
            withheld.insert("result.error.details".to_owned());
        }
        keep_static_guidance(&original, &mut error.details);
    }
    // An expectation names screen text, so a secret of any length anywhere
    // in it withholds the whole expectation, in the condition and in the
    // request alike.
    if let Some(condition) = step.condition.as_mut() {
        let leaks = repeats(&condition.expectation, &secrets, Match::Anywhere);
        if (protected || leaks) && !is_redacted(&condition.expectation) {
            condition.expectation = Value::from(REDACTED);
            withheld.insert("condition.expectation".to_owned());
        }
    }
    if !secrets.is_empty() {
        for (name, slot) in [
            ("detail", &mut step.detail),
            ("verification", &mut step.verification),
            ("shot", &mut step.shot),
            ("target_profile", &mut step.target_profile),
            ("restored", &mut step.restored),
            ("producer", &mut step.producer),
        ] {
            if slot.as_mut().is_some_and(|v| scrub(v, &secrets)) {
                withheld.insert(name.to_owned());
            }
        }
        if let Some(error) = step.result.error.as_mut()
            && scrub(&mut error.details, &with_parts(secrets.clone()))
        {
            withheld.insert("result.error.details".to_owned());
        }
        if step
            .fallback_reason
            .as_ref()
            .is_some_and(|r| leaks(r, &secrets, Match::Anywhere))
        {
            step.fallback_reason = Some(REDACTED.to_owned());
            withheld.insert("fallback_reason".to_owned());
        }
    }
    if let Some(privacy) = step.privacy.as_mut() {
        privacy.withheld = withheld;
    }
}

#[cfg(test)]
#[path = "privacy_batch_tests.rs"]
mod batch_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::evidence::{ConditionRecord, StepResult, TargetRecord};
    use crate::protocol::{Error, ErrorCode};
    use crate::session::SessionId;
    use serde_json::json;

    /// Synthetic marker that stands for a secret in these tests. Never a real
    /// credential.
    const MARK: &str = "SYNTH-SECRET-7Q4Z";

    fn point_refusal() -> Error {
        let capability = crate::adapter::ActionCapability {
            support: crate::adapter::Support::Supported,
            input_class: crate::adapter::InputClass::TargetedInput,
            needs_foreground: false,
            point: true,
            human: None,
        };
        crate::adapter::check_point(&capability, crate::adapter::ActionOp::TypeText, 2).unwrap_err()
    }

    fn assert_point_guidance(details: &Value) {
        assert_eq!(details["reason"], "point_target_unsupported", "{details}");
        assert_eq!(details["op"], "type-text", "{details}");
        assert_eq!(
            details["point_ops"],
            json!(crate::adapter::ActionOp::point_ops()),
            "{details}"
        );
        assert_eq!(
            details["hint"],
            crate::adapter::POINT_TARGET_HINT,
            "{details}"
        );
    }

    /// Harm if it fails: a `--at` refusal sent with `--value`, or inside a
    /// protected interval, loses the list of point actions and the hint in
    /// the reply and the record, so the caller retries the refused request.
    #[test]
    fn point_target_guidance_survives_privacy_rules_in_reply_and_record() {
        let action = json!({"op": "type-text", "at": "s1:1,1", "value": "qa-check"});
        let mut reply = point_refusal();
        withhold_from_error(&action, &mut reply);
        assert_point_guidance(&reply.details);

        for reason in [Reason::TargetUnverified, Reason::Explicit] {
            let mut record = step("act", action.clone());
            record.result = StepResult::failed(point_refusal());
            record.privacy = Some(StepPrivacy::of(reason));
            sanitize_step(&mut record);
            assert_point_guidance(&record.result.error.as_ref().unwrap().details);
            sanitize_step(&mut record);
            assert_point_guidance(&record.result.error.as_ref().unwrap().details);
        }
    }

    /// Harm if it fails: any hint, op or point list an adapter writes passes
    /// the privacy rules, and screen text or a typed value leaks through it.
    #[test]
    fn only_the_static_point_guidance_passes_the_privacy_rules() {
        let action = json!({"op": "type-text", "at": "s1:1,1", "value": MARK});
        let dynamic = || {
            Error::new(ErrorCode::Unsupported, "refused").with_details(json!({
                "reason": "point_target_unsupported",
                "op": format!("type {MARK} here"),
                "point_ops": ["click", MARK],
                "hint": format!("type {MARK} into the field"),
            }))
        };
        let mut reply = dynamic();
        withhold_from_error(&action, &mut reply);
        let mut record = step("act", action.clone());
        record.result = StepResult::failed(dynamic());
        record.privacy = Some(StepPrivacy::of(Reason::TargetUnverified));
        sanitize_step(&mut record);
        for details in [
            &reply.details,
            &record.result.error.as_ref().unwrap().details,
        ] {
            for key in ["op", "point_ops", "hint"] {
                assert!(details.get(key).is_none(), "{key} kept: {details}");
            }
            assert!(!details.to_string().contains(MARK), "{details}");
        }

        let secret =
            json!({"op": "type-text", "at": "s1:1,1", "value": crate::adapter::POINT_TARGET_HINT});
        let mut reply = point_refusal();
        withhold_from_error(&secret, &mut reply);
        assert_ne!(
            reply.details["hint"],
            crate::adapter::POINT_TARGET_HINT,
            "{reply:?}"
        );
    }

    fn node(role: &str, name: Option<&str>, value: Option<&str>) -> Node {
        Node {
            element: 1,
            role: role.to_owned(),
            name: name.map(str::to_owned),
            value: value.map(str::to_owned),
            ..Node::default()
        }
    }

    fn step(op: &str, request: Value) -> StepRecord {
        StepRecord {
            seq: 3,
            ts_start: "t0".into(),
            ts_end: "t1".into(),
            session: SessionId::parse("S1").unwrap(),
            feature_id: None,
            scene_id: None,
            target: TargetRecord::default(),
            op: op.into(),
            request,
            producer: None,
            generation: Some(2),
            result: StepResult::ok(),
            input_class: None,
            input_path: None,
            fallback_reason: None,
            foreground_switched: None,
            focus_change_observed: None,
            condition: None,
            artifacts: vec![],
            diagnostics: None,
            verification: None,
            shot: None,
            target_profile: None,
            restored: None,
            detail: None,
            privacy: None,
        }
    }

    fn text_of(step: &StepRecord) -> String {
        serde_json::to_string(step).unwrap()
    }

    #[test]
    fn secure_fields_masked_values_and_secret_labels_are_sensitive() {
        let mut secure = node("textbox", Some("Account"), None);
        secure.states.push(PROTECTED_STATE.into());
        assert!(is_sensitive(&secure));
        assert!(is_sensitive(&node("securetextfield", None, None)));
        assert!(is_sensitive(&node("textbox", Some("Login"), Some("••••"))));
        assert!(is_sensitive(&node("textbox", Some("비밀번호"), None)));
        assert!(is_sensitive(&node("textbox", Some("Enter PIN"), None)));
        assert!(is_sensitive(&node("textbox", Some("One-time code"), None)));
        let mut web = node("textbox", Some("Account"), None);
        web.platform = Some(json!({"autocomplete": "username current-password"}));
        assert!(is_sensitive(&web));

        assert!(!is_sensitive(&node(
            "textbox",
            Some("Title"),
            Some("draft")
        )));
        assert!(!is_sensitive(&node(
            "textbox",
            Some("Shipping address"),
            None
        )));
        assert!(!is_sensitive(&node(
            "button",
            Some("Forgot password?"),
            None
        )));
        assert!(!is_sensitive(&node("text", Some("Password"), None)));
        assert!(!is_sensitive(&node(
            "textbox",
            Some("Spinner"),
            Some("*a*")
        )));
    }

    #[test]
    fn sensitive_values_and_their_subtree_are_withheld_without_length() {
        let mut field = node("textbox", Some("Password"), Some("••••••••"));
        field.element = 2;
        field.children.push(Node {
            element: 3,
            role: "text".into(),
            name: Some(MARK.into()),
            ..Node::default()
        });
        let mut root = node("window", Some("Sign in"), None);
        root.children.push(field);
        root.children.push(Node {
            element: 4,
            role: "textbox".into(),
            name: Some("User".into()),
            value: Some("alice".into()),
            ..Node::default()
        });
        let short = {
            let mut copy = root.clone();
            copy.children[0].value = Some("••".into());
            copy
        };
        let (mut long, mut short) = (root, short);
        assert!(redact_sensitive(&mut long));
        assert!(redact_sensitive(&mut short));
        assert_eq!(long, short, "masked length must not survive");
        let text = serde_json::to_string(&long).unwrap();
        assert!(!text.contains(MARK) && !text.contains('•'));
        assert_eq!(long.children[0].name.as_deref(), Some("Password"));
        assert!(long.children[0].states.contains(&REDACTED_STATE.to_owned()));
        assert_eq!(long.children[1].value.as_deref(), Some("alice"));

        let mut empty = node("textbox", Some("Password"), None);
        redact_sensitive(&mut empty);
        assert_eq!(
            empty.value.as_deref(),
            Some(REDACTED),
            "emptiness is not kept"
        );
    }

    #[test]
    fn stored_snapshots_withhold_sensitive_values_and_all_text_when_protected() {
        let tree = json!({"ref": "@1:e1", "role": "window", "name": "Bank", "children": [
            {"ref": "@1:e2", "role": "textbox", "name": "Password", "value": "•••", "states": ["focused"]},
            {"ref": "@1:e3", "role": "text", "name": MARK, "platform": {"automation_id": MARK}},
        ]});
        let mut open = json!({"generation": 1, "root": tree.clone()});
        sanitize_snapshot(&mut open, &BTreeSet::new());
        assert_eq!(open["root"]["children"][0]["value"], REDACTED);
        assert_eq!(
            open["root"]["children"][1]["name"], MARK,
            "ordinary text stays"
        );
        assert_eq!(open["privacy"]["sensitive_nodes"], 1);
        assert!(!snapshot_text_withheld(&open));

        let mut protected = json!({"generation": 1, "root": tree});
        sanitize_snapshot(&mut protected, &BTreeSet::from([Reason::Explicit]));
        let text = protected.to_string();
        assert!(!text.contains(MARK) && !text.contains("Bank"), "{text}");
        assert_eq!(protected["root"]["children"][1]["role"], "text");
        assert_eq!(protected["root"]["children"][1]["ref"], "@1:e3");
        assert!(snapshot_text_withheld(&protected));

        let mut plain =
            json!({"generation": 1, "root": {"ref": "@1:e1", "role": "button", "name": "Save"}});
        let before = plain.clone();
        sanitize_snapshot(&mut plain, &BTreeSet::new());
        assert_eq!(plain, before, "an ordinary snapshot is stored unchanged");
    }

    #[test]
    fn typing_into_a_secret_field_withholds_the_value_and_every_echo() {
        let mut typed = step(
            "act",
            json!({"session": "S1", "ref": "@2:e5", "op": "type_text", "value": MARK,
                   "expect": {"find": {"name": "Welcome"}, "state": "exists"}}),
        );
        typed.detail = Some(json!({
            "delivery": {"status": "adapter_returned", "dispatch_invoked": true},
            "typed": MARK, "pointer_events": [{"x": 4, "y": 9}],
        }));
        typed.verification =
            Some(json!({"verdict": "verified", "value_after": "•••", "effect": "changed"}));
        typed.diagnostics = Some(json!({"stderr": format!("echo {MARK}")}));
        typed.condition = Some(ConditionRecord {
            expectation: json!({"find": {"name": "Welcome"}, "state": "exists"}),
            met: true,
            generation: Some(3),
        });
        typed.privacy = Some(StepPrivacy::of(Reason::SensitiveTarget));
        sanitize_step(&mut typed);
        let text = text_of(&typed);
        assert!(!text.contains(MARK), "{text}");
        assert!(
            !text.contains("pointer_events") && !text.contains('•'),
            "{text}"
        );
        assert_eq!(typed.request["value"], REDACTED);
        assert_eq!(typed.request["expect"]["find"]["name"], "Welcome");
        assert_eq!(
            typed.detail.as_ref().unwrap()["delivery"]["status"],
            "adapter_returned"
        );
        assert_eq!(typed.verification.as_ref().unwrap()["verdict"], "verified");
        assert!(typed.condition.as_ref().unwrap().met);
        assert_eq!(
            typed.condition.as_ref().unwrap().expectation["find"]["name"],
            "Welcome"
        );
        let withheld = &typed.privacy.as_ref().unwrap().withheld;
        assert!(withheld.contains("request.value") && withheld.contains("detail"));

        let again = typed.clone();
        sanitize_step(&mut typed);
        assert_eq!(typed, again, "sanitizing twice changes nothing");
    }

    #[test]
    fn the_check_after_a_secret_action_cannot_repeat_its_value() {
        let action = json!({"session": "S1", "op": "type_text", "value": MARK});
        let mut check = step(
            "expect",
            json!({"session": "S1", "expect": {"find": {"value": MARK}}}),
        );
        check.condition = Some(ConditionRecord {
            expectation: json!({"find": {"value": MARK}, "state": "exists"}),
            met: true,
            generation: Some(5),
        });
        follow_action(
            &mut check,
            &action,
            &StepPrivacy::of(Reason::SensitiveTarget),
        );
        assert!(!text_of(&check).contains(MARK), "{}", text_of(&check));
        assert!(check.condition.as_ref().unwrap().met);
        let reasons = &check.privacy.as_ref().unwrap().reasons;
        assert!(reasons.contains(&Reason::SensitiveTarget));

        let mut untouched = step("expect", json!({"session": "S1"}));
        follow_action(&mut untouched, &action, &StepPrivacy::default());
        assert!(untouched.privacy.is_none());
    }

    #[test]
    fn replies_about_a_secret_field_repeat_nothing_of_its_value() {
        let action = json!({"op": "set-value", "value": MARK});
        let mut detail =
            json!({"delivery": {"status": "adapter_returned"}, "element": 4, "echo": MARK});
        let mut verification =
            json!({"verdict": "verified", "value_after": MARK, "basis": ["value_read_back"]});
        withhold_from_reply(&action, &mut detail, &mut verification);
        assert_eq!(detail, json!({"delivery": {"status": "adapter_returned"}}));
        assert_eq!(
            verification,
            json!({"verdict": "verified", "basis": ["value_read_back"]})
        );
        let mut error = Error::new(ErrorCode::AdapterFailed, format!("cannot type {MARK}"))
            .with_details(json!({"reason": "not_editable", "typed": MARK}));
        withhold_from_error(&action, &mut error);
        assert!(!format!("{error:?}").contains(MARK));
        assert_eq!(error.details["reason"], "not_editable");
    }

    #[test]
    fn text_action_parts_are_withheld_even_when_echoed_alone() {
        let value = json!({"text": MARK, "prefix": "pre-ab", "with": "new-cd"}).to_string();
        let mut replaced = step(
            "act",
            json!({"session": "S1", "op": "replace_text", "value": value}),
        );
        replaced.result = StepResult::failed(
            Error::new(ErrorCode::AdapterFailed, format!("no match for {MARK}"))
                .with_details(json!({"reason": "not_found", "range_utf16": [3, 17], "matches": 0})),
        );
        replaced.privacy = Some(StepPrivacy::of(Reason::SensitiveTarget));
        sanitize_step(&mut replaced);
        let text = text_of(&replaced);
        assert!(
            !text.contains(MARK) && !text.contains("range_utf16"),
            "{text}"
        );
        let error = replaced.result.error.as_ref().unwrap();
        assert_eq!(error.code, ErrorCode::AdapterFailed);
        assert_eq!(error.details["reason"], "not_found");
        assert_eq!(error.details["matches"], 0);
    }

    #[test]
    fn a_protected_step_keeps_only_the_allow_list() {
        let mut waited = step(
            "act",
            json!({"session": "S1", "request_id": "r-1", "ref": "@4:e2", "op": "press",
                   "at": {"shot": 1, "x": 10, "y": 20},
                   "expect": {"find": {"name": MARK}, "state": "exists"},
                   "scene": {"id": "login.basic", "step": 2}}),
        );
        waited.condition = Some(ConditionRecord {
            expectation: json!({"find": {"name": MARK}, "state": "exists"}),
            met: true,
            generation: Some(4),
        });
        waited.detail = Some(json!({
            "delivery": {"status": "adapter_returned"},
            "intervention": {"kind": "pointer", "at": {"x": 1, "y": 2}, "window": MARK},
            "tabs": [{"tab": "t1", "url": MARK, "title": MARK, "opener": null}],
            "events": [{"type": "mousePressed", "x": 3, "y": 4}],
        }));
        waited.target_profile = Some(json!({"window_title": MARK}));
        waited.result = StepResult::failed(
            Error::new(ErrorCode::Timeout, format!("waited for {MARK}")).with_details(
                json!({"action_dispatched": true, "retry": "observe_only", "hint": MARK}),
            ),
        );
        waited.privacy = Some(StepPrivacy::of(Reason::Explicit));
        sanitize_step(&mut waited);
        let text = text_of(&waited);
        assert!(!text.contains(MARK), "{text}");
        for absent in ["mousePressed", "\"x\":1", "\"at\":{"] {
            assert!(!text.contains(absent), "{absent} in {text}");
        }
        assert_eq!(waited.request["request_id"], "r-1");
        assert_eq!(waited.request["ref"], "@4:e2");
        assert_eq!(waited.request["scene"]["id"], "login.basic");
        assert_eq!(waited.request["at"], REDACTED);
        assert_eq!(waited.request["expect"], REDACTED);
        let condition = waited.condition.as_ref().unwrap();
        assert!(condition.met && is_redacted(&condition.expectation));
        let detail = waited.detail.as_ref().unwrap();
        assert_eq!(detail["intervention"], json!({"kind": "pointer"}));
        assert_eq!(detail["tabs"], json!([{"tab": "t1", "opener": null}]));
        let error = waited.result.error.as_ref().unwrap();
        assert_eq!(
            error.details,
            json!({"action_dispatched": true, "retry": "observe_only"})
        );
        assert!(waited.target_profile.is_none());
    }

    /// Harm if it fails: the text a `replace-text` selected or typed, or the
    /// field value a person's input overlapped, is stored in a protected or
    /// secret-field step, while the diagnostics of tabs, hover and resume
    /// that hold no text are lost.
    #[test]
    fn text_edits_interventions_tabs_and_hover_keep_facts_but_no_text() {
        let value =
            json!({"text": MARK, "prefix": "pre-", "suffix": "-suf", "with": "SYNTH-NEW-9Z"})
                .to_string();
        let replace = || {
            step(
                "act",
                json!({"session": "S1", "ref": "@2:e4", "op": "replace_text", "value": value}),
            )
        };
        let detail = json!({
            "selection": "accessibility_range",
            "range_utf16": {"start": 4, "length": 17},
            "text_delivery": "keyboard",
            "read_back": "matched",
            "verified": true,
            "timing_ms": {"select": 3, "input": 9, "verify": 2},
            "ax_error": -25205,
            "matches": 1,
            "value_after": "pre-SYNTH-NEW-9Z-suf",
            "text": MARK,
            "with": "SYNTH-NEW-9Z",
            "events": [{"type": "keyDown", "key_code": 12}],
        });
        let intervention_error = || {
            Error::new(ErrorCode::AdapterFailed, "a person used the target app").with_details(
                json!({
                    "reason": "user_intervention",
                    "action_dispatched": true,
                    "phase": "after_action",
                    "intervention": {"kind": "key", "basis": "keyboard_focus_on_target", "seq": 4,
                                     "events": 2, "unix_ms": 1, "at": {"x": 7, "y": 8},
                                     "window": 99, "frontmost": 123},
                    "next": ["snapshot", "resume"],
                    "failure": {"reason": "value_rejected", "message": format!("expected {MARK}"),
                                "actual": {"redacted": true, "chars": 17},
                                "range_utf16": {"start": 4, "length": 17}},
                }),
            )
        };

        for reason in [Reason::Explicit, Reason::SensitiveTarget] {
            let mut done = replace();
            done.detail = Some(detail.clone());
            done.privacy = Some(StepPrivacy::of(reason));
            sanitize_step(&mut done);
            let text = text_of(&done);
            for absent in [
                MARK,
                "SYNTH-NEW-9Z",
                "range_utf16",
                "keyDown",
                "pre-",
                "-suf",
            ] {
                assert!(!text.contains(absent), "{reason:?}: {absent} in {text}");
            }
            assert_eq!(done.request["value"], REDACTED);
            let kept = done.detail.as_ref().unwrap();
            for (key, want) in [
                ("selection", json!("accessibility_range")),
                ("text_delivery", json!("keyboard")),
                ("read_back", json!("matched")),
                ("verified", json!(true)),
                ("ax_error", json!(-25205)),
                ("matches", json!(1)),
            ] {
                assert_eq!(kept[key], want, "{reason:?}: {key} in {kept}");
            }
            assert_eq!(kept["timing_ms"]["input"], 9);

            let mut stopped = replace();
            stopped.result = StepResult::failed(intervention_error());
            stopped.privacy = Some(StepPrivacy::of(reason));
            sanitize_step(&mut stopped);
            let text = text_of(&stopped);
            for absent in [
                MARK,
                "SYNTH-NEW-9Z",
                "failure",
                "\"chars\"",
                "\"at\":{",
                "frontmost",
            ] {
                assert!(!text.contains(absent), "{reason:?}: {absent} in {text}");
            }
            let details = &stopped.result.error.as_ref().unwrap().details;
            assert_eq!(details["reason"], "user_intervention");
            assert_eq!(details["intervention"]["kind"], "key");
            assert_eq!(details["intervention"]["events"], 2);
            assert_eq!(details["next"], json!(["snapshot", "resume"]));
        }

        // The reply to a secret-field action: the same cut, no failure.
        let mut error = intervention_error();
        withhold_from_error(&replace().request, &mut error);
        let shown = format!("{error:?}");
        assert!(
            !shown.contains(MARK) && !shown.contains("failure"),
            "{shown}"
        );
        assert_eq!(error.details["intervention"]["kind"], "key");

        // Facts without text survive a protected interval.
        let mut hovered = step(
            "act",
            json!({"session": "S1", "op": "hover", "ref": "@2:e1"}),
        );
        hovered.detail = Some(json!({
            "hover": format!("pointer moves over {MARK}"),
            "mouse_entered_sent": true,
            "hover_observation": {"dispatched_moves": 3, "mouse_entered_sent": true,
                                  "ax_changed": false, "tooltip_or_help_observed": true,
                                  "real_pointer_moved": false},
            "hit_test": {"x": 5, "y": 6},
        }));
        hovered.privacy = Some(StepPrivacy::of(Reason::Explicit));
        sanitize_step(&mut hovered);
        let kept = hovered.detail.as_ref().unwrap();
        assert!(!text_of(&hovered).contains(MARK));
        assert_eq!(kept["mouse_entered_sent"], true);
        assert_eq!(
            kept["hover_observation"],
            json!({"dispatched_moves": 3, "mouse_entered_sent": true, "ax_changed": false,
                   "tooltip_or_help_observed": true, "real_pointer_moved": false})
        );
        assert!(kept.get("hit_test").is_none(), "{kept}");

        let mut tab = step("tab", json!({"session": "S1", "switch": "t3"}));
        tab.result = StepResult::failed(
            Error::new(ErrorCode::StaleRef, "the tab closed").with_details(json!({
                "reason": "tab_closed", "tab": "t3",
                "open_tabs": [{"tab": "t1", "url": "https://bank.example/SYNTH-SECRET-7Q4Z",
                               "title": MARK},
                              {"tab": "t2", "url": "https://example.test/x", "title": "x",
                               "opener": "t1"}],
                "tabs": [{"tab": "t2", "url": MARK, "title": MARK, "opener": "t1"}],
            })),
        );
        tab.privacy = Some(StepPrivacy::of(Reason::PrivateWindow));
        sanitize_step(&mut tab);
        assert!(!text_of(&tab).contains(MARK));
        let details = &tab.result.error.as_ref().unwrap().details;
        assert_eq!(details["tab"], "t3");
        assert_eq!(
            details["open_tabs"],
            json!([{"tab": "t1"}, {"tab": "t2", "opener": "t1"}]),
            "a URL without spaces looks like a code, so only labels are named"
        );
        assert_eq!(details["tabs"], json!([{"tab": "t2", "opener": "t1"}]));
        assert_eq!(tab.request["switch"], "t3");

        let mut resumed = step("resume", json!({"session": "S1"}));
        resumed.detail = Some(json!({
            "resumed": true, "paused": false, "observed_generation": 7,
            "interventions": [{"kind": "press", "basis": "pointer_in_target_window", "seq": 2,
                               "events": 1, "unix_ms": 5, "at": {"x": 1, "y": 2}}],
        }));
        resumed.privacy = Some(StepPrivacy::of(Reason::Explicit));
        sanitize_step(&mut resumed);
        let kept = resumed.detail.as_ref().unwrap();
        assert_eq!(kept["resumed"], true);
        assert_eq!(kept["observed_generation"], 7);
        assert_eq!(
            kept["interventions"],
            json!([{"kind": "press", "basis": "pointer_in_target_window", "seq": 2,
                    "events": 1, "unix_ms": 5}])
        );
    }

    /// Harm if it fails: a URL or title passed where a tab label belongs
    /// (`tab --switch`, a tab report, a tab error) is stored while protected,
    /// since it has no spaces and passes as a code; or a record written
    /// before the step (the recording's dispatch event) keeps a request part
    /// the step withholds.
    #[test]
    fn tab_fields_keep_labels_only_and_early_requests_match_the_step() {
        let url = "https://example.org/private";
        let mut switched = step("tab", json!({"session": "S1", "switch": url}));
        switched.detail = Some(json!({"active": url, "activated": false,
            "tabs": [{"tab": "t1"}, {"tab": url, "opener": "t1"}, {"tab": "t3", "opener": url}]}));
        switched.result = StepResult::failed(
            Error::new(ErrorCode::InvalidArgs, "no tab")
                .with_details(json!({"reason": "unknown_tab", "tab": url,
                   "open_tabs": [{"tab": "t1"}, {"tab": "t2", "opener": url}]})),
        );
        switched.privacy = Some(StepPrivacy::of(Reason::Explicit));
        sanitize_step(&mut switched);
        assert!(
            !text_of(&switched).contains("example.org"),
            "{}",
            text_of(&switched)
        );
        assert_eq!(switched.request["switch"], REDACTED);
        let withheld = &switched.privacy.as_ref().unwrap().withheld;
        assert!(withheld.contains("request.switch"), "{withheld:?}");
        let detail = switched.detail.as_ref().unwrap();
        assert_eq!(detail["active"], REDACTED);
        assert_eq!(
            detail["tabs"],
            json!([{"tab": "t1"}, {"tab": REDACTED, "opener": "t1"},
                   {"tab": "t3", "opener": REDACTED}])
        );
        let details = &switched.result.error.as_ref().unwrap().details;
        assert_eq!(details["tab"], REDACTED);
        assert_eq!(details["open_tabs"][1]["opener"], REDACTED);
        assert_eq!(details["open_tabs"][0]["tab"], "t1");

        let mut labelled = step("tab", json!({"session": "S1", "switch": "t12"}));
        labelled.privacy = Some(StepPrivacy::of(Reason::PrivateWindow));
        sanitize_step(&mut labelled);
        assert_eq!(labelled.request["switch"], "t12");
        for not_label in ["t", "t1a", "T1", "tab1", "t-1"] {
            assert!(!is_tab_label(not_label), "{not_label}");
        }

        // The request as stored is the request a dispatch event gets.
        let scene = json!({"id": format!("login.{MARK}"), "step": 2, "def": "free text here"});
        for (privacy, request) in [
            (
                StepPrivacy::default(),
                json!({"session": "S1", "op": "press", "scene": scene}),
            ),
            (
                StepPrivacy::of(Reason::Explicit),
                json!({"session": "S1", "op": "press", "scene": {"id": "pay flow", "step": 1, "def": "x y"}}),
            ),
            (
                StepPrivacy::of(Reason::SensitiveTarget),
                json!({"session": "S1", "op": "set_value", "value": MARK, "scene": scene}),
            ),
            (
                StepPrivacy::of(Reason::TargetUnverified),
                json!({"session": "S1", "op": "type_text", "value": "ab", "scene": {"id": "ab", "step": 1}}),
            ),
        ] {
            let early = sanitize_request(&request, &privacy);
            let mut stored = step("act", request.clone());
            stored.privacy = Some(privacy.clone()).filter(|p| !p.is_empty());
            sanitize_step(&mut stored);
            assert_eq!(early, stored.request, "{privacy:?}");
        }
        let early = sanitize_request(
            &json!({"value": MARK, "scene": scene}),
            &StepPrivacy::of(Reason::SensitiveTarget),
        );
        assert_eq!(early["scene"]["id"], REDACTED);
        assert_eq!(early["scene"]["step"], 2);
    }

    #[test]
    fn ordinary_steps_are_left_alone() {
        let mut plain = step(
            "act",
            json!({"session": "S1", "op": "type_text", "value": "hello world"}),
        );
        plain.detail = Some(json!({"typed": "hello world"}));
        let before = plain.clone();
        sanitize_step(&mut plain);
        assert_eq!(plain, before);
        plain.privacy = Some(StepPrivacy::default());
        sanitize_step(&mut plain);
        assert_eq!(plain, before, "an empty privacy record is dropped");
    }

    #[test]
    fn private_windows_are_seen_in_native_window_trees_only() {
        let window = node("window", Some("New Tab — Private Browsing"), None);
        assert!(shows_private_window(&window));
        let mut chrome = node("window", Some("New Tab"), None);
        chrome
            .children
            .push(node("button", Some("Incognito"), None));
        assert!(shows_private_window(&chrome));
        let mut page = node("RootWebArea", Some("How incognito mode works"), None);
        page.children.push(node("button", Some("Incognito"), None));
        assert!(!shows_private_window(&page));
        let mut normal = node("window", Some("Notes"), None);
        normal
            .children
            .push(node("text", Some("Use private browsing to …"), None));
        assert!(!shows_private_window(&normal));
    }

    #[test]
    fn short_secret_values_and_their_repetition_in_conditions_are_withheld() {
        // One- and two-character synthetic values, typed into a secret field.
        for short in ["Ж", "Ж7"] {
            let action =
                json!({"session": "S1", "op": "set-value", "ref": "@2:e4", "value": short});
            let mut typed = step("act", action.clone());
            typed.request["expect"] = json!({"find": {"name": format!("Code {short}")}});
            typed.condition = Some(ConditionRecord {
                expectation: json!({"find": {"name": format!("Code {short}")}, "state": "exists"}),
                met: true,
                generation: Some(3),
            });
            typed.detail =
                Some(json!({"delivery": {"status": "adapter_returned"}, "reason": short}));
            typed.result = StepResult::failed(
                Error::new(
                    ErrorCode::Timeout,
                    format!("no field showed {short} in time"),
                )
                .with_details(json!({"reason": short, "retry": "observe_only"})),
            );
            typed.privacy = Some(StepPrivacy::of(Reason::SensitiveTarget));
            sanitize_step(&mut typed);
            let text = text_of(&typed);
            assert!(!text.contains(short), "{short}: {text}");
            assert_eq!(typed.request["value"], REDACTED);
            assert_eq!(typed.request["expect"], REDACTED);
            assert!(is_redacted(&typed.condition.as_ref().unwrap().expectation));
            assert!(typed.condition.as_ref().unwrap().met, "the verdict stays");
            let detail = typed.detail.as_ref().unwrap();
            assert_eq!(
                detail["delivery"]["status"], "adapter_returned",
                "facts that merely contain the letters stay"
            );
            assert_eq!(typed.request["ref"], "@2:e4");
            let again = typed.clone();
            sanitize_step(&mut typed);
            assert_eq!(typed, again, "idempotent");

            // The check that follows the action repeats the value in its
            // expectation only.
            let mut check = step(
                "expect",
                json!({"session": "S1", "expect": {"find": {"value": short}}}),
            );
            check.condition = Some(ConditionRecord {
                expectation: json!({"find": {"value": short}, "state": "exists"}),
                met: false,
                generation: Some(4),
            });
            follow_action(
                &mut check,
                &action,
                &StepPrivacy::of(Reason::SensitiveTarget),
            );
            assert!(
                !text_of(&check).contains(short),
                "{short}: {}",
                text_of(&check)
            );

            // Replies and errors to the agent.
            let mut detail = json!({"delivery": {"status": "adapter_returned"}, "reason": short, "value_after": short});
            let mut verification = json!({"verdict": "verified", "value_after": short});
            withhold_from_reply(&action, &mut detail, &mut verification);
            assert!(
                !detail.to_string().contains(short) && !verification.to_string().contains(short)
            );
            let mut error = Error::new(ErrorCode::StaleRef, format!("{short} was not accepted"))
                .with_details(json!({"reason": short}));
            withhold_from_error(&action, &mut error);
            assert_eq!(error.message, WITHHELD_MESSAGE);
            assert!(!error.details.to_string().contains(short));
        }

        // Control: an ordinary step with the same expectation keeps it.
        let mut ordinary = step(
            "expect",
            json!({"session": "S1", "expect": {"find": {"name": "Code Ж7"}}}),
        );
        ordinary.condition = Some(ConditionRecord {
            expectation: json!({"find": {"name": "Code Ж7"}, "state": "exists"}),
            met: true,
            generation: Some(4),
        });
        sanitize_step(&mut ordinary);
        assert!(text_of(&ordinary).contains("Code Ж7"));
    }

    #[test]
    fn allow_listed_fields_keep_only_their_named_parts() {
        let mut acted = step(
            "act",
            json!({"session": "S1", "op": "press",
                   "scene": {"id": "login.basic", "step": 2, "def": "sha256:00", "note": MARK},
                   "settle": {"attempts": 2, "elapsed_ms": 40, "within_ms": 500, "observed": MARK}}),
        );
        acted.detail = Some(json!({
            "delivery": {"status": "adapter_returned", "dispatch_invoked": true, "echo": MARK},
            "reobservation": {"after": 3, "status": "late_condition_met", "condition": {"find": {"name": MARK}}},
            "effect_timing": {"latency_upper_bound_ms": 12, "label": MARK},
            "interventions": [{"kind": "pointer", "seq": 4, "at": {"x": 5, "y": 6}, "window": MARK}],
        }));
        acted.result = StepResult::failed(
            Error::new(ErrorCode::Timeout, "timed out").with_details(json!({
                "delivery": {"status": "unconfirmed", "text": MARK},
                "settle": {"attempts": 1, "last_text": MARK},
                "interventions": 2,
            })),
        );
        acted.privacy = Some(StepPrivacy::of(Reason::Explicit));
        sanitize_step(&mut acted);
        let text = text_of(&acted);
        assert!(!text.contains(MARK), "{text}");
        assert!(!text.contains("\"x\":5"), "{text}");
        assert_eq!(
            acted.request["scene"],
            json!({"id": "login.basic", "step": 2, "def": "sha256:00"})
        );
        assert_eq!(acted.request["settle"]["attempts"], 2);
        let detail = acted.detail.as_ref().unwrap();
        assert_eq!(detail["delivery"]["status"], "adapter_returned");
        assert_eq!(
            detail["reobservation"],
            json!({"after": 3, "status": "late_condition_met"})
        );
        assert_eq!(
            detail["effect_timing"],
            json!({"latency_upper_bound_ms": 12})
        );
        assert_eq!(
            detail["interventions"],
            json!([{"kind": "pointer", "seq": 4}])
        );
        let details = &acted.result.error.as_ref().unwrap().details;
        assert_eq!(details["delivery"], json!({"status": "unconfirmed"}));
        assert_eq!(details["settle"], json!({"attempts": 1}));
        assert_eq!(details["interventions"], 2, "a count carries no text");

        // Errors returned for a secret field keep the record's error details.
        let action = json!({"op": "set-value", "value": MARK});
        let mut error = Error::new(ErrorCode::StaleRef, "the element changed").with_details(
            json!({"reason": "element_changed", "name": "Visible Label", "value_after": "other text"}),
        );
        withhold_from_error(&action, &mut error);
        assert_eq!(error.message, "the element changed");
        assert_eq!(error.details, json!({"reason": "element_changed"}));
    }

    #[test]
    fn a_reobservation_keeps_the_privacy_of_the_action_it_follows() {
        let mut waited = step(
            "wait",
            json!({"session": "S1", "after": 3, "expect": {"find": {"name": MARK}}}),
        );
        waited.condition = Some(ConditionRecord {
            expectation: json!({"find": {"name": MARK}}),
            met: true,
            generation: Some(5),
        });
        inherit(&mut waited, &StepPrivacy::of(Reason::Explicit), true);
        sanitize_step(&mut waited);
        assert!(!text_of(&waited).contains(MARK), "{}", text_of(&waited));
        assert!(waited.privacy.as_ref().unwrap().protected());
        assert_eq!(waited.request["after"], 3);

        // An expectation withheld for a secret field is withheld again even
        // without an interval.
        let mut field = step(
            "wait",
            json!({"session": "S1", "after": 3, "expect": {"find": {"name": MARK}}}),
        );
        inherit(&mut field, &StepPrivacy::default(), true);
        sanitize_step(&mut field);
        assert!(!text_of(&field).contains(MARK));
        assert!(field.privacy.as_ref().unwrap().secret_target());

        // Control: an ordinary action passes nothing on.
        let mut plain = step(
            "wait",
            json!({"session": "S1", "after": 3, "expect": {"find": {"name": "Visible"}}}),
        );
        inherit(&mut plain, &StepPrivacy::default(), false);
        sanitize_step(&mut plain);
        assert!(plain.privacy.is_none());
        assert_eq!(plain.request["expect"]["find"]["name"], "Visible");
    }

    #[test]
    fn allow_listed_fields_keep_codes_and_numbers_but_no_free_or_secret_text() {
        let action = json!({"op": "set-value", "value": "Ж7"});
        let mut typed = step("act", action.clone());
        typed.detail = Some(json!({
            "delivery": {"status": "adapter_returned", "condition_status": "met",
                         "condition_observed_at": "2026-12-12T10:00:00.120Z"},
            "reason": "no element named Account Number",
            "selection": {"start": 1, "end": 3, "text": "Ж7", "label": "visible words"},
            "protection": ["explicit"],
            "evidence_dir": "/Users/fixture/Library/Application Support/qracer/S1",
            "next": "observe_only",
        }));
        typed.result = StepResult::failed(
            Error::new(ErrorCode::Timeout, "timed out").with_details(json!({
                "reason": {"code": "element_changed", "text": "Welcome back"},
                "delivery": {"condition_status": "not_met"},
            })),
        );
        typed.privacy = Some(StepPrivacy::of(Reason::SensitiveTarget));
        sanitize_step(&mut typed);
        let text = text_of(&typed);
        for absent in ["Ж7", "Account Number", "visible words", "Welcome back"] {
            assert!(!text.contains(absent), "{absent} in {text}");
        }
        let detail = typed.detail.as_ref().unwrap();
        assert_eq!(detail["delivery"]["condition_status"], "met");
        assert_eq!(
            detail["delivery"]["condition_observed_at"],
            "2026-12-12T10:00:00.120Z"
        );
        assert_eq!(detail["reason"], REDACTED);
        assert_eq!(detail["selection"]["start"], 1);
        assert_eq!(detail["selection"]["end"], 3);
        assert_eq!(detail["selection"]["text"], REDACTED);
        assert_eq!(detail["protection"], json!(["explicit"]));
        assert_eq!(
            detail["evidence_dir"],
            "/Users/fixture/Library/Application Support/qracer/S1"
        );
        assert_eq!(detail["next"], "observe_only");
        let details = &typed.result.error.as_ref().unwrap().details;
        assert_eq!(details["reason"]["code"], "element_changed");
        assert_eq!(details["reason"]["text"], REDACTED);
        assert_eq!(details["delivery"]["condition_status"], "not_met");

        // The same limits apply to replies.
        let mut reply = json!({"reason": "Welcome back", "selection": {"text": "Ж7", "start": 0}});
        let mut verification = json!({"verdict": "verified", "basis": ["expect_met"]});
        withhold_from_reply(&action, &mut reply, &mut verification);
        assert_eq!(
            reply,
            json!({"reason": REDACTED, "selection": {"text": REDACTED, "start": 0}})
        );
        assert_eq!(verification["basis"], json!(["expect_met"]));
    }

    /// Harm if it fails: inter-key window-order diagnostic samples are stripped
    /// under `TargetUnverified`, `SensitiveTarget`, or `Explicit` privacy
    /// filtering (or leak typed text through extra sample fields), leaving
    /// macOS `type-text` `window_raised` investigations blind.
    #[test]
    fn window_order_samples_survive_privacy_filters_without_leaking_secret_text() {
        let action = json!({
            "session": "S1",
            "ref": "@2:e5",
            "op": "type-text",
            "input": "human",
            "value": MARK,
        });
        let raw_samples = json!([
            {
                "stage": "after_focus",
                "t_ms": 1,
                "window_raised": false,
                "overtaken_frontmost_windows": [],
                "raised_target_windows": [],
                "typed_char": MARK,
            },
            {
                "stage": "after_key",
                "index": 0,
                "t_ms": 41,
                "window_raised": false,
                "overtaken_frontmost_windows": [],
                "raised_target_windows": [],
            },
            {
                "stage": "after_key",
                "index": 2,
                "t_ms": 122,
                "window_raised": true,
                "overtaken_frontmost_windows": [300],
                "raised_target_windows": [1001],
            },
            {
                "stage": "after_settle",
                "t_ms": 280,
                "window_raised": true,
                "overtaken_frontmost_windows": [300],
                "raised_target_windows": [1001],
            },
        ]);
        let expected_samples = json!([
            {
                "stage": "after_focus",
                "t_ms": 1,
                "window_raised": false,
                "overtaken_frontmost_windows": [],
                "raised_target_windows": [],
            },
            {
                "stage": "after_key",
                "index": 0,
                "t_ms": 41,
                "window_raised": false,
                "overtaken_frontmost_windows": [],
                "raised_target_windows": [],
            },
            {
                "stage": "after_key",
                "index": 2,
                "t_ms": 122,
                "window_raised": true,
                "overtaken_frontmost_windows": [300],
                "raised_target_windows": [1001],
            },
            {
                "stage": "after_settle",
                "t_ms": 280,
                "window_raised": true,
                "overtaken_frontmost_windows": [300],
                "raised_target_windows": [1001],
            },
        ]);

        let mut reply_detail = json!({
            "delivery": {"status": "adapter_returned"},
            "typed": MARK,
            "window_order_samples": raw_samples.clone(),
        });
        let mut reply_verification = json!({"verdict": "verified", "value_after": MARK});
        withhold_from_reply(&action, &mut reply_detail, &mut reply_verification);
        assert!(!reply_detail.to_string().contains(MARK), "{reply_detail}");
        assert_eq!(reply_detail["window_order_samples"], expected_samples);

        let window_raised_error = || {
            Error::new(
                ErrorCode::AdapterFailed,
                format!("type-text raised window while typing {MARK}"),
            )
            .with_details(json!({
                "reason": "window_raised",
                "action_dispatched": true,
                "phase": "post_action_guard",
                "retry": "observe_only",
                "guard": {
                    "window_raised": true,
                    "window_order": {
                        "overtaken_frontmost_windows": [300],
                        "raised_target_windows": [1001],
                    },
                },
                "window_order_samples": raw_samples.clone(),
                "detail": {
                    "value_after": MARK,
                    "window_order_samples": raw_samples.clone(),
                    "partial_detail": {
                        "value_after": MARK,
                        "window_order_samples": raw_samples.clone(),
                    },
                },
            }))
        };

        for reason in [
            Reason::TargetUnverified,
            Reason::Explicit,
            Reason::SensitiveTarget,
        ] {
            let mut err_reply = window_raised_error();
            withhold_from_action_error(&action, &StepPrivacy::of(reason), &mut err_reply);
            let err_reply_json = serde_json::to_string(&err_reply).unwrap();
            assert!(
                !err_reply_json.contains(MARK),
                "{reason:?}: {err_reply_json}"
            );
            assert_eq!(
                err_reply.details["window_order_samples"], expected_samples,
                "{reason:?}: {err_reply:?}"
            );
            assert_eq!(
                err_reply.details["detail"]["window_order_samples"], expected_samples,
                "{reason:?}: {err_reply:?}"
            );
            assert_eq!(
                err_reply.details["detail"]["partial_detail"]["window_order_samples"],
                expected_samples,
                "{reason:?}: {err_reply:?}"
            );

            let mut ok_record = step("act", action.clone());
            ok_record.detail = Some(json!({
                "typed": MARK,
                "window_order_samples": raw_samples.clone(),
            }));
            ok_record.privacy = Some(StepPrivacy::of(reason));
            sanitize_step(&mut ok_record);
            let ok_text = text_of(&ok_record);
            assert!(!ok_text.contains(MARK), "{reason:?}: {ok_text}");
            assert_eq!(
                ok_record.detail.as_ref().unwrap()["window_order_samples"],
                expected_samples,
                "{reason:?}: {ok_text}"
            );
            let again = ok_record.clone();
            sanitize_step(&mut ok_record);
            assert_eq!(ok_record, again, "{reason:?}: idempotent");

            let mut err_record = step("act", action.clone());
            err_record.result = StepResult::failed(window_raised_error());
            err_record.privacy = Some(StepPrivacy::of(reason));
            sanitize_step(&mut err_record);
            let err_text = text_of(&err_record);
            assert!(!err_text.contains(MARK), "{reason:?}: {err_text}");
            let recorded_details = &err_record.result.error.as_ref().unwrap().details;
            assert_eq!(
                recorded_details["window_order_samples"], expected_samples,
                "{reason:?}: {recorded_details}"
            );
            assert_eq!(
                recorded_details["detail"]["window_order_samples"], expected_samples,
                "{reason:?}: {recorded_details}"
            );
            assert_eq!(
                recorded_details["detail"]["partial_detail"]["window_order_samples"],
                expected_samples,
                "{reason:?}: {recorded_details}"
            );
        }
    }

    /// Harm if it fails: batch `act --actions` strips `window_order_samples`
    /// from `batch.steps[].detail` on success or from `steps[].detail` /
    /// `detail.steps[].detail` on `window_raised` errors under privacy rules,
    /// or leaks typed secrets alongside those samples.
    #[test]
    fn batch_window_order_samples_survive_privacy_filters_without_secret_leak() {
        let action = json!({
            "session": "S1",
            "request_id": "b-diag",
            "actions": [
                {"op": "click", "ref": "@2:e4"},
                {"op": "type-text", "ref": "@2:e5", "value": MARK, "input": "human"},
            ],
        });
        let raw_samples = json!([
            {
                "stage": "after_focus",
                "t_ms": 1,
                "window_raised": false,
                "overtaken_frontmost_windows": [],
                "raised_target_windows": [],
                "typed_char": MARK,
            },
            {
                "stage": "after_key",
                "index": 1,
                "t_ms": 82,
                "window_raised": true,
                "overtaken_frontmost_windows": [300],
                "raised_target_windows": [1001],
            },
            {
                "stage": "after_settle",
                "t_ms": 240,
                "window_raised": true,
                "overtaken_frontmost_windows": [300],
                "raised_target_windows": [1001],
            },
        ]);
        let expected_samples = json!([
            {
                "stage": "after_focus",
                "t_ms": 1,
                "window_raised": false,
                "overtaken_frontmost_windows": [],
                "raised_target_windows": [],
            },
            {
                "stage": "after_key",
                "index": 1,
                "t_ms": 82,
                "window_raised": true,
                "overtaken_frontmost_windows": [300],
                "raised_target_windows": [1001],
            },
            {
                "stage": "after_settle",
                "t_ms": 240,
                "window_raised": true,
                "overtaken_frontmost_windows": [300],
                "raised_target_windows": [1001],
            },
        ]);
        let raw_batch_detail = json!({
            "delivery": {"status": "adapter_returned"},
            "batch": {
                "count": 2,
                "dispatched_count": 2,
                "steps": [
                    {
                        "index": 0,
                        "op": "click",
                        "status": "dispatched",
                        "started_ms": 0,
                        "ended_ms": 10,
                        "detail": {"at": {"x": 1, "y": 2}},
                    },
                    {
                        "index": 1,
                        "op": "type-text",
                        "status": "dispatched",
                        "started_ms": 10,
                        "ended_ms": 240,
                        "detail": {
                            "value_after": MARK,
                            "window_order_samples": raw_samples.clone(),
                        },
                    },
                ],
            },
        });

        let mut ok_reply = raw_batch_detail.clone();
        let mut ok_verif = json!({"verdict": "unknown", "value_after": MARK});
        withhold_from_reply(&action, &mut ok_reply, &mut ok_verif);
        assert!(!ok_reply.to_string().contains(MARK), "{ok_reply}");
        assert!(ok_reply["batch"]["steps"][0].get("detail").is_none());
        assert_eq!(
            ok_reply["batch"]["steps"][1]["detail"]["window_order_samples"],
            expected_samples
        );

        let batch_error = || {
            Error::new(
                ErrorCode::AdapterFailed,
                format!("batch window raised while typing {MARK}"),
            )
            .with_details(json!({
                "reason": "window_raised",
                "action_dispatched": true,
                "phase": "post_action_guard",
                "retry": "observe_only",
                "count": 2,
                "dispatched_count": 2,
                "failed_index": 2,
                "batch_state": "complete",
                "steps": [
                    {"index": 0, "op": "click", "status": "dispatched", "started_ms": 0, "ended_ms": 10},
                    {
                        "index": 1,
                        "op": "type-text",
                        "status": "dispatched",
                        "started_ms": 10,
                        "ended_ms": 240,
                        "detail": {
                            "value_after": MARK,
                            "window_order_samples": raw_samples.clone(),
                        },
                    },
                ],
                "detail": {
                    "guard": {"window_raised": true},
                    "steps": [
                        {"index": 0, "op": "click", "status": "dispatched", "started_ms": 0, "ended_ms": 10},
                        {
                            "index": 1,
                            "op": "type-text",
                            "status": "dispatched",
                            "started_ms": 10,
                            "ended_ms": 240,
                            "detail": {
                                "value_after": MARK,
                                "window_order_samples": raw_samples.clone(),
                            },
                        },
                    ],
                },
            }))
        };

        for reason in [
            Reason::TargetUnverified,
            Reason::Explicit,
            Reason::SensitiveTarget,
        ] {
            let mut ok_step = step("act", action.clone());
            ok_step.detail = Some(raw_batch_detail.clone());
            ok_step.privacy = Some(StepPrivacy::of(reason));
            sanitize_step(&mut ok_step);
            let ok_text = text_of(&ok_step);
            assert!(!ok_text.contains(MARK), "{reason:?}: {ok_text}");
            assert!(
                ok_step.detail.as_ref().unwrap()["batch"]["steps"][0]
                    .get("detail")
                    .is_none()
            );
            assert_eq!(
                ok_step.detail.as_ref().unwrap()["batch"]["steps"][1]["detail"]["window_order_samples"],
                expected_samples,
                "{reason:?}: {ok_text}"
            );
            let again = ok_step.clone();
            sanitize_step(&mut ok_step);
            assert_eq!(ok_step, again, "{reason:?}: idempotent");

            let mut err_reply = batch_error();
            withhold_from_action_error(&action, &StepPrivacy::of(reason), &mut err_reply);
            let err_reply_json = serde_json::to_string(&err_reply).unwrap();
            assert!(
                !err_reply_json.contains(MARK),
                "{reason:?}: {err_reply_json}"
            );
            assert_eq!(
                err_reply.details["steps"][1]["detail"]["window_order_samples"], expected_samples,
                "{reason:?}: {err_reply:?}"
            );
            assert_eq!(
                err_reply.details["detail"]["steps"][1]["detail"]["window_order_samples"],
                expected_samples,
                "{reason:?}: {err_reply:?}"
            );

            let mut err_step = step("act", action.clone());
            err_step.result = StepResult::failed(batch_error());
            err_step.privacy = Some(StepPrivacy::of(reason));
            sanitize_step(&mut err_step);
            let err_text = text_of(&err_step);
            assert!(!err_text.contains(MARK), "{reason:?}: {err_text}");
            let recorded = &err_step.result.error.as_ref().unwrap().details;
            assert_eq!(
                recorded["steps"][1]["detail"]["window_order_samples"], expected_samples,
                "{reason:?}: {recorded}"
            );
            assert_eq!(
                recorded["detail"]["steps"][1]["detail"]["window_order_samples"], expected_samples,
                "{reason:?}: {recorded}"
            );
            let err_again = err_step.clone();
            sanitize_step(&mut err_step);
            assert_eq!(err_step, err_again, "{reason:?}: idempotent");
        }
    }
}
