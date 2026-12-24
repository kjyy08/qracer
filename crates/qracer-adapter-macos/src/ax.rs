//! Every Accessibility (AX) call of the process runs on one dedicated OS
//! thread, `qracer-ax`, fed by a queue of jobs. AX objects never leave that
//! thread: the per-session element tables live in [`World`] on it, and the
//! async side only sends closures and gets plain data back.
//!
//! Each job runs inside its own autorelease pool. AX calls are synchronous
//! and bounded by the AX messaging timeout; the async side also bounds the
//! wait for a job.
//!
//! CF ownership: values from `AXUIElementCopy*` are owned (+1) and are taken
//! with `CFRetained::from_raw`; nothing here uses a Get-rule function whose
//! result would need retaining.

use std::collections::HashMap;
use std::panic::AssertUnwindSafe;
use std::ptr::NonNull;
use std::sync::OnceLock;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use objc2_application_services::{
    AXCopyMultipleAttributeOptions, AXError, AXUIElement, AXValue, AXValueType,
};
use objc2_core_foundation::{
    CFArray, CFBoolean, CFNumber, CFRange, CFRetained, CFString, CFType, CGPoint, CGRect, CGSize,
};
use qracer_core::{Error, ErrorCode, Result};

#[cfg(test)]
#[path = "ax/fake.rs"]
pub(crate) mod fake;
#[path = "ax/watch.rs"]
pub mod watch;

use crate::policy::ax_code;
use crate::tree::{self, AxAttrs, AxValue, Budget, RawNode};
use qracer_core::adapter::Scope;

/// An AX call failed with this AXError code.
pub type AxResult<T> = std::result::Result<T, i32>;

type Job = Box<dyn FnOnce(&mut World) + Send>;

struct AxThread {
    jobs: mpsc::Sender<Job>,
}

static THREAD: OnceLock<AxThread> = OnceLock::new();

fn thread() -> &'static AxThread {
    THREAD.get_or_init(|| {
        let (jobs, queue) = mpsc::channel::<Job>();
        std::thread::Builder::new()
            .name("qracer-ax".to_owned())
            .spawn(move || {
                let mut world = World::new();
                while let Ok(job) = queue.recv() {
                    objc2::rc::autoreleasepool(|_| {
                        // A panicking job must not take the thread down with
                        // it; its caller sees the dropped reply.
                        let _ = std::panic::catch_unwind(AssertUnwindSafe(|| job(&mut world)));
                    });
                }
            })
            .expect("cannot start the AX thread");
        AxThread { jobs }
    })
}

/// Runs `job` on the AX thread and waits up to `limit` for its result.
/// `what` names the work in the timeout error.
pub async fn run<T: Send + 'static>(
    limit: Duration,
    what: &str,
    job: impl FnOnce(&mut World) -> T + Send + 'static,
) -> Result<T> {
    let (reply, answer) = tokio::sync::oneshot::channel();
    thread()
        .jobs
        .send(Box::new(move |world| {
            let _ = reply.send(job(world));
        }))
        .map_err(|_| Error::adapter_failed("the AX thread has stopped"))?;
    match tokio::time::timeout(limit, answer).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(_)) => Err(Error::adapter_failed(format!(
            "{what} failed inside the AX thread"
        ))),
        Err(_) => Err(Error::new(
            ErrorCode::Timeout,
            format!("{what} did not finish within {} ms", limit.as_millis()),
        )
        .with_details(serde_json::json!({"reason": "ax_queue_timeout"}))),
    }
}

/// Drops the element table of session `key` on the AX thread without
/// waiting: a non-blocking send to its queue. Used when an adapter is
/// dropped without a cleanup, or after a cleanup whose own release timed
/// out. Does nothing if the AX thread was never started.
pub fn forget(key: u64) {
    watch::forget_feed(key);
    if let Some(thread) = THREAD.get() {
        let _ = thread.jobs.send(Box::new(move |world| {
            world.sessions.remove(&key);
            world.pending.remove(&key);
            world.caches.remove(&key);
        }));
    }
}

/// Queues `job` on the AX thread without waiting for it. Jobs run in the
/// order they were queued, so a later [`run`] sees its effect.
pub fn post(job: impl FnOnce(&mut World) + Send + 'static) {
    let _ = thread().jobs.send(Box::new(job));
}

/// The elements of a session's latest snapshot, in walk order (`element`
/// n is `list[n - 1]`).
pub struct Elements {
    pub generation: u64,
    pub list: Vec<CFRetained<AXUIElement>>,
}

/// State owned by the AX thread.
pub struct World {
    system: CFRetained<AXUIElement>,
    /// Session key → its element table. Removed on cleanup.
    pub sessions: HashMap<u64, Elements>,
    /// A second walk's table, until the async side either takes its
    /// result (and promotes it) or gave up waiting (and drops it).
    pub pending: HashMap<u64, Elements>,
    /// Session key → its reads that later walks may reuse.
    pub caches: HashMap<u64, Cache>,
}

impl World {
    fn new() -> World {
        World {
            // SAFETY: plain constructor; the result is owned.
            system: unsafe { AXUIElement::new_system_wide() },
            sessions: HashMap::new(),
            pending: HashMap::new(),
            caches: HashMap::new(),
        }
    }

