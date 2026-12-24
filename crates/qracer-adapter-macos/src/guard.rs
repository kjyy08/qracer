//! The process's listen-only view of the session's input stream, through
//! two taps on one thread. The session tap, ahead of window annotation,
//! counts this process's own events that reached it (they must not) and
//! pointer moves of everyone else. The annotated session tap, after the
//! window server chose the window and the process an event goes to, logs
//! other processes' presses, scrolls and keys for [`crate::intervention`];
//! this process's events posted to an app pass there too and are skipped.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicPtr, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, mpsc};
use std::time::Duration;

use objc2_core_foundation::{
    CFDictionary, CFMachPort, CFNumber, CFRetained, CFRunLoop, CFString, CFType, CGRect,
    kCFRunLoopCommonModes,
};
use objc2_core_graphics::{
    CGEvent, CGEventField, CGEventMask, CGEventTapLocation, CGEventTapOptions, CGEventTapPlacement,
    CGEventTapProxy, CGEventType, CGPreflightListenEventAccess,
    CGRectMakeWithDictionaryRepresentation, CGWindowListCopyWindowInfo, CGWindowListOption,
    kCGNullWindowID, kCGWindowAlpha, kCGWindowBounds, kCGWindowLayer, kCGWindowNumber,
    kCGWindowOwnerPID,
};
use serde_json::{Value, json};

use crate::intervention::{self, Context, Owner, UserEvent, UserInput};
use crate::policy::{Reading, TargetWindowOrder, WindowOrder};

static EVENTS: AtomicU64 = AtomicU64::new(0);
static OTHER_POINTER: AtomicU64 = AtomicU64::new(0);
static SESSION_PORT: AtomicPtr<CFMachPort> = AtomicPtr::new(std::ptr::null_mut());
static ANNOTATED_PORT: AtomicPtr<CFMachPort> = AtomicPtr::new(std::ptr::null_mut());
static COVERAGE: OnceLock<Option<&'static str>> = OnceLock::new();

const MOUSE_TYPES: [u32; 11] = [1, 2, 3, 4, 5, 6, 7, 22, 25, 26, 27];
const KEY_TYPES: [u32; 3] = [10, 11, 12];
const POINTER_MOVES: [u32; 4] = [5, 6, 7, 27];

/// Events kept for judging between two polls of a session; more than this
/// many since a poll counts as an intervention, since one may be lost.
const USER_LOG_LIMIT: usize = 4_096;

struct UserLog {
    events: VecDeque<UserEvent>,
    /// Sequence number of the next event.
    next: u64,
}

static USER_LOG: Mutex<UserLog> = Mutex::new(UserLog {
    events: VecDeque::new(),
    next: 1,
});

fn user_log() -> std::sync::MutexGuard<'static, UserLog> {
    USER_LOG
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn user_input(kind: u32) -> Option<UserInput> {
    match kind {
        1 | 3 | 25 => Some(UserInput::Press),
        22 => Some(UserInput::Scroll),
        10 => Some(UserInput::Key),
        12 => Some(UserInput::Modifier),
        _ => None,
    }
}

fn positive(value: i64) -> Option<i64> {
    (value > 0).then_some(value)
}

fn log_user_event(kind: UserInput, at: (f64, f64), window: Option<u32>, target_pid: Option<i32>) {
    let unix_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    let mut log = user_log();
    let seq = log.next;
    log.next += 1;
    if log.events.len() == USER_LOG_LIMIT {
        log.events.pop_front();
    }
    log.events.push_back(UserEvent {
        seq,
        kind,
        at,
        window,
        target_pid,
        unix_ms,
    });
}

/// The sequence number the next logged event gets: a session's starting
/// cursor.
pub fn user_cursor() -> u64 {
    user_log().next
}

/// Events logged at or after `cursor`, the next cursor, and whether some
/// were dropped before they could be read.
pub fn user_events_since(cursor: u64) -> (Vec<UserEvent>, u64, bool) {
    let log = user_log();
    let events: Vec<_> = log
        .events
        .iter()
        .filter(|e| e.seq >= cursor)
        .cloned()
        .collect();
    let dropped = log.events.front().is_some_and(|e| e.seq > cursor);
    (events, log.next, dropped)
}

/// On-screen window tuple: `(window_id, owner_pid, frame, layer, alpha)`.
pub type WindowEntry = (u32, i32, CGRect, f64, f64);

