use super::*;

/// The drawn pointer's travel that the posted moves follow, and the signal
/// for its press mark.
pub(in crate::adapter) struct Approach {
    pub from: Option<(f64, f64)>,
    pub started: Instant,
    pub duration: Duration,
    pub pressed: Option<tokio::sync::oneshot::Sender<()>>,
}

fn approach_events(
    approach: Approach,
    target: input::Window,
    source: Bounds,
    destination: Bounds,
    at: WindowPoint,
) -> Result<(u32, Option<tokio::sync::oneshot::Sender<()>>)> {
    let translated = |point: (f64, f64)| {
        let point = crate::pointer_plan::translate_point(
            &source,
            &destination,
            WindowPoint {
                x: point.0,
                y: point.1,
            },
        );
        (point.x, point.y)
    };
    let mut moves = 0;
    let from = approach.from.unwrap_or((at.x, at.y));
    if !approach.duration.is_zero() {
        for tick in 1.. {
            let elapsed = overlay::FRAME * tick;
            if elapsed >= approach.duration {
                break;
            }
            sleep_until(approach.started + elapsed);
            let point = overlay::interpolate(
                from,
                (at.x, at.y),
                elapsed.as_secs_f64() / approach.duration.as_secs_f64(),
                false,
            );
            input::mouse_moved(target, translated(point))?;
            moves += 1;
        }
        sleep_until(approach.started + approach.duration);
    }
    input::mouse_moved(target, translated((at.x, at.y)))?;
    Ok((moves + 1, approach.pressed))
}

pub(in crate::adapter) fn pointer_sync(
    world: &mut World,
    job: PointerJob,
) -> Step<(Value, ActivationEffect)> {
    pointer_on(world, job, None)
}