    /// Starts watching app `pid` for session `key` so that its walks can
    /// reuse reads nothing changed since. Reuse stays off (and is reported
    /// so) when the app refuses a notification a change could hide behind.
    /// Idempotent for the same `(key, pid)`: re-calling reuses the existing
    /// observer instead of registering a duplicate.
    pub fn watch(&mut self, key: u64, pid: i32) -> serde_json::Value {
        if let Some(existing) = self
            .caches
            .get(&key)
            .and_then(|cache| cache.observer.as_ref())
            && existing.pid == pid
        {
            return existing.status();
        }
        self.caches.remove(&key);
        let (cache, status) = match watch::observe(key, pid) {
            Ok(observer) => {
                let complete = observer.complete();
                let status = observer.status();
                let off = (!complete).then_some("required_notification_refused");
                (Cache::new(Some(observer), off), status)
            }
            Err(error) => (
                Cache::new(None, Some("observer_unavailable")),
                serde_json::json!({"reuse": false, "error": error}),
            ),
        };
        self.caches.insert(key, cache);
        status
    }

    /// Stops watching app changes for session `key`, dropping any registered
    /// observer and its feed.
    pub fn unwatch(&mut self, key: u64) {
        self.caches.remove(&key);
    }

    /// The walk mode for session `key`'s next reusing walk, with what
    /// changed applied to its cache; `None` when the session is not watched.
    pub fn begin_reuse(&mut self, key: u64) -> Option<(&mut Cache, Reuse)> {
        let cache = self.caches.get_mut(&key)?;
        let mode = cache.begin(watch::drain(key));
        Some((cache, mode))
    }

    /// Sets the AX messaging timeout for every element of this process
    /// (it is process-wide when set on the system-wide element).
    pub fn set_timeout(&self, timeout: Duration) {
        // SAFETY: valid element; a float timeout in seconds.
        unsafe {
            self.system
                .set_messaging_timeout(timeout.as_secs_f32().max(0.1))
        };
    }

    /// Pid of the app that has the keyboard focus (the frontmost app), as
    /// the window server reports it now.
    pub fn frontmost_pid(&self) -> Option<i32> {
        #[cfg(test)]
        if fake::with(|_| ()).is_some() {
            return Some(std::process::id() as i32);
        }
        focused_app(&self.system)
    }

    /// The element `element` of the session's snapshot `generation`.
    pub fn element(
        &self,
        session: u64,
        generation: u64,
        element: u32,
    ) -> Result<CFRetained<AXUIElement>> {
        let table = self.sessions.get(&session).ok_or_else(|| {
            Error::new(
                ErrorCode::StaleRef,
                "the session has no snapshot; take a snapshot first",
            )
            .with_details(serde_json::json!({"reason": "no_snapshot"}))
        })?;
        if table.generation != generation {
            return Err(Error::new(
                ErrorCode::StaleRef,
                format!(
                    "the ref is from snapshot {generation}, the latest is {}; take a new snapshot",
                    table.generation
                ),
            )
            .with_details(serde_json::json!({"reason": "old_generation"})));
        }
        element
            .checked_sub(1)
            .and_then(|i| table.list.get(i as usize))
            .cloned()
            .ok_or_else(|| {
                Error::new(
                    ErrorCode::StaleRef,
                    format!("e{element} is not in the latest snapshot"),
                )
                .with_details(serde_json::json!({"reason": "unknown_element"}))
            })
    }
}

fn check(error: AXError) -> AxResult<()> {
    if error.0 == 0 { Ok(()) } else { Err(error.0) }
}

/// Takes ownership of a +1 reference written by a Copy function.
///
/// # Safety
/// `ptr` is null or a +1 reference to a `T`.
unsafe fn owned<T: objc2_core_foundation::Type>(ptr: *const T) -> Option<CFRetained<T>> {
    // SAFETY: by the caller.
    NonNull::new(ptr.cast_mut()).map(|p| unsafe { CFRetained::from_raw(p) })
}

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn _AXUIElementGetWindow(element: &AXUIElement, id: *mut u32) -> i32;
}

pub fn window_id(window: &AXUIElement) -> Option<u32> {
    #[cfg(test)]
    if let Some(result) = fake::with(|s| s.window_id(window)) {
        return result;
    }
    let mut id = 0u32;
    // SAFETY: `window` is a valid AX element and `id` a valid out pointer.
    let error = unsafe { _AXUIElementGetWindow(window, &mut id) };
    (error == 0 && id != 0).then_some(id)
}

/// The application element of `pid`.
pub fn application(pid: i32) -> CFRetained<AXUIElement> {
    #[cfg(test)]
    if let Some(result) = fake::with(|s| s.nodes[0].clone()) {
        return result;
    }
    // SAFETY: plain constructor; the result is owned.
    unsafe { AXUIElement::new_application(pid) }
}

