//! The capability table, the minimum macOS version and the errors for
//! missing privacy permissions.

use std::collections::BTreeMap;
use std::path::Path;

use qracer_core::adapter::{
    ActionCapability, ActionOp, Capabilities, InputClass, InputMode, PermissionDetail, Support,
};
use qracer_core::{Error, ErrorCode, Result};
use serde_json::{Value, json};

/// Oldest supported macOS (ScreenCaptureKit's SCScreenshotManager).
pub const MIN_MACOS: (u64, u64) = (14, 0);

/// `unsupported` below [`MIN_MACOS`].
pub fn check_os_version(major: u64, minor: u64) -> Result<()> {
    if (major, minor) < MIN_MACOS {
        return Err(Error::new(
            ErrorCode::Unsupported,
            format!(
                "the macos adapter needs macOS {}.{} or later; this is macOS {major}.{minor}",
                MIN_MACOS.0, MIN_MACOS.1
            ),
        )
        .with_details(json!({
            "reason": "macos_too_old",
            "required": format!("{}.{}", MIN_MACOS.0, MIN_MACOS.1),
            "found": format!("{major}.{minor}"),
        })));
    }
    Ok(())
}

/// How each action is carried out.
///
/// - AX actions and settable attributes are `semantic`.
/// - Keyboard and pointer input is posted to the target process only
///   (`CGEventPostToPid`, events addressed to the target window):
///   `targeted-input`. The owner's frontmost app, keyboard focus and
///   pointer stay where they are; each action checks that afterwards.
/// - With `--input human` the element actions other than `show-menu` are
///   sent as that pointer and key input too (`human`).
/// - `hover` sends pointer moves, but apps track the real pointer for
///   entered and exited areas and tooltips, so it is `partial`.
pub fn action_capabilities() -> BTreeMap<ActionOp, ActionCapability> {
    let supported = |input_class, needs_foreground, point| ActionCapability {
        support: Support::Supported,
        input_class,
        needs_foreground,
        point,
        human: None,
    };
    let mut actions = BTreeMap::new();
    for op in [
        ActionOp::Press,
        ActionOp::SetValue,
        ActionOp::Focus,
        ActionOp::Toggle,
        ActionOp::Select,
        ActionOp::ScrollIntoView,
        ActionOp::Increment,
        ActionOp::Decrement,
        ActionOp::Confirm,
        ActionOp::Cancel,
    ] {
        actions.insert(
            op,
            ActionCapability {
                human: Some(InputClass::TargetedInput),
                ..supported(InputClass::Semantic, false, false)
            },
        );
    }
    actions.insert(
        ActionOp::ShowMenu,
        supported(InputClass::Semantic, false, false),
    );
    actions.insert(
        ActionOp::Raise,
        ActionCapability {
            support: Support::Unsupported,
            input_class: InputClass::Semantic,
            needs_foreground: false,
            point: false,
            human: None,
        },
    );
    for op in [ActionOp::TypeText, ActionOp::Key, ActionOp::ReplaceText] {
        actions.insert(op, supported(InputClass::TargetedInput, false, false));
    }
    actions.insert(
        ActionOp::SelectText,
        supported(InputClass::Semantic, false, false),
    );
    for op in [
        ActionOp::Click,
        ActionOp::DoubleClick,
        ActionOp::RightClick,
        ActionOp::Drag,
        ActionOp::Scroll,
    ] {
        actions.insert(op, supported(InputClass::TargetedInput, false, true));
    }
    actions.insert(
        ActionOp::Hover,
        ActionCapability {
            support: Support::Partial,
            ..supported(InputClass::TargetedInput, false, true)
        },
    );
    actions
}

pub fn partial_details() -> BTreeMap<String, PermissionDetail> {
    BTreeMap::from([(
        ActionOp::Hover.as_str().to_owned(),
        PermissionDetail {
            message: "hover sends pointer moves to the app, but tracking areas, cursor changes \
                      and tooltips follow the real pointer, which qracer never moves"
                .to_owned(),
            details: json!({"reason": "tracking_areas_need_real_pointer"}),
        },
    )])
}

pub fn unsupported_details() -> BTreeMap<String, PermissionDetail> {
    BTreeMap::from([(
        ActionOp::Raise.as_str().to_owned(),
        PermissionDetail {
            message: "raising a macOS window is unsupported".to_owned(),
            details: json!({"reason": "background"}),
        },
    )])
}

