//! UI Automation runs on one dedicated OS thread per session, `qracer-uia`,
//! fed by a queue of jobs. The thread joins the multithreaded apartment
//! once (`CoInitializeEx(COINIT_MULTITHREADED)`), owns the IUIAutomation
//! instance, the cache request and the session's element table, and never
//! creates a window. COM objects never leave it: the async side sends
//! closures and gets plain data back.
//!
//! Limits: every UIA call is bounded inside the thread by the UIA
//! transaction timeout (IUIAutomation2), and the async side bounds its wait
//! for a job. If the async side gives up while the thread is still inside
//! a call (its limit passed, or the waiting future was dropped), the
//! session is marked abnormal at once: its queue is closed, later requests
//! are refused, and cleanup does not wait for the thread. A thread left
//! inside a call counts as blocked from that moment until it returns (see
//! `blocked.rs`); while `MAX_BLOCKED` threads are blocked, no new session
//! starts, so threads never pile up.
//!
//! Teardown when the queue closes: event handlers (none are registered,
//! all are removed anyway) → COM objects → `CoUninitialize`, which is
//! called whenever `CoInitializeEx` succeeded, `S_FALSE` included.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use qracer_core::adapter::ActionOp;
use qracer_core::{Error, ErrorCode, Result};
use serde_json::{Value, json};
use windows::Win32::Foundation::{POINT, RECT};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::Win32::System::Variant::{VARIANT, VT_BOOL, VT_BSTR, VT_I4, VT_R8, VariantClear};
use windows::Win32::UI::Accessibility::*;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
};
use windows::core::{BSTR, Interface};

use crate::blocked::{Blocked, ThreadState};
use crate::config::WindowsAdapterConfig;
use crate::guard::OnDrop;
use crate::policy::{self, pattern_missing, uia_failure};
use crate::tree::{Budget, Expand, Patterns, RawNode, Toggle, UiaProps};
use crate::win;

/// Threads left inside a UIA call by a session that gave up on them.
static BLOCKED: Blocked = Blocked::new();

type Job = Box<dyn FnOnce(&mut World) + Send>;

/// One session's UIA thread.
pub struct Uia {
    jobs: Mutex<Option<mpsc::Sender<Job>>>,
    abnormal: AtomicBool,
    thread: Arc<ThreadState>,
}

fn blocked_error() -> Error {
    Error::adapter_failed(
        "an earlier UI Automation call of this session never returned (the program is hung); \
         the session cannot be used any more, clean it up",
    )
    .with_details(json!({"reason": "uia_thread_blocked"}))
}

impl Uia {
    /// Starts the thread and waits for UIA to be ready on it.
    pub async fn start(config: &WindowsAdapterConfig) -> Result<Uia> {
        if !BLOCKED.admits_new_thread() {
            let blocked = BLOCKED.count();
            return Err(Error::adapter_failed(format!(
                "{blocked} UI Automation threads are still blocked inside hung programs; no new \
                 windows session starts until they return (restart the daemon to clear them)"
            ))
            .with_details(json!({"reason": "too_many_blocked_threads", "blocked": blocked})));
        }
        let (jobs, queue) = mpsc::channel::<Job>();
        let (ready, started) = tokio::sync::oneshot::channel::<Result<()>>();
        let thread = Arc::new(ThreadState::default());
        let thread_state = Arc::clone(&thread);
        let connection = config.connection_timeout();
        let transaction = config.transaction_timeout();
        std::thread::Builder::new()
            .name("qracer-uia".to_owned())
            .spawn(move || {
                run_thread(queue, ready, connection, transaction);
                BLOCKED.exited(&thread_state);
            })
            .map_err(|e| Error::adapter_failed(format!("cannot start the UIA thread: {e}")))?;
        // A thread that does not answer in time, or whose waiting future is
        // dropped, is given up on: counted as blocked until it exits. The
        // queue closes with `jobs`, so it exits once UIA returns.
        let give_up = OnDrop::new({
            let thread = Arc::clone(&thread);
            move || BLOCKED.gave_up(&thread)
        });
        let outcome = tokio::time::timeout(Duration::from_secs(10), started).await;
        match outcome {
            Ok(Ok(Ok(()))) => {
                give_up.disarm();
                Ok(Uia {
                    jobs: Mutex::new(Some(jobs)),
                    abnormal: AtomicBool::new(false),
                    thread,
                })
            }
            Ok(Ok(Err(error))) => {
                give_up.disarm();
                Err(error)
            }
            Ok(Err(_)) => {
                give_up.disarm();
                Err(Error::adapter_failed(
                    "the UIA thread stopped while starting",
                ))
            }
            Err(_) => {
                drop(jobs);
                drop(give_up);
                Err(Error::new(
                    ErrorCode::Timeout,
                    "UI Automation did not start within 10 s; its thread is counted as blocked \
                     until it returns",
                )
                .with_details(json!({"reason": "uia_thread_blocked"})))
            }
        }
    }