/// On-screen windows front to back: number, owner, frame, layer, alpha.
/// Returns `None` when `CGWindowListCopyWindowInfo` itself fails so callers
/// can distinguish a window-server query failure from a genuinely empty list.
fn window_entries() -> Option<Vec<WindowEntry>> {
    let list = CGWindowListCopyWindowInfo(CGWindowListOption::OptionOnScreenOnly, kCGNullWindowID)?;
    // SAFETY: the list holds dictionaries; items are only downcast.
    let list = unsafe { list.cast_unchecked::<CFType>() };
    Some(
        list.iter()
            .filter_map(|item| item.downcast::<CFDictionary>().ok())
            .filter_map(|info| {
                // SAFETY: keys are CFStrings, values only read and downcast.
                let info =
                    unsafe { CFRetained::cast_unchecked::<CFDictionary<CFString, CFType>>(info) };
                let number = |key: &CFString| {
                    info.get(key)
                        .and_then(|v| v.downcast_ref::<CFNumber>().and_then(|n| n.as_f64()))
                };
                // SAFETY: framework constants.
                let (id, owner, layer, alpha) = unsafe {
                    (
                        number(kCGWindowNumber)?,
                        number(kCGWindowOwnerPID)?,
                        number(kCGWindowLayer),
                        number(kCGWindowAlpha),
                    )
                };
                // SAFETY: framework constant.
                let bounds = unsafe { info.get(kCGWindowBounds) }?
                    .downcast::<CFDictionary>()
                    .ok()?;
                let mut rect = CGRect::ZERO;
                // SAFETY: `rect` is a valid out pointer.
                unsafe { CGRectMakeWithDictionaryRepresentation(Some(&bounds), &mut rect) }
                    .then_some(())?;
                Some((
                    id as u32,
                    owner as i32,
                    rect,
                    layer.unwrap_or(0.0),
                    alpha.unwrap_or(1.0),
                ))
            })
            .collect(),
    )
}

/// On-screen windows front to back: number, owner, frame, layer.
fn window_owners() -> Vec<(u32, i32, CGRect, f64)> {
    window_entries()
        .unwrap_or_default()
        .into_iter()
        .map(|(id, owner, rect, layer, _)| (id, owner, rect, layer))
        .collect()
}

fn owner_in(windows: &[(u32, i32, CGRect, f64)], event: &UserEvent) -> Owner {
    if let Some(window) = event.window {
        // A window that is gone (a menu, a sheet, a closed window) says
        // nothing about whoever is at that point now.
        return windows
            .iter()
            .find(|w| w.0 == window)
            .map_or(Owner::Unknown, |&(_, owner, _, _)| Owner::Pid(owner));
    }
    // Without the window server's answer: the frontmost ordinary window at
    // the point. Layers above 0 (menu bar, Dock, click-through overlays
    // such as the drawn pointer) do not take clicks for the window below.
    let (x, y) = event.at;
    windows
        .iter()
        .find(|(_, _, r, layer)| {
            *layer == 0.0
                && x >= r.origin.x
                && y >= r.origin.y
                && x < r.origin.x + r.size.width
                && y < r.origin.y + r.size.height
        })
        .map_or(Owner::Unknown, |&(_, owner, _, _)| Owner::Pid(owner))
}

/// Who owns the window under a pointer event, as a test says.
#[cfg(test)]
type TestOwners = fn(&UserEvent) -> Owner;

#[cfg(test)]
thread_local! {
    static TEST_OWNERS: std::cell::Cell<Option<TestOwners>> = const { std::cell::Cell::new(None) };
    /// The frontmost app as a test says (outer `None`: ask the system).
    static TEST_FRONTMOST: std::cell::Cell<Option<Option<i32>>> = const { std::cell::Cell::new(None) };
}

/// The app with the keyboard focus right now, read when it is needed
/// rather than kept from the start of an action.
pub fn frontmost_now() -> Option<i32> {
    #[cfg(test)]
    if let Some(front) = TEST_FRONTMOST.with(|f| f.get()) {
        return front;
    }
    crate::ax::focused_app_pid()
}

/// Judges the input other processes gave since `cursor` against app
/// `target`: the evidence of the first event that reached it, and the next
/// cursor. Reads the window list only when there are pointer events.
pub fn check_user_input(cursor: u64, target: i32, frontmost: Option<i32>) -> (Option<Value>, u64) {
    let (events, next, dropped) = user_events_since(cursor);
    if events.is_empty() && !dropped {
        return (None, next);
    }
    let windows = std::cell::OnceCell::new();
    let owner = |event: &UserEvent| -> Owner {
        #[cfg(test)]
        if let Some(owners) = TEST_OWNERS.with(|o| o.get()) {
            return owners(event);
        }
        owner_in(windows.get_or_init(window_owners), event)
    };
    let context = Context {
        target,
        frontmost,
        owner: &owner,
    };
    let mut evidence = intervention::judge(&events, &context);
    if evidence.is_none() && dropped {
        evidence = Some(
            json!({"basis": "event_log_overflow", "events": events.len(), "frontmost": frontmost}),
        );
    }
    if let Some(evidence) = evidence.as_mut() {
        evidence["input_watch"] = json!(COVERAGE.get().copied().flatten());
    }
    (evidence, next)
}

/// Judges the input since session `key` last looked and pauses it when a
/// person used its app. Returns the evidence of a new intervention.
pub fn poll_session(key: u64, frontmost: Option<i32>) -> Option<Value> {
    let (cursor, pid) = intervention::with(key, |t| (t.cursor(), t.pid))?;
    let (evidence, next) = check_user_input(cursor, pid, frontmost);
    intervention::with(key, |t| {
        t.advance(next);
        if let Some(evidence) = &evidence {
            t.interrupt(evidence.clone());
        }
    });
    evidence
}