/// A pointer action on `aim` when given, else on the job's target. With an
/// approach the action is checked against what a person would hit there,
/// and pointer moves along the drawn pointer's path come first.
pub(in crate::adapter) fn pointer_on(
    world: &mut World,
    mut job: PointerJob,
    aim: Option<CFRetained<AXUIElement>>,
) -> Step<(Value, ActivationEffect)> {
    let _encoding = input::ModifierEncodingGuard::new(job.toolkit);
    let what = job.op.as_str();
    let aim = match (aim, job.target) {
        (Some(el), _) => Some(el),
        (None, ActTarget::Element { element }) => {
            Some(world.element(job.key, job.generation, element)?)
        }
        (None, ActTarget::Point { .. }) => None,
    };
    let (window, frame, at, page) = match (&aim, job.target) {
        (Some(el), _) => {
            let window = window_of(el, what)?;
            let frame = window_frame(&window)?;
            let rect = ax::frame(el)
                .map_err(ax_step(what))?
                .ok_or_else(|| refused("no_frame", format!("{what}: the element has no frame")))?;
            let at = WindowPoint {
                x: rect.origin.x + rect.size.width / 2.0 - frame.origin.x,
                y: rect.origin.y + rect.size.height / 2.0 - frame.origin.y,
            };
            (window, frame, at, rect.size.height)
        }
        (None, ActTarget::Element { .. }) => unreachable!("an element target has an aim"),
        (None, ActTarget::Point { point }) => {
            let app = ax::application(job.pid);
            let window = match point.window_id {
                Some(id) => ax::elements_attribute(&app, "AXWindows")
                    .map_err(ax_step(what))?
                    .into_iter()
                    .find(|window| ax::window_id(window) == Some(id))
                    .ok_or_else(|| {
                        Failure::Other(
                            Error::new(ErrorCode::StaleRef, "the screenshot window is gone")
                                .with_details(json!({"reason": "window_gone", "window_id": id})),
                        )
                    })?,
                None => target_window_bound(&app, job.selector.as_ref(), job.bound_window_id)?,
            };
            let frame = window_frame(&window)?;
            if crate::pointer_plan::shot_geometry_changed(bounds(frame), point) {
                return Err(Failure::Other(
                    Error::new(
                        ErrorCode::StaleRef,
                        "the window moved or changed size since the screenshot; take a new screenshot",
                    )
                    .with_details(json!({
                        "reason": "window_moved",
                        "window": bounds(frame),
                        "shot_window": point.window,
                    })),
                ));
            }
            (
                window,
                frame,
                WindowPoint {
                    x: point.x,
                    y: point.y,
                },
                frame.size.height,
            )
        }
    };
    let points: Vec<_> = [Some(at), job.to].into_iter().flatten().collect();
    if let Some(point) = crate::pointer_plan::PointerPlan::invalid_point(&bounds(frame), &points) {
        return Err(refused(
            "point_outside_window",
            format!(
                "{what}: ({}, {}) is outside the window ({} x {} points)",
                point.x, point.y, frame.size.width, frame.size.height
            ),
        ));
    }
    occlusion::reject_minimized(&window, what)?;
    let screens: Vec<Bounds> = capture::screens_with_scale()
        .into_iter()
        .map(|(rect, _)| bounds(rect))
        .collect();
    let main = ax::bool_attribute(&window, "AXMain").ok().flatten() == Some(true);
    let app_active = world.frontmost_pid() == Some(job.pid);
    let key_window = ax::element_attribute(&ax::application(job.pid), "AXFocusedWindow")
        .ok()
        .flatten()
        .is_some_and(|focused| focused == window);
    let plan = crate::pointer_plan::PointerPlan::new(
        &bounds(frame),
        &points,
        &screens,
        job.toolkit,
        key_window,
        app_active,
    )
    .for_coverage(job.covered_flutter);
    let offscreen = &plan.outside;
    if plan.refuses_offscreen(job.toolkit) {
        let hint = "move the window onto a display, then take a new screenshot";
        return Err(Failure::Other(
            Error::adapter_failed(format!(
                "{what}: the point lies on no display, and {} does not take input there; {hint}",
                job.toolkit.as_str()
            ))
            .with_details(json!({
                "reason": "offscreen_target",
                "at": at,
                "global": offscreen,
                "window": bounds(frame),
                "displays": screens,
                "hint": hint,
            })),
        ));
    }
    let mut target = window_number(job.pid, &window)?;
    let overlay_window = target;
    let global = visibility::global_point(&bounds(frame), at);
    let window_hit = capture::hit_window(job.pid, target.number as u32, global);
    if let Some((number, _)) = window_hit {
        target.number = number as isize;
    }
    let delivery_window = window_hit.map_or(bounds(frame), |(_, hit_frame)| bounds(hit_frame));
    let delivery_at = crate::pointer_plan::translate_point(&bounds(frame), &delivery_window, at);
    let delivery_to = crate::pointer_plan::translate_point(
        &bounds(frame),
        &delivery_window,
        job.to.unwrap_or(at),
    );
    let keying = plan.keying_click && job.op != ActionOp::DoubleClick;
    let synthetic = plan.activation;
    let zero_click_count = !app_active && job.toolkit.background_zero_click_count();
    let steady = synthetic && job.toolkit.steady_background_activation();
    let steady_active = job
        .tracker
        .as_ref()
        .and_then(|t| t.steady())
        .or(job.synthetic_active);
    if app_active && let Some(tracker) = &job.tracker {
        tracker.clear_steady();
    }
    let already_active = steady && steady_active == Some(target);
    let non_raising_left = !app_active
        && !synthetic
        && !zero_click_count
        && matches!(
            job.op,
            ActionOp::Click | ActionOp::DoubleClick | ActionOp::Drag
        );
    let mut approach = job.approach.take();
    let hit = match &approach {
        Some(_) if offscreen.is_empty() => {
            Some(hit_test(job.pid, aim.as_ref(), global, what, job.toolkit)?)
        }
        Some(_) => Some(json!({"result": "offscreen"})),
        None => None,
    };
    let activate_now = (synthetic && !already_active).then_some(target);
    let mut activation_guard = if non_raising_left {
        crate::activation::ActivationGuard::immediate(Some(target))?
    } else if already_active {
        crate::activation::ActivationGuard::held(target, job.tracker.clone())
    } else {
        crate::activation::ActivationGuard::track(activate_now, steady, job.tracker.clone())?
    };
    let recording = input::EventRecording::start_with_overlay(approach.as_ref().map(|a| a.started));
    let mut pressed = None;
    let mut moves = 0;
    let xy = (delivery_at.x, delivery_at.y);
    let read_digest = || {
        let mut budget = Budget::new(PRINT_NODES, PRINT_DEPTH, PRINT_TIME);
        let walk = ax::walk(&window, &mut budget, Scope::Content).ok()?;
        budget.cuts().is_empty().then(|| tree::digest(&walk.root))
    };
    let mut digest_before = None;
    let mut dispatched = Instant::now();
    let sent = (|| -> Result<Value> {
        let mut detail = json!({
            "at": at,
            "window": bounds(frame),
            "overlay_window": {"pid": overlay_window.pid, "number": overlay_window.number},
            "deactivation_wait_limit_ms": if synthetic && !steady { crate::activation::ACTIVATION_SETTLE.as_millis() } else { 0 },
            "delivery": "AppKit events for the target window, posted to its process (CGEventPostToPid); the pointer does not move",
            "on_display": offscreen.is_empty(),
        });
        if job.op != ActionOp::Hover
            && let Some(approach) = approach.take()
        {
            (moves, pressed) =
                approach_events(approach, target, bounds(frame), delivery_window, at)?;
        }
        if !matches!(job.op, ActionOp::Scroll | ActionOp::Hover) && keying {
            input::click(target, xy, Button::Left, 1)?;
            std::thread::sleep(KEYING_SETTLE);
        }
        if job.observe_effect || (synthetic && !steady) {
            digest_before = read_digest();
        }
        let mut modifiers = input::ModifierGuard::new(job.pid, job.options.flags)?;
        detail["modifier_flags"] = json!(job.options.flags);
        detail["delivered_modifier_flags"] = json!(input::delivery_flags(job.options.flags));
        detail["modifier_encoding"] = input::modifier_encoding(job.toolkit);
        dispatched = Instant::now();
        detail["dispatch_started_at_unix_ms"] = json!(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis()
        );
        let mut mouse_entered_sent = false;
        if job.op == ActionOp::Hover {
            if let Some(approach) = approach.take() {
                (moves, pressed) =
                    approach_events(approach, target, bounds(frame), delivery_window, at)?;
            } else {
                input::mouse_moved(target, xy)?;
                moves += 1;
            }
            if job.options.flags == 0 {
                // Gated like every other event: a person's input stops it.
                mouse_entered_sent = input::mouse_entered(target, xy)?;
            }
        }
        if !matches!(job.op, ActionOp::Scroll | ActionOp::Hover)
            && let Some(pressed) = pressed.take()
        {
            let _ = pressed.send(());
        }
        match job.op {
            ActionOp::Hover => {
                detail["hover"] = json!(if mouse_entered_sent {
                    "pointer moves and targeted mouseEntered posted to the target window without moving the real pointer; tracking areas and tooltips may still follow the real pointer"
                } else {
                    "pointer moves only: tracking areas, cursor changes and tooltips follow the real pointer"
                });
                detail["mouse_entered_sent"] = json!(mouse_entered_sent);
            }
            ActionOp::Click => {
                if zero_click_count {
                    input::click_background(target, xy, Button::Left, 1)?;
                    detail["keying_down"] = json!(false);
                } else {
                    input::click_primed(target, xy, Button::Left, 1, false)?;
                    detail["keying_down"] = json!(false);
                }
            }
            ActionOp::DoubleClick => {
                if zero_click_count {
                    input::click_background(target, xy, Button::Left, 2)?;
                } else if non_raising_left {
                    input::click_non_raising(target, xy, Button::Left, 2, false)?;
                } else {
                    let prime = if job.toolkit == Toolkit::Flutter {
                        !key_window
                    } else {
                        job.toolkit.first_click_keys_window()
                    };
                    input::click_primed(target, xy, Button::Left, 2, prime)?;
                }
            }
            ActionOp::RightClick => input::click(target, xy, Button::Right, 1)?,
            ActionOp::Drag => {
                let to = job.to.unwrap_or(at);
                if zero_click_count {
                    input::drag_background(
                        target,
                        xy,
                        (delivery_to.x, delivery_to.y),
                        job.options.duration,
                    )?;
                } else {
                    input::drag(
                        target,
                        xy,
                        (delivery_to.x, delivery_to.y),
                        job.options.duration,
                    )?;
                }
                detail["duration_ms"] = json!(job.options.duration.as_millis());
                detail["to"] = json!(to);
            }
            ActionOp::Scroll => {
                let (dx, dy) = match job.scroll {
                    Some(ScrollBy::Delta { dx, dy }) => (dx, dy),
                    Some(ScrollBy::Pages(pages)) => (0.0, pages * page * 0.9),
                    None => (0.0, page * 0.9),
                };
                let events = input::scroll(target, xy, dx, dy)?;
                detail["scroll"] = json!({"dx": dx, "dy": dy, "events": events});
            }
            other => {
                return Err(Error::adapter_failed(format!(
                    "internal: {} is not a pointer action",
                    other.as_str()
                )));
            }
        }
        let release_wait = job.options.release_wait(job.toolkit, job.op);
        detail["modifier_release_wait_ms"] = json!(release_wait.as_millis());
        detail["modifier_release_wait_basis"] = json!("bounded_settle_not_receiver_ack");
        if !release_wait.is_zero() {
            std::thread::sleep(release_wait);
        }
        modifiers.release()?;
        Ok(detail)
    })();
    let mut detail = match sent {
        Ok(detail) => detail,
        Err(error) => {
            drop(activation_guard);
            let events = recording.finish();
            let mut error = input::dispatch_failure(error, !events.is_empty());
            error.details["events"] = json!(events);
            return Err(Failure::Other(error));
        }
    };
    if let Some(hit) = hit {
        detail["hit_test"] = hit;
        detail["moves"] = json!(moves);
        detail["activation"] = json!("not_performed");
        let then = match job.op {
            ActionOp::Hover if detail["mouse_entered_sent"] == true => {
                "then a targeted mouseEntered and nothing else"
            }
            ActionOp::Hover => "and nothing else",
            ActionOp::Scroll => "then wheel steps",
            ActionOp::Drag => "then press, drag steps and release",
            ActionOp::Click if detail["keying_down"] == true => {
                "then a priming press that keys the inactive window, press and release"
            }
            _ => "then press and release",
        };
        detail["delivery"] = json!(format!(
            "pointer moves along the drawn pointer's path, {then}, as AppKit events for the target window posted to its process (CGEventPostToPid); the real pointer does not move"
        ));
    }
    let mut ax_changed: Option<bool> = None;
    if let Some(before) = digest_before {
        let observed = Instant::now();
        let mut changed = false;
        loop {
            if read_digest().is_some_and(|after| after != before) {
                changed = true;
                detail["effect_latency_ms"] = json!(dispatched.elapsed().as_millis());
                detail["value_observed_at_unix_ms"] = json!(
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis()
                );
                detail["effect_observation_basis"] = json!("accessibility_window_changed");
                activation_guard.acknowledge();
                break;
            }
            if observed.elapsed() >= crate::activation::ACTIVATION_SETTLE {
                activation_guard.acknowledge();
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        ax_changed = Some(changed);
    }
    if job.op == ActionOp::Hover {
        let tooltip_observed = has_help_tag(&window);
        detail["hover_observation"] = json!({
            "dispatched_moves": moves,
            "mouse_entered_sent": detail["mouse_entered_sent"].as_bool().unwrap_or(false),
            "ax_changed": ax_changed,
            "tooltip_or_help_observed": tooltip_observed,
            "real_pointer_moved": false,
        });
    }
    let events = recording.finish();
    if steady {
        activation_guard.keep_active();
    }
    drop(activation_guard);
    let pointer = crate::pointer_plan::PointerDetail {
        ax_main: main,
        key_window,
        app_active,
        keying_click: !matches!(job.op, ActionOp::Scroll | ActionOp::Hover) && keying,
        activation: synthetic || non_raising_left,
        window_number: target.number,
        window_hit: window_hit
            .map(|(number, frame)| json!({"number": number, "frame": bounds(frame)})),
        events,
    };
    if let (Some(detail), Value::Object(fields)) = (
        detail.as_object_mut(),
        serde_json::to_value(pointer).unwrap_or_default(),
    ) {
        detail.extend(fields);
    }
    Ok((
        detail,
        ActivationEffect {
            used: activate_now,
            steady: if steady { Some(target) } else { None },
        },
    ))
}

fn sleep_until(deadline: Instant) {
    let now = Instant::now();
    if deadline > now {
        std::thread::sleep(deadline - now);
    }
}

/// What a person's click at `global` would reach once the app's window is in
/// front: `covered` when the app's topmost element there is neither the
/// target, inside it, nor one of its containers. Another app's window on top
/// is not a failure (qracer never raises the target); it is recorded as
/// `other_app_on_top` with its pid and role only, never its text, which is
/// the owner's.
/// An app that answers with its menu bar for a point inside its window
/// (Flutter does not hit-test its own elements) is `unresolved`: nothing
/// can be said about covering there.
pub(in crate::adapter) fn hit_test(
    pid: i32,
    target: Option<&CFRetained<AXUIElement>>,
    global: WindowPoint,
    what: &str,
    toolkit: Toolkit,
) -> Step<Value> {
    let describe = |element: &AXUIElement| {
        json!({
            "pid": ax::pid_of(element),
            "role": ax::text_attribute(element, "AXRole").ok().flatten(),
            "title": ax::text_attribute(element, "AXTitle").ok().flatten()
                .or_else(|| ax::text_attribute(element, "AXDescription").ok().flatten()),
        })
    };
    let covered = |by: Value| {
        Failure::Other(
            Error::adapter_failed(format!(
                "{what}: the point is covered by another element of the app; a person's click there would not reach the target"
            ))
            .with_details(json!({
                "reason": "covered",
                "covered_by": by,
                "at": global,
                "hint": "close or move what covers it, or pass --input semantic to use the accessibility action",
            })).before_dispatch(),
        )
    };
    if toolkit == Toolkit::Flutter
        && let Some(target) = target
    {
        let window = window_of(target, "checking current Flutter target")?;
        if !current_target_is_uncovered(&window, target) {
            return Err(covered(
                json!({"reason":"target_not_current_or_modal", "scope":"current_window_tree"}),
            ));
        }
    }
    let hit = match ax::element_at(Some(pid), global.x, global.y) {
        Ok(Some(hit)) => hit,
        Ok(None) => return Ok(json!({"result": "no_element"})),
        Err(code) => return Ok(json!({"result": "unavailable", "ax_error": code})),
    };
    let role = ax::text_attribute(&hit, "AXRole").ok().flatten();
    let mut found = match target {
        _ if matches!(role.as_deref(), Some("AXMenuBar" | "AXApplication")) => {
            json!({"result": "unresolved", "hit_role": role})
        }
        None => json!({"result": "same_app"}),
        Some(target) if hit == *target => json!({"result": "target"}),
        Some(target) if has_ancestor(&hit, target) => json!({"result": "inside_target"}),
        Some(target) if has_ancestor(target, &hit) => {
            json!({"result": "target_container", "hit": describe(&hit)})
        }
        Some(target) if flutter_container_hit(toolkit, &hit, target) => {
            json!({"result":"unresolved", "reason":"flutter_full_view_hit", "hit":describe(&hit)})
        }
        Some(_) => return Err(covered(describe(&hit))),
    };
    if let Ok(Some(top)) = ax::element_at(None, global.x, global.y)
        && ax::pid_of(&top) != Some(pid)
    {
        found["other_app_on_top"] = json!({
            "pid": ax::pid_of(&top),
            "role": ax::text_attribute(&top, "AXRole").ok().flatten(),
        });
    }
    Ok(found)
}

fn flutter_container_hit(
    toolkit: Toolkit,
    hit: &CFRetained<AXUIElement>,
    target: &CFRetained<AXUIElement>,
) -> bool {
    if toolkit != Toolkit::Flutter
        || ax::text_attribute(hit, "AXRole").ok().flatten().as_deref() != Some("AXStaticText")
        || ax::text_attribute(hit, "AXTitle")
            .ok()
            .flatten()
            .is_some_and(|s| !s.is_empty())
        || ax::text_attribute(hit, "AXDescription")
            .ok()
            .flatten()
            .is_some_and(|s| !s.is_empty())
        || !matches!(ax::text_attribute(hit, "AXValue"), Ok(Some(text)) if text.trim().is_empty())
    {
        return false;
    }
    let Some(window) = window_of(target, "checking Flutter hit scope").ok() else {
        return false;
    };
    if window_of(hit, "checking Flutter hit scope").ok().as_ref() != Some(&window) {
        return false;
    }
    let mut ancestor = Some(hit.clone());
    for _ in 0..64 {
        let Some(element) = ancestor else {
            break;
        };
        let Ok(modal) = ax::bool_attribute(&element, "AXModal") else {
            return false;
        };
        if modal == Some(true) && element != *target && !has_ancestor(target, &element) {
            return false;
        }
        ancestor = ax::element_attribute(&element, "AXParent").ok().flatten();
    }
    if !current_target_is_uncovered(&window, target) {
        return false;
    }
    let Some(rect) = ax::frame(hit).ok().flatten() else {
        return false;
    };
    let Some(frame) = ax::frame(&window).ok().flatten() else {
        return false;
    };
    rect.size.width >= frame.size.width * 0.95 && rect.size.height >= frame.size.height * 0.9
}

fn current_target_is_uncovered(
    window: &CFRetained<AXUIElement>,
    target: &CFRetained<AXUIElement>,
) -> bool {
    let deadline = Instant::now() + PRINT_TIME;
    let mut pending = VecDeque::from([window.clone()]);
    let mut seen = Vec::new();
    let mut found = false;
    while let Some(element) = pending.pop_front() {
        if seen.contains(&element) {
            continue;
        }
        if seen.len() >= 512 || Instant::now() >= deadline {
            return false;
        }
        seen.push(element.clone());
        found |= element == *target;
        if ax::bool_attribute(&element, "AXModal").ok().flatten() == Some(true)
            && element != *target
            && !has_ancestor(target, &element)
        {
            return false;
        }
        let Ok(children) = ax::elements_attribute(&element, "AXChildren") else {
            return false;
        };
        pending.extend(children);
        if ax::text_attribute(&element, "AXRole")
            .ok()
            .flatten()
            .as_deref()
            == Some("AXWindow")
            && let Ok(sheets) = ax::elements_attribute(&element, "AXSheets")
        {
            pending.extend(sheets);
        }
        if let Ok(Some(menu)) = ax::element_attribute(&element, "AXShownMenuUIElement") {
            pending.push_back(menu);
        }
    }
    found && ax::bool_attribute(target, "AXHidden").ok().flatten() != Some(true)
}

fn has_help_tag(window: &CFRetained<AXUIElement>) -> bool {
    let deadline = Instant::now() + PRINT_TIME;
    let mut pending = VecDeque::from([window.clone()]);
    let mut seen = Vec::new();
    while let Some(element) = pending.pop_front() {
        if seen.contains(&element) || seen.len() >= 256 || Instant::now() >= deadline {
            continue;
        }
        seen.push(element.clone());
        let role = ax::text_attribute(&element, "AXRole").ok().flatten();
        let subrole = ax::text_attribute(&element, "AXSubrole").ok().flatten();
        if role.as_deref() == Some("AXHelpTag") || subrole.as_deref() == Some("AXHelpTag") {
            return true;
        }
        if let Ok(children) = ax::elements_attribute(&element, "AXChildren") {
            pending.extend(children);
        }
    }
    false
}

fn has_ancestor(element: &AXUIElement, ancestor: &CFRetained<AXUIElement>) -> bool {
    const MAX_DEPTH: usize = 64;
    let mut current = ax::element_attribute(element, "AXParent").ok().flatten();
    for _ in 0..MAX_DEPTH {
        match current {
            Some(parent) if parent == *ancestor => return true,
            Some(parent) => current = ax::element_attribute(&parent, "AXParent").ok().flatten(),
            None => return false,
        }
    }
    false
}