    /// Gives up on the thread: the session is abnormal, its queue closed
    /// (so the thread exits once its call returns), and the thread counts
    /// as blocked until then.
    fn give_up(&self) {
        self.abnormal.store(true, Ordering::SeqCst);
        drop(self.jobs.lock().expect("uia jobs lock").take());
        BLOCKED.gave_up(&self.thread);
    }

    pub fn is_abnormal(&self) -> bool {
        self.abnormal.load(Ordering::SeqCst)
    }

    /// Runs `job` on the thread and waits up to `limit` for its result.
    pub async fn run<T: Send + 'static>(
        &self,
        limit: Duration,
        what: &str,
        job: impl FnOnce(&mut World) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        if self.is_abnormal() {
            return Err(blocked_error());
        }
        let (reply, answer) = tokio::sync::oneshot::channel();
        let sent = self
            .jobs
            .lock()
            .expect("uia jobs lock")
            .as_ref()
            .map(|jobs| {
                jobs.send(Box::new(move |world| {
                    let _ = reply.send(job(world));
                }))
            });
        match sent {
            Some(Ok(())) => {}
            _ => return Err(Error::adapter_failed("the UIA thread has stopped")),
        }
        // A caller that stops waiting (its future dropped) leaves the job
        // running or queued: the thread is given up on as on a timeout.
        let give_up = OnDrop::new(|| self.give_up());
        let outcome = tokio::time::timeout(limit, answer).await;
        give_up.disarm();
        match outcome {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(Error::adapter_failed(format!(
                "{what} failed inside the UIA thread"
            ))),
            Err(_) => {
                self.give_up();
                Err(Error::new(
                    ErrorCode::Timeout,
                    format!(
                        "{what} did not finish within {} ms; the UIA thread is still waiting \
                         for the program, so the session is marked abnormal",
                        limit.as_millis()
                    ),
                )
                .with_details(json!({"reason": "uia_thread_blocked"})))
            }
        }
    }

    /// Closes the queue without waiting: the thread tears down after the
    /// job it runs. A thread of an abnormal session is counted as blocked
    /// until it exits (counted once, also when it was given up on before).
    pub fn shutdown(&self) {
        drop(self.jobs.lock().expect("uia jobs lock").take());
        if self.is_abnormal() {
            BLOCKED.gave_up(&self.thread);
        }
    }
}

impl Drop for Uia {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn run_thread(
    queue: mpsc::Receiver<Job>,
    ready: tokio::sync::oneshot::Sender<Result<()>>,
    connection: Duration,
    transaction: Duration,
) {
    // SAFETY: thread-level DPI awareness for this thread only: every
    // window rectangle it reads is in physical pixels, like UIA's.
    unsafe {
        SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    // SAFETY: joins this thread to the MTA once; balanced below.
    let joined = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    if joined.is_err() {
        let _ = ready.send(Err(Error::adapter_failed(format!(
            "CoInitializeEx failed: 0x{:08X}",
            joined.0 as u32
        ))
        .with_details(json!({"reason": "com_init_failed"}))));
        return;
    }
    match World::new(connection, transaction) {
        Ok(mut world) => {
            let _ = ready.send(Ok(()));
            while let Ok(job) = queue.recv() {
                // A panicking job must not take the thread down with it;
                // its caller sees the dropped reply.
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| job(&mut world)));
            }
            world.teardown();
        }
        Err(error) => {
            let _ = ready.send(Err(error));
        }
    }
    // SAFETY: balances the successful CoInitializeEx above (S_OK or
    // S_FALSE); every COM object of this thread is released by now.
    unsafe { CoUninitialize() };
}

