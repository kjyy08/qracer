use super::pointer_delivery::pointer_on;
use super::*;

const TEXT_ROLES: &[&str] = &["AXTextField", "AXTextArea", "AXComboBox", "AXSearchField"];
const SCROLL_TRIES: u32 = 12;
const SCROLL_SETTLE: Duration = Duration::from_millis(120);
const UNREACHABLE: &[&str] = &["no_frame", "offscreen_target", "point_outside_window"];

/// An element action sent as pointer and key input.
pub(in crate::adapter) struct HumanJob {
    pub key: u64,
    pub generation: u64,
    pub pid: i32,
    pub element: u32,
    pub op: ActionOp,
    pub value: Option<String>,
    pub selector: Option<WindowSelector>,
    pub toolkit: Toolkit,
    pub covered_flutter: bool,
    pub synthetic_active: Option<input::Window>,
    pub tracker: Option<crate::activation::ActivationTracker>,
    pub approach: Option<Approach>,
    /// The accessibility action may stand in when no pointer or key route
    /// reaches the element.
    pub fallback: bool,
    /// Whether a pointer action waits to see the window change.
    pub observe_effect: bool,
    pub window_order_baseline: Option<WindowOrderBaseline>,
}

pub(in crate::adapter) struct HumanDone {
    pub detail: Value,
    pub activation: ActivationEffect,
    pub path: InputMode,
    pub fallback_reason: Option<String>,
}

/// What a person clicks for `op` on `element`, when it is not the element
/// itself: the labelled item of `select`, the arrow of `increment` and
/// `decrement`, the scroll area of `scroll-into-view`.
pub(in crate::adapter) fn aim_of(
    element: &CFRetained<AXUIElement>,
    op: ActionOp,
    value: Option<&str>,
) -> Option<CFRetained<AXUIElement>> {
    match op {
        ActionOp::Select => select_item(element, value?).ok(),
        ActionOp::Increment | ActionOp::Decrement => stepper_arrow(element, op),
        ActionOp::ScrollIntoView => scroll_area(element),
        _ => None,
    }
}

pub(in crate::adapter) fn human_sync(world: &mut World, mut job: HumanJob) -> Step<HumanDone> {
    let result = human_sync_inner(world, &mut job);
    if result.is_err() {
        let still_active = job
            .tracker
            .as_ref()
            .map_or(job.synthetic_active, |t| t.steady());
        if let Some(window) = still_active {
            let frontmost = world.frontmost_pid();
            if let Some(tracker) = &job.tracker {
                tracker.deactivate_window(window, frontmost);
            } else if frontmost != Some(window.pid) {
                let _ = input::synthetic_activation(window, false);
            }
        }
    }
    result
}