/// An attribute value; `None` when the element has no such attribute or
/// no value for it.
pub fn attribute(element: &AXUIElement, name: &str) -> AxResult<Option<CFRetained<CFType>>> {
    #[cfg(test)]
    if let Some(result) = fake::with(|s| s.attribute(element, name)) {
        return result;
    }
    let name = CFString::from_str(name);
    let mut out: *const CFType = std::ptr::null();
    // SAFETY: `out` receives an owned reference or stays null.
    let error = unsafe { element.copy_attribute_value(&name, NonNull::from(&mut out)) };
    match error.0 {
        0 => Ok(unsafe { owned(out) }),
        ax_code::NO_VALUE | ax_code::ATTRIBUTE_UNSUPPORTED => Ok(None),
        code => Err(code),
    }
}

pub fn text_attribute(element: &AXUIElement, name: &str) -> AxResult<Option<String>> {
    Ok(attribute(element, name)?.and_then(|v| v.downcast_ref::<CFString>().map(|s| s.to_string())))
}

/// An attribute whose value is an element (`AXWindow`, `AXFocusedUIElement`).
pub fn element_attribute(
    element: &AXUIElement,
    name: &str,
) -> AxResult<Option<CFRetained<AXUIElement>>> {
    Ok(attribute(element, name)?.and_then(|v| v.downcast::<AXUIElement>().ok()))
}

/// An attribute whose value is an array of elements (`AXWindows`).
pub fn elements_attribute(
    element: &AXUIElement,
    name: &str,
) -> AxResult<Vec<CFRetained<AXUIElement>>> {
    Ok(attribute(element, name)?
        .map(|v| elements_of(&v))
        .unwrap_or_default())
}

fn elements_of(value: &CFType) -> Vec<CFRetained<AXUIElement>> {
    let Some(array) = value.downcast_ref::<CFArray>() else {
        return Vec::new();
    };
    // SAFETY: only reads items as CFType and downcasts each one.
    let array = unsafe { array.cast_unchecked::<CFType>() };
    array
        .iter()
        .filter_map(|item| item.downcast::<AXUIElement>().ok())
        .collect()
}

fn focused_app(system: &AXUIElement) -> Option<i32> {
    let app = attribute(system, "AXFocusedApplication").ok()??;
    let app = app.downcast::<AXUIElement>().ok()?;
    pid_of(&app)
}

/// Pid of the app with the keyboard focus right now, from any thread.
pub fn focused_app_pid() -> Option<i32> {
    #[cfg(test)]
    if fake::with(|_| ()).is_some() {
        return Some(std::process::id() as i32);
    }
    // SAFETY: creates the system-wide element; nothing is sent until read.
    focused_app(&*unsafe { AXUIElement::new_system_wide() })
}

pub fn set_attribute(element: &AXUIElement, name: &str, value: &CFType) -> AxResult<()> {
    #[cfg(test)]
    if let Some(result) = fake::with(|s| s.set(element, name, value)) {
        return result;
    }
    let name = CFString::from_str(name);
    // SAFETY: valid element, name and value.
    check(unsafe { element.set_attribute_value(&name, value) })
}

pub fn bool_attribute(element: &AXUIElement, name: &str) -> AxResult<Option<bool>> {
    Ok(attribute(element, name)?.and_then(|v| match value_of(&v) {
        AxValue::Bool(b) => Some(b),
        AxValue::Number(n) => Some(n != 0.0),
        _ => None,
    }))
}

pub fn settable(element: &AXUIElement, name: &str) -> AxResult<bool> {
    #[cfg(test)]
    if let Some(settable) = fake::with(|s| s.settable(element, name)) {
        return Ok(settable);
    }
    let name = CFString::from_str(name);
    let mut settable: u8 = 0;
    // SAFETY: `settable` is a valid Boolean out pointer.
    let error = unsafe { element.is_attribute_settable(&name, NonNull::from(&mut settable)) };
    match error.0 {
        0 => Ok(settable != 0),
        ax_code::ATTRIBUTE_UNSUPPORTED | ax_code::NO_VALUE => Ok(false),
        code => Err(code),
    }
}

pub fn action_names(element: &AXUIElement) -> AxResult<Vec<String>> {
    #[cfg(test)]
    if fake::with(|_| ()).is_some() {
        return Ok([
            "AXPress",
            "AXConfirm",
            "AXCancel",
            "AXShowMenu",
            "AXIncrement",
            "AXDecrement",
            "AXScrollToVisible",
        ]
        .map(str::to_owned)
        .to_vec());
    }
    let mut out: *const CFArray = std::ptr::null();
    // SAFETY: `out` receives an owned array or stays null.
    let error = unsafe { element.copy_action_names(NonNull::from(&mut out)) };
    match error.0 {
        0 => {}
        ax_code::ACTION_UNSUPPORTED | ax_code::NOT_IMPLEMENTED => return Ok(Vec::new()),
        code => return Err(code),
    }
    let Some(array) = (unsafe { owned(out) }) else {
        return Ok(Vec::new());
    };
    // SAFETY: only reads items as CFType and downcasts each one.
    let array = unsafe { array.cast_unchecked::<CFType>() };
    Ok(array
        .iter()
        .filter_map(|item| item.downcast_ref::<CFString>().map(|s| s.to_string()))
        .collect())
}