/// A VARIANT read from UIA, cleared on drop.
struct Var(VARIANT);

impl Drop for Var {
    fn drop(&mut self) {
        // SAFETY: a VARIANT returned by UIA, cleared once.
        unsafe {
            let _ = VariantClear(&mut self.0);
        }
    }
}

impl Var {
    fn vt(&self) -> u16 {
        // SAFETY: every VARIANT starts with its type tag.
        unsafe { self.0.Anonymous.Anonymous.vt.0 }
    }

    fn bool(&self) -> Option<bool> {
        // SAFETY: the union member matching the type tag.
        (self.vt() == VT_BOOL.0)
            .then(|| unsafe { self.0.Anonymous.Anonymous.Anonymous.boolVal.0 != 0 })
    }

    fn i32(&self) -> Option<i32> {
        // SAFETY: as above.
        (self.vt() == VT_I4.0).then(|| unsafe { self.0.Anonymous.Anonymous.Anonymous.lVal })
    }

    fn f64(&self) -> Option<f64> {
        // SAFETY: as above.
        (self.vt() == VT_R8.0).then(|| unsafe { self.0.Anonymous.Anonymous.Anonymous.dblVal })
    }

    fn string(&self) -> Option<String> {
        // SAFETY: as above; the BSTR stays owned by the VARIANT.
        (self.vt() == VT_BSTR.0).then(|| unsafe {
            self.0
                .Anonymous
                .Anonymous
                .Anonymous
                .bstrVal
                .display()
                .to_string()
        })
    }
}

/// An element of the latest snapshot and the top-level window it was
/// walked under.
pub struct Entry {
    pub element: IUIAutomationElement,
    pub window: u64,
}

/// State owned by the UIA thread.
pub struct World {
    automation: IUIAutomation,
    control_view: IUIAutomationCondition,
    cache: IUIAutomationCacheRequest,
    /// Element `n` is `elements[n - 1]`; `None` for the synthetic root
    /// that holds several windows.
    pub elements: Vec<Option<Entry>>,
    pub generation: u64,
    /// IUIAutomation2 timeouts are in effect (Windows 8 and later).
    pub timeouts: bool,
    /// IUIAutomation2::AutoSetFocus as read back after turning it off
    /// (`None`: not available).
    pub auto_set_focus: Option<bool>,
}

const CACHED: [UIA_PROPERTY_ID; 23] = [
    UIA_ControlTypePropertyId,
    UIA_NamePropertyId,
    UIA_AutomationIdPropertyId,
    UIA_ClassNamePropertyId,
    UIA_IsEnabledPropertyId,
    UIA_HasKeyboardFocusPropertyId,
    UIA_IsOffscreenPropertyId,
    UIA_NativeWindowHandlePropertyId,
    UIA_IsInvokePatternAvailablePropertyId,
    UIA_IsTogglePatternAvailablePropertyId,
    UIA_IsSelectionItemPatternAvailablePropertyId,
    UIA_IsExpandCollapsePatternAvailablePropertyId,
    UIA_IsValuePatternAvailablePropertyId,
    UIA_IsRangeValuePatternAvailablePropertyId,
    UIA_IsScrollItemPatternAvailablePropertyId,
    UIA_IsWindowPatternAvailablePropertyId,
    UIA_ToggleToggleStatePropertyId,
    UIA_ExpandCollapseExpandCollapseStatePropertyId,
    UIA_SelectionItemIsSelectedPropertyId,
    UIA_ValueValuePropertyId,
    UIA_RangeValueValuePropertyId,
    UIA_ValueIsReadOnlyPropertyId,
    UIA_RangeValueIsReadOnlyPropertyId,
];

fn failed(what: &str) -> impl Fn(windows::core::Error) -> Error + '_ {
    move |e| uia_failure(e.code().0, what)
}