pub const POINTER_TOLERANCE_PX: f64 = 1.0;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetWindowOrder {
    pub window: u32,
    pub frontmost_windows_above: Vec<u32>,
    pub frontmost_windows_below: Vec<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowOrder {
    pub target_window: u32,
    pub frontmost_window: u32,
    pub target_above_frontmost: bool,
    pub windows_above_target: u32,
    pub frontmost_windows_above_target: Vec<u32>,
    pub frontmost_windows_below_target: Vec<u32>,
    /// Every layer-0 window of the target app with the frontmost-app windows
    /// above and below it, so unspecified-window and multi-window sessions
    /// catch any target window that rises over a frontmost window without false
    /// alarms when sibling windows close or reorder.
    pub target_windows: Vec<TargetWindowOrder>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Reading {
    pub frontmost: Option<i32>,
    pub key_focus: Option<i32>,
    pub pointer: Option<(f64, f64)>,
    pub global_events: Option<u64>,
    pub other_pointer_events: Option<u64>,
    pub window_order: Option<WindowOrder>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Disturbance {
    pub global_events: Option<u64>,
    pub pointer_moved: Option<f64>,
    pub other_pointer_events: Option<u64>,
    pub front_switched: bool,
    pub focus_taken: bool,
    pub window_raised: bool,
    pub evidence: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct WindowOrderChange {
    pub window_raised: bool,
    pub overtaken_frontmost_windows: Vec<u32>,
    pub raised_target_windows: Vec<u32>,
}

/// Computes whether any target window rose above an owner frontmost window
/// between `before` and `after` while the owner remained frontmost.
pub fn compare_window_order(target: i32, before: &Reading, after: &Reading) -> WindowOrderChange {
    let mut overtaken_frontmost_windows: Vec<u32> = Vec::new();
    let mut raised_target_windows: Vec<u32> = Vec::new();
    if before.frontmost.is_some()
        && before.frontmost != Some(target)
        && after.frontmost == before.frontmost
        && let (Some(b), Some(a)) = (&before.window_order, &after.window_order)
    {
        if !b.target_windows.is_empty() && !a.target_windows.is_empty() {
            for bw in &b.target_windows {
                let Some(aw) = a.target_windows.iter().find(|aw| aw.window == bw.window) else {
                    continue;
                };
                let mut raised = false;
                for &front in &bw.frontmost_windows_above {
                    if aw.frontmost_windows_below.contains(&front) {
                        raised = true;
                        if !overtaken_frontmost_windows.contains(&front) {
                            overtaken_frontmost_windows.push(front);
                        }
                    }
                }
                if raised && !raised_target_windows.contains(&bw.window) {
                    raised_target_windows.push(bw.window);
                }
            }
        } else if b.target_window == a.target_window {
            for &front in &b.frontmost_windows_above_target {
                if a.frontmost_windows_below_target.contains(&front)
                    && !overtaken_frontmost_windows.contains(&front)
                {
                    overtaken_frontmost_windows.push(front);
                }
            }
            if !overtaken_frontmost_windows.is_empty() {
                raised_target_windows.push(b.target_window);
            }
        }
    }
    let window_raised = !overtaken_frontmost_windows.is_empty();
    WindowOrderChange {
        window_raised,
        overtaken_frontmost_windows,
        raised_target_windows,
    }
}

/// Maximum number of window-order samples retained per key-input action.
pub const MAX_WINDOW_ORDER_SAMPLES: usize = 32;

const FULL_KEY_SAMPLE_PREFIX: usize = 16;
const TAIL_KEY_PROBE_BUDGET: usize = 16;

/// One privacy-safe window-order sample taken around or between key events.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct WindowOrderSample {
    pub stage: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub index: Option<usize>,
    pub t_ms: u64,
    pub window_raised: bool,
    pub overtaken_frontmost_windows: Vec<u32>,
    pub raised_target_windows: Vec<u32>,
}

impl WindowOrderSample {
    pub fn from_reading(
        stage: &'static str,
        index: Option<usize>,
        t_ms: u64,
        target: i32,
        before: &Reading,
        after: &Reading,
    ) -> Self {
        let change = compare_window_order(target, before, after);
        Self {
            stage,
            index,
            t_ms,
            window_raised: change.window_raised,
            overtaken_frontmost_windows: change.overtaken_frontmost_windows,
            raised_target_windows: change.raised_target_windows,
        }
    }

    fn same_order_state(&self, other: &Self) -> bool {
        self.window_raised == other.window_raised
            && self.overtaken_frontmost_windows == other.overtaken_frontmost_windows
            && self.raised_target_windows == other.raised_target_windows
    }
}

/// Collects bounded, transition-preserving window-order samples across a key
/// input sequence against a single baseline [`Reading`].
pub struct WindowOrderSampler {
    target: i32,
    baseline: Reading,
    started: std::time::Instant,
    total_keys: usize,
    stride: usize,
    samples: Vec<WindowOrderSample>,
    last_probed: Option<WindowOrderSample>,
    last_probed_retained: bool,
    first_raised_seen: bool,
}

impl WindowOrderSampler {
    pub fn new(
        target: i32,
        baseline: Reading,
        started: std::time::Instant,
        total_keys: usize,
    ) -> Self {
        let stride = if total_keys <= FULL_KEY_SAMPLE_PREFIX {
            1
        } else {
            ((total_keys - FULL_KEY_SAMPLE_PREFIX) / TAIL_KEY_PROBE_BUDGET).max(1)
        };
        Self {
            target,
            baseline,
            started,
            total_keys,
            stride,
            samples: Vec::new(),
            last_probed: None,
            last_probed_retained: false,
            first_raised_seen: false,
        }
    }

    pub fn baseline_frontmost(&self) -> Option<i32> {
        self.baseline.frontmost
    }

    /// Whether keystroke `index` should be queried from the window server.
    pub fn should_probe_key(&self, index: usize) -> bool {
        if self.total_keys == 0 || index >= self.total_keys {
            return false;
        }
        let is_first = index == 0;
        let is_last = index + 1 == self.total_keys;
        if is_first || is_last {
            return true;
        }
        if self.first_raised_seen {
            return false;
        }
        if self.baseline.frontmost.is_none() || self.baseline.frontmost == Some(self.target) {
            return false;
        }
        index < FULL_KEY_SAMPLE_PREFIX
            || (index - FULL_KEY_SAMPLE_PREFIX).is_multiple_of(self.stride)
    }

    pub fn record(&mut self, stage: &'static str, index: Option<usize>, reading: &Reading) {
        let t_ms = self.started.elapsed().as_millis() as u64;
        self.record_at(stage, index, t_ms, reading);
    }

    pub fn record_at(
        &mut self,
        stage: &'static str,
        index: Option<usize>,
        t_ms: u64,
        reading: &Reading,
    ) {
        let sample = WindowOrderSample::from_reading(
            stage,
            index,
            t_ms,
            self.target,
            &self.baseline,
            reading,
        );
        let is_key = stage == "after_key";
        let is_boundary_key = index.is_some_and(|i| i == 0 || i + 1 == self.total_keys);
        let state_changed = self
            .last_probed
            .as_ref()
            .is_some_and(|prev| !prev.same_order_state(&sample));
        let is_first_raise = !self.first_raised_seen && sample.window_raised;
        if sample.window_raised {
            self.first_raised_seen = true;
        }

        let cap = MAX_WINDOW_ORDER_SAMPLES - 1;
        let retain = !is_key || is_boundary_key || state_changed || is_first_raise;
        if retain {
            if (state_changed || is_first_raise)
                && !self.last_probed_retained
                && let Some(prev) = self.last_probed.as_ref()
                && self.samples.len() + 1 < cap
            {
                self.samples.push(prev.clone());
            }
            if self.samples.len() < cap {
                self.samples.push(sample.clone());
                self.last_probed_retained = true;
            } else {
                self.last_probed_retained = false;
            }
        } else {
            self.last_probed_retained = false;
        }
        self.last_probed = Some(sample);
    }

    pub fn finish(self) -> Vec<WindowOrderSample> {
        self.samples
    }
}

pub fn disturbance(
    target: i32,
    before: &Reading,
    after: &Reading,
    watch: Option<&str>,
) -> Disturbance {
    let global_events = match (before.global_events, after.global_events) {
        (Some(b), Some(a)) => Some(a.saturating_sub(b)),
        _ => None,
    };
    let pointer_moved = match (before.pointer, after.pointer) {
        (Some((bx, by)), Some((ax, ay))) => Some((ax - bx).hypot(ay - by)),
        _ => None,
    };
    let other_pointer_events = match (before.other_pointer_events, after.other_pointer_events) {
        (Some(b), Some(a)) => Some(a.saturating_sub(b)),
        _ => None,
    };
    let moved_to_target =
        |b: Option<i32>, a: Option<i32>| a == Some(target) && b.is_some() && b != Some(target);
    let front_switched = moved_to_target(before.frontmost, after.frontmost);
    let focus_taken = front_switched || moved_to_target(before.key_focus, after.key_focus);
    let WindowOrderChange {
        window_raised,
        overtaken_frontmost_windows,
        raised_target_windows,
    } = compare_window_order(target, before, after);
    let order_json = |order: Option<&WindowOrder>| {
        order.map(|w| {
            let targets: Vec<Value> = w
                .target_windows
                .iter()
                .map(|tw| {
                    json!({
                        "window": tw.window,
                        "frontmost_windows_above": tw.frontmost_windows_above,
                        "frontmost_windows_below": tw.frontmost_windows_below,
                    })
                })
                .collect();
            json!({
                "target_window": w.target_window,
                "frontmost_window": w.frontmost_window,
                "target_above_frontmost": w.target_above_frontmost,
                "windows_above_target": w.windows_above_target,
                "frontmost_windows_above_target": w.frontmost_windows_above_target,
                "frontmost_windows_below_target": w.frontmost_windows_below_target,
                "target_windows": targets,
            })
        })
    };
    Disturbance {
        global_events,
        pointer_moved,
        other_pointer_events,
        front_switched,
        focus_taken,
        window_raised,
        evidence: json!({
            "frontmost": {"before": before.frontmost, "after": after.frontmost},
            "key_focus": {"before": before.key_focus, "after": after.key_focus},
            "pointer": {"before": before.pointer, "after": after.pointer},
            "pointer_moved_px": pointer_moved,
            "owner_pointer_events": other_pointer_events,
            "global_input_events": global_events,
            "input_watch": watch,
            "window_order": {
                "before": order_json(before.window_order.as_ref()),
                "after": order_json(after.window_order.as_ref()),
                "overtaken_frontmost_windows": overtaken_frontmost_windows,
                "raised_target_windows": raised_target_windows,
            },
            "window_raised": window_raised,
        }),
    }
}

pub fn watch_covers(watch: Option<&str>, op: ActionOp) -> bool {
    match watch {
        Some("mouse_and_keyboard") => true,
        Some("mouse") => !matches!(
            op,
            ActionOp::TypeText | ActionOp::Key | ActionOp::ReplaceText
        ),
        _ => false,
    }
}

impl Disturbance {
    pub fn for_op(self, op: ActionOp) -> Disturbance {
        self.for_ops(&[op])
    }

    /// Like [`Disturbance::for_op`] for the actions of a batch: global
    /// events count only when the watch covers every one of them.
    pub fn for_ops(mut self, ops: &[ActionOp]) -> Disturbance {
        let watch = self.evidence["input_watch"].as_str();
        let covered = ops.iter().all(|op| watch_covers(watch, *op));
        if !covered {
            self.global_events = None;
            self.evidence["global_input_events"] = Value::Null;
        }
        self.evidence["input_watch_covers_op"] = json!(covered);
        self
    }

    pub fn check(&self, op: ActionOp) -> Result<()> {
        if self.focus_taken {
            return Err(Error::adapter_failed(format!(
                "{}: the target app took the owner's foreground or keyboard focus",
                op.as_str()
            ))
            .with_details(json!({"reason": "focus_disturbed", "guard": self.evidence})));
        }
        if self.window_raised {
            return Err(Error::adapter_failed(format!(
                "{}: the target window rose above the owner's frontmost window",
                op.as_str()
            ))
            .with_details(json!({"reason": "window_raised", "guard": self.evidence})));
        }
        if self.global_events.is_some_and(|n| n > 0) {
            return Err(Error::adapter_failed(format!(
                "{}: input events reached the global event stream",
                op.as_str()
            ))
            .with_details(json!({"reason": "global_input_leaked", "guard": self.evidence})));
        }
        if self.pointer_moved.is_some_and(|d| d > POINTER_TOLERANCE_PX)
            && self.other_pointer_events == Some(0)
        {
            return Err(Error::adapter_failed(format!(
                "{}: the pointer moved while the owner sent no pointer input",
                op.as_str()
            ))
            .with_details(json!({"reason": "pointer_disturbed", "guard": self.evidence})));
        }
        Ok(())
    }

    /// Like [`Self::check`], for an action whose input was already delivered:
    /// records `action_dispatched: true`, `phase: "post_action_guard"`,
    /// `retry: "observe_only"`, and the adapter detail with field values
    /// redacted so callers never resend an already-dispatched action.
    pub fn check_after_dispatch(&self, op: ActionOp, detail: Value) -> Result<()> {
        match self.check(op) {
            Ok(()) => Ok(()),
            Err(mut error) => {
                error.details["action_dispatched"] = json!(true);
                error.details["phase"] = json!("post_action_guard");
                error.details["retry"] = json!("observe_only");
                error.details["detail"] = without_field_values(detail);
                Err(error)
            }
        }
    }

    /// Like [`Self::check_after_dispatch`], for `act_batch`: keeps
    /// `phase: "post_action_guard"`, `action_dispatched: true`,
    /// `retry: "observe_only"`, and masked `detail`, while preserving batch
    /// progress metadata (`batch_state`: `"complete"` vs `"partial"`,
    /// `count`, `dispatched_count`, `failed_index`, `steps`, and redacted
    /// `prior_error` when a mid-batch error occurred first).
    pub fn check_after_batch_dispatch(
        &self,
        op: ActionOp,
        detail: Value,
        prior_error: Option<&Error>,
    ) -> Result<()> {
        match self.check_after_dispatch(op, detail) {
            Ok(()) => Ok(()),
            Err(mut guard_error) => {
                if let Some(prior) = prior_error {
                    for key in ["count", "dispatched_count", "failed_index", "steps"] {
                        if let Some(val) = prior.details.get(key) {
                            guard_error.details[key] = without_field_values(val.clone());
                        }
                    }
                    guard_error.details["batch_state"] = json!("partial");
                    guard_error.details["prior_error"] = json!({
                        "code": prior.code,
                        "reason": prior.details["reason"],
                        "phase": prior.details["phase"],
                    });
                } else {
                    guard_error.details["batch_state"] = json!("complete");
                }
                Err(guard_error)
            }
        }
    }
}

/// `detail` without the field values it read back: after a person used the
/// app or a post-action guard failed they may hold sensitive text. Only
/// character lengths are kept, recursively across nested objects and arrays.
pub fn without_field_values(mut detail: Value) -> Value {
    fn redact(value: &mut Value) {
        match value {
            Value::Object(fields) => {
                for (key, item) in fields.iter_mut() {
                    if matches!(
                        key.as_str(),
                        "value" | "value_after" | "value_before" | "actual" | "text"
                    ) {
                        if item.is_null() {
                            continue;
                        }
                        *item = match item.as_str() {
                            Some(text) => {
                                json!({"redacted": true, "chars": text.chars().count()})
                            }
                            None => json!({"redacted": true}),
                        };
                    } else {
                        redact(item);
                    }
                }
            }
            Value::Array(items) => {
                for item in items {
                    redact(item);
                }
            }
            _ => {}
        }
    }
    redact(&mut detail);
    detail
}

/// Compact Z-order and focus diagnostic around an internal `AXFocused` write
/// (such as Flutter `set-value` calling `set_focus` after clicking), so any
/// window raise can be isolated to the exact sub-step.
pub fn set_focus_guard_diagnostic(target: i32, before: &Reading, after: &Reading) -> Value {
    let d = disturbance(target, before, after, None);
    json!({
        "window_raised": d.window_raised,
        "front_switched": d.front_switched,
        "focus_taken": d.focus_taken,
        "frontmost": d.evidence["frontmost"],
        "overtaken_frontmost_windows": d.evidence["window_order"]["overtaken_frontmost_windows"],
        "raised_target_windows": d.evidence["window_order"]["raised_target_windows"],
    })
}

/// Attaches a `set_focus_guard` diagnostic to a subsequent key-input or
/// value-verification error, redacting any field values in `error.details` so
/// secret text is never leaked alongside the diagnostic.
pub fn attach_set_focus_guard_to_error(mut error: Error, guard_diag: Option<&Value>) -> Error {
    let Some(diag) = guard_diag else {
        return error;
    };
    if !error.details.is_object() {
        error.details = match error.details {
            Value::Null => json!({}),
            other => json!({"adapter_details": other}),
        };
    }
    error.details = without_field_values(error.details);
    error.details["set_focus_guard"] = without_field_values(diag.clone());
    error
}

/// Upper bound for configurable post-action `focus_settle_ms`.
pub const MAX_FOCUS_SETTLE_MS: u64 = 1_000;

/// Result of querying the window server for the frontmost visible layer-0
/// window owner PID. Distinguishes a genuine empty window list from a query
/// failure so uncertain window-server states always trigger safe fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowListFrontmost {
    Owner(i32),
    Empty,
    QueryFailed,
}

/// Resolves the frontmost application PID purely in-process when the live
/// AX focused application agrees with the frontmost layer-0 window owner (or
/// the window list query succeeded and was genuinely empty). Returns `None` on
/// disagreement, missing AX focus, or window-list query failure so the caller
/// falls back safely to `lsappinfo`.
pub fn resolve_in_process_frontmost(
    ax_focused_pid: Option<i32>,
    window_list: WindowListFrontmost,
) -> Option<i32> {
    let ax_pid = ax_focused_pid?;
    match window_list {
        WindowListFrontmost::Owner(win_pid) if win_pid == ax_pid => Some(ax_pid),
        WindowListFrontmost::Empty => Some(ax_pid),
        WindowListFrontmost::Owner(_) | WindowListFrontmost::QueryFailed => None,
    }
}

/// Returns whether the Flutter target was ALREADY in steady background
/// activation before dispatch (and remained steady after). Initial activation
/// returns `false` so it preserves the full 150 ms focus/Z-order settle margin.
pub fn is_already_steady_flutter(
    toolkit: crate::toolkit::Toolkit,
    steady_before: bool,
    steady_after: bool,
) -> bool {
    toolkit == crate::toolkit::Toolkit::Flutter && steady_before && steady_after
}

/// Returns the owner PID of the frontmost visible, opaque, non-empty layer-0
/// window from `(window_id, owner_pid, layer, alpha, width, height)` tuples.
pub fn top_layer0_owner(windows: &[(u32, i32, f64, f64, f64, f64)]) -> Option<i32> {
    windows
        .iter()
        .find(|&&(_, _, layer, alpha, width, height)| {
            layer == 0.0 && alpha > 0.0 && width > 0.0 && height > 0.0
        })
        .map(|&(_, owner, _, _, _, _)| owner)
}

/// Adaptive post-action focus/Z-order settle wait:
/// - Explicit `configured_ms` always wins.
/// - Pure `semantic` AX actions use 50 ms (no synthetic mouse/key activation).
/// - Steady background Flutter actions (`clickCount = 0`, already active) use
///   75 ms (half the legacy margin while still detecting delayed ordering).
/// - All other targeted-input actions preserve the full 150 ms safety margin.
pub fn effective_focus_settle(
    configured_ms: Option<u64>,
    input_class: InputClass,
    is_steady_flutter: bool,
) -> std::time::Duration {
    if let Some(ms) = configured_ms {
        return std::time::Duration::from_millis(ms);
    }
    let ms = match input_class {
        InputClass::Semantic => 50,
        _ if is_steady_flutter => 75,
        _ => 150,
    };
    std::time::Duration::from_millis(ms)
}

/// The table for the permissions this process has now. Every
/// `permission_denied` entry carries the same message and details as the
/// adapter's own refusal ([`Permission::denied`]), so the core's refusal
/// names the permission, the executable and where to grant it.
pub fn capabilities(
    accessibility: bool,
    screen_recording: bool,
    executable: &Path,
    input: InputMode,
) -> Capabilities {
    let mut actions = action_capabilities();
    let mut permission_details = BTreeMap::new();
    let mut deny = |key: &str, permission: Permission| {
        let error = permission.denied(executable);
        permission_details.insert(
            key.to_owned(),
            PermissionDetail {
                message: error.message,
                details: error.details,
            },
        );
    };
    // Permission details remain available for an explicit system capture,
    // while app-owned screenshots do not require Screen Recording access.
    if !screen_recording {
        deny("screenshot", Permission::ScreenRecording);
    }
    if !accessibility {
        deny("snapshot", Permission::Accessibility);
        for (op, capability) in actions.iter_mut() {
            if !matches!(capability.support, Support::Supported | Support::Partial) {
                continue;
            }
            capability.support = Support::PermissionDenied;
            deny(op.as_str(), Permission::Accessibility);
        }
    }
    Capabilities {
        snapshot: if accessibility {
            Support::Supported
        } else {
            Support::PermissionDenied
        },
        screenshot: Support::Supported,
        actions,
        permission_details,
        unsupported_details: unsupported_details(),
        partial_details: partial_details(),
        default_input: input,
        batch: Support::Supported,
    }
}

/// A privacy permission the adapter needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Permission {
    Accessibility,
    ScreenRecording,
}

impl Permission {
    pub fn key(self) -> &'static str {
        match self {
            Permission::Accessibility => "accessibility",
            Permission::ScreenRecording => "screen_recording",
        }
    }

    fn pane(self) -> &'static str {
        match self {
            Permission::Accessibility => "Privacy & Security > Accessibility",
            Permission::ScreenRecording => "Privacy & Security > Screen & System Audio Recording",
        }
    }

    fn needed_for(self) -> &'static str {
        match self {
            Permission::Accessibility => "reading and operating app UIs",
            Permission::ScreenRecording => "screenshots",
        }
    }

    /// `permission_denied` naming the permission and the executable. qracer
    /// never opens the permission prompt or System Settings itself.
    pub fn denied(self, executable: &Path) -> Error {
        Error::new(
            ErrorCode::PermissionDenied,
            format!(
                "the {} permission is missing ({}). macOS grants it per app: turn it on in \
                 System Settings > {} for the app that runs qracer (the terminal or the app \
                 that started it), then restart the qracer daemon (`qracer daemon stop`). \
                 Executable: {}",
                self.key().replace('_', " "),
                self.needed_for(),
                self.pane(),
                executable.display()
            ),
        )
        .with_details(json!({
            "reason": "permission_missing",
            "permission": self.key(),
            "executable": executable,
            "settings": self.pane(),
        }))
    }
}