/// Whether session `key` has unjudged key events that do not say which app
/// they went to, so judging them needs the frontmost app.
pub fn keys_need_frontmost(key: u64) -> bool {
    let Some(cursor) = intervention::with(key, |t| t.cursor()) else {
        return false;
    };
    user_events_since(cursor)
        .0
        .iter()
        .any(|e| matches!(e.kind, UserInput::Key | UserInput::Modifier) && e.target_pid.is_none())
}

/// What the person-input watch covers: `mouse_and_keyboard`, `mouse`, or
/// null when it could not start. Does not start it.
pub fn user_watch() -> Option<&'static str> {
    COVERAGE.get().copied().flatten()
}

fn mask(types: &[u32]) -> CGEventMask {
    types.iter().fold(0, |m, t| m | (1 << t))
}

fn user_mask() -> CGEventMask {
    (0..32)
        .filter(|&kind| user_input(kind).is_some())
        .fold(0, |m, kind| m | (1 << kind))
}

fn reenable(port: &AtomicPtr<CFMachPort>) {
    if let Some(port) = NonNull::new(port.load(Ordering::Acquire)) {
        // SAFETY: the port is kept alive by the tap thread for the life of the process.
        CGEvent::tap_enable(unsafe { port.as_ref() }, true);
    }
}

fn disabled(kind: CGEventType) -> bool {
    kind == CGEventType::TapDisabledByTimeout || kind == CGEventType::TapDisabledByUserInput
}

fn from_this_process(event: &CGEvent) -> bool {
    CGEvent::integer_value_field(Some(event), CGEventField::EventSourceUnixProcessID)
        == i64::from(std::process::id())
}

unsafe extern "C-unwind" fn count(
    _proxy: CGEventTapProxy,
    kind: CGEventType,
    event: NonNull<CGEvent>,
    _info: *mut c_void,
) -> *mut CGEvent {
    if disabled(kind) {
        reenable(&SESSION_PORT);
        return event.as_ptr();
    }
    // SAFETY: the event is valid for the duration of the callback.
    if from_this_process(unsafe { event.as_ref() }) {
        EVENTS.fetch_add(1, Ordering::Relaxed);
    } else if POINTER_MOVES.contains(&kind.0) {
        OTHER_POINTER.fetch_add(1, Ordering::Relaxed);
    }
    event.as_ptr()
}

type AnnotatedInput = (UserInput, (f64, f64), Option<u32>, Option<i32>);

/// A person's input an annotated event carries: kind, point, the window
/// that takes it (else the one under the pointer) and the process it goes
/// to. `None` for this process's own events and for other kinds.
fn annotated_user_input(kind: CGEventType, event: &CGEvent) -> Option<AnnotatedInput> {
    if from_this_process(event) {
        return None;
    }
    let input = user_input(kind.0)?;
    let event = Some(event);
    let at = CGEvent::location(event);
    let window = positive(CGEvent::integer_value_field(
        event,
        CGEventField::MouseEventWindowUnderMousePointerThatCanHandleThisEvent,
    ))
    .or_else(|| {
        positive(CGEvent::integer_value_field(
            event,
            CGEventField::MouseEventWindowUnderMousePointer,
        ))
    })
    .filter(|_| matches!(input, UserInput::Press | UserInput::Scroll))
    .map(|w| w as u32);
    let target = positive(CGEvent::integer_value_field(
        event,
        CGEventField::EventTargetUnixProcessID,
    ))
    .map(|p| p as i32);
    Some((input, (at.x, at.y), window, target))
}

unsafe extern "C-unwind" fn log_annotated(
    _proxy: CGEventTapProxy,
    kind: CGEventType,
    event: NonNull<CGEvent>,
    _info: *mut c_void,
) -> *mut CGEvent {
    if disabled(kind) {
        reenable(&ANNOTATED_PORT);
        return event.as_ptr();
    }
    // SAFETY: the event is valid for the duration of the callback.
    if let Some((input, at, window, target)) = annotated_user_input(kind, unsafe { event.as_ref() })
    {
        log_user_event(input, at, window, target);
    }
    event.as_ptr()
}

type TapCallback = unsafe extern "C-unwind" fn(
    CGEventTapProxy,
    CGEventType,
    NonNull<CGEvent>,
    *mut c_void,
) -> *mut CGEvent;

fn listen(
    location: CGEventTapLocation,
    mask: CGEventMask,
    callback: TapCallback,
) -> Option<CFRetained<CFMachPort>> {
    // SAFETY: a listen-only tap with a callback that only reads events.
    unsafe {
        CGEvent::tap_create(
            location,
            CGEventTapPlacement::TailAppendEventTap,
            CGEventTapOptions::ListenOnly,
            mask,
            Some(callback),
            std::ptr::null_mut(),
        )
    }
}

/// Both taps for `events`, or neither.
fn taps(events: CGEventMask) -> Option<(CFRetained<CFMachPort>, CFRetained<CFMachPort>)> {
    let session = listen(CGEventTapLocation::SessionEventTap, events, count)?;
    match listen(
        CGEventTapLocation::AnnotatedSessionEventTap,
        events & user_mask(),
        log_annotated,
    ) {
        Some(annotated) => Some((session, annotated)),
        None => {
            session.invalidate();
            None
        }
    }
}