impl World {
    fn new(connection: Duration, transaction: Duration) -> Result<World> {
        // SAFETY: plain COM creation on an MTA thread.
        let (automation, timeouts) = match unsafe {
            CoCreateInstance::<_, IUIAutomation>(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)
        } {
            Ok(automation) => (automation, true),
            // SAFETY: as above; Windows 7 has only CUIAutomation.
            Err(_) => (
                unsafe {
                    CoCreateInstance::<_, IUIAutomation>(&CUIAutomation, None, CLSCTX_INPROC_SERVER)
                }
                .map_err(failed("creating CUIAutomation"))?,
                false,
            ),
        };
        let mut timeouts = timeouts;
        let mut auto_set_focus = None;
        if let Ok(automation2) = automation.cast::<IUIAutomation2>() {
            // SAFETY: plain property setters.
            unsafe {
                let ms = |d: Duration| d.as_millis().min(u128::from(u32::MAX)) as u32;
                timeouts &= automation2.SetConnectionTimeout(ms(connection)).is_ok();
                timeouts &= automation2.SetTransactionTimeout(ms(transaction)).is_ok();
                // Do not move the keyboard focus as a side effect of calls.
                // Read back, so a foreground change can be told apart from
                // UIA setting the focus itself.
                let _ = automation2.SetAutoSetFocus(false);
                auto_set_focus = automation2.AutoSetFocus().ok().map(|on| on.as_bool());
            }
        } else {
            timeouts = false;
        }
        // SAFETY: plain COM calls.
        let (control_view, cache) = unsafe {
            let control_view = automation
                .ControlViewCondition()
                .map_err(failed("ControlViewCondition"))?;
            let cache = automation
                .CreateCacheRequest()
                .map_err(failed("CreateCacheRequest"))?;
            for property in CACHED {
                cache.AddProperty(property).map_err(failed("AddProperty"))?;
            }
            (control_view, cache)
        };
        Ok(World {
            automation,
            control_view,
            cache,
            elements: Vec::new(),
            generation: 0,
            timeouts,
            auto_set_focus,
        })
    }

    /// Events first, then every COM object, before CoUninitialize.
    fn teardown(self) {
        // SAFETY: plain COM call; no handler is registered.
        unsafe {
            let _ = self.automation.RemoveAllEventHandlers();
        }
        let World {
            automation,
            control_view,
            cache,
            elements,
            ..
        } = self;
        drop(elements);
        drop(cache);
        drop(control_view);
        drop(automation);
    }

    /// Checks that UIA can reach `hwnd` (fails for a higher integrity level).
    pub fn probe(&self, hwnd: u64) -> Result<String> {
        // SAFETY: plain COM calls.
        unsafe {
            let element = self
                .automation
                .ElementFromHandle(win::hwnd_from(hwnd))
                .map_err(failed("ElementFromHandle"))?;
            element
                .CurrentName()
                .map(|name| name.display().to_string())
                .map_err(failed("reading the window name"))
        }
    }

