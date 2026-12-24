use std::time::Duration;

use objc2::rc::Retained;
use objc2_app_kit::{NSEvent, NSEventModifierFlags, NSEventType};
use objc2_core_foundation::CFRetained;
use objc2_core_graphics::{
    CGDisplayBounds, CGEvent, CGEventField, CGEventFlags, CGEventSource, CGEventSourceStateID,
    CGEventType, CGMainDisplayID,
};
use objc2_foundation::{NSPoint, NSProcessInfo};
use qracer_core::{Error, Result};
use serde_json::json;

use crate::keys::{self, Chord, KeyStroke};
use crate::toolkit::Toolkit;

const FLUTTER_CONTROL_RIGHT_ALIAS: u64 = 0x200;

thread_local! {
    static FLUTTER_MODIFIER_ENCODING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub struct ModifierEncodingGuard {
    previous: bool,
}

impl ModifierEncodingGuard {
    pub fn new(toolkit: Toolkit) -> Self {
        Self {
            previous: FLUTTER_MODIFIER_ENCODING
                .with(|state| state.replace(toolkit == Toolkit::Flutter)),
        }
    }
}

impl Drop for ModifierEncodingGuard {
    fn drop(&mut self) {
        FLUTTER_MODIFIER_ENCODING.with(|state| state.set(self.previous));
    }
}

pub fn delivery_flags(flags: u64) -> u64 {
    let flags = keys::sided_flags(flags);
    if flags & keys::flag::CONTROL_RIGHT_DEVICE != 0
        && FLUTTER_MODIFIER_ENCODING.with(|state| state.get())
    {
        flags | FLUTTER_CONTROL_RIGHT_ALIAS
    } else {
        flags
    }
}

pub fn modifier_encoding(toolkit: Toolkit) -> serde_json::Value {
    json!({"right_control_sdk_bit":keys::flag::CONTROL_RIGHT_DEVICE,
        "right_control_alias_bit": if toolkit == Toolkit::Flutter { FLUTTER_CONTROL_RIGHT_ALIAS } else { 0 },
        "alias_scope": if toolkit == Toolkit::Flutter { "identified_flutter_right_control_only" } else { "none" }})
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Window {
    pub pid: i32,
    pub number: isize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Button {
    Left,
    Right,
}

const STEP: Duration = Duration::from_millis(30);
const KEY_RESET_STEP: Duration = Duration::from_millis(25);
const SCROLL_CHUNK: f64 = 120.0;

fn failed(what: &str) -> Error {
    Error::adapter_failed(format!("could not create {what}"))
        .with_details(json!({"reason": "event_failed"}))
}

fn uptime() -> f64 {
    NSProcessInfo::processInfo().systemUptime()
}

fn flipped(at: (f64, f64), main_height: f64) -> (f64, f64) {
    (at.0, main_height - at.1)
}

fn main_height() -> f64 {
    #[cfg(test)]
    if let Some(height) = tests::MAIN_HEIGHT.get() {
        return height;
    }
    CGDisplayBounds(CGMainDisplayID()).size.height
}

fn location(at: (f64, f64)) -> NSPoint {
    let (x, y) = flipped(at, main_height());
    NSPoint::new(x, y)
}

fn pointer_event(
    kind: NSEventType,
    window: Window,
    at: (f64, f64),
    clicks: isize,
) -> Result<Retained<CGEvent>> {
    let pressure = match kind {
        NSEventType::LeftMouseDown
        | NSEventType::RightMouseDown
        | NSEventType::LeftMouseDragged => 1.0,
        _ => 0.0,
    };
    event_at(at, |location| {
        NSEvent::mouseEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_clickCount_pressure(
            kind,
            location,
            NSEventModifierFlags(delivery_flags(modifier_flags()) as usize),
            uptime(),
            window.number,
            None,
            0,
            clicks,
            pressure,
        )?
        .CGEvent()
    })
    .ok_or_else(|| failed("a pointer event"))
}

/// The event that `make` creates for `at`. AppKit converts the point with the
/// height of the main display it last heard of, which may be another one
/// after a display changed, as a process without an event loop hears nothing.
/// The event is then made anew: `CGEventSetLocation` drops its window point,
/// without which the target app ignores the click.
fn event_at(
    at: (f64, f64),
    make: impl Fn(NSPoint) -> Option<Retained<CGEvent>>,
) -> Option<Retained<CGEvent>> {
    let point = location(at);
    let event = make(point)?;
    let off = CGEvent::location(Some(&event)).y - at.1;
    if off.abs() < 0.5 {
        return Some(event);
    }
    make(NSPoint::new(point.x, point.y + off))
}

struct Recorded {
    started: std::time::Instant,
    overlay: Option<std::time::Instant>,
    events: Vec<serde_json::Value>,
    dropped: u64,
    first_dropped_ms: Option<serde_json::Value>,
}

impl Recorded {
    fn push(&mut self, entry: serde_json::Value) {
        let threshold = if self.dropped == 0 { 256 } else { 255 };
        if self.events.len() == threshold {
            let discard = if self.dropped == 0 { 2 } else { 1 };
            for _ in 0..discard {
                let removed = self.events.remove(223);
                self.first_dropped_ms
                    .get_or_insert_with(|| removed["t_ms"].clone());
                self.dropped += 1;
            }
        }
        self.events.push(entry);
    }

    fn finish(mut self) -> Vec<serde_json::Value> {
        if self.dropped > 0 {
            self.events.insert(223, json!({"type":"eventsTruncated", "dropped":self.dropped, "retained":self.events.len(), "limit":256, "t_ms":self.first_dropped_ms}));
        }
        self.events
    }
}

thread_local! {
    static EVENTS: std::cell::RefCell<Option<Recorded>> = const { std::cell::RefCell::new(None) };
}

pub struct EventRecording;

impl EventRecording {
    /// Also numbers each event with the drawn pointer's frame
    /// (`overlay_frame`): 16 ms frames counted from `overlay`, when the
    /// pointer was sent its move.
    pub fn start_with_overlay(overlay: Option<std::time::Instant>) -> Self {
        EVENTS.with(|events| {
            *events.borrow_mut() = Some(Recorded {
                started: std::time::Instant::now(),
                overlay,
                events: Vec::new(),
                dropped: 0,
                first_dropped_ms: None,
            })
        });
        Self
    }

    pub fn finish(self) -> Vec<serde_json::Value> {
        take_events()
    }
}

impl Drop for EventRecording {
    fn drop(&mut self) {
        let _ = take_events();
    }
}

fn take_events() -> Vec<serde_json::Value> {
    EVENTS.with(|events| {
        events
            .borrow_mut()
            .take()
            .map(Recorded::finish)
            .unwrap_or_default()
    })
}

/// The action being sent on this thread: the session whose pause stops
/// it, and how many events reached the app so far.
struct Gate {
    key: u64,
    pid: i32,
    sent: u32,
}

thread_local! {
    static GATE: std::cell::RefCell<Option<Gate>> = const { std::cell::RefCell::new(None) };
}

/// While alive, every event that starts or continues input to `pid` on
/// this thread is sent only if no person used the app since session `key`
/// last looked (see [`crate::intervention`]). Releases always go out, so a
/// stopped action never leaves a button or key held.
pub struct DeliveryGate {
    previous: Option<Gate>,
}

impl DeliveryGate {
    pub fn open(key: u64, pid: i32) -> Self {
        let previous = GATE.with(|gate| gate.borrow_mut().replace(Gate { key, pid, sent: 0 }));
        DeliveryGate { previous }
    }

    /// How many events or accessibility writes reached the app so far.
    pub fn sent(&self) -> u32 {
        GATE.with(|gate| gate.borrow().as_ref().map_or(0, |g| g.sent))
    }
}

/// Before an accessibility write an action makes (focus, value, selection,
/// an AX action): refused like posted input while a person uses the app.
pub fn admit_ax_write() -> Result<()> {
    match GATE.with(|gate| gate.borrow().as_ref().map(|g| g.pid)) {
        Some(pid) => admit(pid),
        None => Ok(()),
    }
}

/// After an accessibility write was tried: it may have changed the app, so
/// a later stop reports the action as dispatched.
pub fn ax_written() {
    GATE.with(|gate| {
        if let Some(gate) = gate.borrow_mut().as_mut() {
            gate.sent += 1;
        }
    });
}

impl Drop for DeliveryGate {
    fn drop(&mut self) {
        let previous = self.previous.take();
        GATE.with(|gate| *gate.borrow_mut() = previous);
    }
}

fn with_dispatch(error: Error, sent: bool) -> Error {
    if sent {
        dispatch_failure(error, true)
    } else {
        error.before_dispatch()
    }
}

/// Refuses an event that would start or continue input to a paused app.
fn admit(pid: i32) -> Result<()> {
    let gate = GATE.with(|gate| {
        gate.borrow()
            .as_ref()
            .filter(|g| g.pid == pid)
            .map(|g| (g.key, g.sent))
    });
    if let Some((key, sent)) = gate {
        // Which app has the keys now, not when the action started: the
        // person may have switched apps since.
        let frontmost = crate::guard::keys_need_frontmost(key)
            .then(crate::guard::frontmost_now)
            .flatten();
        crate::guard::poll_session(key, frontmost);
        let paused = crate::intervention::with(key, |t| t.paused().map(|p| p.evidence.clone()));
        if let Some(evidence) = paused.flatten() {
            return Err(with_dispatch(
                crate::intervention::interrupted_error(&evidence),
                sent > 0,
            ));
        }
    }
    match crate::intervention::pid_paused_error(pid) {
        Some(error) => Err(with_dispatch(error, gate.is_some_and(|(_, sent)| sent > 0))),
        None => Ok(()),
    }
}

/// Starts or continues input: refused while a person uses the app.
fn post(window: Window, event: &CGEvent, at: Option<(f64, f64)>) -> Result<()> {
    post_to_pid(window.pid, event, at)
}

fn post_to_pid(pid: i32, event: &CGEvent, at: Option<(f64, f64)>) -> Result<()> {
    post_to_pid_recorded(pid, event, at, true)
}

fn post_to_pid_recorded(
    pid: i32,
    event: &CGEvent,
    at: Option<(f64, f64)>,
    record: bool,
) -> Result<()> {
    admit(pid)?;
    send(pid, event, at, record);
    Ok(())
}

/// A button up, key up, modifier release or deactivation: always sent.
fn post_release(window: Window, event: &CGEvent, at: Option<(f64, f64)>) {
    send(window.pid, event, at, true);
}

fn send(pid: i32, event: &CGEvent, at: Option<(f64, f64)>, record: bool) {
    #[cfg(test)]
    let intercepted = tests::intercept_post(event);
    #[cfg(not(test))]
    let intercepted = false;
    if !intercepted {
        CGEvent::post_to_pid(pid, Some(event));
    }
    GATE.with(|gate| {
        if let Some(gate) = gate.borrow_mut().as_mut().filter(|g| g.pid == pid) {
            gate.sent += 1;
        }
    });
    if !record {
        return;
    }
    EVENTS.with(|events| {
        if let Some(recorded) = events.borrow_mut().as_mut() {
            let mut entry = json!({
                "type": event_name(CGEvent::r#type(Some(event))),
                "t_ms": recorded.started.elapsed().as_millis(),
                "monotonic_ms": qracer_core::adapter::monotonic_ms(),
                "flags": CGEvent::flags(Some(event)).0,
            });
            if matches!(
                CGEvent::r#type(Some(event)),
                CGEventType::KeyDown | CGEventType::KeyUp | CGEventType::FlagsChanged
            ) {
                entry["key_code"] = json!(CGEvent::integer_value_field(
                    Some(event),
                    CGEventField::KeyboardEventKeycode
                ));
            }
            if let Some((x, y)) = at {
                entry["x"] = json!((x * 10.0).round() / 10.0);
                entry["y"] = json!((y * 10.0).round() / 10.0);
            }
            if let Some(overlay) = recorded.overlay {
                entry["overlay_frame"] =
                    json!(overlay.elapsed().as_millis() / crate::overlay::FRAME.as_millis());
            }
            recorded.push(entry);
        }
    });
}

fn event_name(kind: CGEventType) -> String {
    let name = match kind {
        CGEventType::MouseMoved => "mouseMoved",
        CGEventType::LeftMouseDown => "leftMouseDown",
        CGEventType::LeftMouseUp => "leftMouseUp",
        CGEventType::RightMouseDown => "rightMouseDown",
        CGEventType::RightMouseUp => "rightMouseUp",
        CGEventType::LeftMouseDragged => "leftMouseDragged",
        CGEventType::ScrollWheel => "scrollWheel",
        CGEventType::KeyDown => "keyDown",
        CGEventType::KeyUp => "keyUp",
        CGEventType::FlagsChanged => "flagsChanged",
        CGEventType(8) => "mouseEntered",
        CGEventType(9) => "mouseExited",
        CGEventType(13) => "appKitDefined",
        other => return format!("{other:?}"),
    };
    name.to_owned()
}

/// A pointer move with no button down, at a point of the window.
pub fn mouse_moved(window: Window, at: (f64, f64)) -> Result<()> {
    let event = pointer_event(NSEventType::MouseMoved, window, at, 0)?;
    post(window, &event, Some(at))
}

/// Best-effort public AppKit `MouseEntered` event targeted to `window` via
/// `post` (never moves the real pointer and always passes through `post`).
/// Returns `Ok(true)` if AppKit produced a `CGEvent` and it was posted, or
/// `Ok(false)` if AppKit declined `CGEvent` conversion.
pub fn mouse_entered(window: Window, at: (f64, f64)) -> Result<bool> {
    let entered = event_at(at, |location| {
        // SAFETY: `userData` is null and all other arguments are plain value types.
        let event = unsafe {
            NSEvent::enterExitEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_trackingNumber_userData(
                NSEventType::MouseEntered,
                location,
                NSEventModifierFlags(delivery_flags(modifier_flags()) as usize),
                uptime(),
                window.number,
                None,
                0,
                0,
                std::ptr::null_mut(),
            )
        };
        event?.CGEvent()
    });
    let Some(cg) = entered else {
        return Ok(false);
    };
    post(window, &cg, Some(at))?;
    Ok(true)
}

pub fn click(window: Window, at: (f64, f64), button: Button, count: u32) -> Result<()> {
    click_primed(window, at, button, count, false)
}

fn click_phases(prime: bool) -> &'static [bool] {
    if prime {
        &[true, true, false]
    } else {
        &[true, false]
    }
}

fn multi_click_steps(
    down: NSEventType,
    up: NSEventType,
    count: u32,
    interval: Duration,
) -> Vec<(NSEventType, isize, Duration)> {
    let gap = (interval / 2).min(Duration::from_millis(80));
    (1..=count)
        .flat_map(|n| {
            [
                (down, n as isize, STEP),
                (up, n as isize, if n < count { gap } else { STEP }),
            ]
        })
        .collect()
}

pub fn click_primed(
    window: Window,
    at: (f64, f64),
    button: Button,
    count: u32,
    prime: bool,
) -> Result<()> {
    click_with_mode(window, at, button, count, prime, false, false)
}

/// Posts a click with `clickCount = 0` so AppKit bypasses its window-ordering
/// and first-mouse-swallowing branches for toolkits (Flutter) that ignore
/// `NSEvent.clickCount`.
pub fn click_background(window: Window, at: (f64, f64), button: Button, count: u32) -> Result<()> {
    click_with_mode(window, at, button, count, false, true, false)
}

/// Like [`click_primed`], but for multi-click left clicks on background windows
/// where `clickCount >= 1` is required: resets synthetic activation between
/// clicks inside the double-click gap so click 2 arrives while the window is
/// not key and AppKit does not order the window forward.
pub fn click_non_raising(
    window: Window,
    at: (f64, f64),
    button: Button,
    count: u32,
    prime: bool,
) -> Result<()> {
    click_with_mode(
        window,
        at,
        button,
        count,
        prime,
        false,
        button == Button::Left && count > 1,
    )
}

fn click_with_mode(
    window: Window,
    at: (f64, f64),
    button: Button,
    count: u32,
    prime: bool,
    zero_click_count: bool,
    reset_key_between_clicks: bool,
) -> Result<()> {
    let (down, up) = match button {
        Button::Left => (NSEventType::LeftMouseDown, NSEventType::LeftMouseUp),
        Button::Right => (NSEventType::RightMouseDown, NSEventType::RightMouseUp),
    };
    let mut held = None;
    let result = (|| -> Result<()> {
        if count > 1 {
            let interval = Duration::from_secs_f64(NSEvent::doubleClickInterval());
            for (kind, clicks, pause) in multi_click_steps(down, up, count, interval) {
                let delivered_clicks = if zero_click_count { 0 } else { clicks };
                let event = pointer_event(kind, window, at, delivered_clicks)?;
                if kind == down {
                    if prime && clicks == 1 {
                        post(window, &event, Some(at))?;
                        // From here a stop must release the button.
                        held = Some(delivered_clicks);
                    }
                    post(window, &event, Some(at))?;
                    held = Some(delivered_clicks);
                } else {
                    post_release(window, &event, Some(at));
                    held = None;
                    if reset_key_between_clicks && clicks < count as isize {
                        synthetic_activation_with_pause(window, false, KEY_RESET_STEP)?;
                        synthetic_activation_with_pause(window, true, KEY_RESET_STEP)?;
                        let remaining = pause.saturating_sub(KEY_RESET_STEP * 2);
                        if !remaining.is_zero() {
                            std::thread::sleep(remaining);
                        }
                        continue;
                    }
                }
                std::thread::sleep(pause);
            }
            return Ok(());
        }
        for n in 1..=count.max(1) as isize {
            let delivered_clicks = if zero_click_count { 0 } else { n };
            let down = pointer_event(down, window, at, delivered_clicks)?;
            let up = pointer_event(up, window, at, delivered_clicks)?;
            for pressed in click_phases(prime && n == 1) {
                if *pressed {
                    post(window, &down, Some(at))?;
                    held = Some(delivered_clicks);
                } else {
                    post_release(window, &up, Some(at));
                    held = None;
                }
                std::thread::sleep(STEP);
            }
        }
        Ok(())
    })();
    if result.is_err()
        && let Some(clicks) = held
        && let Ok(release) = pointer_event(up, window, at, clicks)
    {
        post_release(window, &release, Some(at));
    }
    result
}

/// The pause between the press and the first drag step.
pub const DRAG_HOLD: Duration = STEP;

/// Press at `from`, drag in straight steps one drawn-pointer frame apart
/// (the drawn pointer's drag takes the same time along the same line), and
/// release at `to`.
pub fn drag(window: Window, from: (f64, f64), to: (f64, f64), duration: Duration) -> Result<()> {
    drag_with_click_count(window, from, to, duration, 1)
}

/// Like [`drag`], using `clickCount = 0` so background Flutter drags never
/// raise Z-order.
pub fn drag_background(
    window: Window,
    from: (f64, f64),
    to: (f64, f64),
    duration: Duration,
) -> Result<()> {
    drag_with_click_count(window, from, to, duration, 0)
}

fn drag_with_click_count(
    window: Window,
    from: (f64, f64),
    to: (f64, f64),
    duration: Duration,
    clicks: isize,
) -> Result<()> {
    let steps = steps_for_drag(duration);
    let down = pointer_event(NSEventType::LeftMouseDown, window, from, clicks)?;
    post(window, &down, Some(from))?;
    let mut last = from;
    let moved = (|| -> Result<()> {
        std::thread::sleep(DRAG_HOLD);
        let started = std::time::Instant::now();
        for step in 1..=steps {
            let deadline = started + duration.mul_f64(f64::from(step) / f64::from(steps));
            std::thread::sleep(deadline.saturating_duration_since(std::time::Instant::now()));
            let at =
                crate::overlay::interpolate(from, to, f64::from(step) / f64::from(steps), true);
            let dragged = pointer_event(NSEventType::LeftMouseDragged, window, at, clicks)?;
            post(window, &dragged, Some(at))?;
            last = at;
        }
        Ok(())
    })();
    // A stopped drag is released where it stopped, not carried to `to`.
    let end = if moved.is_ok() { to } else { last };
    let up = pointer_event(NSEventType::LeftMouseUp, window, end, clicks);
    if let Ok(up) = &up {
        post_release(window, up, Some(end));
    }
    moved?;
    up.map(|_| ())
}

pub fn steps_for_drag(duration: Duration) -> u32 {
    (duration.as_millis() / crate::overlay::FRAME.as_millis()).max(1) as u32
}

pub fn scroll_chunks(dx: f64, dy: f64) -> Vec<(f64, f64)> {
    let steps = (dx.abs().max(dy.abs()) / SCROLL_CHUNK).ceil().max(1.0);
    (0..steps as u32)
        .map(|_| (dx / steps, dy / steps))
        .collect()
}

fn lines(pixels: f64) -> i64 {
    if pixels == 0.0 {
        0
    } else {
        let lines = (pixels / 10.0).round() as i64;
        if lines == 0 {
            pixels.signum() as i64
        } else {
            lines
        }
    }
}

pub fn scroll(window: Window, at: (f64, f64), dx: f64, dy: f64) -> Result<u32> {
    let chunks = scroll_chunks(dx, dy);
    for &(cx, cy) in &chunks {
        let event = pointer_event(NSEventType::MouseMoved, window, at, 0)?;
        let event = Some(&*event);
        CGEvent::set_type(event, CGEventType::ScrollWheel);
        let (wheel_y, wheel_x) = (-cy, -cx);
        CGEvent::set_integer_value_field(event, CGEventField::ScrollWheelEventIsContinuous, 1);
        CGEvent::set_integer_value_field(
            event,
            CGEventField::ScrollWheelEventDeltaAxis1,
            lines(wheel_y),
        );
        CGEvent::set_integer_value_field(
            event,
            CGEventField::ScrollWheelEventDeltaAxis2,
            lines(wheel_x),
        );
        CGEvent::set_integer_value_field(
            event,
            CGEventField::ScrollWheelEventPointDeltaAxis1,
            wheel_y.round() as i64,
        );
        CGEvent::set_integer_value_field(
            event,
            CGEventField::ScrollWheelEventPointDeltaAxis2,
            wheel_x.round() as i64,
        );
        CGEvent::set_double_value_field(
            event,
            CGEventField::ScrollWheelEventFixedPtDeltaAxis1,
            wheel_y,
        );
        CGEvent::set_double_value_field(
            event,
            CGEventField::ScrollWheelEventFixedPtDeltaAxis2,
            wheel_x,
        );
        if let Some(event) = event {
            post(window, event, Some(at))?;
        }
        std::thread::sleep(STEP / 2);
    }
    Ok(chunks.len() as u32)
}

pub fn synthetic_activation(window: Window, active: bool) -> Result<()> {
    synthetic_activation_with_pause(window, active, STEP)
}

/// Posts a process-local `AppKitDefined` activation or deactivation event
/// without sleeping afterward so callers can release locks before pausing.
pub fn synthetic_activation_post(window: Window, active: bool) -> Result<()> {
    #[cfg(test)]
    if crate::ax::fake::with(|s| s.event("activation")).is_some() {
        return Ok(());
    }
    let event = activation_event(window, active)?;
    if active {
        post_to_pid_recorded(window.pid, &event, None, false)?;
    } else {
        send(window.pid, &event, None, false);
    }
    Ok(())
}

/// The activation that makes a covered app draw again. It carries no input,
/// so it also goes to an app whose session a person's input paused.
pub fn synthetic_wake_post(window: Window) -> Result<()> {
    let event = activation_event(window, true)?;
    send(window.pid, &event, None, false);
    Ok(())
}

fn activation_event(window: Window, active: bool) -> Result<objc2::rc::Retained<CGEvent>> {
    let subtype = if active { 1 } else { 2 };
    NSEvent::otherEventWithType_location_modifierFlags_timestamp_windowNumber_context_subtype_data1_data2(
        NSEventType::AppKitDefined,
        NSPoint::new(0.0, 0.0),
        NSEventModifierFlags::empty(),
        uptime(),
        window.number,
        None,
        subtype,
        0,
        0,
    )
    .and_then(|event| event.CGEvent())
    .ok_or_else(|| failed("an activation event"))
}

pub fn synthetic_activation_pause() {
    #[cfg(test)]
    if crate::ax::fake::with(|_| ()).is_some() {
        return;
    }
    std::thread::sleep(STEP);
}

fn synthetic_activation_with_pause(window: Window, active: bool, pause: Duration) -> Result<()> {
    synthetic_activation_post(window, active)?;
    #[cfg(test)]
    if crate::ax::fake::with(|_| ()).is_some() {
        return Ok(());
    }
    if !pause.is_zero() {
        std::thread::sleep(pause);
    }
    Ok(())
}

fn source() -> Option<CFRetained<CGEventSource>> {
    CGEventSource::new(CGEventSourceStateID::Private)
}

fn key_event(
    source: Option<&CGEventSource>,
    code: u16,
    down: bool,
    text: Option<&[u16]>,
    flags: u64,
) -> Result<CFRetained<CGEvent>> {
    #[cfg(test)]
    tests::before_event(code, flags)?;
    let event = CGEvent::new_keyboard_event(source, code, down)
        .ok_or_else(|| failed("a keyboard event"))?;
    if let Some(text) = text {
        // SAFETY: `text` is a valid UTF-16 buffer of the given length.
        unsafe {
            CGEvent::keyboard_set_unicode_string(Some(&event), text.len() as _, text.as_ptr())
        };
    }
    CGEvent::set_flags(Some(&event), CGEventFlags(delivery_flags(flags)));
    Ok(event)
}

fn stroke(
    pid: i32,
    source: Option<&CGEventSource>,
    code: u16,
    text: Option<&[u16]>,
    flags: u64,
) -> Result<()> {
    let mut modifiers = ModifierGuard::new(pid, flags)?;
    let mut dispatched = modifiers.sent();
    let result = (|| {
        let down = key_event(source, code, true, text, flags)?;
        let up = key_event(source, code, false, text, flags)?;
        post_to_pid(pid, &down, None)?;
        dispatched = true;
        post_release(Window { pid, number: 0 }, &up, None);
        Ok(())
    })();
    let released = modifiers.release();
    match result {
        Err(error) => Err(dispatch_failure(error, dispatched)),
        Ok(()) => released,
    }
}

pub fn dispatch_failure(mut error: Error, sent: bool) -> Error {
    // A gate that stopped input after part of it went out already said so.
    let sent = sent || error.details["action_dispatched"] == true;
    if !sent {
        return error.before_dispatch();
    }
    error.details["action_dispatched"] = json!(sent);
    error.details["retry"] = json!("observe_only");
    error.details["phase"] = json!(if sent {
        "partial_action"
    } else {
        "pre_action_validation"
    });
    error
}

thread_local! {
    static MODIFIER_FLAGS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

fn modifier_flags() -> u64 {
    MODIFIER_FLAGS.with(|flags| flags.get())
}

pub struct ModifierGuard {
    pid: i32,
    pressed: Vec<keys::Modifier>,
    previous: u64,
    released: bool,
}

impl ModifierGuard {
    pub fn new(pid: i32, flags: u64) -> Result<Self> {
        let mut guard = Self {
            pid,
            pressed: Vec::new(),
            previous: modifier_flags(),
            released: false,
        };
        for modifier in keys::MODIFIERS {
            if keys::sided_flags(flags) & modifier.side != 0 && guard.previous & modifier.side == 0
            {
                let next = guard.flags() | modifier.general | modifier.side;
                if let Err(error) = guard.send(modifier.code, next, false) {
                    let sent = guard.sent();
                    let _ = guard.release();
                    return Err(dispatch_failure(error, sent));
                }
                guard.pressed.push(modifier);
            }
        }
        Ok(guard)
    }

    fn flags(&self) -> u64 {
        self.pressed
            .iter()
            .fold(self.previous, |bits, key| bits | key.general | key.side)
    }

    pub fn sent(&self) -> bool {
        !self.pressed.is_empty()
    }

    fn send(&self, code: u16, flags: u64, release: bool) -> Result<()> {
        let event = key_event(source().as_deref(), code, true, None, flags)?;
        CGEvent::set_type(Some(&event), CGEventType::FlagsChanged);
        if release {
            post_release(
                Window {
                    pid: self.pid,
                    number: 0,
                },
                &event,
                None,
            );
        } else {
            post_to_pid(self.pid, &event, None)?;
        }
        MODIFIER_FLAGS.with(|state| state.set(flags));
        Ok(())
    }

    pub fn release(&mut self) -> Result<()> {
        if self.released {
            return Ok(());
        }
        self.released = true;
        let mut failure = None;
        while let Some(modifier) = self.pressed.pop() {
            if let Err(error) = self.send(modifier.code, self.flags(), true) {
                failure.get_or_insert(error);
            }
        }
        MODIFIER_FLAGS.with(|state| state.set(self.previous));
        failure.map_or(Ok(()), |error| Err(dispatch_failure(error, true)))
    }
}

impl Drop for ModifierGuard {
    fn drop(&mut self) {
        let _ = self.release();
    }
}

pub enum TypeStroke {
    Ansi {
        code: u16,
        units: [u16; 2],
        len: usize,
        flags: u64,
    },
    Unicode(Vec<u16>),
}

pub fn plan_type_text_strokes(text: &str) -> Vec<TypeStroke> {
    let mut strokes = Vec::new();
    let mut chunk: Vec<u16> = Vec::new();
    let mut buffer = [0u16; 2];
    for c in text.chars() {
        let units = c.encode_utf16(&mut buffer);
        match keys::ansi(c) {
            Some((code, flags)) => {
                if !chunk.is_empty() {
                    strokes.push(TypeStroke::Unicode(std::mem::take(&mut chunk)));
                }
                let mut copied = [0u16; 2];
                copied[..units.len()].copy_from_slice(units);
                strokes.push(TypeStroke::Ansi {
                    code,
                    units: copied,
                    len: units.len(),
                    flags,
                });
            }
            None => {
                if chunk.len() + units.len() > 16 {
                    strokes.push(TypeStroke::Unicode(std::mem::take(&mut chunk)));
                }
                chunk.extend_from_slice(units);
            }
        }
    }
    if !chunk.is_empty() {
        strokes.push(TypeStroke::Unicode(chunk));
    }
    strokes
}

pub fn type_text(
    pid: i32,
    text: &str,
    pace: Duration,
    mut on_stroke: impl FnMut(usize),
) -> Result<()> {
    let strokes = plan_type_text_strokes(text);
    #[cfg(test)]
    if crate::ax::fake::with(|s| s.typed(text, pace)).is_some() {
        for index in 0..strokes.len() {
            on_stroke(index);
        }
        return Ok(());
    }
    let source = source();
    let source = source.as_deref();
    for (index, item) in strokes.into_iter().enumerate() {
        match item {
            TypeStroke::Ansi {
                code,
                units,
                len,
                flags,
            } => {
                stroke(pid, source, code, Some(&units[..len]), flags)?;
            }
            TypeStroke::Unicode(units) => {
                stroke(pid, source, 0, Some(&units), 0)?;
            }
        }
        std::thread::sleep(pace);
        on_stroke(index);
    }
    Ok(())
}

pub fn key(pid: i32, chord: &Chord) -> Result<()> {
    #[cfg(test)]
    if crate::ax::fake::with(|s| s.event("key")).is_some() {
        return Ok(());
    }
    let source = source();
    let mut buffer = [0u16; 2];
    let (code, text, flags) = match &chord.key {
        KeyStroke::Code(code) => (*code, None, chord.flags),
        KeyStroke::Char(c) => {
            let units = &*c.encode_utf16(&mut buffer);
            match keys::ansi(*c) {
                Some((code, shift)) => (code, Some(units), chord.flags | shift),
                None => (0, Some(units), chord.flags),
            }
        }
    };
    stroke(pid, source.as_deref(), code, text, flags)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[derive(Default)]
    struct Transport {
        fail: Vec<usize>,
        attempts: Vec<(u16, u64)>,
        posted: Vec<serde_json::Value>,
        posted_at: Vec<std::time::Instant>,
        /// After this many posts, a person's input arrives.
        person_after: Option<(usize, fn())>,
    }

    thread_local! {
        static TRANSPORT: std::cell::RefCell<Option<Transport>> = const { std::cell::RefCell::new(None) };
        pub(super) static MAIN_HEIGHT: std::cell::Cell<Option<f64>> = const { std::cell::Cell::new(None) };
    }

    pub(crate) struct TestTransport {
        previous: u64,
    }

    impl TestTransport {
        pub(crate) fn new(fail: &[usize]) -> Self {
            TRANSPORT.with(|slot| {
                *slot.borrow_mut() = Some(Transport {
                    fail: fail.to_vec(),
                    ..Transport::default()
                })
            });
            Self {
                previous: modifier_flags(),
            }
        }

        pub(crate) fn posted(&self) -> Vec<serde_json::Value> {
            TRANSPORT.with(|slot| slot.borrow().as_ref().unwrap().posted.clone())
        }

        pub(crate) fn modifier_state(&self) -> u64 {
            modifier_flags()
        }

        /// When each event of [`TestTransport::posted`] was posted.
        pub(crate) fn posted_at(&self) -> Vec<std::time::Instant> {
            TRANSPORT.with(|slot| slot.borrow().as_ref().unwrap().posted_at.clone())
        }

        fn attempts(&self) -> Vec<(u16, u64)> {
            TRANSPORT.with(|slot| slot.borrow().as_ref().unwrap().attempts.clone())
        }

        pub(crate) fn person_after(&self, posts: usize, input: fn()) {
            TRANSPORT.with(|slot| {
                slot.borrow_mut().as_mut().unwrap().person_after = Some((posts, input))
            });
        }
    }

    impl Drop for TestTransport {
        fn drop(&mut self) {
            TRANSPORT.with(|slot| *slot.borrow_mut() = None);
            MODIFIER_FLAGS.with(|state| state.set(self.previous));
        }
    }

    pub(super) fn before_event(code: u16, flags: u64) -> Result<()> {
        TRANSPORT.with(|slot| {
            if let Some(probe) = slot.borrow_mut().as_mut() {
                probe.attempts.push((code, flags));
                if probe.fail.contains(&probe.attempts.len()) {
                    return Err(failed("a test keyboard event"));
                }
            }
            Ok(())
        })
    }

    pub(super) fn intercept_post(event: &CGEvent) -> bool {
        TRANSPORT.with(|slot| {
            let mut slot = slot.borrow_mut();
            let Some(probe) = slot.as_mut() else { return false; };
            probe.posted.push(json!({
                "code": CGEvent::integer_value_field(Some(event), CGEventField::KeyboardEventKeycode),
                "type": event_name(CGEvent::r#type(Some(event))),
                "flags": CGEvent::flags(Some(event)).0,
                "click_count": CGEvent::integer_value_field(Some(event), CGEventField::MouseEventClickState),
            }));
            probe.posted_at.push(std::time::Instant::now());
            if let Some((after, input)) = probe.person_after
                && probe.posted.len() == after
            {
                input();
            }
            true
        })
    }

    #[test]
    fn failed_modifier_press_releases_only_keys_that_were_sent() {
        let probe = TestTransport::new(&[2]);
        let error = match ModifierGuard::new(1234, keys::flag::SHIFT | keys::flag::CONTROL | 0x2000)
        {
            Err(error) => error,
            Ok(_) => panic!("second modifier creation should fail"),
        };
        assert_eq!(
            probe.attempts().iter().map(|a| a.0).collect::<Vec<_>>(),
            [56, 62, 56]
        );
        assert_eq!(
            probe
                .posted()
                .iter()
                .map(|e| e["code"].as_u64().unwrap())
                .collect::<Vec<_>>(),
            [56, 56]
        );
        assert_eq!(probe.posted().last().unwrap()["flags"], 0);
        assert_eq!(modifier_flags(), 0);
        assert_eq!(error.details["action_dispatched"], true);
        assert_eq!(error.details["phase"], "partial_action");
    }

    #[test]
    fn failed_first_modifier_never_posts_a_release() {
        let probe = TestTransport::new(&[1]);
        let error = match ModifierGuard::new(1234, keys::flag::CONTROL | 0x2000) {
            Err(error) => error,
            Ok(_) => panic!("first event creation should fail"),
        };
        assert!(probe.posted().is_empty());
        assert_eq!(probe.attempts().len(), 1);
        assert_eq!(error.details["action_dispatched"], false);
        assert_eq!(modifier_flags(), 0);
    }

    #[test]
    fn partial_delivery_overrides_pre_dispatch_retry_advice() {
        let before = failed("a keyboard event").before_dispatch();
        let error = dispatch_failure(before, true);
        assert_eq!(error.details["action_dispatched"], true);
        assert_eq!(error.details["phase"], "partial_action");
        assert_eq!(error.details["retry"], "observe_only");
    }

    #[test]
    fn failed_release_restores_prior_thread_state_and_does_not_contaminate_next_input() {
        let probe = TestTransport::new(&[2]);
        let previous = keys::flag::OPTION | 0x20;
        MODIFIER_FLAGS.with(|state| state.set(previous));
        let mut guard = ModifierGuard::new(1234, keys::flag::SHIFT | 0x4).unwrap();
        assert_eq!(modifier_flags(), previous | keys::flag::SHIFT | 0x4);
        assert_eq!(
            guard.release().unwrap_err().details["phase"],
            "partial_action"
        );
        assert_eq!(modifier_flags(), previous);
        drop(guard);
        assert_eq!(probe.attempts().len(), 2);
        let event = pointer_event(
            NSEventType::LeftMouseDown,
            Window {
                pid: 1234,
                number: 1,
            },
            (10.0, 10.0),
            1,
        )
        .unwrap();
        assert_eq!(CGEvent::flags(Some(&event)).0, previous);
    }

    #[test]
    fn main_key_failure_reports_partial_delivery_and_releases_modifiers() {
        let probe = TestTransport::new(&[2]);
        let error = stroke(1234, source().as_deref(), 0, None, keys::flag::SHIFT).unwrap_err();
        assert_eq!(error.details["action_dispatched"], true);
        assert_eq!(error.details["phase"], "partial_action");
        assert_eq!(probe.posted().len(), 2);
        assert_eq!(probe.posted().last().unwrap()["flags"], 0);
        assert_eq!(modifier_flags(), 0);
    }

    #[test]
    fn truncated_recording_keeps_releases_and_declares_the_gap() {
        let mut exact = Recorded {
            started: std::time::Instant::now(),
            overlay: None,
            events: Vec::new(),
            dropped: 0,
            first_dropped_ms: None,
        };
        for i in 0..256 {
            exact.push(json!({"type":"mouseMoved", "t_ms":i}));
        }
        let exact = exact.finish();
        assert_eq!(exact.len(), 256);
        assert!(exact.iter().all(|event| event["type"] == "mouseMoved"));
        let mut recorded = Recorded {
            started: std::time::Instant::now(),
            overlay: None,
            events: Vec::new(),
            dropped: 0,
            first_dropped_ms: None,
        };
        for i in 0..300 {
            recorded.push(json!({"type":"mouseMoved", "t_ms":i}));
        }
        recorded.push(json!({"type":"leftMouseUp", "t_ms":300}));
        recorded.push(json!({"type":"flagsChanged", "flags":0, "t_ms":301}));
        let events = recorded.finish();
        assert_eq!(events.len(), 256);
        assert_eq!(events[223]["type"], "eventsTruncated");
        assert_eq!(events[223]["dropped"], 47);
        assert_eq!(events[254]["type"], "leftMouseUp");
        assert_eq!(events[255]["flags"], 0);
    }

    #[test]
    fn flutter_right_control_encoding_preserves_sdk_bit_and_never_leaks_to_appkit() {
        let sdk = keys::flag::CONTROL | keys::flag::CONTROL_RIGHT_DEVICE;
        assert_eq!(delivery_flags(sdk), sdk);
        {
            let _flutter = ModifierEncodingGuard::new(Toolkit::Flutter);
            assert_eq!(delivery_flags(sdk), sdk | FLUTTER_CONTROL_RIGHT_ALIAS);
            assert_eq!(
                delivery_flags(keys::flag::CONTROL | 1),
                keys::flag::CONTROL | 1
            );
            let event = key_event(source().as_deref(), 62, true, None, sdk).unwrap();
            assert_eq!(
                CGEvent::flags(Some(&event)).0,
                sdk | FLUTTER_CONTROL_RIGHT_ALIAS
            );
            {
                let _appkit = ModifierEncodingGuard::new(Toolkit::AppKit);
                assert_eq!(delivery_flags(sdk), sdk);
            }
            assert_eq!(delivery_flags(sdk), sdk | FLUTTER_CONTROL_RIGHT_ALIAS);
            let probe = TestTransport::new(&[1]);
            assert!(ModifierGuard::new(1234, sdk).is_err());
            assert!(probe.posted().is_empty());
            assert_eq!(modifier_flags(), 0);
        }
        assert_eq!(delivery_flags(sdk), sdk);
        assert_eq!(modifier_flags(), 0);
        let sdk_device_mask = keys::MODIFIERS.iter().fold(0, |mask, key| mask | key.side);
        let sdk_reserved_and_independent_mask = 0xffff0000_u64 | 0x80 | 0x100;
        assert_eq!(
            FLUTTER_CONTROL_RIGHT_ALIAS & (sdk_device_mask | sdk_reserved_and_independent_mask),
            0
        );
    }

    #[test]
    fn flutter_partial_send_and_release_failures_restore_encoding_and_modifier_state() {
        let sdk = keys::flag::CONTROL | keys::flag::CONTROL_RIGHT_DEVICE;
        for failed_attempt in [2, 4] {
            let probe = TestTransport::new(&[failed_attempt]);
            let result = {
                let _encoding = ModifierEncodingGuard::new(Toolkit::Flutter);
                stroke(1234, source().as_deref(), 0, None, sdk)
            };
            let error = result.unwrap_err();
            assert_eq!(error.details["phase"], "partial_action");
            assert_eq!(error.details["retry"], "observe_only");
            assert_eq!(
                probe.posted()[0]["flags"],
                sdk | FLUTTER_CONTROL_RIGHT_ALIAS
            );
            assert_eq!(modifier_flags(), 0);
            assert_eq!(delivery_flags(sdk), sdk);
            let event = pointer_event(
                NSEventType::LeftMouseDown,
                Window {
                    pid: 1234,
                    number: 1,
                },
                (10.0, 10.0),
                1,
            )
            .unwrap();
            assert_eq!(CGEvent::flags(Some(&event)).0, 0);
            if failed_attempt == 2 {
                assert_eq!(probe.posted().last().unwrap()["flags"], 0);
            } else {
                assert!(probe.posted().iter().all(|event| event["flags"] != 0));
            }
        }
    }

    #[test]
    fn key_events_preserve_explicit_sides_and_default_to_left() {
        for (flags, expected) in [
            (keys::flag::SHIFT, keys::flag::SHIFT | 0x2),
            (keys::flag::CONTROL | 0x2000, keys::flag::CONTROL | 0x2000),
            (keys::flag::COMMAND | 0x10, keys::flag::COMMAND | 0x10),
        ] {
            let event = key_event(source().as_deref(), 0, true, None, flags).unwrap();
            assert_eq!(CGEvent::flags(Some(&event)).0, expected);
        }
    }

    #[test]
    fn drag_steps_fill_the_drawn_pointers_drag_one_frame_apart() {
        let steps = steps_for_drag(crate::overlay::DRAG_DURATION);
        let pace = crate::overlay::DRAG_DURATION / steps;
        assert!(pace >= crate::overlay::FRAME, "{pace:?}");
        assert!(pace < crate::overlay::FRAME * 2, "{pace:?}");
        assert!(pace * steps <= crate::overlay::DRAG_DURATION);
    }

    #[test]
    fn double_click_has_two_pairs_with_time_to_recognize_each_click() {
        let down = NSEventType::LeftMouseDown;
        let up = NSEventType::LeftMouseUp;
        for interval in [Duration::from_millis(200), Duration::from_millis(500)] {
            let steps = multi_click_steps(down, up, 2, interval);
            assert_eq!(steps.len(), 4);
            assert_eq!(
                steps.iter().map(|s| (s.0, s.1)).collect::<Vec<_>>(),
                [(down, 1), (up, 1), (down, 2), (up, 2)]
            );
            assert!(steps[1].2 >= Duration::from_millis(60));
            assert!(steps[0].2 + steps[1].2 < interval);
            assert_eq!(steps[0].2, STEP);
            assert_eq!(steps[2].2, STEP);
            assert_eq!(steps[3].2, STEP);
        }
    }

    #[test]
    fn priming_produces_one_flutter_gesture_with_or_without_first_mouse_acceptance() {
        for accepts_first in [false, true] {
            let mut down = false;
            let mut clicks = 0;
            for (index, pressed) in click_phases(true).iter().enumerate() {
                if index == 0 && !accepts_first {
                    continue;
                }
                if *pressed {
                    down = true;
                } else if down {
                    clicks += 1;
                    down = false;
                }
            }
            assert_eq!(clicks, 1);
            assert!(!down);
        }
        assert_eq!(click_phases(false), &[true, false]);
    }

    #[test]
    fn an_early_error_clears_the_event_recording() {
        let result: Result<()> = (|| {
            let _recording = EventRecording::start_with_overlay(None);
            Err::<(), _>(Error::adapter_failed("delivery failed"))?;
            Ok(())
        })();
        assert!(result.is_err());
        EVENTS.with(|events| assert!(events.borrow().is_none()));
    }

    #[test]
    fn finishing_returns_events_and_clears_the_recording() {
        let recording = EventRecording::start_with_overlay(None);
        let event = json!({"type": "test", "t_ms": 1});
        EVENTS.with(|events| {
            events
                .borrow_mut()
                .as_mut()
                .unwrap()
                .events
                .push(event.clone())
        });
        assert_eq!(recording.finish(), vec![event]);
        EVENTS.with(|events| assert!(events.borrow().is_none()));
    }

    #[test]
    fn window_points_are_flipped_against_the_main_display_only() {
        assert_eq!(flipped((1010.0, 268.0), 1080.0), (1010.0, 812.0));
        assert_eq!(flipped((1010.0, 268.0), 982.0), (1010.0, 714.0));
        for main in [800.0, 1080.0, 1440.0] {
            let (x, y) = flipped((50.0, 100.0), main);
            assert_eq!(flipped((x, y), main), (50.0, 100.0));
        }
    }

    /// Harm if it fails: after a display was plugged in or resized, every
    /// click of the running daemon misses by the difference in height.
    #[test]
    fn a_pointer_event_lands_on_its_point_after_the_main_display_changed() {
        let window = Window { pid: 1, number: 1 };
        for changed_by in [0.0, 89.0, -89.0] {
            let height = CGDisplayBounds(CGMainDisplayID()).size.height;
            MAIN_HEIGHT.set(Some(height + changed_by));
            let event = pointer_event(NSEventType::LeftMouseDown, window, (503.0, 391.0), 1);
            MAIN_HEIGHT.set(None);
            let at = CGEvent::location(Some(&event.unwrap()));
            assert_eq!((at.x, at.y), (503.0, 391.0), "changed by {changed_by}");
        }
    }

    #[test]
    fn long_scrolls_are_split_into_even_chunks() {
        assert_eq!(scroll_chunks(0.0, 40.0), [(0.0, 40.0)]);
        assert_eq!(scroll_chunks(0.0, 0.0), [(0.0, 0.0)]);
        let chunks = scroll_chunks(30.0, -300.0);
        assert_eq!(chunks.len(), 3);
        assert!(chunks.iter().all(|&(x, y)| x == 10.0 && y == -100.0));
        assert_eq!(lines(4.0), 1);
        assert_eq!(lines(-4.0), -1);
        assert_eq!(lines(0.0), 0);
        assert_eq!(lines(-40.0), -4);
    }

    mod person {
        use super::*;
        use crate::intervention::{self, Owner, UserEvent, UserInput};

        /// Pids no real process has (each test its own), so a real person's
        /// events never match and tests never pause each other. A target's
        /// window number is its pid.
        const OTHER: i32 = i32::MAX - 1;
        const OTHER_WINDOW: u32 = 0x7fff_fffe;

        fn owners(event: &UserEvent) -> Owner {
            match event.window {
                Some(window) if window >= 0x7fff_ff00 && window != OTHER_WINDOW => {
                    Owner::Pid(window as i32)
                }
                _ => Owner::Pid(OTHER),
            }
        }

        pub(super) struct Session {
            key: u64,
            pub(super) pid: i32,
            _owners: crate::guard::test_input::Owners,
        }

        impl Session {
            pub(super) fn new(n: i32) -> Self {
                let pid = 0x7fff_ff00 + n;
                let key = u64::MAX - 100 - n as u64;
                intervention::register(key, pid, crate::guard::user_cursor());
                Session {
                    key,
                    pid,
                    _owners: crate::guard::test_input::Owners::new(owners),
                }
            }

            pub(super) fn gate(&self) -> DeliveryGate {
                DeliveryGate::open(self.key, self.pid)
            }

            pub(super) fn window(&self) -> Window {
                Window {
                    pid: self.pid,
                    number: 1,
                }
            }

            pub(super) fn clicks_target(&self) {
                clicks(self.pid);
            }
        }

        impl Drop for Session {
            fn drop(&mut self) {
                intervention::forget(self.key);
            }
        }

        pub(super) fn clicks(pid: i32) {
            crate::guard::test_input::push(UserInput::Press, (5.0, 5.0), Some(pid as u32), None);
        }

        pub(super) fn types_into(pid: i32) {
            crate::guard::test_input::push(UserInput::Key, (0.0, 0.0), None, Some(pid));
        }

        pub(super) fn clicks_and_types_elsewhere() {
            crate::guard::test_input::push(UserInput::Press, (5.0, 5.0), Some(OTHER_WINDOW), None);
            crate::guard::test_input::push(UserInput::Key, (0.0, 0.0), None, Some(OTHER));
        }
    }

    fn types(probe: &TestTransport) -> Vec<String> {
        probe
            .posted()
            .iter()
            .map(|e| e["type"].as_str().unwrap().to_owned())
            .collect()
    }

    #[test]
    fn a_person_clicking_the_target_stops_a_drag_and_releases_the_button_where_it_stopped() {
        let session = person::Session::new(1);
        let probe = TestTransport::new(&[]);
        probe.person_after(2, || person::clicks(0x7fff_ff01));
        let gate = session.gate();
        let error = drag(
            session.window(),
            (10.0, 10.0),
            (200.0, 10.0),
            crate::overlay::FRAME * 6,
        )
        .unwrap_err();
        assert_eq!(
            types(&probe),
            ["leftMouseDown", "leftMouseDragged", "leftMouseUp"]
        );
        assert_eq!(error.details["reason"], "user_intervention");
        assert_eq!(
            error.details["intervention"]["basis"],
            "pointer_over_target_window"
        );
        assert_eq!(error.details["action_dispatched"], true);
        assert_eq!(error.details["phase"], "partial_action");
        assert_eq!(error.details["retry"], "observe_only");
        drop(gate);

        let refused = click(session.window(), (10.0, 10.0), Button::Left, 1).unwrap_err();
        assert_eq!(refused.details["reason"], "user_intervention_paused");
        assert_eq!(refused.details["action_dispatched"], false);
        assert_eq!(probe.posted().len(), 3, "nothing more reaches a paused app");
        synthetic_activation(session.window(), false).unwrap();
        assert_eq!(
            probe.posted().len(),
            4,
            "a deactivation is a release and still goes out"
        );
    }

    #[test]
    fn a_person_typing_into_the_target_stops_a_key_after_its_modifier_and_releases_it() {
        let session = person::Session::new(2);
        let probe = TestTransport::new(&[]);
        probe.person_after(1, || person::types_into(0x7fff_ff02));
        let _gate = session.gate();
        let error =
            stroke(session.pid, source().as_deref(), 0, None, keys::flag::SHIFT).unwrap_err();
        assert_eq!(types(&probe), ["flagsChanged", "flagsChanged"]);
        assert_eq!(probe.posted().last().unwrap()["flags"], 0);
        assert_eq!(modifier_flags(), 0);
        assert_eq!(error.details["reason"], "user_intervention");
        assert_eq!(error.details["action_dispatched"], true);
        assert_eq!(error.details["phase"], "partial_action");
    }

    #[test]
    fn a_person_working_in_another_app_never_stops_the_targets_input() {
        let session = person::Session::new(3);
        let probe = TestTransport::new(&[]);
        probe.person_after(1, person::clicks_and_types_elsewhere);
        let _gate = session.gate();
        drag(
            session.window(),
            (10.0, 10.0),
            (200.0, 10.0),
            crate::overlay::FRAME * 3,
        )
        .unwrap();
        let posted = types(&probe);
        assert_eq!(posted.first().unwrap(), "leftMouseDown");
        assert_eq!(posted.last().unwrap(), "leftMouseUp");
        assert_eq!(
            posted.len(),
            2 + steps_for_drag(crate::overlay::FRAME * 3) as usize
        );
        assert!(crate::intervention::pid_paused(session.pid).is_none());
    }

    /// Harm if it fails: a person's input right after a Flutter or Electron
    /// double click's priming press leaves the button held in the app.
    #[test]
    fn a_stop_right_after_the_priming_press_releases_the_button() {
        let session = person::Session::new(5);
        let probe = TestTransport::new(&[]);
        probe.person_after(1, || person::clicks(0x7fff_ff05));
        let _gate = session.gate();
        let error =
            click_primed(session.window(), (10.0, 10.0), Button::Left, 2, true).unwrap_err();
        assert_eq!(types(&probe), ["leftMouseDown", "leftMouseUp"]);
        assert_eq!(error.details["reason"], "user_intervention");
        assert_eq!(error.details["action_dispatched"], true);
        assert_eq!(error.details["phase"], "partial_action");
    }

    /// Harm if it fails: the app that was frontmost when the action began
    /// judges keys typed after the person switched to the target, and their
    /// typing into it goes unnoticed.
    #[test]
    fn keys_without_their_app_are_judged_by_the_app_frontmost_when_input_is_sent() {
        let session = person::Session::new(6);
        let _front = crate::guard::test_input::Frontmost::set(Some(i32::MAX - 1));
        let probe = TestTransport::new(&[]);
        probe.person_after(1, || {
            crate::guard::test_input::switch_frontmost(Some(0x7fff_ff06));
            crate::guard::test_input::push(
                crate::intervention::UserInput::Key,
                (0.0, 0.0),
                None,
                None,
            );
        });
        let _gate = session.gate();
        let error =
            stroke(session.pid, source().as_deref(), 0, None, keys::flag::SHIFT).unwrap_err();
        assert_eq!(types(&probe), ["flagsChanged", "flagsChanged"]);
        assert_eq!(error.details["reason"], "user_intervention");
        assert_eq!(
            error.details["intervention"]["basis"],
            "keyboard_focus_on_target"
        );
    }

    /// Harm if it fails: background Flutter clicks or drags send clickCount >= 1
    /// (ordering the window forward) or fail to release the button if interrupted.
    #[test]
    fn background_click_and_drag_use_zero_click_count_and_release_on_stop() {
        let win = Window {
            pid: 0x7fff_ff10,
            number: 42,
        };
        {
            let probe = TestTransport::new(&[]);
            click_background(win, (10.0, 20.0), Button::Left, 1).unwrap();
            let posted = probe.posted();
            assert_eq!(types(&probe), ["leftMouseDown", "leftMouseUp"]);
            assert!(posted.iter().all(|e| e["click_count"] == 0), "{posted:?}");
        }
        {
            let probe = TestTransport::new(&[]);
            click_background(win, (10.0, 20.0), Button::Left, 2).unwrap();
            let posted = probe.posted();
            assert_eq!(
                types(&probe),
                [
                    "leftMouseDown",
                    "leftMouseUp",
                    "leftMouseDown",
                    "leftMouseUp"
                ]
            );
            assert!(posted.iter().all(|e| e["click_count"] == 0), "{posted:?}");
        }
        {
            let session = person::Session::new(7);
            let probe = TestTransport::new(&[]);
            probe.person_after(2, || person::clicks(0x7fff_ff07));
            let _gate = session.gate();
            let error = drag_background(
                session.window(),
                (10.0, 10.0),
                (100.0, 10.0),
                crate::overlay::FRAME * 4,
            )
            .unwrap_err();
            assert_eq!(error.details["reason"], "user_intervention");
            assert_eq!(
                types(&probe),
                ["leftMouseDown", "leftMouseDragged", "leftMouseUp"]
            );
            assert!(
                probe.posted().iter().all(|e| e["click_count"] == 0),
                "{:?}",
                probe.posted()
            );
        }
    }

    /// Harm if it fails: a background double-click on AppKit or Chromium sends
    /// click 2 while the window is already key (ordering the window above the
    /// owner) or leaks internal gap `appKitDefined` events into `EventRecording`.
    #[test]
    fn non_raising_double_click_resets_activation_between_clicks() {
        let probe = TestTransport::new(&[]);
        let recording = EventRecording::start_with_overlay(None);
        click_non_raising(
            Window {
                pid: 0x7fff_ff11,
                number: 43,
            },
            (10.0, 20.0),
            Button::Left,
            2,
            false,
        )
        .unwrap();
        let recorded_types: Vec<String> = recording
            .finish()
            .into_iter()
            .map(|e| e["type"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(
            recorded_types,
            [
                "leftMouseDown",
                "leftMouseUp",
                "leftMouseDown",
                "leftMouseUp"
            ],
            "gap activation resets must not pollute EventRecording"
        );
        let posted = probe.posted();
        assert_eq!(
            types(&probe),
            [
                "leftMouseDown",
                "leftMouseUp",
                "appKitDefined",
                "appKitDefined",
                "leftMouseDown",
                "leftMouseUp",
            ]
        );
        assert_eq!(posted[0]["click_count"], 1);
        assert_eq!(posted[1]["click_count"], 1);
        assert_eq!(posted[4]["click_count"], 2);
        assert_eq!(posted[5]["click_count"], 2);
    }

    #[test]
    fn input_to_a_paused_app_is_refused_before_anything_is_sent() {
        let session = person::Session::new(4);
        session.clicks_target();
        let probe = TestTransport::new(&[]);
        let _gate = session.gate();
        let error = click(session.window(), (10.0, 10.0), Button::Left, 2).unwrap_err();
        assert!(probe.posted().is_empty());
        assert_eq!(error.details["reason"], "user_intervention");
        assert_eq!(error.details["action_dispatched"], false);
        assert_eq!(error.details["phase"], "pre_action_validation");
    }

    /// Harm if it fails: planned stroke count diverges from actual Unicode/ANSI
    /// dispatch chunks, misindexing inter-key window-order samples.
    #[test]
    fn type_text_stroke_planning_groups_unicode_chunks_and_splits_ansi() {
        assert!(plan_type_text_strokes("").is_empty());
        assert_eq!(plan_type_text_strokes("abc").len(), 3);
        let mixed = plan_type_text_strokes("한글ab");
        assert_eq!(mixed.len(), 3);
        assert!(matches!(mixed[0], TypeStroke::Unicode(ref u) if u.len() == 2));
        assert!(matches!(mixed[1], TypeStroke::Ansi { .. }));
        assert!(matches!(mixed[2], TypeStroke::Ansi { .. }));
        let long_unicode = "한".repeat(17);
        let chunked = plan_type_text_strokes(&long_unicode);
        assert_eq!(chunked.len(), 2);
        assert!(matches!(chunked[0], TypeStroke::Unicode(ref u) if u.len() == 16));
        assert!(matches!(chunked[1], TypeStroke::Unicode(ref u) if u.len() == 1));
    }
}