/// AXError codes (HIServices/AXError.h).
pub mod ax_code {
    pub const FAILURE: i32 = -25200;
    pub const ILLEGAL_ARGUMENT: i32 = -25201;
    pub const INVALID_UI_ELEMENT: i32 = -25202;
    pub const CANNOT_COMPLETE: i32 = -25204;
    pub const ATTRIBUTE_UNSUPPORTED: i32 = -25205;
    pub const ACTION_UNSUPPORTED: i32 = -25206;
    pub const NOT_IMPLEMENTED: i32 = -25208;
    pub const API_DISABLED: i32 = -25211;
    pub const NO_VALUE: i32 = -25212;
    pub const PARAMETERIZED_ATTRIBUTE_UNSUPPORTED: i32 = -25213;
}

/// The qracer error for a failed AX call `what` (e.g. `AXPress on e4`).
/// `CANNOT_COMPLETE` also happens when the app quit; callers check the
/// process first and report `stale_ref` in that case.
pub fn ax_failure(code: i32, what: &str, executable: &Path) -> Error {
    use ax_code::*;
    let details = |reason: &str| json!({"reason": reason, "ax_error": code});
    match code {
        INVALID_UI_ELEMENT => Error::new(
            ErrorCode::StaleRef,
            format!("{what}: the element no longer exists; take a new snapshot"),
        )
        .with_details(details("element_gone")),
        CANNOT_COMPLETE => Error::new(
            ErrorCode::Timeout,
            format!("{what}: the app did not answer within the AX messaging timeout"),
        )
        .with_details(details("app_not_responding")),
        API_DISABLED => Permission::Accessibility.denied(executable),
        ATTRIBUTE_UNSUPPORTED
        | ACTION_UNSUPPORTED
        | NOT_IMPLEMENTED
        | NO_VALUE
        | PARAMETERIZED_ATTRIBUTE_UNSUPPORTED => {
            Error::adapter_failed(format!("{what}: the element does not support this"))
                .with_details(details("not_supported_by_element"))
        }
        ILLEGAL_ARGUMENT => Error::adapter_failed(format!("{what}: the app rejected the value"))
            .with_details(details("value_rejected")),
        _ => Error::adapter_failed(format!("{what}: AX error {code}"))
            .with_details(details("ax_failure")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reading(front: i32, key: i32, pointer: (f64, f64), events: u64) -> Reading {
        Reading {
            frontmost: Some(front),
            key_focus: Some(key),
            pointer: Some(pointer),
            global_events: Some(events),
            other_pointer_events: Some(0),
            window_order: None,
        }
    }

    /// Harm if it fails: a background target window jumps on top of the owner's
    /// frontmost window during a click while frontmost PID stays unchanged, and
    /// the guard reports no disturbance and keeps firing clicks.
    #[test]
    fn background_window_rising_above_frontmost_fails_the_guard_even_when_focus_stays() {
        let below = Reading {
            window_order: Some(WindowOrder {
                target_window: 700,
                frontmost_window: 300,
                target_above_frontmost: false,
                windows_above_target: 3,
                frontmost_windows_above_target: vec![300],
                frontmost_windows_below_target: vec![],
                target_windows: vec![],
            }),
            ..reading(3, 3, (10.0, 10.0), 0)
        };
        let raised = Reading {
            window_order: Some(WindowOrder {
                target_window: 700,
                frontmost_window: 300,
                target_above_frontmost: true,
                windows_above_target: 0,
                frontmost_windows_above_target: vec![],
                frontmost_windows_below_target: vec![300],
                target_windows: vec![],
            }),
            ..reading(3, 3, (10.0, 10.0), 0)
        };
        let d = disturbance(7, &below, &raised, Some("mouse"));
        assert!(!d.front_switched && !d.focus_taken);
        assert!(d.window_raised);
        assert_eq!(d.evidence["window_raised"], true);
        assert_eq!(
            d.evidence["window_order"]["before"]["target_above_frontmost"],
            false
        );
        assert_eq!(
            d.evidence["window_order"]["after"]["target_above_frontmost"],
            true
        );
        assert_eq!(
            d.evidence["window_order"]["overtaken_frontmost_windows"],
            json!([300])
        );
        let error = d.check(ActionOp::Click).unwrap_err();
        assert_eq!(error.code, ErrorCode::AdapterFailed);
        assert_eq!(error.details["reason"], "window_raised");
        assert_eq!(error.details["guard"]["window_raised"], true);

        // Staying below passes.
        let stayed = disturbance(7, &below, &below, Some("mouse"));
        assert!(!stayed.window_raised);
        assert!(stayed.check(ActionOp::Click).is_ok());

        // Already above before the action passes.
        let already_above = disturbance(7, &raised, &raised, Some("mouse"));
        assert!(!already_above.window_raised);
        assert!(already_above.check(ActionOp::Click).is_ok());

        // Owner switching to another app or closing their frontmost window passes.
        let owner_switched = Reading {
            frontmost: Some(9),
            key_focus: Some(9),
            ..raised.clone()
        };
        assert!(!disturbance(7, &below, &owner_switched, None).window_raised);
        let front_window_closed = Reading {
            window_order: Some(WindowOrder {
                frontmost_window: 301,
                frontmost_windows_above_target: vec![],
                frontmost_windows_below_target: vec![301],
                ..raised.window_order.clone().unwrap()
            }),
            ..raised.clone()
        };
        assert!(!disturbance(7, &below, &front_window_closed, None).window_raised);
        let different_target_window = Reading {
            window_order: Some(WindowOrder {
                target_window: 701,
                ..raised.window_order.clone().unwrap()
            }),
            ..raised
        };
        assert!(!disturbance(7, &below, &different_target_window, None).window_raised);
    }

    #[test]
    fn an_action_that_leaves_the_owner_alone_passes() {
        let before = reading(3, 3, (10.0, 10.0), 5);
        let d = disturbance(7, &before, &before, Some("mouse"));
        assert_eq!(d.global_events, Some(0));
        assert_eq!(d.pointer_moved, Some(0.0));
        assert!(!d.focus_taken && !d.front_switched);
        assert!(d.check(ActionOp::Click).is_ok());
        assert_eq!(d.evidence["input_watch"], "mouse");
        let owner_moved = Reading {
            other_pointer_events: Some(3),
            ..reading(4, 4, (13.0, 14.0), 5)
        };
        let d = disturbance(7, &before, &owner_moved, None);
        assert_eq!(d.pointer_moved, Some(5.0));
        assert_eq!(d.other_pointer_events, Some(3));
        assert_eq!(d.evidence["owner_pointer_events"], 3);
        assert!(
            d.check(ActionOp::Click).is_ok(),
            "the owner may switch apps"
        );
        let unknown = Reading::default();
        let d = disturbance(7, &unknown, &unknown, None);
        assert_eq!((d.global_events, d.pointer_moved), (None, None));
        assert!(d.check(ActionOp::Key).is_ok());
    }

    #[test]
    fn focus_moving_to_the_target_or_leaked_input_fails_the_action() {
        let before = reading(3, 3, (0.0, 0.0), 0);
        let front = disturbance(7, &before, &reading(7, 7, (0.0, 0.0), 0), None);
        assert!(front.front_switched);
        let error = front.check(ActionOp::Click).unwrap_err();
        assert_eq!(error.code, ErrorCode::AdapterFailed);
        assert_eq!(error.details["reason"], "focus_disturbed");
        assert_eq!(error.details["guard"]["frontmost"]["after"], 7);
        let key = disturbance(7, &before, &reading(3, 7, (0.0, 0.0), 0), None);
        assert!(key.focus_taken && !key.front_switched);
        assert_eq!(
            key.check(ActionOp::Key).unwrap_err().details["reason"],
            "focus_disturbed"
        );
        let warped = disturbance(7, &before, &reading(3, 3, (100.0, 0.0), 0), None);
        assert_eq!(warped.pointer_moved, Some(100.0));
        assert_eq!(warped.other_pointer_events, Some(0));
        let error = warped.check(ActionOp::Click).unwrap_err();
        assert_eq!(error.code, ErrorCode::AdapterFailed);
        assert_eq!(error.details["reason"], "pointer_disturbed");
        assert_eq!(error.details["guard"]["pointer_moved_px"], 100.0);
        assert_eq!(error.details["guard"]["owner_pointer_events"], 0);
        let jitter = disturbance(7, &before, &reading(3, 3, (0.5, 0.5), 0), None);
        assert!(jitter.check(ActionOp::Click).is_ok());
        let owner_moved = Reading {
            other_pointer_events: Some(1),
            ..reading(3, 3, (100.0, 0.0), 0)
        };
        assert!(
            disturbance(7, &before, &owner_moved, None)
                .check(ActionOp::Click)
                .is_ok()
        );
        let unwatched = Reading {
            other_pointer_events: None,
            ..reading(3, 3, (100.0, 0.0), 0)
        };
        assert!(
            disturbance(7, &before, &unwatched, None)
                .check(ActionOp::Click)
                .is_ok()
        );
        let mouse_only = disturbance(7, &before, &before, Some("mouse"));
        let typed = mouse_only.clone().for_op(ActionOp::TypeText);
        assert_eq!(typed.global_events, None);
        assert_eq!(typed.evidence["global_input_events"], Value::Null);
        assert_eq!(typed.evidence["input_watch_covers_op"], false);
        let clicked = mouse_only.for_op(ActionOp::Click);
        assert_eq!(clicked.global_events, Some(0));
        assert_eq!(clicked.evidence["input_watch_covers_op"], true);
        let full =
            disturbance(7, &before, &before, Some("mouse_and_keyboard")).for_op(ActionOp::Key);
        assert_eq!(full.global_events, Some(0));
        let unwatched = disturbance(7, &before, &before, None).for_op(ActionOp::Click);
        assert_eq!(unwatched.evidence["input_watch_covers_op"], false);
        let leaked = disturbance(7, &before, &reading(3, 3, (0.0, 0.0), 2), None);
        assert_eq!(
            leaked.check(ActionOp::Drag).unwrap_err().details["reason"],
            "global_input_leaked"
        );
    }

    #[test]
    fn macos_14_is_the_minimum() {
        assert!(check_os_version(14, 0).is_ok());
        assert!(check_os_version(15, 3).is_ok());
        assert!(check_os_version(27, 2).is_ok());
        let error = check_os_version(13, 6).unwrap_err();
        assert_eq!(error.code, ErrorCode::Unsupported);
        assert_eq!(error.details["found"], "13.6");
    }

    #[test]
    fn capability_table_separates_input_classes() {
        let caps = capabilities(
            true,
            true,
            Path::new("/usr/local/bin/qracer"),
            InputMode::Semantic,
        );
        let get = |op| caps.actions[&op];
        for op in [
            ActionOp::Press,
            ActionOp::SetValue,
            ActionOp::Focus,
            ActionOp::Toggle,
            ActionOp::Select,
            ActionOp::ScrollIntoView,
            ActionOp::Increment,
            ActionOp::Decrement,
            ActionOp::Confirm,
            ActionOp::Cancel,
        ] {
            assert_eq!(get(op).input_class, InputClass::Semantic, "{op:?}");
            assert_eq!(get(op).human, Some(InputClass::TargetedInput), "{op:?}");
            assert!(!get(op).needs_foreground, "{op:?}");
        }
        assert_eq!(get(ActionOp::ShowMenu).input_class, InputClass::Semantic);
        assert_eq!(get(ActionOp::ShowMenu).human, None);
        assert_eq!(get(ActionOp::Raise).input_class, InputClass::Semantic);
        assert_eq!(get(ActionOp::Raise).support, Support::Unsupported);
        assert_eq!(get(ActionOp::Key).input_class, InputClass::TargetedInput);
        assert_eq!(
            get(ActionOp::TypeText).input_class,
            InputClass::TargetedInput
        );
        for op in [
            ActionOp::Click,
            ActionOp::DoubleClick,
            ActionOp::RightClick,
            ActionOp::Drag,
            ActionOp::Scroll,
        ] {
            assert_eq!(get(op).input_class, InputClass::TargetedInput, "{op:?}");
            assert!(!get(op).needs_foreground, "{op:?}");
            assert!(get(op).point, "{op:?}");
        }
        assert!(
            caps.actions
                .values()
                .all(|c| c.input_class != InputClass::GlobalInput),
            "nothing is sent through the global event stream"
        );
        assert_eq!(get(ActionOp::Hover).support, Support::Partial);
        assert_eq!(
            caps.partial_details["hover"].details["reason"],
            "tracking_areas_need_real_pointer"
        );
        assert_eq!(
            caps.actions.len(),
            ActionOp::ALL.len(),
            "every op is declared"
        );
        // The core's strict policy refuses the invasive ones.
        use qracer_core::adapter::{FocusPolicy, check_action};
        assert!(
            check_action(
                &caps,
                ActionOp::Press,
                FocusPolicy::Strict,
                InputMode::Semantic
            )
            .is_ok()
        );
        assert!(
            check_action(
                &caps,
                ActionOp::Key,
                FocusPolicy::Strict,
                InputMode::Semantic
            )
            .is_ok()
        );
        assert!(
            check_action(
                &caps,
                ActionOp::Click,
                FocusPolicy::Strict,
                InputMode::Semantic
            )
            .is_ok()
        );
        let error = check_action(
            &caps,
            ActionOp::Raise,
            FocusPolicy::Strict,
            InputMode::Semantic,
        )
        .unwrap_err();
        assert_eq!(error.code, ErrorCode::Unsupported);
        assert!(
            check_action(
                &caps,
                ActionOp::Hover,
                FocusPolicy::Strict,
                InputMode::Human
            )
            .is_ok()
        );
    }

    #[test]
    fn missing_permissions_show_in_the_table() {
        let caps = capabilities(
            false,
            false,
            Path::new("/usr/local/bin/qracer"),
            InputMode::Semantic,
        );
        assert_eq!(caps.snapshot, Support::PermissionDenied);
        assert_eq!(caps.screenshot, Support::Supported);
        assert!(
            caps.actions
                .iter()
                .filter(|(op, _)| !matches!(op, ActionOp::Hover | ActionOp::Raise))
                .all(|(_, c)| c.support == Support::PermissionDenied)
        );
        let caps = capabilities(
            true,
            false,
            Path::new("/usr/local/bin/qracer"),
            InputMode::Semantic,
        );
        assert_eq!(caps.snapshot, Support::Supported);
        assert_eq!(caps.screenshot, Support::Supported);
    }

    #[test]
    fn ax_errors_map_to_qracer_codes() {
        let exe = Path::new("/bin/qracer");
        let code_of = |ax| ax_failure(ax, "AXPress on e2", exe);
        let gone = code_of(ax_code::INVALID_UI_ELEMENT);
        assert_eq!(gone.code, ErrorCode::StaleRef);
        assert_eq!(gone.details["reason"], "element_gone");
        assert!(gone.message.starts_with("AXPress on e2"));
        assert_eq!(code_of(ax_code::CANNOT_COMPLETE).code, ErrorCode::Timeout);
        assert_eq!(
            code_of(ax_code::API_DISABLED).code,
            ErrorCode::PermissionDenied
        );
        for unsupported in [
            ax_code::ATTRIBUTE_UNSUPPORTED,
            ax_code::ACTION_UNSUPPORTED,
            ax_code::NOT_IMPLEMENTED,
            ax_code::NO_VALUE,
        ] {
            let error = code_of(unsupported);
            assert_eq!(error.code, ErrorCode::AdapterFailed);
            assert_eq!(error.details["reason"], "not_supported_by_element");
        }
        assert_eq!(
            code_of(ax_code::ILLEGAL_ARGUMENT).details["reason"],
            "value_rejected"
        );
        let other = code_of(ax_code::FAILURE);
        assert_eq!(other.details["reason"], "ax_failure");
        assert_eq!(other.details["ax_error"], -25200);
    }

    #[test]
    fn refusals_from_the_table_match_the_adapters_own() {
        use qracer_core::adapter::{FocusPolicy, check_action};
        let exe = Path::new("/usr/local/bin/qracer");
        let caps = capabilities(true, false, exe, InputMode::Semantic);
        let core = caps.permission_denied("screenshot", "generic".into());
        let own = Permission::ScreenRecording.denied(exe);
        assert_eq!(
            (core.code, core.message, core.details),
            (own.code, own.message, own.details)
        );
        assert!(!caps.permission_details.contains_key("snapshot"));
        let caps = capabilities(false, true, exe, InputMode::Semantic);
        let refused = check_action(
            &caps,
            ActionOp::Press,
            FocusPolicy::Strict,
            InputMode::Semantic,
        )
        .unwrap_err();
        assert_eq!(refused.code, ErrorCode::PermissionDenied);
        assert_eq!(refused.details["permission"], "accessibility");
        assert_eq!(refused.details["executable"], "/usr/local/bin/qracer");
        assert_eq!(
            refused.details["settings"],
            "Privacy & Security > Accessibility"
        );
        let snapshot = caps.permission_denied("snapshot", "generic".into());
        assert_eq!(snapshot.details["permission"], "accessibility");
        assert!(!caps.permission_details.contains_key("screenshot"));
    }

    #[test]
    fn permission_errors_name_the_permission_and_executable() {
        let exe = Path::new("/usr/local/bin/qracer");
        let error = Permission::Accessibility.denied(exe);
        assert_eq!(error.code, ErrorCode::PermissionDenied);
        assert_eq!(error.details["permission"], "accessibility");
        assert_eq!(error.details["executable"], "/usr/local/bin/qracer");
        assert!(error.message.contains("Privacy & Security > Accessibility"));
        assert!(error.message.contains("/usr/local/bin/qracer"));
        let error = Permission::ScreenRecording.denied(exe);
        assert_eq!(error.details["permission"], "screen_recording");
        assert!(error.message.contains("Screen & System Audio Recording"));
    }

    #[test]
    fn post_action_guard_preserves_dispatch_phase_retry_and_redacted_detail() {
        let secret = "TOP-SECRET-VALUE-99";
        let detail = json!({
            "cleared_by": "end_then_select_to_start",
            "value_after": secret,
            "actual": secret,
            "value_before": null,
            "click": {"window_number": 700, "value": secret},
            "verified": true,
        });
        let below = Reading {
            window_order: Some(WindowOrder {
                target_window: 700,
                frontmost_window: 300,
                target_above_frontmost: false,
                windows_above_target: 1,
                frontmost_windows_above_target: vec![300],
                frontmost_windows_below_target: vec![],
                target_windows: vec![TargetWindowOrder {
                    window: 700,
                    frontmost_windows_above: vec![300],
                    frontmost_windows_below: vec![],
                }],
            }),
            ..reading(3, 3, (10.0, 10.0), 0)
        };
        let raised = Reading {
            window_order: Some(WindowOrder {
                target_window: 700,
                frontmost_window: 300,
                target_above_frontmost: true,
                windows_above_target: 0,
                frontmost_windows_above_target: vec![],
                frontmost_windows_below_target: vec![300],
                target_windows: vec![TargetWindowOrder {
                    window: 700,
                    frontmost_windows_above: vec![],
                    frontmost_windows_below: vec![300],
                }],
            }),
            ..reading(3, 3, (10.0, 10.0), 0)
        };

        let cases = [
            (
                "window_raised",
                disturbance(7, &below, &raised, Some("mouse_and_keyboard")),
            ),
            (
                "focus_disturbed",
                disturbance(
                    7,
                    &reading(3, 3, (0.0, 0.0), 0),
                    &reading(7, 7, (0.0, 0.0), 0),
                    Some("mouse_and_keyboard"),
                ),
            ),
            (
                "global_input_leaked",
                disturbance(
                    7,
                    &reading(3, 3, (0.0, 0.0), 0),
                    &reading(3, 3, (0.0, 0.0), 1),
                    Some("mouse_and_keyboard"),
                ),
            ),
            (
                "pointer_disturbed",
                disturbance(
                    7,
                    &reading(3, 3, (0.0, 0.0), 0),
                    &reading(3, 3, (50.0, 0.0), 0),
                    Some("mouse_and_keyboard"),
                ),
            ),
        ];

        for (expected_reason, d) in cases {
            let error = d
                .check_after_dispatch(ActionOp::SetValue, detail.clone())
                .unwrap_err();
            assert_eq!(error.code, ErrorCode::AdapterFailed, "{expected_reason}");
            assert_eq!(error.details["reason"], expected_reason);
            assert_eq!(
                error.details["action_dispatched"], true,
                "{expected_reason}"
            );
            assert_eq!(
                error.details["phase"], "post_action_guard",
                "{expected_reason}"
            );
            assert_eq!(error.details["retry"], "observe_only", "{expected_reason}");
            assert_eq!(
                error.details["detail"]["cleared_by"],
                "end_then_select_to_start"
            );
            assert_eq!(
                error.details["detail"]["value_after"],
                json!({"redacted": true, "chars": secret.chars().count()})
            );
            assert_eq!(
                error.details["detail"]["click"]["value"],
                json!({"redacted": true, "chars": secret.chars().count()})
            );
            let serialized = serde_json::to_string(&error).unwrap();
            assert!(
                !serialized.contains(secret),
                "{expected_reason} leaked secret: {serialized}"
            );
        }

        let diag = set_focus_guard_diagnostic(7, &below, &raised);
        assert_eq!(diag["window_raised"], true);
        assert_eq!(diag["overtaken_frontmost_windows"], json!([300]));
        assert_eq!(diag["raised_target_windows"], json!([700]));
        let calm = set_focus_guard_diagnostic(7, &below, &below);
        assert_eq!(calm["window_raised"], false);
    }

    #[test]
    fn in_process_frontmost_and_adaptive_focus_settle_policies() {
        assert_eq!(
            resolve_in_process_frontmost(Some(42), WindowListFrontmost::Owner(42)),
            Some(42)
        );
        assert_eq!(
            resolve_in_process_frontmost(Some(42), WindowListFrontmost::Empty),
            Some(42)
        );
        // Disagreement, query failure, or missing AX focus triggers safe lsappinfo fallback (None).
        assert_eq!(
            resolve_in_process_frontmost(Some(42), WindowListFrontmost::Owner(99)),
            None
        );
        assert_eq!(
            resolve_in_process_frontmost(Some(42), WindowListFrontmost::QueryFailed),
            None
        );
        assert_eq!(
            resolve_in_process_frontmost(None, WindowListFrontmost::Owner(42)),
            None
        );

        // Top layer-0 opaque non-empty window owner extraction.
        let windows = [
            (10, 100, 25.0, 1.0, 100.0, 100.0), // overlay layer 25 -> skip
            (11, 101, 0.0, 0.0, 100.0, 100.0),  // alpha 0 -> skip
            (12, 102, 0.0, 1.0, 0.0, 100.0),    // zero width -> skip
            (13, 42, 0.0, 1.0, 800.0, 600.0),   // real frontmost layer-0 window
            (14, 7, 0.0, 1.0, 800.0, 600.0),
        ];
        assert_eq!(top_layer0_owner(&windows), Some(42));
        assert_eq!(top_layer0_owner(&windows[..3]), None);

        // Adaptive FOCUS_SETTLE: semantic=50ms, steady Flutter=75ms, other targeted=150ms.
        assert_eq!(
            effective_focus_settle(None, InputClass::Semantic, false),
            std::time::Duration::from_millis(50)
        );
        assert_eq!(
            effective_focus_settle(None, InputClass::TargetedInput, true),
            std::time::Duration::from_millis(75)
        );
        assert_eq!(
            effective_focus_settle(None, InputClass::TargetedInput, false),
            std::time::Duration::from_millis(150)
        );
        assert_eq!(
            effective_focus_settle(Some(0), InputClass::TargetedInput, false),
            std::time::Duration::ZERO
        );
        assert_eq!(
            effective_focus_settle(Some(120), InputClass::Semantic, false),
            std::time::Duration::from_millis(120)
        );
    }

    #[test]
    fn batch_post_action_guard_preserves_phase_and_masks_values_for_complete_and_partial() {
        let below = Reading {
            frontmost: Some(3),
            key_focus: Some(3),
            pointer: Some((10.0, 10.0)),
            global_events: Some(0),
            other_pointer_events: Some(0),
            window_order: Some(WindowOrder {
                target_window: 700,
                frontmost_window: 300,
                target_above_frontmost: false,
                windows_above_target: 1,
                frontmost_windows_above_target: vec![300],
                frontmost_windows_below_target: vec![],
                target_windows: vec![TargetWindowOrder {
                    window: 700,
                    frontmost_windows_above: vec![300],
                    frontmost_windows_below: vec![],
                }],
            }),
        };
        let raised = Reading {
            window_order: Some(WindowOrder {
                target_window: 700,
                frontmost_window: 300,
                target_above_frontmost: true,
                windows_above_target: 0,
                frontmost_windows_above_target: vec![],
                frontmost_windows_below_target: vec![300],
                target_windows: vec![TargetWindowOrder {
                    window: 700,
                    frontmost_windows_above: vec![],
                    frontmost_windows_below: vec![300],
                }],
            }),
            ..below.clone()
        };
        let d = disturbance(7, &below, &raised, Some("mouse_and_keyboard"))
            .for_ops(&[ActionOp::Click, ActionOp::TypeText]);
        let secret = "BATCH-SECRET-9876";

        // 1. All items dispatched -> post-action guard fails
        let complete_err = d
            .check_after_batch_dispatch(
                ActionOp::Click,
                json!({"guard": d.evidence, "typed": {"value": secret}}),
                None,
            )
            .unwrap_err();
        assert_eq!(complete_err.details["phase"], "post_action_guard");
        assert_eq!(complete_err.details["action_dispatched"], true);
        assert_eq!(complete_err.details["retry"], "observe_only");
        assert_eq!(complete_err.details["batch_state"], "complete");
        assert!(
            !serde_json::to_string(&complete_err)
                .unwrap()
                .contains(secret)
        );

        // 2. Partial items dispatched, mid-batch error -> post-action guard fails
        let msg_secret = "PRIOR-MSG-SECRET-4321";
        let prior = Error::adapter_failed(format!("mid-batch failed while typing {msg_secret}"))
            .with_details(json!({
                "reason": "element_gone",
                "count": 3,
                "dispatched_count": 1,
                "failed_index": 1,
                "steps": [{"index": 0, "op": "click", "status": "dispatched"}],
                "action_dispatched": true,
                "phase": "partial_action",
                "retry": "observe_only",
                "detail": {
                    "cleared_by": "end_then_select_to_start",
                    "verified": false,
                    "value_after": secret,
                    "set_focus_guard": {"window_raised": true, "raised_target_windows": [700]},
                },
            }));
        let partial_err = d
            .check_after_batch_dispatch(
                ActionOp::Click,
                json!({"guard": d.evidence, "partial_detail": prior.details["detail"]}),
                Some(&prior),
            )
            .unwrap_err();
        assert_eq!(partial_err.details["phase"], "post_action_guard");
        assert_eq!(partial_err.details["batch_state"], "partial");
        assert_eq!(partial_err.details["count"], 3);
        assert_eq!(partial_err.details["dispatched_count"], 1);
        assert_eq!(partial_err.details["failed_index"], 1);
        assert_eq!(partial_err.details["prior_error"]["code"], "adapter_failed");
        assert_eq!(partial_err.details["prior_error"]["reason"], "element_gone");
        assert_eq!(
            partial_err.details["prior_error"]["phase"],
            "partial_action"
        );
        assert!(
            partial_err.details["prior_error"].get("message").is_none(),
            "prior_error must not copy raw error message: {:?}",
            partial_err.details["prior_error"]
        );
        let serialized_partial = serde_json::to_string(&partial_err).unwrap();
        assert!(!serialized_partial.contains(secret));
        assert!(!serialized_partial.contains(msg_secret));

        // 3. Under both Explicit (protect) and SensitiveTarget privacy filtering,
        // complete and partial batch post-action guard errors keep safe detail facts
        // and leak 0% of secret text.
        let action_req = json!({
            "actions": [
                {"op": "click", "ref": "@1:e1"},
                {"op": "type-text", "ref": "@1:e2", "value": secret},
            ]
        });
        for reason in [
            qracer_core::privacy::Reason::Explicit,
            qracer_core::privacy::Reason::SensitiveTarget,
        ] {
            let privacy = qracer_core::privacy::StepPrivacy::of(reason);

            let mut complete = d
                .check_after_batch_dispatch(
                    ActionOp::Click,
                    json!({
                        "guard": d.evidence,
                        "stale": true,
                        "steps": [{"index": 0, "op": "click", "status": "dispatched", "started_ms": 0, "ended_ms": 4}],
                        "typed": {"value": secret},
                    }),
                    None,
                )
                .unwrap_err();
            qracer_core::privacy::withhold_from_action_error(&action_req, &privacy, &mut complete);
            assert_eq!(
                complete.details["detail"]["guard"]["window_raised"], true,
                "complete detail.guard dropped under {reason:?}: {complete:?}"
            );
            assert_eq!(
                complete.details["detail"]["stale"], true,
                "complete detail.stale dropped under {reason:?}: {complete:?}"
            );
            assert_eq!(
                complete.details["detail"]["steps"][0]["op"], "click",
                "complete detail.steps dropped under {reason:?}: {complete:?}"
            );
            assert!(!serde_json::to_string(&complete).unwrap().contains(secret));

            let mut partial = partial_err.clone();
            qracer_core::privacy::withhold_from_action_error(&action_req, &privacy, &mut partial);
            assert_eq!(
                partial.details["detail"]["guard"]["window_raised"], true,
                "partial detail.guard dropped under {reason:?}: {partial:?}"
            );
            assert_eq!(
                partial.details["detail"]["partial_detail"]["cleared_by"],
                "end_then_select_to_start",
                "partial detail.partial_detail dropped under {reason:?}: {partial:?}"
            );
            assert_eq!(
                partial.details["detail"]["partial_detail"]["set_focus_guard"]["window_raised"],
                true,
                "partial detail.partial_detail.set_focus_guard dropped under {reason:?}: {partial:?}"
            );
            assert_eq!(
                partial.details["prior_error"]["code"], "adapter_failed",
                "prior_error.code dropped under {reason:?}: {partial:?}"
            );
            assert_eq!(
                partial.details["prior_error"]["reason"], "element_gone",
                "prior_error.reason dropped under {reason:?}: {partial:?}"
            );
            let partial_json = serde_json::to_string(&partial).unwrap();
            assert!(!partial_json.contains(secret));
            assert!(!partial_json.contains(msg_secret));
        }
    }

    #[test]
    fn flutter_initial_activation_keeps_150ms_and_set_focus_guard_propagates_redacted_on_error() {
        // Initial activation: steady_before=false, steady_after=true -> NOT already steady -> 150ms!
        assert!(!is_already_steady_flutter(
            crate::toolkit::Toolkit::Flutter,
            false,
            true
        ));
        assert_eq!(
            effective_focus_settle(
                None,
                InputClass::TargetedInput,
                is_already_steady_flutter(crate::toolkit::Toolkit::Flutter, false, true)
            ),
            std::time::Duration::from_millis(150)
        );
        // Subsequent steady action: steady_before=true, steady_after=true -> 75ms
        assert!(is_already_steady_flutter(
            crate::toolkit::Toolkit::Flutter,
            true,
            true
        ));
        assert_eq!(
            effective_focus_settle(
                None,
                InputClass::TargetedInput,
                is_already_steady_flutter(crate::toolkit::Toolkit::Flutter, true, true)
            ),
            std::time::Duration::from_millis(75)
        );

        // set_focus_guard attached to subsequent key failure error redacts field values
        let secret = "KEY-ERR-SECRET-55";
        let err = Error::adapter_failed("value rejected").with_details(json!({
            "reason": "value_rejected",
            "actual": secret,
        }));
        let diag = json!({"window_raised": true, "raised_target_windows": [700]});
        let enriched = attach_set_focus_guard_to_error(err, Some(&diag));
        assert_eq!(enriched.details["set_focus_guard"]["window_raised"], true);
        assert_eq!(
            enriched.details["actual"],
            json!({"redacted": true, "chars": secret.chars().count()})
        );
        assert!(!serde_json::to_string(&enriched).unwrap().contains(secret));
    }

    #[test]
    fn window_list_query_failure_is_distinguished_from_empty_window_list() {
        assert_eq!(
            resolve_in_process_frontmost(Some(42), WindowListFrontmost::Owner(42)),
            Some(42)
        );
        assert_eq!(
            resolve_in_process_frontmost(Some(42), WindowListFrontmost::Empty),
            Some(42)
        );
        // Query failure MUST trigger fallback (None), unlike a genuinely empty list!
        assert_eq!(
            resolve_in_process_frontmost(Some(42), WindowListFrontmost::QueryFailed),
            None
        );
        assert_eq!(
            resolve_in_process_frontmost(Some(42), WindowListFrontmost::Owner(99)),
            None
        );
    }

    /// Harm if it fails: long-text sampling either probes every key on huge
    /// strings, loses the first raising key index, or omits clean bracketing
    /// around the transition.
    #[test]
    fn window_order_sampler_brackets_first_raise_and_bounds_long_text_probes() {
        let below = Reading {
            window_order: Some(WindowOrder {
                target_window: 700,
                frontmost_window: 300,
                target_above_frontmost: false,
                windows_above_target: 2,
                frontmost_windows_above_target: vec![300],
                frontmost_windows_below_target: vec![],
                target_windows: vec![TargetWindowOrder {
                    window: 700,
                    frontmost_windows_above: vec![300],
                    frontmost_windows_below: vec![],
                }],
            }),
            ..reading(3, 3, (10.0, 10.0), 0)
        };
        let raised = Reading {
            window_order: Some(WindowOrder {
                target_window: 700,
                frontmost_window: 300,
                target_above_frontmost: true,
                windows_above_target: 0,
                frontmost_windows_above_target: vec![],
                frontmost_windows_below_target: vec![300],
                target_windows: vec![TargetWindowOrder {
                    window: 700,
                    frontmost_windows_above: vec![],
                    frontmost_windows_below: vec![300],
                }],
            }),
            ..reading(3, 3, (10.0, 10.0), 0)
        };

        let mut short = WindowOrderSampler::new(7, below.clone(), std::time::Instant::now(), 6);
        short.record_at("after_focus", None, 1, &below);
        let mut probed_indices = Vec::new();
        for idx in 0..6 {
            if short.should_probe_key(idx) {
                probed_indices.push(idx);
                let r = if idx >= 3 { &raised } else { &below };
                short.record_at("after_key", Some(idx), 10 + idx as u64 * 40, r);
            }
        }
        assert_eq!(probed_indices, vec![0, 1, 2, 3, 5]);
        let samples = short.finish();
        assert_eq!(
            samples
                .iter()
                .map(|s| (s.stage, s.index, s.window_raised))
                .collect::<Vec<_>>(),
            vec![
                ("after_focus", None, false),
                ("after_key", Some(0), false),
                ("after_key", Some(2), false),
                ("after_key", Some(3), true),
                ("after_key", Some(5), true),
            ]
        );
        assert_eq!(samples[3].overtaken_frontmost_windows, vec![300]);
        assert_eq!(samples[3].raised_target_windows, vec![700]);

        let mut long = WindowOrderSampler::new(7, below.clone(), std::time::Instant::now(), 200);
        long.record_at("after_focus", None, 0, &below);
        let mut long_probes = 0;
        for idx in 0..200 {
            if long.should_probe_key(idx) {
                long_probes += 1;
                long.record_at("after_key", Some(idx), idx as u64, &below);
            }
        }
        assert!(
            long_probes <= 36,
            "expected bounded probes for 200 keys, got {long_probes}"
        );
        let long_samples = long.finish();
        assert_eq!(
            long_samples
                .iter()
                .map(|s| (s.stage, s.index, s.window_raised))
                .collect::<Vec<_>>(),
            vec![
                ("after_focus", None, false),
                ("after_key", Some(0), false),
                ("after_key", Some(199), false),
            ]
        );

        let fg = reading(7, 7, (10.0, 10.0), 0);
        let fg_sampler = WindowOrderSampler::new(7, fg, std::time::Instant::now(), 10);
        let fg_probed: Vec<usize> = (0..10)
            .filter(|&idx| fg_sampler.should_probe_key(idx))
            .collect();
        assert_eq!(fg_probed, vec![0, 9]);
    }
}