    fn props(&self, element: &IUIAutomationElement) -> UiaProps {
        let var = |id: UIA_PROPERTY_ID| -> Option<Var> {
            // SAFETY: a cached property of an element built with `cache`.
            unsafe { element.GetCachedPropertyValue(id) }.ok().map(Var)
        };
        let flag = |id| var(id).and_then(|v| v.bool());
        let text = |id| var(id).and_then(|v| v.string()).filter(|s| !s.is_empty());
        let patterns = Patterns {
            invoke: flag(UIA_IsInvokePatternAvailablePropertyId).unwrap_or(false),
            toggle: flag(UIA_IsTogglePatternAvailablePropertyId).unwrap_or(false),
            selection_item: flag(UIA_IsSelectionItemPatternAvailablePropertyId).unwrap_or(false),
            expand_collapse: flag(UIA_IsExpandCollapsePatternAvailablePropertyId).unwrap_or(false),
            value: flag(UIA_IsValuePatternAvailablePropertyId).unwrap_or(false),
            range_value: flag(UIA_IsRangeValuePatternAvailablePropertyId).unwrap_or(false),
            scroll_item: flag(UIA_IsScrollItemPatternAvailablePropertyId).unwrap_or(false),
            window: flag(UIA_IsWindowPatternAvailablePropertyId).unwrap_or(false),
        };
        let toggle = patterns
            .toggle
            .then(|| var(UIA_ToggleToggleStatePropertyId).and_then(|v| v.i32()))
            .flatten()
            .map(|state| match state {
                1 => Toggle::On,
                2 => Toggle::Indeterminate,
                _ => Toggle::Off,
            });
        let expand = patterns
            .expand_collapse
            .then(|| var(UIA_ExpandCollapseExpandCollapseStatePropertyId).and_then(|v| v.i32()))
            .flatten()
            .map(|state| match state {
                0 => Expand::Collapsed,
                1 => Expand::Expanded,
                _ => Expand::Other,
            });
        let value = if patterns.value {
            text(UIA_ValueValuePropertyId)
        } else if patterns.range_value {
            var(UIA_RangeValueValuePropertyId)
                .and_then(|v| v.f64())
                .map(|n| {
                    if n.fract() == 0.0 {
                        format!("{}", n as i64)
                    } else {
                        n.to_string()
                    }
                })
        } else {
            None
        };
        UiaProps {
            control_type: var(UIA_ControlTypePropertyId)
                .and_then(|v| v.i32())
                .unwrap_or(0),
            name: text(UIA_NamePropertyId),
            automation_id: text(UIA_AutomationIdPropertyId),
            class_name: text(UIA_ClassNamePropertyId),
            // VT_I4; 0 for windowless elements.
            own_window: var(UIA_NativeWindowHandlePropertyId)
                .and_then(|v| v.i32())
                .is_some_and(|hwnd| hwnd != 0),
            value,
            enabled: flag(UIA_IsEnabledPropertyId),
            focused: flag(UIA_HasKeyboardFocusPropertyId),
            offscreen: flag(UIA_IsOffscreenPropertyId),
            selected: patterns
                .selection_item
                .then(|| flag(UIA_SelectionItemIsSelectedPropertyId))
                .flatten(),
            toggle,
            expand,
            read_only: patterns.read_only(
                flag(UIA_ValueIsReadOnlyPropertyId),
                flag(UIA_RangeValueIsReadOnlyPropertyId),
            ),
            patterns,
        }
    }

    fn walk_element(
        &mut self,
        element: IUIAutomationElement,
        window: u64,
        depth: u32,
        budget: &mut Budget,
    ) -> RawNode {
        let props = self.props(&element); // cached: no call into the program
        // Out of time: no further call, which could block for up to the
        // transaction timeout; the node is kept without its children.
        let children = if budget.out_of_time() {
            None
        } else {
            // SAFETY: plain COM call with this thread's condition and cache.
            Some(unsafe {
                element.FindAllBuildCache(TreeScope_Children, &self.control_view, &self.cache)
            })
        };
        self.elements.push(Some(Entry { element, window }));
        let mut node = RawNode {
            element: self.elements.len() as u32,
            props,
            children: Vec::new(),
        };
        let Some(Ok(children)) = children else {
            return node; // the element went away during the walk
        };
        // SAFETY: plain COM calls on the returned array.
        let count = unsafe { children.Length() }.unwrap_or(0);
        for index in 0..count {
            if !budget.admit(depth + 1) {
                break;
            }
            // SAFETY: index < Length.
            let Ok(child) = (unsafe { children.GetElement(index) }) else {
                continue;
            };
            node.children
                .push(self.walk_element(child, window, depth + 1, budget));
        }
        node
    }