pub fn perform(element: &AXUIElement, action: &str) -> AxResult<()> {
    #[cfg(test)]
    if let Some(result) = fake::with(|s| s.perform(element, action)) {
        return result;
    }
    let action = CFString::from_str(action);
    // SAFETY: valid element and action name.
    check(unsafe { element.perform_action(&action) })
}

pub fn pid_of(element: &AXUIElement) -> Option<i32> {
    #[cfg(test)]
    if fake::with(|_| ()).is_some() {
        return Some(std::process::id() as i32);
    }
    let mut pid: libc::pid_t = 0;
    // SAFETY: `pid` is a valid out pointer.
    let error = unsafe { element.pid(NonNull::from(&mut pid)) };
    (error.0 == 0).then_some(pid)
}

/// The topmost accessibility element at a global screen point (top-left
/// origin). With `within`, only that app's windows are tested, so another
/// app's window on top does not hide the app's own element there; without
/// it the element belongs to whichever app is on top.
pub fn element_at(
    within: Option<i32>,
    x: f64,
    y: f64,
) -> AxResult<Option<CFRetained<AXUIElement>>> {
    #[cfg(test)]
    if let Some(hit) = fake::with(|state| state.hit.map(|index| state.nodes[index].clone())) {
        return Ok(hit);
    }
    let root = match within {
        Some(pid) => application(pid),
        // SAFETY: plain constructor; the result is owned.
        None => unsafe { AXUIElement::new_system_wide() },
    };
    let mut out: *const AXUIElement = std::ptr::null();
    // SAFETY: `out` receives an owned reference or stays null.
    let error =
        unsafe { root.copy_element_at_position(x as f32, y as f32, NonNull::from(&mut out)) };
    match error.0 {
        0 => Ok(unsafe { owned(out) }),
        ax_code::NO_VALUE => Ok(None),
        code => Err(code),
    }
}