fn start() -> Option<&'static str> {
    let (ready, answer) = mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("qracer-input-watch".to_owned())
        .spawn(move || {
            let tapped = attempts(CGPreflightListenEventAccess())
                .into_iter()
                .find_map(|(coverage, mask)| taps(mask).map(|ports| (coverage, ports)));
            let Some((coverage, (session, annotated))) = tapped else {
                let _ = ready.send(None);
                return;
            };
            let sources = [&session, &annotated]
                .map(|port| CFMachPort::new_run_loop_source(None, Some(port), 0));
            let (Some(run_loop), [Some(session_source), Some(annotated_source)]) =
                (CFRunLoop::current(), sources)
            else {
                session.invalidate();
                annotated.invalidate();
                let _ = ready.send(None);
                return;
            };
            for (port, source, slot) in [
                (&session, session_source, &SESSION_PORT),
                (&annotated, annotated_source, &ANNOTATED_PORT),
            ] {
                // SAFETY: framework constant.
                run_loop.add_source(Some(&source), unsafe { kCFRunLoopCommonModes });
                CGEvent::tap_enable(port, true);
                slot.store(CFRetained::as_ptr(port).as_ptr(), Ordering::Release);
            }
            let _ = ready.send(Some(coverage));
            CFRunLoop::run();
            drop((session, annotated));
        });
    if spawned.is_err() {
        return None;
    }
    answer.recv_timeout(Duration::from_secs(2)).ok().flatten()
}

/// The taps to try, widest first. Without the Input Monitoring permission
/// a tap that asks for keys is still created, but the system drops every
/// key event from it, so keys are not claimed then.
fn attempts(keyboard_allowed: bool) -> Vec<(&'static str, CGEventMask)> {
    let mut attempts = Vec::new();
    if keyboard_allowed {
        attempts.push((
            "mouse_and_keyboard",
            mask(&[&MOUSE_TYPES[..], &KEY_TYPES[..]].concat()),
        ));
    }
    attempts.push(("mouse", mask(&MOUSE_TYPES)));
    attempts
}

pub fn coverage() -> Option<&'static str> {
    *COVERAGE.get_or_init(start)
}

pub fn global_events() -> Option<u64> {
    coverage().map(|_| EVENTS.load(Ordering::Relaxed))
}

pub fn pointer() -> Option<(f64, f64)> {
    let event = CGEvent::new(None)?;
    let at = CGEvent::location(Some(&event));
    Some((at.x, at.y))
}

pub fn window_order_in(
    windows: &[WindowEntry],
    target_pid: i32,
    target_window: Option<u32>,
    frontmost_pid: Option<i32>,
) -> Option<WindowOrder> {
    let front_pid = frontmost_pid?;
    if front_pid == target_pid {
        return None;
    }
    let normal: Vec<(u32, i32)> = windows
        .iter()
        .filter(|(_, _, rect, layer, alpha)| {
            *layer == 0.0 && *alpha > 0.0 && rect.size.width > 0.0 && rect.size.height > 0.0
        })
        .map(|&(id, owner, _, _, _)| (id, owner))
        .collect();
    let (frontmost_idx, &(frontmost_window, _)) = normal
        .iter()
        .enumerate()
        .find(|(_, (_, owner))| *owner == front_pid)?;
    let (target_idx, &(resolved_target, _)) = target_window
        .and_then(|wanted| {
            normal
                .iter()
                .enumerate()
                .find(|(_, (id, owner))| *id == wanted && *owner == target_pid)
        })
        .or_else(|| {
            normal
                .iter()
                .enumerate()
                .find(|(_, (_, owner))| *owner == target_pid)
        })?;
    let frontmost_windows_above_target: Vec<u32> = normal[..target_idx]
        .iter()
        .filter_map(|&(id, owner)| (owner == front_pid).then_some(id))
        .collect();
    let frontmost_windows_below_target: Vec<u32> = normal[target_idx + 1..]
        .iter()
        .filter_map(|&(id, owner)| (owner == front_pid).then_some(id))
        .collect();
    let target_windows: Vec<TargetWindowOrder> = normal
        .iter()
        .enumerate()
        .filter(|(_, (_, owner))| *owner == target_pid)
        .map(|(idx, &(window, _))| TargetWindowOrder {
            window,
            frontmost_windows_above: normal[..idx]
                .iter()
                .filter_map(|&(id, owner)| (owner == front_pid).then_some(id))
                .collect(),
            frontmost_windows_below: normal[idx + 1..]
                .iter()
                .filter_map(|&(id, owner)| (owner == front_pid).then_some(id))
                .collect(),
        })
        .collect();
    Some(WindowOrder {
        target_window: resolved_target,
        frontmost_window,
        target_above_frontmost: target_idx < frontmost_idx,
        windows_above_target: target_idx as u32,
        frontmost_windows_above_target,
        frontmost_windows_below_target,
        target_windows,
    })
}