fn human_sync_inner(world: &mut World, job: &mut HumanJob) -> Step<HumanDone> {
    let _encoding = input::ModifierEncodingGuard::new(job.toolkit);
    let el = world.element(job.key, job.generation, job.element)?;
    let what = format!("{} on e{}", job.op.as_str(), job.element);
    let what = what.as_str();
    let role = ax::text_attribute(&el, "AXRole").map_err(ax_step(what))?;
    let focused = || ax::bool_attribute(&el, "AXFocused").ok().flatten() == Some(true);
    let text_field = role.as_deref().is_some_and(|r| TEXT_ROLES.contains(&r));
    match job.op {
        ActionOp::Press | ActionOp::Focus => match click(world, job, el.clone())? {
            Ok(done) => Ok(done),
            Err(reason) => fallback(world, job, &reason, what),
        },
        ActionOp::Toggle => {
            check_toggleable(&el, role.as_deref(), what)?;
            match click(world, job, el.clone())? {
                Ok(mut done) => {
                    done.detail["value"] = json!(checked_value(&el));
                    Ok(done)
                }
                Err(reason) => fallback(world, job, &reason, what),
            }
        }
        ActionOp::Select => {
            let item = select_item(&el, job.value.as_deref().unwrap_or_default())?;
            match click(world, job, item)? {
                Ok(mut done) => {
                    done.detail["selected"] = json!(job.value);
                    Ok(done)
                }
                Err(reason) => fallback(world, job, &reason, what),
            }
        }
        ActionOp::Increment | ActionOp::Decrement => match stepper_arrow(&el, job.op) {
            Some(arrow) => match click(world, job, arrow)? {
                Ok(done) => Ok(done),
                Err(reason) => fallback(world, job, &reason, what),
            },
            None => fallback(world, job, "no_stepper_arrow", what),
        },
        ActionOp::Confirm | ActionOp::Cancel => {
            let key = if job.op == ActionOp::Confirm {
                "return"
            } else {
                "escape"
            };
            let mut clicked = None;
            let mut used = None;
            if !focused() {
                if !text_field {
                    return fallback(world, job, "not_focused", what);
                }
                match click(world, job, el.clone())? {
                    Ok(done) => {
                        used = done.activation.used;
                        clicked = Some(done);
                    }
                    Err(reason) => return fallback(world, job, &reason, what),
                }
            }
            let (mut detail, activation) = keys_on(world, job, ActionOp::Key, key)?;
            used = activation.used.or(used);
            if let Some(clicked) = clicked {
                detail["click"] = clicked.detail;
            }
            Ok(human(
                detail,
                ActivationEffect {
                    used,
                    steady: job.synthetic_active,
                },
            ))
        }
        ActionOp::SetValue => {
            if !text_field {
                return fallback(world, job, "not_text_field", what);
            }
            let mut clicked = None;
            let mut used = None;
            if !focused() {
                match click(world, job, el.clone())? {
                    Ok(done) => {
                        used = done.activation.used;
                        clicked = Some(done);
                    }
                    Err(reason) => return fallback(world, job, &reason, what),
                }
            }
            let (ax_focus, set_focus_guard) =
                if clicked.is_some() && job.toolkit == Toolkit::Flutter {
                    focus_flutter_after_click(world, &el, job, what)?
                } else {
                    (false, None)
                };
            let after_focus = (|| -> Step<HumanDone> {
                let pid = job.pid;
                let mut clear_samples: Vec<Value> = Vec::new();
                let (cleared_by, length) = if job.toolkit == Toolkit::Flutter {
                    // Posted cmd+a does not select in a Flutter field, and its
                    // editing element comes and goes between key events, so the
                    // selection is made without reading it; the value read back
                    // at the end decides.
                    let (d1, act1) = keys_on(world, job, ActionOp::Key, "cmd+down")?;
                    merge_key_samples(&mut clear_samples, &d1);
                    used = act1.used.or(used);
                    let (d2, act2) = keys_on(world, job, ActionOp::Key, "cmd+shift+up")?;
                    merge_key_samples(&mut clear_samples, &d2);
                    used = act2.used.or(used);
                    ("end_then_select_to_start", None)
                } else {
                    let (d1, act1) = keys_on(world, job, ActionOp::Key, "cmd+a")?;
                    merge_key_samples(&mut clear_samples, &d1);
                    used = act1.used.or(used);
                    let held = ax::text_attribute(&el, "AXValue")
                        .ok()
                        .flatten()
                        .unwrap_or_default();
                    let length = held.encode_utf16().count();
                    let cleared_by = if length == 0 {
                        "empty"
                    } else if ax::range_attribute(&el, "AXSelectedTextRange")
                        == Some((0, length as isize))
                    {
                        "select_all"
                    } else {
                        let (d2, act2) = keys_on(world, job, ActionOp::Key, "cmd+down")?;
                        merge_key_samples(&mut clear_samples, &d2);
                        used = act2.used.or(used);
                        for _ in 0..length {
                            let (d3, act3) = keys_on(world, job, ActionOp::Key, "delete")?;
                            merge_key_samples(&mut clear_samples, &d3);
                            used = act3.used.or(used);
                        }
                        "end_and_delete"
                    };
                    (cleared_by, Some(length))
                };
                let value = job.value.clone().unwrap_or_default();
                let (mut detail, activation) = if value.is_empty() {
                    if cleared_by != "empty" && cleared_by != "end_and_delete" {
                        keys_on(world, job, ActionOp::Key, "delete")?
                    } else {
                        let mut detail = json!({});
                        if !clear_samples.is_empty() {
                            detail["window_order_samples"] = json!(clear_samples);
                        }
                        (detail, ActivationEffect::unchanged(job.synthetic_active))
                    }
                } else {
                    let (detail, activation) = type_text_for_replace(world, job, &value)?;
                    job.synthetic_active = activation.steady;
                    (detail, activation)
                };
                used = activation.used.or(used);
                let deadline = Instant::now() + SETTLE_WAIT;
                let after = loop {
                    let after = ax::text_attribute(&text_reader(pid, &el), "AXValue")
                        .ok()
                        .flatten();
                    if after.as_deref() == Some(value.as_str()) || Instant::now() >= deadline {
                        break after;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                };
                if after.as_deref() != Some(value.as_str()) {
                    let mut details = json!({
                        "reason": "value_rejected",
                        "action_dispatched": true,
                        "actual": after,
                        "cleared_by": cleared_by,
                        "held_length": length,
                        "input_source": keys::input_source(),
                    });
                    if let Some(samples) = detail.get("window_order_samples") {
                        details["window_order_samples"] = samples.clone();
                    }
                    return Err(Failure::Other(
                        Error::adapter_failed(format!(
                            "{what}: after select-all and typing, the field does not hold the value"
                        ))
                        .with_details(details),
                    ));
                }
                detail["value_after"] = json!(after);
                detail["verified"] = json!(true);
                detail["cleared_by"] = json!(cleared_by);
                detail["note"] =
                    json!("the field's value, as the app reports it, shows the typed text");
                if ax_focus {
                    detail["ax_focus_after_click"] = json!(AX_FOCUS_NOTE);
                }
                if let Some(guard_diag) = &set_focus_guard {
                    detail["set_focus_guard"] = guard_diag.clone();
                }
                if let Some(clicked) = clicked {
                    detail["click"] = clicked.detail;
                }
                Ok(human(
                    detail,
                    ActivationEffect {
                        used,
                        steady: job.synthetic_active,
                    },
                ))
            })();
            after_focus.map_err(|failure| attach_set_focus_guard(failure, set_focus_guard.as_ref()))
        }
        ActionOp::ScrollIntoView => scroll_into_view(world, job, &el, what),
        ActionOp::TypeText => {
            let mut clicked = None;
            let mut used = None;
            if !focused() {
                match click(world, job, el.clone())? {
                    Ok(done) => {
                        used = done.activation.used;
                        clicked = Some(done);
                    }
                    Err(reason) => return fallback(world, job, &reason, what),
                }
            }
            let (ax_focus, set_focus_guard) =
                if clicked.is_some() && job.toolkit == Toolkit::Flutter {
                    focus_flutter_after_click(world, &el, job, what)?
                } else {
                    (false, None)
                };
            let value = job.value.clone().unwrap_or_default();
            let (mut detail, activation) = keys_on(world, job, ActionOp::TypeText, &value)
                .map_err(|failure| attach_set_focus_guard(failure, set_focus_guard.as_ref()))?;
            used = activation.used.or(used);
            if let Some(clicked) = clicked {
                detail["click"] = clicked.detail;
            }
            if ax_focus {
                detail["ax_focus_after_click"] = json!(AX_FOCUS_NOTE);
            }
            if let Some(guard_diag) = set_focus_guard {
                detail["set_focus_guard"] = guard_diag;
            }
            Ok(human(
                detail,
                ActivationEffect {
                    used,
                    steady: job.synthetic_active,
                },
            ))
        }
        other => Err(Failure::Other(Error::adapter_failed(format!(
            "internal: {} has no pointer and key route",
            other.as_str()
        )))),
    }
}

/// The element that holds the text being edited: the app's focused text
/// element when it has one (Flutter edits through its own text input
/// element, made anew on each activation, and leaves the field's value
/// stale), else `element`. Look it up again for every read.
fn text_reader(pid: i32, element: &CFRetained<AXUIElement>) -> CFRetained<AXUIElement> {
    match ax::element_attribute(&ax::application(pid), "AXFocusedUIElement") {
        Ok(Some(focused))
            if matches!(
                ax::text_attribute(&focused, "AXRole")
                    .ok()
                    .flatten()
                    .as_deref(),
                Some("AXTextArea" | "AXTextField")
            ) =>
        {
            focused
        }
        _ => element.clone(),
    }
}

/// Why a Flutter field clicked by the human path is also focused through
/// accessibility: only then does it report its value and selection there.
const AX_FOCUS_NOTE: &str = "Flutter reports a field's text and selection to accessibility only when it is focused through it";

/// Applies `AXFocused = true` after clicking a Flutter text field and captures
/// a Z-order diagnostic immediately before and after so any window raise can
/// be attributed to `set_focus` versus later key events.
fn focus_flutter_after_click(
    world: &World,
    el: &CFRetained<AXUIElement>,
    job: &HumanJob,
    what: &str,
) -> Step<(bool, Option<Value>)> {
    let pid = job.pid;
    let win_id = window_of(el, what).ok().and_then(|w| ax::window_id(&w));
    let front_before = world.frontmost_pid();
    let before_focus = guard::read_live_for_target(front_before, front_before, pid, win_id);
    let focused_now = set_focus(el, what)?;
    let front_after = world.frontmost_pid();
    let after_focus = guard::read_live_for_target(front_after, front_after, pid, win_id);
    let diag =
        focused_now.then(|| policy::set_focus_guard_diagnostic(pid, &before_focus, &after_focus));
    if focused_now && let Some(tracker) = &job.tracker {
        tracker.renew_after_focus();
    }
    Ok((focused_now, diag))
}

fn attach_set_focus_guard(failure: Failure, guard_diag: Option<&Value>) -> Failure {
    match failure {
        Failure::Other(error) => {
            Failure::Other(policy::attach_set_focus_guard_to_error(error, guard_diag))
        }
        other => other,
    }
}

/// How long the field may take to show the value it was given.
const SETTLE_WAIT: Duration = Duration::from_millis(600);

fn human(detail: Value, activation: ActivationEffect) -> HumanDone {
    HumanDone {
        detail,
        activation,
        path: InputMode::Human,
        fallback_reason: None,
    }
}

/// A click on `aim`; `Err(reason)` inside when no click can reach it (no
/// frame, off every display, outside the window) and nothing was sent.
fn click(
    world: &mut World,
    job: &mut HumanJob,
    aim: CFRetained<AXUIElement>,
) -> Step<std::result::Result<HumanDone, String>> {
    let pointer = PointerJob {
        key: job.key,
        generation: job.generation,
        pid: job.pid,
        selector: job.selector.clone(),
        bound_window_id: None,
        target: ActTarget::Element {
            element: job.element,
        },
        op: ActionOp::Click,
        to: None,
        scroll: None,
        options: crate::pointer_plan::PointerOptions::default(),
        toolkit: job.toolkit,
        covered_flutter: job.covered_flutter,
        synthetic_active: job.synthetic_active,
        tracker: job.tracker.clone(),
        approach: job.approach.take(),
        observe_effect: job.observe_effect,
    };
    match pointer_on(world, pointer, Some(aim)) {
        Ok((detail, activation)) => {
            job.synthetic_active = activation.steady;
            Ok(Ok(human(detail, activation)))
        }
        Err(Failure::Other(error)) => match unreachable(&error) {
            Some(reason) => Ok(Err(reason)),
            None => Err(Failure::Other(error)),
        },
        Err(other) => Err(other),
    }
}

fn unreachable(error: &Error) -> Option<String> {
    let reason = error.details["reason"].as_str()?;
    UNREACHABLE.contains(&reason).then(|| reason.to_owned())
}

fn merge_key_samples(merged: &mut Vec<Value>, step_detail: &Value) {
    let Some(samples) = step_detail
        .get("window_order_samples")
        .and_then(Value::as_array)
    else {
        return;
    };
    let cap = policy::MAX_WINDOW_ORDER_SAMPLES - 1;
    for sample in samples {
        let raised = sample["window_raised"] == true;
        let prev_raised = merged.last().is_some_and(|s| s["window_raised"] == true);
        if merged.is_empty() || raised != prev_raised {
            if merged.len() < cap {
                merged.push(sample.clone());
            }
        } else if merged.len() >= 2 && sample["stage"] == "after_key" {
            let tail_is_same_state = merged
                .get(merged.len() - 2)
                .is_some_and(|prev| prev["window_raised"] == sample["window_raised"]);
            if tail_is_same_state {
                *merged.last_mut().unwrap() = sample.clone();
            } else if merged.len() < cap {
                merged.push(sample.clone());
            }
        } else if merged.len() < cap && sample["stage"] == "after_key" {
            merged.push(sample.clone());
        }
    }
}

/// Keys to the app, with the element focused first by `act_sync` if the
/// click did not focus it.
fn keys_on(
    world: &mut World,
    job: &mut HumanJob,
    op: ActionOp,
    value: &str,
) -> Step<(Value, ActivationEffect)> {
    let chord = match op {
        ActionOp::Key => Some(keys::parse(value)?),
        _ => None,
    };
    let (detail, activation) = act_sync_with_baseline(
        world,
        ElementAction {
            key: job.key,
            generation: job.generation,
            element: job.element,
            op,
            value: Some(value),
            chord: chord.as_ref(),
            pid: job.pid,
            toolkit: job.toolkit,
            input: InputMode::Human,
            synthetic_active: job.synthetic_active,
            tracker: job.tracker.clone(),
            window_order_baseline: job.window_order_baseline.clone(),
        },
    )?;
    job.synthetic_active = activation.steady;
    Ok((detail, activation))
}

/// The accessibility action instead, when allowed; else `adapter_failed`
/// (`human_path_unavailable`).
fn fallback(world: &mut World, job: &HumanJob, reason: &str, what: &str) -> Step<HumanDone> {
    if !job.fallback {
        return Err(Failure::Other(
            Error::adapter_failed(format!(
                "{what}: no pointer or key input reaches the element ({reason}), and --no-fallback forbids the accessibility action"
            ))
            .with_details(json!({"reason": "human_path_unavailable", "cause": reason})),
        ));
    }
    let (detail, activation) = act_sync(
        world,
        job.key,
        job.generation,
        job.element,
        job.op,
        job.value.as_deref(),
        None,
        job.pid,
        job.toolkit,
        InputMode::Semantic,
        job.synthetic_active,
        job.tracker.clone(),
    )?;
    Ok(HumanDone {
        detail,
        activation,
        path: InputMode::Semantic,
        fallback_reason: Some(reason.to_owned()),
    })
}

fn stepper_arrow(element: &AXUIElement, op: ActionOp) -> Option<CFRetained<AXUIElement>> {
    let wanted = if op == ActionOp::Increment {
        "AXIncrementArrow"
    } else {
        "AXDecrementArrow"
    };
    let mut queue: VecDeque<(CFRetained<AXUIElement>, u32)> =
        ax::elements_attribute(element, "AXChildren")
            .unwrap_or_default()
            .into_iter()
            .map(|child| (child, 1))
            .collect();
    while let Some((candidate, depth)) = queue.pop_front() {
        if ax::text_attribute(&candidate, "AXSubrole")
            .ok()
            .flatten()
            .as_deref()
            == Some(wanted)
        {
            return Some(candidate);
        }
        if depth < 2 {
            for child in ax::elements_attribute(&candidate, "AXChildren").unwrap_or_default() {
                queue.push_back((child, depth + 1));
            }
        }
    }
    None
}

fn scroll_area(element: &AXUIElement) -> Option<CFRetained<AXUIElement>> {
    const MAX_DEPTH: usize = 64;
    let mut current = ax::element_attribute(element, "AXParent").ok().flatten();
    for _ in 0..MAX_DEPTH {
        let parent = current?;
        if ax::text_attribute(&parent, "AXRole")
            .ok()
            .flatten()
            .as_deref()
            == Some("AXScrollArea")
        {
            return Some(parent);
        }
        current = ax::element_attribute(&parent, "AXParent").ok().flatten();
    }
    None
}

fn shown_in(element: CGRect, area: CGRect) -> bool {
    let inside = |at: f64, size: f64, from: f64, extent: f64| {
        if size <= extent {
            at >= from - 1.0 && at + size <= from + extent + 1.0
        } else {
            at + size / 2.0 >= from && at + size / 2.0 <= from + extent
        }
    };
    inside(
        element.origin.x,
        element.size.width,
        area.origin.x,
        area.size.width,
    ) && inside(
        element.origin.y,
        element.size.height,
        area.origin.y,
        area.size.height,
    )
}

/// Wheel steps over the scroll area toward the element until it shows.
fn scroll_into_view(
    world: &mut World,
    job: &mut HumanJob,
    el: &CFRetained<AXUIElement>,
    what: &str,
) -> Step<HumanDone> {
    let Some(area) = scroll_area(el) else {
        return fallback(world, job, "no_scroll_area", what);
    };
    let frames =
        || -> Option<(CGRect, CGRect)> { Some((ax::frame(el).ok()??, ax::frame(&area).ok()??)) };
    let Some((mut element, region)) = frames() else {
        return fallback(world, job, "no_frame", what);
    };
    let mut steps = Vec::new();
    let mut used = None;
    for _ in 0..SCROLL_TRIES {
        if shown_in(element, region) {
            return Ok(human(
                json!({"scroll_area": bounds(region), "frame": bounds(element), "wheel_steps": steps}),
                ActivationEffect {
                    used,
                    steady: job.synthetic_active,
                },
            ));
        }
        let center = |r: CGRect| {
            (
                r.origin.x + r.size.width / 2.0,
                r.origin.y + r.size.height / 2.0,
            )
        };
        let (ex, ey) = center(element);
        let (ax_, ay) = center(region);
        let limit = |d: f64, extent: f64| d.clamp(-extent * 0.8, extent * 0.8);
        let (dx, dy) = (
            limit(ex - ax_, region.size.width),
            limit(ey - ay, region.size.height),
        );
        let pointer = PointerJob {
            key: job.key,
            generation: job.generation,
            pid: job.pid,
            selector: job.selector.clone(),
            bound_window_id: None,
            target: ActTarget::Element {
                element: job.element,
            },
            op: ActionOp::Scroll,
            to: None,
            scroll: Some(ScrollBy::Delta { dx, dy }),
            options: crate::pointer_plan::PointerOptions::default(),
            toolkit: job.toolkit,
            covered_flutter: job.covered_flutter,
            synthetic_active: job.synthetic_active,
            tracker: job.tracker.clone(),
            approach: job.approach.take().or_else(|| {
                Some(Approach {
                    from: None,
                    started: Instant::now(),
                    duration: Duration::ZERO,
                    pressed: None,
                })
            }),
            observe_effect: job.observe_effect,
        };
        let (detail, activation) = match pointer_on(world, pointer, Some(area.clone())) {
            Ok(done) => done,
            Err(Failure::Other(mut error)) => match unreachable(&error) {
                Some(reason) if steps.is_empty() => return fallback(world, job, &reason, what),
                _ => {
                    if !steps.is_empty() {
                        error.details["action_dispatched"] = json!(true);
                        error.details["phase"] = json!("partial_action");
                        error.details["retry"] = json!("observe_only");
                    }
                    return Err(Failure::Other(error));
                }
            },
            Err(other) => return Err(other),
        };
        job.synthetic_active = activation.steady;
        used = activation.used.or(used);
        steps.push(json!({
            "scroll": detail["scroll"],
            "hit_test": detail["hit_test"],
            "events": detail["events"],
        }));
        std::thread::sleep(SCROLL_SETTLE);
        let Some((moved, _)) = frames() else { break };
        if moved == element {
            break;
        }
        element = moved;
    }
    if steps.is_empty() {
        return fallback(world, job, "scroll_did_not_move", what);
    }
    Err(Failure::Other(
        Error::adapter_failed(format!(
            "{what}: wheel steps over the scroll area did not bring the element into view"
        ))
        .with_details(json!({
            "reason": "scroll_did_not_reach",
            "frame": bounds(element),
            "scroll_area": bounds(region),
            "wheel_steps": steps.len(),
        })),
    ))
}