fn is_ax_error(value: &CFType) -> bool {
    value
        .downcast_ref::<AXValue>()
        // SAFETY: reads the type of a valid AXValue.
        .is_some_and(|v| unsafe { v.r#type() } == AXValueType::AXError)
}

fn value_of(value: &CFType) -> AxValue {
    if let Some(text) = value.downcast_ref::<CFString>() {
        AxValue::Text(text.to_string())
    } else if let Some(flag) = value.downcast_ref::<CFBoolean>() {
        AxValue::Bool(flag.as_bool())
    } else if let Some(number) = value.downcast_ref::<CFNumber>() {
        number
            .as_f64()
            .map_or(AxValue::Other("number".to_owned()), AxValue::Number)
    } else if value.downcast_ref::<AXValue>().is_some() {
        AxValue::Other("geometry".to_owned())
    } else if value.downcast_ref::<AXUIElement>().is_some() {
        AxValue::Other("element".to_owned())
    } else if value.downcast_ref::<CFArray>().is_some() {
        AxValue::Other("array".to_owned())
    } else {
        AxValue::Other("other".to_owned())
    }
}

fn geometry<T: Copy>(value: &CFType, kind: AXValueType, mut out: T) -> Option<T> {
    let value = value.downcast_ref::<AXValue>()?;
    // SAFETY: `out` has the C layout of `kind` (CGPoint or CGSize).
    unsafe {
        (value.r#type() == kind && value.value(kind, NonNull::from(&mut out).cast())).then_some(out)
    }
}

/// Writes a text range attribute as (location, length).
pub fn set_range(element: &AXUIElement, name: &str, range: (isize, isize)) -> AxResult<()> {
    let mut range = CFRange::new(range.0, range.1);
    // SAFETY: `range` has the C layout of a CFRange and outlives the call,
    // which copies it.
    let value = unsafe { AXValue::new(AXValueType::CFRange, NonNull::from(&mut range).cast()) }
        .ok_or(ax_code::FAILURE)?;
    set_attribute(element, name, &value)
}

/// A text range attribute (`AXSelectedTextRange`) as (location, length).
pub fn range_attribute(element: &AXUIElement, name: &str) -> Option<(isize, isize)> {
    let value = attribute(element, name).ok()??;
    let range = geometry(&value, AXValueType::CFRange, CFRange::new(0, 0))?;
    Some((range.location, range.length))
}

/// The element's frame in global screen points (top-left origin).
pub fn frame(element: &AXUIElement) -> AxResult<Option<CGRect>> {
    #[cfg(test)]
    if let Some(result) = fake::with(|s| s.frame(element)) {
        return result;
    }
    let position = attribute(element, "AXPosition")?
        .and_then(|v| geometry(&v, AXValueType::CGPoint, CGPoint::ZERO));
    let size =
        attribute(element, "AXSize")?.and_then(|v| geometry(&v, AXValueType::CGSize, CGSize::ZERO));
    Ok(match (position, size) {
        (Some(origin), Some(size)) => Some(CGRect { origin, size }),
        _ => None,
    })
}

/// Attributes read for each node, in the order [`read_node`] expects.
const NODE_ATTRIBUTES: [&str; 19] = [
    "AXRole",
    "AXSubrole",
    "AXTitle",
    "AXDescription",
    "AXPlaceholderValue",
    "AXIdentifier",
    "AXValue",
    "AXEnabled",
    "AXFocused",
    "AXSelected",
    "AXExpanded",
    "AXMinimized",
    "AXModal",
    "AXChildren",
    "AXPosition",
    "AXSize",
    "AXRoleDescription",
    "AXHelp",
    "AXDOMIdentifier",
];

/// Longest value text kept in a node.
const MAX_VALUE_CHARS: usize = 2_000;

fn cut(text: String) -> String {
    match text.char_indices().nth(MAX_VALUE_CHARS) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text,
    }
}

/// One element's attributes and children, in one AX round trip.
fn read_node(
    element: &AXUIElement,
    names: &CFArray<CFString>,
) -> AxResult<(AxAttrs, Vec<CFRetained<AXUIElement>>)> {
    #[cfg(test)]
    if let Some(result) = fake::with(|s| s.read_node(element)) {
        return result;
    }
    let mut out: *const CFArray = std::ptr::null();
    // SAFETY: `out` receives an owned array or stays null.
    let error = unsafe {
        element.copy_multiple_attribute_values(
            names.as_ref(),
            AXCopyMultipleAttributeOptions::empty(),
            NonNull::from(&mut out),
        )
    };
    check(error)?;
    let values = unsafe { owned(out) }.ok_or(ax_code::FAILURE)?;
    // SAFETY: only reads items as CFType.
    let values = unsafe { values.cast_unchecked::<CFType>() };
    let get = |i: usize| values.get(i).filter(|v| !is_ax_error(v));
    let text = |i: usize| get(i).and_then(|v| v.downcast_ref::<CFString>().map(|s| s.to_string()));
    let flag = |i: usize| {
        get(i).and_then(|v| match value_of(&v) {
            AxValue::Bool(b) => Some(b),
            AxValue::Number(n) => Some(n != 0.0),
            _ => None,
        })
    };
    let value = match get(6).map(|v| value_of(&v)) {
        Some(AxValue::Text(text)) => AxValue::Text(cut(text)),
        Some(other) => other,
        None => AxValue::None,
    };
    let point = |i: usize| {
        get(i)
            .and_then(|v| geometry(&v, AXValueType::CGPoint, CGPoint::ZERO))
            .map(|p| (p.x, p.y))
    };
    let size = get(15)
        .and_then(|v| geometry(&v, AXValueType::CGSize, CGSize::ZERO))
        .map(|s| (s.width, s.height));
    let children = get(13).map(|v| elements_of(&v)).unwrap_or_default();
    let role = text(0);
    let actions = if children.is_empty() || !tree::is_container(role.as_deref()) {
        action_names(element).unwrap_or_default()
    } else {
        Vec::new()
    };
    let attrs = AxAttrs {
        role,
        subrole: text(1),
        title: text(2),
        description: text(3),
        placeholder: text(4),
        identifier: text(5),
        value,
        enabled: flag(7),
        focused: flag(8),
        selected: flag(9),
        expanded: flag(10),
        minimized: flag(11),
        modal: flag(12),
        position: point(14),
        size,
        actions,
        role_description: text(16),
        help: text(17),
        dom_identifier: text(18),
    };
    Ok((attrs, children))
}

/// How a walk may use its session's cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reuse {
    /// Reuse is off for the session: read everything, keep nothing.
    Off,
    /// Changes are still arriving: read everything, keep the reads.
    Fill,
    /// Reuse reads nothing changed since, rechecking a few against the app.
    On,
}

impl Reuse {
    pub fn as_str(self) -> &'static str {
        match self {
            Reuse::Off => "off",
            Reuse::Fill => "fill",
            Reuse::On => "reuse",
        }
    }
}

/// AX reads a walk made and reused.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct ReadStats {
    /// Elements read from the app.
    pub read: u32,
    /// Elements taken from the cache.
    pub reused: u32,
    /// Cached elements read again to check the cache.
    pub rechecked: u32,
    /// Rechecks that found a change no notification announced.
    pub mismatched: u32,
}

/// The oldest read a walk reuses: everything is read from the app again at
/// least this often, whatever notifications said.
pub const MAX_AGE: Duration = Duration::from_secs(5);
/// How long the app must have been quiet before a walk reuses reads.
pub const QUIET: Duration = Duration::from_millis(150);
/// Most cached reads a walk checks against the app.
pub const RECHECKS: u32 = 8;
/// Changes without a notification that turn reuse off for the session.
pub const STRIKES: u32 = 3;
/// A window's title bar buttons. AppKit rebuilds what is under them (the
/// zoom button's group, every few seconds) without a notification, so they
/// and everything below them are always read from the app.
const WINDOW_CONTROLS: [&str; 4] = [
    "AXCloseButton",
    "AXMinimizeButton",
    "AXZoomButton",
    "AXFullScreenButton",
];

fn window_control(attrs: &AxAttrs) -> bool {
    attrs
        .subrole
        .as_deref()
        .is_some_and(|subrole| WINDOW_CONTROLS.contains(&subrole))
}

type Read = (AxAttrs, Vec<CFRetained<AXUIElement>>);