fn window_order(
    target_pid: i32,
    target_window: Option<u32>,
    frontmost_pid: Option<i32>,
) -> Option<WindowOrder> {
    #[cfg(test)]
    if crate::ax::fake::active() {
        return None;
    }
    if frontmost_pid.is_none() || frontmost_pid == Some(target_pid) {
        return None;
    }
    let entries = window_entries()?;
    window_order_in(&entries, target_pid, target_window, frontmost_pid)
}

pub fn read(frontmost: Option<i32>, key_focus: Option<i32>) -> Reading {
    Reading {
        frontmost,
        key_focus,
        pointer: pointer(),
        global_events: global_events(),
        other_pointer_events: coverage().map(|_| OTHER_POINTER.load(Ordering::Relaxed)),
        window_order: None,
    }
}

#[cfg(test)]
static TEST_READINGS: Mutex<VecDeque<Reading>> = Mutex::new(VecDeque::new());

#[cfg(test)]
static TEST_SAMPLE_READINGS: Mutex<VecDeque<Reading>> = Mutex::new(VecDeque::new());

fn top_layer0_owner_in(windows: &[WindowEntry]) -> Option<i32> {
    let tuples: Vec<(u32, i32, f64, f64, f64, f64)> = windows
        .iter()
        .map(|&(id, owner, rect, layer, alpha)| {
            (id, owner, layer, alpha, rect.size.width, rect.size.height)
        })
        .collect();
    crate::policy::top_layer0_owner(&tuples)
}

/// Frontmost visible layer-0 window owner PID from `CGWindowListCopyWindowInfo`,
/// distinguishing query failure from a genuinely empty window list.
pub fn top_layer0_pid() -> crate::policy::WindowListFrontmost {
    #[cfg(test)]
    if crate::ax::fake::active() {
        return crate::policy::WindowListFrontmost::Empty;
    }
    match window_entries() {
        Some(entries) => top_layer0_owner_in(&entries).map_or(
            crate::policy::WindowListFrontmost::Empty,
            crate::policy::WindowListFrontmost::Owner,
        ),
        None => {
            tracing::debug!("CGWindowListCopyWindowInfo returned null; falling back to lsappinfo");
            crate::policy::WindowListFrontmost::QueryFailed
        }
    }
}

/// Attempts to build a full guard [`Reading`] purely in-process using the live
/// AX focused app and a single `CGWindowListCopyWindowInfo` snapshot. Returns
/// `None` if the window-list query fails, the two signals disagree, or AX
/// focus is unavailable, signalling the caller to fall back to `lsappinfo`.
pub fn try_read_for_target_in_process(
    key_focus: Option<i32>,
    target_pid: i32,
    target_window: Option<u32>,
) -> Option<Reading> {
    #[cfg(test)]
    if let Some(injected) = TEST_READINGS
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .pop_front()
    {
        return Some(injected);
    }
    #[cfg(test)]
    if crate::ax::fake::active() {
        return Some(Reading {
            window_order: None,
            ..read(key_focus, key_focus)
        });
    }
    let Some(entries) = window_entries() else {
        tracing::debug!("CGWindowListCopyWindowInfo failed during guard reading; falling back");
        return None;
    };
    let window_list = top_layer0_owner_in(&entries).map_or(
        crate::policy::WindowListFrontmost::Empty,
        crate::policy::WindowListFrontmost::Owner,
    );
    let frontmost = crate::policy::resolve_in_process_frontmost(key_focus, window_list)?;
    let order = (frontmost != target_pid)
        .then(|| window_order_in(&entries, target_pid, target_window, Some(frontmost)))
        .flatten();
    Some(Reading {
        window_order: order,
        ..read(Some(frontmost), key_focus)
    })
}

fn read_for_target_impl(
    frontmost: Option<i32>,
    key_focus: Option<i32>,
    target_pid: i32,
    target_window: Option<u32>,
    use_test_queue: bool,
) -> Reading {
    #[cfg(test)]
    if use_test_queue
        && let Some(injected) = TEST_READINGS
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .pop_front()
    {
        return injected;
    }
    #[cfg(not(test))]
    let _ = use_test_queue;
    Reading {
        window_order: window_order(target_pid, target_window, frontmost),
        ..read(frontmost, key_focus)
    }
}

pub fn read_live_for_target(
    frontmost: Option<i32>,
    key_focus: Option<i32>,
    target_pid: i32,
    target_window: Option<u32>,
) -> Reading {
    read_for_target_impl(frontmost, key_focus, target_pid, target_window, false)
}

pub fn read_for_target(
    frontmost: Option<i32>,
    key_focus: Option<i32>,
    target_pid: i32,
    target_window: Option<u32>,
) -> Reading {
    read_for_target_impl(frontmost, key_focus, target_pid, target_window, true)
}