    /// Walks the windows `windows` (one: that window is the root; several:
    /// under a synthetic application node named `app`).
    pub fn walk(
        &mut self,
        windows: &[u64],
        app: &str,
        generation: u64,
        budget: &mut Budget,
    ) -> Result<RawNode> {
        self.elements.clear();
        self.generation = generation;
        let mut roots = Vec::new();
        for hwnd in windows {
            if !roots.is_empty() && budget.out_of_time() {
                break; // the windows read so far are the snapshot
            }
            // SAFETY: plain COM call.
            let element = unsafe {
                self.automation
                    .ElementFromHandleBuildCache(win::hwnd_from(*hwnd), &self.cache)
            };
            match element {
                Ok(element) => roots.push((element, *hwnd)),
                Err(error) if windows.len() == 1 => {
                    return Err(uia_failure(error.code().0, "reading the window"));
                }
                Err(_) => {} // a window that closed meanwhile
            }
        }
        if let [(element, hwnd)] = roots.as_slice() {
            budget.admit(0);
            return Ok(self.walk_element(element.clone(), *hwnd, 0, budget));
        }
        budget.admit(0);
        self.elements.push(None);
        let mut root = RawNode {
            element: 1,
            props: UiaProps {
                control_type: crate::tree::APPLICATION,
                name: Some(app.to_owned()),
                ..UiaProps::default()
            },
            children: Vec::new(),
        };
        for (element, hwnd) in roots {
            if !budget.admit(1) {
                break;
            }
            root.children
                .push(self.walk_element(element, hwnd, 1, budget));
        }
        Ok(root)
    }

    pub fn entry(&self, generation: u64, n: u32, op: ActionOp) -> Result<&Entry> {
        if generation != self.generation {
            return Err(Error::new(
                ErrorCode::StaleRef,
                format!("e{n} is from generation {generation}; take a new snapshot"),
            )
            .with_details(json!({"reason": "old_generation"})));
        }
        match self.elements.get((n as usize).wrapping_sub(1)) {
            Some(Some(entry)) => Ok(entry),
            Some(None) => Err(pattern_missing(op, "any", n)),
            None => Err(Error::new(
                ErrorCode::StaleRef,
                format!("e{n} is not in the latest snapshot"),
            )
            .with_details(json!({"reason": "not_in_snapshot"}))),
        }
    }

    /// The element's screen rectangle.
    pub fn rect(&self, generation: u64, n: u32) -> Result<RECT> {
        let entry = self.entry(generation, n, ActionOp::ScrollIntoView)?;
        // SAFETY: plain COM call.
        unsafe { entry.element.CurrentBoundingRectangle() }
            .map_err(failed("reading the element's rectangle"))
    }

    /// The element's own window handle (0 for windowless elements).
    pub fn native_window(&self, generation: u64, n: u32, op: ActionOp) -> Result<u64> {
        let entry = self.entry(generation, n, op)?;
        // SAFETY: plain COM call.
        let hwnd = unsafe { entry.element.CurrentNativeWindowHandle() }
            .map_err(failed("reading the element's window handle"))?;
        if hwnd.0.is_null() {
            return Err(Error::adapter_failed(format!(
                "{} on e{n}: the element has no window of its own to post keyboard messages to \
                 (windowless frameworks such as WPF, UWP and browsers draw their controls \
                 inside one window)",
                op.as_str()
            ))
            .with_details(
                json!({"reason": "not_supported_by_element", "pattern": "window_handle"}),
            ));
        }
        Ok(win::hwnd_value(hwnd))
    }

    /// The point a click on the element should land on.
    pub fn click_point(&self, generation: u64, n: u32) -> Result<(i32, i32)> {
        let entry = self.entry(generation, n, ActionOp::Click)?;
        let mut point = POINT::default();
        // SAFETY: plain COM call with an out pointer.
        if let Ok(found) = unsafe { entry.element.GetClickablePoint(&mut point) }
            && found.as_bool()
        {
            return Ok((point.x, point.y));
        }
        let rect = self.rect(generation, n)?;
        if rect.right <= rect.left || rect.bottom <= rect.top {
            return Err(uia_failure(
                policy::hresult::UIA_E_NOCLICKABLEPOINT,
                "click",
            ));
        }
        Ok(((rect.left + rect.right) / 2, (rect.top + rect.bottom) / 2))
    }

    fn pattern<T: Interface>(
        element: &IUIAutomationElement,
        pattern: UIA_PATTERN_ID,
        available: UIA_PROPERTY_ID,
        op: ActionOp,
        name: &str,
        n: u32,
    ) -> Result<T> {
        let what = format!("{} on e{n}", op.as_str());
        // SAFETY: plain COM calls. A failed read (the element is gone, the
        // program does not answer) is reported as such, not as a missing
        // pattern.
        let supported = unsafe { element.GetCurrentPropertyValue(available) }
            .map(Var)
            .map_err(|e| uia_failure(e.code().0, &what))?
            .bool()
            .unwrap_or(false);
        if !supported {
            return Err(pattern_missing(op, name, n));
        }
        // SAFETY: as above.
        unsafe { element.GetCurrentPatternAs::<T>(pattern) }
            .map_err(|e| uia_failure(e.code().0, &what))
    }