struct Cached {
    element: CFRetained<AXUIElement>,
    read: Read,
    child_hashes: Vec<u64>,
    read_at: Instant,
}

pub(crate) fn same_element(a: &AXUIElement, b: &AXUIElement) -> bool {
    let (a, b): (&CFType, &CFType) = (a, b);
    objc2_core_foundation::CFEqual(Some(a), Some(b))
}

/// A session's reads that a later walk may reuse.
pub struct Cache {
    observer: Option<watch::Observer>,
    entries: HashMap<u64, Vec<Cached>>,
    /// Why reuse is off for the session, for good.
    off: Option<&'static str>,
    /// Walks begun; shifts which cached reads a walk rechecks.
    walks: u64,
    /// Cache hits of the previous walk, to spread rechecks over the tree.
    previous_hits: u32,
    hits: u32,
    rechecks_left: u32,
    rechecks: u32,
    /// Changes found without a notification so far.
    strikes: u32,
}

impl Cache {
    fn new(observer: Option<watch::Observer>, off: Option<&'static str>) -> Self {
        Cache {
            observer,
            entries: HashMap::new(),
            off,
            walks: 0,
            previous_hits: 0,
            hits: 0,
            rechecks_left: 0,
            rechecks: RECHECKS,
            strikes: 0,
        }
    }

    /// A cache without notifications that rechecks at most `rechecks`
    /// reads per walk.
    #[cfg(test)]
    pub(crate) fn for_test(rechecks: u32) -> Self {
        Cache {
            rechecks,
            ..Cache::new(None, None)
        }
    }

    /// Why reuse is off, if it is.
    pub fn off(&self) -> Option<&'static str> {
        self.off
    }

    /// Applies what changed and picks how the next walk uses the cache.
    pub fn begin(&mut self, changes: watch::Feed) -> Reuse {
        if self.off.is_some() {
            self.entries.clear();
            return Reuse::Off;
        }
        if changes.structural {
            self.entries.clear();
        }
        for hash in &changes.changed {
            if !self.drop_subtree(*hash) {
                // A change above the cached elements (the app, an unread
                // ancestor) may reach any of them.
                self.entries.clear();
                break;
            }
        }
        self.entries.retain(|_, list| {
            list.retain(|c| c.read_at.elapsed() < MAX_AGE);
            !list.is_empty()
        });
        self.walks += 1;
        self.previous_hits = std::mem::take(&mut self.hits).max(self.previous_hits / 2);
        self.rechecks_left = self.rechecks;
        let held = changes.hold.is_some_and(|until| until > Instant::now());
        match changes.last {
            _ if held => Reuse::Fill,
            Some(last) if last.elapsed() < QUIET => Reuse::Fill,
            _ => Reuse::On,
        }
    }

    /// Drops the element `hash` and everything cached below it; false when
    /// it is not cached.
    fn drop_subtree(&mut self, hash: u64) -> bool {
        let Some(first) = self.entries.remove(&hash) else {
            return false;
        };
        let mut pending: Vec<u64> = first.iter().flat_map(|c| c.child_hashes.clone()).collect();
        while let Some(hash) = pending.pop() {
            if let Some(list) = self.entries.remove(&hash) {
                pending.extend(list.iter().flat_map(|c| c.child_hashes.clone()));
            }
        }
        true
    }

    fn get(&self, hash: u64, element: &AXUIElement) -> Option<Read> {
        self.entries
            .get(&hash)?
            .iter()
            .find(|c| same_element(&c.element, element))
            .map(|c| c.read.clone())
    }

    fn put(&mut self, hash: u64, element: &CFRetained<AXUIElement>, read: &Read) {
        let list = self.entries.entry(hash).or_default();
        list.retain(|c| !same_element(&c.element, element));
        list.push(Cached {
            element: element.clone(),
            read: read.clone(),
            child_hashes: read.1.iter().map(|c| watch::hash_of(c)).collect(),
            read_at: Instant::now(),
        });
    }

    fn remove(&mut self, hash: u64) {
        self.entries.remove(&hash);
    }

    /// Whether this cache hit is read again from the app: spread over the
    /// tree by the previous walk's size, a different slice each walk, at
    /// most [`RECHECKS`] per walk.
    fn recheck_due(&mut self) -> bool {
        let index = u64::from(self.hits);
        self.hits += 1;
        if self.rechecks_left == 0 {
            return false;
        }
        let stride = u64::from(self.previous_hits.div_ceil(self.rechecks.max(1)).max(1));
        let due = (index + self.walks).is_multiple_of(stride);
        if due {
            self.rechecks_left -= 1;
        }
        due
    }

    /// A change came without its notification: drop every read, and stop
    /// reusing for good after [`STRIKES`] of them. AppKit fills some
    /// elements in only after the first time they are read (the title bar
    /// of a window gains a child), so one difference alone does not end
    /// reuse.
    fn distrust(&mut self, reason: &'static str) {
        self.strikes += 1;
        if self.strikes >= STRIKES {
            self.off = Some(reason);
        }
        self.entries.clear();
    }
}

fn same_read(a: &Read, b: &Read) -> bool {
    a.0 == b.0 && a.1.len() == b.1.len() && a.1.iter().zip(&b.1).all(|(x, y)| same_element(x, y))
}