/// Lightweight in-process window-order reading for mid-action sampling around
/// key events. Never spawns `lsappinfo` and skips pointer/global-event queries.
pub fn read_window_order_sample(
    target_pid: i32,
    target_window: Option<u32>,
    baseline_frontmost: Option<i32>,
) -> Reading {
    #[cfg(test)]
    if let Some(injected) = TEST_SAMPLE_READINGS
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .pop_front()
    {
        return injected;
    }
    #[cfg(test)]
    if crate::ax::fake::active() {
        return Reading {
            frontmost: baseline_frontmost,
            key_focus: baseline_frontmost,
            window_order: None,
            ..Reading::default()
        };
    }
    if baseline_frontmost.is_none() || baseline_frontmost == Some(target_pid) {
        return Reading {
            frontmost: baseline_frontmost,
            key_focus: baseline_frontmost,
            window_order: None,
            ..Reading::default()
        };
    }
    let frontmost = frontmost_now();
    let order = (frontmost == baseline_frontmost)
        .then(|| {
            window_entries().and_then(|e| window_order_in(&e, target_pid, target_window, frontmost))
        })
        .flatten();
    Reading {
        frontmost,
        key_focus: frontmost,
        window_order: order,
        ..Reading::default()
    }
}

#[cfg(test)]
pub(crate) mod test_input {
    use super::*;

    /// Logs a person's event as the tap would.
    pub(crate) fn push(
        kind: UserInput,
        at: (f64, f64),
        window: Option<u32>,
        target_pid: Option<i32>,
    ) {
        log_user_event(kind, at, window, target_pid);
    }

    /// Judges pointer events with `owners` instead of the window list on
    /// this thread until the guard drops.
    pub(crate) struct Owners;

    impl Owners {
        pub(crate) fn new(owners: fn(&UserEvent) -> Owner) -> Self {
            TEST_OWNERS.with(|o| o.set(Some(owners)));
            Owners
        }
    }

    impl Drop for Owners {
        fn drop(&mut self) {
            TEST_OWNERS.with(|o| o.set(None));
        }
    }

    /// Reports `front` as the frontmost app on this thread until the guard
    /// drops.
    pub(crate) struct Frontmost;

    impl Frontmost {
        pub(crate) fn set(front: Option<i32>) -> Self {
            TEST_FRONTMOST.with(|f| f.set(Some(front)));
            Frontmost
        }
    }

    impl Drop for Frontmost {
        fn drop(&mut self) {
            TEST_FRONTMOST.with(|f| f.set(None));
        }
    }

    /// Switches the frontmost app a `Frontmost` guard reports.
    pub(crate) fn switch_frontmost(front: Option<i32>) {
        TEST_FRONTMOST.with(|f| f.set(Some(front)));
    }

    /// Feeds pre-baked readings into [`read_for_target`] in FIFO order until
    /// dropped.
    pub(crate) struct Readings;

    impl Readings {
        pub(crate) fn queue(readings: impl IntoIterator<Item = Reading>) -> Self {
            let mut slot = TEST_READINGS.lock().unwrap_or_else(|p| p.into_inner());
            slot.clear();
            slot.extend(readings);
            Readings
        }
    }

    impl Drop for Readings {
        fn drop(&mut self) {
            TEST_READINGS
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clear();
        }
    }

    /// Feeds pre-baked readings into [`read_window_order_sample`] in FIFO
    /// order until dropped.
    pub(crate) struct WindowOrderSamples;

    impl WindowOrderSamples {
        pub(crate) fn queue(readings: impl IntoIterator<Item = Reading>) -> Self {
            let mut slot = TEST_SAMPLE_READINGS
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            slot.clear();
            slot.extend(readings);
            WindowOrderSamples
        }
    }

    impl Drop for WindowOrderSamples {
        fn drop(&mut self) {
            TEST_SAMPLE_READINGS
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: f64, y: f64) -> CGRect {
        CGRect {
            origin: objc2_core_foundation::CGPoint::new(x, y),
            size: objc2_core_foundation::CGSize::new(100.0, 100.0),
        }
    }

    fn press(window: Option<u32>) -> UserEvent {
        UserEvent {
            seq: 1,
            kind: UserInput::Press,
            at: (50.0, 50.0),
            window,
            target_pid: None,
            unix_ms: 0,
        }
    }

    #[test]
    fn a_window_that_is_gone_does_not_hand_its_point_to_the_app_below() {
        // The target's window 7 closed; app 20's window now lies at the point.
        let windows = [(9, 20, rect(0.0, 0.0), 0.0)];
        assert_eq!(owner_in(&windows, &press(Some(7))), Owner::Unknown);
        assert_eq!(owner_in(&windows, &press(Some(9))), Owner::Pid(20));
        assert_eq!(
            owner_in(&windows, &press(None)),
            Owner::Pid(20),
            "without a window number the point decides"
        );
    }

    fn event_from(source: i64, kind: CGEventType, at: (f64, f64)) -> CFRetained<CGEvent> {
        let event = if kind == CGEventType::KeyDown {
            CGEvent::new_keyboard_event(None, 0, true)
        } else {
            CGEvent::new_mouse_event(
                None,
                kind,
                objc2_core_foundation::CGPoint::new(at.0, at.1),
                objc2_core_graphics::CGMouseButton::Left,
            )
        }
        .unwrap();
        CGEvent::set_integer_value_field(
            Some(&event),
            CGEventField::EventSourceUnixProcessID,
            source,
        );
        CGEvent::set_integer_value_field(
            Some(&event),
            CGEventField::MouseEventWindowUnderMousePointerThatCanHandleThisEvent,
            77,
        );
        CGEvent::set_integer_value_field(Some(&event), CGEventField::EventTargetUnixProcessID, 500);
        event
    }