    /// Runs a semantic action. Returns its detail.
    /// `allow_foreground`: the focus policy permits switching the
    /// foreground (actions that activate a window are refused otherwise).
    pub fn act(
        &self,
        generation: u64,
        n: u32,
        op: ActionOp,
        value: Option<&str>,
        allow_foreground: bool,
    ) -> Result<Value> {
        let element = &self.entry(generation, n, op)?.element;
        let what = format!("{} on e{n}", op.as_str());
        let fail = |e: windows::core::Error| uia_failure(e.code().0, &what);
        // SAFETY: plain COM calls on this thread's objects.
        unsafe {
            match op {
                ActionOp::Press => {
                    let invoke = Self::pattern::<IUIAutomationInvokePattern>(
                        element,
                        UIA_InvokePatternId,
                        UIA_IsInvokePatternAvailablePropertyId,
                        op,
                        "Invoke",
                        n,
                    )?;
                    // A classic Win32 button activates its window when
                    // clicked: refused under the strict policy before
                    // anything is sent.
                    let hwnd = element.CurrentNativeWindowHandle().map_err(fail)?;
                    let own_window = !hwnd.0.is_null();
                    let class = own_window.then(|| win::class_name(win::hwnd_value(hwnd)));
                    if policy::activates_window(op, own_window, class.as_deref())
                        && !allow_foreground
                    {
                        return Err(policy::activation_refused(
                            op,
                            n,
                            class.as_deref().unwrap_or_default(),
                            win::hwnd_value(hwnd),
                        ));
                    }
                    invoke.Invoke().map_err(fail)?;
                    Ok(json!({"pattern": "Invoke", "class_name": class}))
                }
                ActionOp::Toggle => {
                    let toggle = Self::pattern::<IUIAutomationTogglePattern>(
                        element,
                        UIA_TogglePatternId,
                        UIA_IsTogglePatternAvailablePropertyId,
                        op,
                        "Toggle",
                        n,
                    )?;
                    toggle.Toggle().map_err(fail)?;
                    let state = toggle.CurrentToggleState().map(|s| s.0).ok();
                    Ok(json!({"pattern": "Toggle", "toggle_state": state}))
                }
                ActionOp::Select => {
                    // Like macOS and web: the item named --value below the
                    // element (a list, a combo box, a tab control) is picked.
                    let value = value.ok_or_else(|| Error::invalid_args("select needs --value"))?;
                    let found = element
                        .FindAllBuildCache(TreeScope_Descendants, &self.control_view, &self.cache)
                        .map_err(fail)?;
                    let count = found
                        .Length()
                        .unwrap_or(0)
                        .min(policy::MAX_SELECT_CANDIDATES);
                    let mut items = Vec::new();
                    let mut candidates = Vec::new();
                    for index in 0..count {
                        let Ok(item) = found.GetElement(index) else {
                            continue;
                        };
                        let props = self.props(&item);
                        candidates.push((
                            props.name.unwrap_or_default(),
                            props.patterns.selection_item,
                        ));
                        items.push(item);
                    }
                    match policy::pick_option(&candidates, value) {
                        Ok(index) => {
                            Self::pattern::<IUIAutomationSelectionItemPattern>(
                                &items[index],
                                UIA_SelectionItemPatternId,
                                UIA_IsSelectionItemPatternAvailablePropertyId,
                                op,
                                "SelectionItem",
                                n,
                            )?
                            .Select()
                            .map_err(fail)?;
                            Ok(json!({"pattern": "SelectionItem", "selected": value}))
                        }
                        Err(options) => {
                            let expandable = element
                                .GetCurrentPropertyValue(
                                    UIA_IsExpandCollapsePatternAvailablePropertyId,
                                )
                                .ok()
                                .and_then(|v| Var(v).bool())
                                .unwrap_or(false);
                            // ExpandCollapseState_Collapsed is 0.
                            let collapsed = expandable
                                && element
                                    .GetCurrentPropertyValue(
                                        UIA_ExpandCollapseExpandCollapseStatePropertyId,
                                    )
                                    .ok()
                                    .and_then(|v| Var(v).i32())
                                    == Some(0);
                            Err(policy::no_such_option(n, value, options, collapsed))
                        }
                    }
                }
                ActionOp::ShowMenu => {
                    let expand = Self::pattern::<IUIAutomationExpandCollapsePattern>(
                        element,
                        UIA_ExpandCollapsePatternId,
                        UIA_IsExpandCollapsePatternAvailablePropertyId,
                        op,
                        "ExpandCollapse",
                        n,
                    )?;
                    expand.Expand().map_err(fail)?;
                    Ok(json!({"pattern": "ExpandCollapse", "method": "Expand"}))
                }
                ActionOp::ScrollIntoView => {
                    Self::pattern::<IUIAutomationScrollItemPattern>(
                        element,
                        UIA_ScrollItemPatternId,
                        UIA_IsScrollItemPatternAvailablePropertyId,
                        op,
                        "ScrollItem",
                        n,
                    )?
                    .ScrollIntoView()
                    .map_err(fail)?;
                    Ok(json!({"pattern": "ScrollItem"}))
                }
                ActionOp::Focus => {
                    element.SetFocus().map_err(fail)?;
                    Ok(json!({"method": "SetFocus"}))
                }
                ActionOp::SetValue => {
                    let value =
                        value.ok_or_else(|| Error::invalid_args("set-value needs --value"))?;
                    match Self::pattern::<IUIAutomationValuePattern>(
                        element,
                        UIA_ValuePatternId,
                        UIA_IsValuePatternAvailablePropertyId,
                        op,
                        "Value",
                        n,
                    ) {
                        Ok(pattern) => {
                            pattern.SetValue(&BSTR::from(value)).map_err(fail)?;
                            Ok(json!({"pattern": "Value"}))
                        }
                        // Only a missing Value pattern tries RangeValue; any
                        // other failure is the answer.
                        Err(missing) if policy::is_pattern_missing(&missing) => {
                            let range = match Self::pattern::<IUIAutomationRangeValuePattern>(
                                element,
                                UIA_RangeValuePatternId,
                                UIA_IsRangeValuePatternAvailablePropertyId,
                                op,
                                "RangeValue",
                                n,
                            ) {
                                Ok(range) => range,
                                Err(error) if policy::is_pattern_missing(&error) => {
                                    return Err(missing);
                                }
                                Err(error) => return Err(error),
                            };
                            let number = value
                                .trim()
                                .parse::<f64>()
                                .ok()
                                .filter(|number| number.is_finite())
                                .ok_or_else(|| {
                                    Error::invalid_args(format!(
                                        "e{n} takes a number (RangeValue); {value:?} is not one"
                                    ))
                                })?;
                            range.SetValue(number).map_err(fail)?;
                            Ok(json!({"pattern": "RangeValue", "value": number}))
                        }
                        Err(error) => Err(error),
                    }
                }
                ActionOp::Increment | ActionOp::Decrement => {
                    let range = Self::pattern::<IUIAutomationRangeValuePattern>(
                        element,
                        UIA_RangeValuePatternId,
                        UIA_IsRangeValuePatternAvailablePropertyId,
                        op,
                        "RangeValue",
                        n,
                    )?;
                    let current = range.CurrentValue().map_err(fail)?;
                    let target = policy::range_step(
                        current,
                        range.CurrentSmallChange().ok(),
                        range.CurrentMinimum().ok(),
                        range.CurrentMaximum().ok(),
                        op == ActionOp::Increment,
                        n,
                    )?;
                    range.SetValue(target).map_err(fail)?;
                    Ok(json!({"pattern": "RangeValue", "from": current, "to": target}))
                }
                other => Err(Error::adapter_failed(format!(
                    "internal: {} is not a semantic action of this adapter",
                    other.as_str()
                ))),
            }
        }
    }
}