/// A finished walk: the tree, the elements in walk order, AX errors of
/// elements that were skipped, and how many reads came from a cache.
pub struct Walk {
    pub root: RawNode,
    pub elements: Vec<CFRetained<AXUIElement>>,
    pub skipped: Vec<i32>,
    pub reads: ReadStats,
}

/// Public related AX children beyond `AXChildren`: attached sheets on windows
/// and any currently shown menu (`AXShownMenuUIElement`).
fn related_children(element: &AXUIElement, role: Option<&str>) -> Vec<CFRetained<AXUIElement>> {
    let mut extra = Vec::new();
    if role == Some("AXWindow")
        && let Ok(sheets) = elements_attribute(element, "AXSheets")
    {
        extra.extend(sheets);
    }
    if let Ok(Some(menu)) = element_attribute(element, "AXShownMenuUIElement") {
        extra.push(menu);
    }
    extra
}

/// Walks the tree under `root` within `budget` (pre-order numbering from 1).
/// Fails only when the root itself cannot be read.
pub fn walk(root: &CFRetained<AXUIElement>, budget: &mut Budget, scope: Scope) -> AxResult<Walk> {
    walk_cached(root, Vec::new(), budget, scope, None)
}

/// Walks `root` and attaches any caller-supplied same-PID related roots (such as
/// transient popover/menu/sheet windows when scoped to a single window),
/// deduplicating visited `AXUIElement`s so extra links never cycle or duplicate.
pub fn walk_with_extras(
    root: &CFRetained<AXUIElement>,
    extras: Vec<CFRetained<AXUIElement>>,
    budget: &mut Budget,
    scope: Scope,
) -> AxResult<Walk> {
    walk_cached(root, extras, budget, scope, None)
}

/// [`walk_with_extras`] through a session's cache. The root is always read
/// from the app; below it, [`Reuse::On`] takes reads nothing changed since.
/// Sheets, a shown menu and `extras` are never taken from the cache: they
/// are asked of the app on every walk, so one that just opened is found even
/// when everything else is reused.
pub fn walk_cached(
    root: &CFRetained<AXUIElement>,
    extras: Vec<CFRetained<AXUIElement>>,
    budget: &mut Budget,
    scope: Scope,
    cache: Option<(&mut Cache, Reuse)>,
) -> AxResult<Walk> {
    let names = CFArray::from_retained_objects(&NODE_ATTRIBUTES.map(CFString::from_static_str));
    let (mut cache, reuse) = match cache {
        Some((cache, mode)) if mode != Reuse::Off => (Some(cache), mode == Reuse::On),
        _ => (None, false),
    };
    let fresh_budget = budget.clone();
    let walked = walk_once(
        root,
        extras.clone(),
        budget,
        scope,
        &names,
        cache.as_deref_mut(),
        reuse,
    )?;
    if !walked.distrusted {
        return Ok(walked.walk);
    }
    // A reused read turned out stale, so reads taken from the cache earlier
    // in this walk may be too: the whole walk is read again from the app.
    *budget = fresh_budget;
    let cache = cache.filter(|c| c.off().is_none());
    let mut again = walk_once(root, extras, budget, scope, &names, cache, false)?.walk;
    let first = walked.walk.reads;
    again.reads.read += first.read;
    again.reads.reused += first.reused;
    again.reads.rechecked += first.rechecked;
    again.reads.mismatched += first.mismatched;
    Ok(again)
}

struct Walked {
    walk: Walk,
    /// A recheck found a change no notification announced; the walk
    /// stopped there.
    distrusted: bool,
}

fn walk_once(
    root: &CFRetained<AXUIElement>,
    extras: Vec<CFRetained<AXUIElement>>,
    budget: &mut Budget,
    scope: Scope,
    names: &CFArray<CFString>,
    cache: Option<&mut Cache>,
    reuse: bool,
) -> AxResult<Walked> {
    let mut elements = Vec::new();
    let mut skipped = Vec::new();
    let mut seen = vec![root.clone()];
    let mut walker = Walker {
        budget,
        names,
        elements: &mut elements,
        skipped: &mut skipped,
        seen: &mut seen,
        skip_menu_bar: scope == Scope::Content,
        cache,
        reuse: false,
        controls: false,
        distrusted: false,
        stats: ReadStats::default(),
    };
    let (attrs, mut children) = walker.read(root)?;
    // Read from the app on every walk, not the cache: see `walk_cached`.
    children.extend(related_children(root, attrs.role.as_deref()));
    children.extend(extras);
    walker.reuse = reuse;
    walker.budget.admit(0);
    walker.elements.push(root.clone());
    let mut node = RawNode {
        element: 1,
        attrs,
        children: Vec::new(),
    };
    walker.children(&mut node, children, 1);
    let (reads, distrusted) = (walker.stats, walker.distrusted);
    Ok(Walked {
        walk: Walk {
            root: node,
            elements,
            skipped,
            reads,
        },
        distrusted,
    })
}