    /// Harm if it fails: a person's click on another app is logged with the
    /// stale process the session tap names, and pauses the target's session.
    #[test]
    fn the_session_tap_never_logs_a_persons_input() {
        let other = i64::from(std::process::id()) + 1;
        let at = (-31_337.25, 4_242.75);
        let press = event_from(other, CGEventType::LeftMouseDown, at);
        let cursor = user_cursor();
        // SAFETY: the callback only reads the event it is given.
        unsafe {
            count(
                std::ptr::null_mut(),
                CGEventType::LeftMouseDown,
                NonNull::from(&*press),
                std::ptr::null_mut(),
            )
        };
        assert!(user_events_since(cursor).0.iter().all(|e| e.at != at));
    }

    /// Harm if it fails: qracer's own input pauses its sessions, or a
    /// person's input loses the window and process it went to.
    #[test]
    fn the_annotated_tap_takes_others_input_with_its_window_and_routed_pid_never_its_own() {
        let own = i64::from(std::process::id());
        let at = (10.0, 20.0);
        let press = event_from(own + 1, CGEventType::LeftMouseDown, at);
        assert_eq!(
            annotated_user_input(CGEventType::LeftMouseDown, &press),
            Some((UserInput::Press, at, Some(77), Some(500)))
        );
        let own_press = event_from(own, CGEventType::LeftMouseDown, at);
        assert_eq!(
            annotated_user_input(CGEventType::LeftMouseDown, &own_press),
            None
        );
        let key = event_from(own + 1, CGEventType::KeyDown, at);
        assert!(matches!(
            annotated_user_input(CGEventType::KeyDown, &key),
            Some((UserInput::Key, _, None, Some(500)))
        ));
        let own_key = event_from(own, CGEventType::KeyDown, at);
        assert_eq!(annotated_user_input(CGEventType::KeyDown, &own_key), None);
        let moved = event_from(own + 1, CGEventType::MouseMoved, at);
        assert_eq!(annotated_user_input(CGEventType::MouseMoved, &moved), None);
    }

    /// Harm if it fails: invisible overlays or non-zero-layer windows skew Z-order
    /// detection so a background window rising above the owner's frontmost window
    /// goes undetected or triggers false positives.
    #[test]
    fn window_order_ignores_non_normal_layers_and_detects_target_above_frontmost() {
        let normal = rect(0.0, 0.0);
        let empty = CGRect::ZERO;
        // Overlay (layer 25), hidden window (alpha 0), empty window, owner (pid 3, win 300),
        // another app (pid 5, win 500), target (pid 7, win 700).
        let below = [
            (10, 7, normal, 25.0, 1.0),
            (11, 7, normal, 0.0, 0.0),
            (12, 7, empty, 0.0, 1.0),
            (300, 3, normal, 0.0, 1.0),
            (500, 5, normal, 0.0, 1.0),
            (700, 7, normal, 0.0, 1.0),
        ];
        assert_eq!(
            window_order_in(&below, 7, Some(700), Some(3)),
            Some(WindowOrder {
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
            })
        );
        // Without an explicit target window id, resolves the target PID's frontmost layer-0 window.
        assert_eq!(
            window_order_in(&below, 7, None, Some(3)),
            Some(WindowOrder {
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
            })
        );
        // Target jumped to rank 0 above owner window 300.
        let raised = [
            (700, 7, normal, 0.0, 1.0),
            (300, 3, normal, 0.0, 1.0),
            (500, 5, normal, 0.0, 1.0),
        ];
        assert_eq!(
            window_order_in(&raised, 7, Some(700), Some(3)),
            Some(WindowOrder {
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
            })
        );
        // Target already frontmost returns None.
        assert_eq!(window_order_in(&raised, 7, Some(700), Some(7)), None);
    }