struct Walker<'a> {
    budget: &'a mut Budget,
    names: &'a CFArray<CFString>,
    elements: &'a mut Vec<CFRetained<AXUIElement>>,
    skipped: &'a mut Vec<i32>,
    seen: &'a mut Vec<CFRetained<AXUIElement>>,
    skip_menu_bar: bool,
    cache: Option<&'a mut Cache>,
    reuse: bool,
    /// Under a window control: read from the app, whatever the cache holds.
    controls: bool,
    /// A recheck found a stale read: stop, the walk is redone.
    distrusted: bool,
    stats: ReadStats,
}

impl Walker<'_> {
    /// One element's attributes and children: from the cache when the walk
    /// reuses and nothing changed, otherwise from the app (kept for later).
    fn read(&mut self, element: &CFRetained<AXUIElement>) -> AxResult<Read> {
        let Some(cache) = self.cache.as_deref_mut() else {
            self.stats.read += 1;
            return read_node(element, self.names);
        };
        let hash = watch::hash_of(element);
        let hit = if self.reuse && !self.controls {
            cache
                .get(hash, element)
                .filter(|(attrs, _)| !window_control(attrs))
        } else {
            None
        };
        if let Some(hit) = &hit
            && !cache.recheck_due()
        {
            self.stats.reused += 1;
            return Ok(hit.clone());
        }
        let fresh = read_node(element, self.names);
        match (&fresh, &hit) {
            (Err(_), checked) => {
                if checked.is_some() {
                    self.stats.rechecked += 1;
                } else {
                    self.stats.read += 1;
                }
                cache.remove(hash);
            }
            (Ok(fresh), Some(hit)) if !same_read(fresh, hit) => {
                self.stats.rechecked += 1;
                self.stats.mismatched += 1;
                cache.distrust("change_without_notification");
                self.cache = None;
                self.distrusted = true;
            }
            (Ok(fresh), checked) => {
                if checked.is_some() {
                    self.stats.rechecked += 1;
                } else {
                    self.stats.read += 1;
                }
                cache.put(hash, element, fresh);
            }
        }
        fresh
    }
    fn children(
        &mut self,
        parent: &mut RawNode,
        children: Vec<CFRetained<AXUIElement>>,
        depth: u32,
    ) {
        for child in children {
            if self.distrusted || self.budget.out_of_time() {
                return;
            }
            if self.seen.contains(&child) {
                continue;
            }
            let top = depth == 1 && self.skip_menu_bar;
            if !top && !self.budget.admit(depth) {
                continue;
            }
            let (attrs, mut grandchildren) = match self.read(&child) {
                Ok(read) => read,
                Err(code) => {
                    self.skipped.push(code);
                    continue;
                }
            };
            if top && (attrs.role.as_deref() == Some("AXMenuBar") || !self.budget.admit(depth)) {
                continue;
            }
            self.seen.push(child.clone());
            // A cached read holds `AXChildren` only; sheets and a shown menu
            // are asked of the app each time, so a reused parent still shows
            // one that opened since it was cached.
            grandchildren.extend(related_children(&child, attrs.role.as_deref()));
            self.elements.push(child);
            let controls = self.controls;
            self.controls |= window_control(&attrs);
            let mut node = RawNode {
                element: self.elements.len() as u32,
                attrs,
                children: Vec::new(),
            };
            self.children(&mut node, grandchildren, depth + 1);
            self.controls = controls;
            parent.children.push(node);
        }
    }
}

#[cfg(test)]
mod watch_idempotency_tests {
    use super::*;

    /// Harm if it fails: re-running `setup_ax_reads` during `finish_prepare`
    /// registers a duplicate AXObserver and drops the old one afterward, wiping
    /// the session's live change feed and silently disabling AX read reuse.
    #[tokio::test]
    async fn world_watch_is_idempotent_and_preserves_feed_on_recheck() {
        let key = u64::MAX - 42;
        let pid = std::process::id() as i32;
        let (first_id, second_id, first_feed, second_feed) = run(
            Duration::from_secs(5),
            "test world.watch idempotency",
            move |world| {
                let first = world.watch(key, pid);
                assert!(first.get("error").is_none(), "first watch failed: {first}");
                let first_id = world
                    .caches
                    .get(&key)
                    .and_then(|c| c.observer.as_ref())
                    .map(watch::Observer::owner_id);
                let first_feed = watch::has_feed(key);
                let second = world.watch(key, pid);
                assert!(
                    second.get("error").is_none(),
                    "second watch failed: {second}"
                );
                let second_id = world
                    .caches
                    .get(&key)
                    .and_then(|c| c.observer.as_ref())
                    .map(watch::Observer::owner_id);
                let second_feed = watch::has_feed(key);
                world.unwatch(key);
                (first_id, second_id, first_feed, second_feed)
            },
        )
        .await
        .unwrap();
        assert!(first_id.is_some());
        assert_eq!(
            first_id, second_id,
            "re-watching the same (key, pid) must reuse the existing observer"
        );
        assert!(first_feed, "first watch must start the feed");
        assert!(
            second_feed,
            "re-watching the same (key, pid) must keep the feed alive"
        );
        assert!(
            !watch::has_feed(key),
            "unwatching the session must drop the observer and forget the feed"
        );
    }
}