    /// Harm if it fails: closing a background sibling window causes a false
    /// `window_raised` alarm, or a background window rising above the owner's
    /// window on another monitor goes undetected because a different frontmost
    /// window remained topmost.
    #[test]
    fn z_order_guard_requires_same_target_window_and_catches_multimonitor_overtake() {
        let normal = rect(0.0, 0.0);
        // Case A: sibling 701 was already above owner 300; target 700 was below 300.
        // If 700 closes and after resolves sibling 701, nothing rose.
        let before_sibling = [
            (701, 7, normal, 0.0, 1.0),
            (300, 3, normal, 0.0, 1.0),
            (700, 7, normal, 0.0, 1.0),
        ];
        let after_closed = [(701, 7, normal, 0.0, 1.0), (300, 3, normal, 0.0, 1.0)];
        let b = Reading {
            frontmost: Some(3),
            key_focus: Some(3),
            window_order: window_order_in(&before_sibling, 7, Some(700), Some(3)),
            ..Reading::default()
        };
        let a = Reading {
            frontmost: Some(3),
            key_focus: Some(3),
            window_order: window_order_in(&after_closed, 7, Some(700), Some(3)),
            ..Reading::default()
        };
        let d = crate::policy::disturbance(7, &b, &a, None);
        assert!(
            !d.window_raised,
            "switching from closed window 700 to sibling 701 must not false-alarm: {}",
            d.evidence
        );

        // Case B: multi-monitor — frontmost app has window 301 on monitor 2 (top)
        // and window 300 on monitor 1 (above target 700). Target 700 rises above 300
        // while 301 stays on top: [301, 300, 700] -> [301, 700, 300].
        let before_multi = [
            (301, 3, normal, 0.0, 1.0),
            (300, 3, normal, 0.0, 1.0),
            (700, 7, normal, 0.0, 1.0),
        ];
        let after_multi = [
            (301, 3, normal, 0.0, 1.0),
            (700, 7, normal, 0.0, 1.0),
            (300, 3, normal, 0.0, 1.0),
        ];
        let bm = Reading {
            frontmost: Some(3),
            key_focus: Some(3),
            window_order: window_order_in(&before_multi, 7, Some(700), Some(3)),
            ..Reading::default()
        };
        let am = Reading {
            frontmost: Some(3),
            key_focus: Some(3),
            window_order: window_order_in(&after_multi, 7, Some(700), Some(3)),
            ..Reading::default()
        };
        let dm = crate::policy::disturbance(7, &bm, &am, None);
        assert!(
            dm.window_raised,
            "target 700 overtaking frontmost window 300 on another monitor must fail: {}",
            dm.evidence
        );
        assert_eq!(
            dm.check(qracer_core::adapter::ActionOp::Click)
                .unwrap_err()
                .details["reason"],
            "window_raised"
        );
    }

    /// Harm if it fails: in a session without a fixed window selector, clicking a
    /// secondary window of a multi-window target app raises that window above the
    /// owner's frontmost window while the representative target_window ID changes,
    /// letting the Z-order disturbance slip past the guard.
    #[test]
    fn z_order_guard_catches_secondary_window_rise_without_window_selector() {
        let normal = rect(0.0, 0.0);
        // [300(frontmost), 1702(target), 1001(target)] -> [1001(target), 300(frontmost), 1702(target)]
        let before = [
            (300, 3, normal, 0.0, 1.0),
            (1702, 7, normal, 0.0, 1.0),
            (1001, 7, normal, 0.0, 1.0),
        ];
        let after = [
            (1001, 7, normal, 0.0, 1.0),
            (300, 3, normal, 0.0, 1.0),
            (1702, 7, normal, 0.0, 1.0),
        ];
        let b = Reading {
            frontmost: Some(3),
            key_focus: Some(3),
            window_order: window_order_in(&before, 7, None, Some(3)),
            ..Reading::default()
        };
        let a = Reading {
            frontmost: Some(3),
            key_focus: Some(3),
            window_order: window_order_in(&after, 7, None, Some(3)),
            ..Reading::default()
        };
        let d = crate::policy::disturbance(7, &b, &a, None);
        assert!(
            d.window_raised,
            "window 1001 rising over frontmost 300 in an unspecified-window session must fail: {}",
            d.evidence
        );
        assert_eq!(
            d.check(qracer_core::adapter::ActionOp::Click)
                .unwrap_err()
                .details["reason"],
            "window_raised"
        );

        // Also ensure no false positive when no target window rises and 1001 closes
        // while 1702 was already above 300: [1702, 300, 1001] -> [1702, 300].
        let before_stable = [
            (1702, 7, normal, 0.0, 1.0),
            (300, 3, normal, 0.0, 1.0),
            (1001, 7, normal, 0.0, 1.0),
        ];
        let after_closed = [(1702, 7, normal, 0.0, 1.0), (300, 3, normal, 0.0, 1.0)];
        let bs = Reading {
            frontmost: Some(3),
            key_focus: Some(3),
            window_order: window_order_in(&before_stable, 7, None, Some(3)),
            ..Reading::default()
        };
        let ac = Reading {
            frontmost: Some(3),
            key_focus: Some(3),
            window_order: window_order_in(&after_closed, 7, None, Some(3)),
            ..Reading::default()
        };
        let ds = crate::policy::disturbance(7, &bs, &ac, None);
        assert!(
            !ds.window_raised,
            "closing a lower sibling window must not false-alarm: {}",
            ds.evidence
        );
    }

    #[test]
    fn keys_are_watched_only_with_the_input_monitoring_permission() {
        let names = |allowed| {
            attempts(allowed)
                .into_iter()
                .map(|(name, _)| name)
                .collect::<Vec<_>>()
        };
        assert_eq!(names(true), ["mouse_and_keyboard", "mouse"]);
        assert_eq!(names(false), ["mouse"]);
        let (_, mouse) = attempts(false)[0];
        assert!(KEY_TYPES.iter().all(|t| mouse & (1 << t) == 0));
    }
}
