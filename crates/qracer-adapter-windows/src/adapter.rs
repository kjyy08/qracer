//! The Windows adapter: one session per adapter instance, one UIA thread
//! per session (see `uia.rs`).

use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use qracer_core::adapter::{
    ActOutcome, ActRequest, ActTarget, ActionOp, Adapter, AdapterInfo, Bounds, CleanupOutcome,
    CleanupRequest, FocusPolicy, InputClass, OwnedProcess, PrepareOutcome, PrepareRequest, Shot,
    ShotRequest, Snapshot, SnapshotRequest, Support, TargetIdentity, WindowRequest,
};
use qracer_core::protocol::ADAPTER_PROTOCOL_VERSION;
use qracer_core::{Error, ErrorCode, Result};
use serde_json::{Value, json};

use crate::config::{ProcessSelector, Target, WindowSelector, WindowsAdapterConfig};
use crate::guard::Provisional;
use crate::identity::{self, ProcessStamp};
use crate::policy;
use crate::tree::{Budget, convert};
use crate::uia::Uia;
use crate::{capture, keys, png, win};

/// Time Windows gets to switch the foreground before a click is checked
/// and sent. Waited on the async side, never on the UIA thread.
const CLICK_SETTLE: Duration = Duration::from_millis(200);

const WINDOW_TOLERANCE: f64 = 1.0;

/// How long the foreground is watched after an action returned, and how
/// often. UIA Invoke is asynchronous: a classic Win32 button handles the
/// click after the call returned, so a window it activates comes forward
/// later. A switch after this long is not seen.
const ACTION_SETTLE: Duration = Duration::from_millis(300);
const ACTION_SETTLE_STEP: Duration = Duration::from_millis(20);

/// Ends a program this adapter launched for a prepare that did not
/// complete: nothing else knows about it yet (owned.json is written only
/// for a prepared session).
fn end_launched(launched: &win::Launched) {
    win::terminate(&launched.process);
}

/// The foreground after an action: what was in front when the call
/// returned, or the target if it came forward within [`ACTION_SETTLE`]
/// (with the milliseconds after which it was seen).
async fn settle_foreground(
    target: u32,
    before: Option<u32>,
    on_return: Option<u32>,
) -> (Option<u32>, Option<u64>) {
    if !policy::settle_needed(target, before, on_return) {
        return (on_return, None);
    }
    let started = std::time::Instant::now();
    while started.elapsed() < ACTION_SETTLE {
        tokio::time::sleep(ACTION_SETTLE_STEP).await;
        let now = win::foreground_pid();
        if now == Some(target) {
            return (now, Some(started.elapsed().as_millis() as u64));
        }
    }
    (on_return, None)
}

pub struct WindowsAdapter {
    name: String,
    config: WindowsAdapterConfig,
    live: tokio::sync::Mutex<Option<Live>>,
    /// Set by cleanup: new requests are refused from then on.
    closing: AtomicBool,
    notes: Mutex<Vec<Value>>,
}

struct Live {
    uia: Uia,
    stamp: ProcessStamp,
    image: Option<String>,
    /// The process handle when qracer started it.
    launched: Option<win::Handle>,
    /// The selected top-level window, if the target named one.
    window: Option<u64>,
}

fn not_prepared() -> Error {
    Error::new(
        ErrorCode::SessionNotFound,
        "the windows adapter has no target (it was cleaned up or never prepared)",
    )
}

/// Writes `bytes` to a new file at `path` (refuses to overwrite).
fn write_new(path: &std::path::Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|e| Error::adapter_failed(format!("cannot create {}: {e}", path.display())))?;
    file.write_all(bytes)
        .map_err(|e| Error::adapter_failed(format!("cannot write {}: {e}", path.display())))
}

fn target_error(message: String, reason: &str) -> Error {
    Error::adapter_failed(message).with_details(json!({"reason": reason}))
}

impl WindowsAdapter {
    pub fn new(name: &str, config: Value) -> Result<Self> {
        Ok(WindowsAdapter {
            name: name.to_owned(),
            config: WindowsAdapterConfig::from_value(config)?,
            live: tokio::sync::Mutex::new(None),
            closing: AtomicBool::new(false),
            notes: Mutex::new(Vec::new()),
        })
    }

    fn note(&self, note: Value) {
        self.notes.lock().expect("notes lock").push(note);
    }

    fn refuse_if_closing(&self) -> Result<()> {
        if self.closing.load(Ordering::SeqCst) {
            return Err(not_prepared());
        }
        Ok(())
    }

    /// `stale_ref` when the session's process exited or its pid was reused.
    fn check_process(stamp: ProcessStamp) -> Result<()> {
        identity::check(stamp, win::current_created(stamp.pid))
    }

    /// The windows a snapshot looks at: the selected one, or every visible
    /// top-level window of the process.
    fn windows(live: &Live) -> Result<Vec<u64>> {
        if let Some(hwnd) = live.window {
            if !win::is_window(hwnd) {
                return Err(Error::new(
                    ErrorCode::StaleRef,
                    format!("the selected window 0x{hwnd:X} was closed"),
                )
                .with_details(json!({"reason": "window_gone"})));
            }
            return Ok(vec![hwnd]);
        }
        let windows: Vec<u64> = win::top_windows(Some(live.stamp.pid))
            .into_iter()
            .map(|w| w.hwnd)
            .collect();
        if windows.is_empty() {
            return Err(target_error(
                format!("pid {} shows no visible window", live.stamp.pid),
                "no_window",
            ));
        }
        Ok(windows)
    }

    /// Finds the process and window of `target`, launching it if asked. A
    /// launched program ends unless attaching to it completes: on an error,
    /// and when this future is dropped (even while the launch runs).
    async fn resolve(
        &self,
        target: &Target,
    ) -> Result<(
        ProcessStamp,
        Option<Provisional<win::Launched>>,
        Option<u64>,
    )> {
        let launch_timeout = self.config.launch_timeout();
        let (stamp, launched) = match &target.process {
            ProcessSelector::Exe(exe) if target.launch => {
                let exe = exe.clone();
                let args = target.args.clone();
                // The result of a task whose waiter was dropped is dropped
                // too, which ends the program.
                let launched = tokio::task::spawn_blocking(move || {
                    let launched = Provisional::new(win::launch(&exe, &args)?, end_launched);
                    win::wait_for_window(launched.get(), launch_timeout)?;
                    Ok::<_, Error>(launched)
                })
                .await
                .map_err(|e| Error::adapter_failed(format!("launch task failed: {e}")))??;
                (launched.get().stamp, Some(launched))
            }
            ProcessSelector::Exe(exe) => {
                let pids = win::pids_with_image(exe);
                let with_windows: Vec<u32> = pids
                    .iter()
                    .copied()
                    .filter(|pid| !win::top_windows(Some(*pid)).is_empty())
                    .collect();
                let pid = match (with_windows.as_slice(), pids.as_slice()) {
                    ([pid], _) => *pid,
                    (_, [pid]) => *pid,
                    (_, []) => {
                        return Err(target_error(
                            format!(
                                "no running process has the image {}; add launch=true to start it",
                                exe.display()
                            ),
                            "target_not_found",
                        ));
                    }
                    _ => {
                        return Err(Error::invalid_args(format!(
                            "several processes run {}: {pids:?}; select one with pid=",
                            exe.display()
                        ))
                        .with_details(json!({"reason": "ambiguous_target", "pids": pids})));
                    }
                };
                (Self::stamp_of(pid)?, None)
            }
            ProcessSelector::Pid(pid) => (Self::stamp_of(*pid)?, None),
            ProcessSelector::OfWindow => {
                let hwnd = Self::find_window(target.window.as_ref(), None)?;
                let pid = win::window_pid(win::hwnd_from(hwnd)).ok_or_else(|| {
                    target_error(format!("window 0x{hwnd:X} has no process"), "window_gone")
                })?;
                (Self::stamp_of(pid)?, None)
            }
        };
        let window = match &target.window {
            Some(selector) => Some(Self::find_window(Some(selector), Some(stamp.pid))?),
            None => None,
        };
        Ok((stamp, launched, window))
    }

    fn stamp_of(pid: u32) -> Result<ProcessStamp> {
        win::stamp(pid).ok_or_else(|| {
            target_error(
                format!("no running process has pid {pid} (or it cannot be opened)"),
                "target_not_found",
            )
        })
    }

    /// A visible top-level window by title or handle (of `pid` if given).
    fn find_window(selector: Option<&WindowSelector>, pid: Option<u32>) -> Result<u64> {
        let candidates = win::top_windows(pid);
        let found = match selector {
            Some(WindowSelector::Handle(hwnd)) => candidates.iter().find(|w| w.hwnd == *hwnd),
            Some(WindowSelector::Title(title)) => candidates.iter().find(|w| &w.title == title),
            None => candidates.first(),
        };
        found.map(|w| w.hwnd).ok_or_else(|| {
            let titles: Vec<&str> = candidates
                .iter()
                .take(20)
                .map(|w| w.title.as_str())
                .collect();
            target_error(
                format!(
                    "no visible top-level window matches {selector:?}{}; visible: {titles:?}",
                    pid.map(|p| format!(" in pid {p}")).unwrap_or_default()
                ),
                "window_not_found",
            )
        })
    }

    async fn prepare_live(&self, req: &PrepareRequest) -> Result<(Live, PrepareOutcome)> {
        let target = Target::parse(&req.target)?;
        let (desktop, name) = win::input_desktop();
        policy::check_desktop(desktop, name.as_deref())?;
        let (stamp, launched, window) = self.resolve(&target).await?;
        self.attach(stamp, launched, window).await
    }

    async fn attach(
        &self,
        stamp: ProcessStamp,
        launched: Option<Provisional<win::Launched>>,
        window: Option<u64>,
    ) -> Result<(Live, PrepareOutcome)> {
        // Any return or drop before the end ends a launched program.
        let ours = win::own_integrity().unwrap_or(policy::integrity::MEDIUM);
        policy::check_integrity(ours, win::integrity(stamp.pid), stamp.pid)?;
        let uia = Uia::start(&self.config).await?;
        let probe = window.or_else(|| win::top_windows(Some(stamp.pid)).first().map(|w| w.hwnd));
        let timeouts = match probe {
            Some(hwnd) => {
                uia.run(
                    self.config.timeout(),
                    "reaching the target through UI Automation",
                    move |world| world.probe(hwnd).map(|_| world.timeouts),
                )
                .await?
            }
            None => {
                return Err(target_error(
                    format!("pid {} shows no visible window", stamp.pid),
                    "no_window",
                ));
            }
        };
        if !timeouts {
            self.note(json!({"uia": "IUIAutomation2 timeouts are not available; a hung program can block this session until the request limit"}));
        }
        let image = win::image_path(stamp.pid);
        let identity = image
            .as_deref()
            .map(|path| {
                PathBuf::from(path)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| path.to_owned())
            })
            .unwrap_or_else(|| format!("pid:{}", stamp.pid));
        let state = json!({
            "pid": stamp.pid,
            "created": stamp.created,
            "image": image,
            "launched": launched.is_some(),
            "window": window.map(|w| format!("0x{w:X}")),
        });
        let owned = if launched.is_some() {
            vec![OwnedProcess {
                pid: stamp.pid,
                group: false,
                temp_dirs: Vec::new(),
            }]
        } else {
            Vec::new()
        };
        Ok((
            Live {
                uia,
                stamp,
                image,
                launched: launched.map(|launched| launched.keep().process),
                window,
            },
            PrepareOutcome {
                target: TargetIdentity {
                    identity,
                    version: None,
                },
                state,
                owned,
                profile: None,
            },
        ))
    }

    async fn take_snapshot(&self, live: &Live, req: &SnapshotRequest) -> Result<Snapshot> {
        Self::check_process(live.stamp)?;
        let windows = Self::windows(live)?;
        let max_nodes = req
            .max_nodes
            .unwrap_or(self.config.max_nodes)
            .min(self.config.max_nodes);
        let max_depth = req
            .depth
            .unwrap_or(self.config.max_depth)
            .min(self.config.max_depth);
        let time = self.config.snapshot_timeout();
        let generation = req.generation;
        let app = live
            .image
            .as_deref()
            .and_then(|p| p.rsplit(['\\', '/']).next())
            .unwrap_or("application")
            .to_owned();
        let (raw, cuts) = live
            .uia
            .run(self.config.snapshot_wait(), "snapshot", move |world| {
                let mut budget = Budget::new(max_nodes, max_depth, time);
                let raw = world.walk(&windows, &app, generation, &mut budget)?;
                let cuts: Vec<&'static str> = budget.cuts().iter().map(|c| c.reason()).collect();
                Ok((raw, cuts))
            })
            .await
            .map_err(|e| self.or_gone(live.stamp, e))?;
        if !cuts.is_empty() {
            self.note(json!({"truncated": cuts}));
        }
        Ok(Snapshot {
            root: convert(&raw),
            truncated: !cuts.is_empty(),
            state: None,
        })
    }

    /// A failure while the process is gone is `stale_ref`.
    fn or_gone(&self, stamp: ProcessStamp, error: Error) -> Error {
        match Self::check_process(stamp) {
            Err(gone) => gone,
            Ok(()) => error,
        }
    }

    async fn act_on(&self, live: &Live, req: &ActRequest) -> Result<ActOutcome> {
        let declared = policy::action_capabilities()
            .get(&req.op)
            .copied()
            .ok_or_else(|| Error::new(ErrorCode::Unsupported, "unsupported action"))?;
        if declared.support == Support::Unsupported {
            return Err(Error::new(
                ErrorCode::Unsupported,
                format!(
                    "{} has no UI Automation equivalent on Windows",
                    req.op.as_str()
                ),
            ));
        }
        // Refused here too, not only by the core, and before anything is
        // touched.
        if declared.needs_foreground && req.focus_policy != FocusPolicy::AllowForeground {
            return Err(Error::new(
                ErrorCode::FocusRequired,
                format!(
                    "the {} action needs the window in the foreground; pass --allow-foreground to permit it",
                    req.op.as_str()
                ),
            )
            .with_details(json!({
                "op": req.op,
                "input_class": declared.input_class,
                "needs_foreground": true,
            })));
        }
        if req.op.takes_value() && req.value.is_none() {
            return Err(Error::invalid_args(format!(
                "{} needs --value",
                req.op.as_str()
            )));
        }
        Self::check_process(live.stamp)?;
        if req.op.takes_point() {
            return self.pointer(live, req).await;
        }
        let pid = live.stamp.pid;
        let (generation, n, op) = (req.generation, req.element()?, req.op);
        let limit = self.config.timeout();
        let value = req.value.clone();
        let allow_foreground = req.focus_policy == FocusPolicy::AllowForeground;
        let (input_class, detail, before, on_return, auto_set_focus) = live
            .uia
            .run(limit, op.as_str(), move |world| {
                let before = win::foreground_pid();
                let (class, detail) = match op {
                    ActionOp::Raise => {
                        let window = world.entry(generation, n, op)?.window;
                        if !win::set_foreground(window) {
                            return Err(Error::adapter_failed(format!(
                                "Windows refused to bring window 0x{window:X} to the front \
                                 (only the foreground process may switch the foreground)"
                            ))
                            .with_details(json!({"reason": "foreground_refused"})));
                        }
                        (InputClass::Semantic, json!({"method": "SetForegroundWindow"}))
                    }
                    ActionOp::TypeText => {
                        let text = value.ok_or_else(|| Error::invalid_args("type-text needs --value"))?;
                        let hwnd = world.native_window(generation, n, op)?;
                        let units = win::post_text(hwnd, &text)?;
                        (
                            InputClass::TargetedInput,
                            json!({"method": "PostMessage(WM_CHAR)", "window": format!("0x{hwnd:X}"), "units": units,
                                   "note": "posted messages reach classic Win32 controls; many WPF, UWP and browser windows ignore them"}),
                        )
                    }
                    ActionOp::Key => {
                        let value = value.ok_or_else(|| Error::invalid_args("key needs --value"))?;
                        let stroke = keys::parse(&value)?;
                        let hwnd = world.native_window(generation, n, op)?;
                        win::post_key(hwnd, &stroke)?;
                        (
                            InputClass::TargetedInput,
                            json!({"method": "PostMessage(WM_KEYDOWN/WM_KEYUP/WM_CHAR)", "window": format!("0x{hwnd:X}"),
                                   "note": "posted messages reach classic Win32 controls; many WPF, UWP and browser windows ignore them"}),
                        )
                    }
                    _ => (
                        InputClass::Semantic,
                        world.act(generation, n, op, value.as_deref(), allow_foreground)?,
                    ),
                };
                Ok((class, detail, before, win::foreground_pid(), world.auto_set_focus))
            })
            .await
            .map_err(|e| self.or_gone(live.stamp, e))?;
        let (after, settled_ms) = settle_foreground(pid, before, on_return).await;
        let mut detail = detail;
        if before != after {
            // Which processes, when the change was seen, and whether Windows
            // lets anyone take the foreground (no input for longer than
            // ForegroundLockTimeout).
            detail["foreground"] = json!({
                "step": op.as_str(),
                "before": win::describe_pid(before),
                "after": win::describe_pid(after),
                "on_return": win::describe_pid(on_return),
                "seen_after_return_ms": settled_ms,
                "target": win::describe_pid(Some(pid)),
                "input_idle_ms": win::input_idle_ms(),
                "foreground_lock_timeout_ms": win::foreground_lock_timeout_ms(),
                "uia_auto_set_focus": auto_set_focus,
            });
        }
        Ok(ActOutcome {
            input_class,
            foreground_switched: policy::foreground_switched(pid, before, after),
            focus_change_observed: policy::focus_change(before, after),
            detail,
            state: None,
            verification: None,
        })
    }

    fn session_window(live: &Live) -> Result<u64> {
        Ok(match live.window {
            Some(hwnd) => hwnd,
            None => *Self::windows(live)?
                .first()
                .expect("windows() is never empty"),
        })
    }

    async fn pointer(&self, live: &Live, req: &ActRequest) -> Result<ActOutcome> {
        let pid = live.stamp.pid;
        let limit = self.config.timeout();
        let session_window = Self::session_window(live)?;
        let (generation, target, op) = (req.generation, req.target, req.op);
        let (to, scroll) = (req.to, req.scroll);
        let (steps, window, at, before, before_window, cursor, idle) = live
            .uia
            .run(limit, op.as_str(), move |world| {
                let frame_of = |hwnd: u64| {
                    win::frame_rect(hwnd)
                        .map(|r| (r.left, r.top, r.right, r.bottom))
                        .ok_or_else(|| {
                            Error::adapter_failed("cannot read the window's position")
                                .with_details(json!({"reason": "window_rect"}))
                        })
                };
                let shot_frame = frame_of(session_window)?;
                let (window, at) = match target {
                    ActTarget::Element { element } => (
                        world.entry(generation, element, op)?.window,
                        world.click_point(generation, element)?,
                    ),
                    ActTarget::Point { point } => {
                        let current = policy::frame_bounds(shot_frame);
                        if current.moved_from(&point.window, WINDOW_TOLERANCE) {
                            return Err(Error::new(
                                ErrorCode::StaleRef,
                                "the window moved or changed size since the screenshot; take a new screenshot",
                            )
                            .with_details(json!({
                                "reason": "window_moved",
                                "window": current,
                                "shot_window": point.window,
                            })));
                        }
                        let at = qracer_core::adapter::WindowPoint {
                            x: point.x,
                            y: point.y,
                        };
                        (session_window, policy::to_screen(shot_frame, at)?)
                    }
                };
                let frame = frame_of(window)?;
                let to = to.map(|p| policy::to_screen(shot_frame, p)).transpose()?;
                let inside = [Some(at), to]
                    .into_iter()
                    .flatten()
                    .all(|point| policy::inside(frame, point));
                policy::click_target_visible(win::is_minimized(window), inside)?;
                let idle = win::input_idle_ms();
                policy::user_active(idle)?;
                let wheel = policy::wheel_amounts(scroll, f64::from(frame.3 - frame.1));
                let steps = policy::pointer_steps(op, at, to, wheel)?;
                let before = win::foreground_pid();
                let before_window = win::foreground_window();
                let cursor = win::cursor_pos();
                win::set_foreground(window);
                Ok((steps, window, at, before, before_window, cursor, idle))
            })
            .await
            .map_err(|e| self.or_gone(live.stamp, e))?;
        tokio::time::sleep(CLICK_SETTLE).await;
        let expected = steps.len() as u32;
        let (checked, sent, after, guard) = live
            .uia
            .run(limit, op.as_str(), move |_| {
                let foreground = win::foreground_window().map(win::root_of);
                let roots: Vec<Option<u64>> = policy::landing_points(&steps)
                    .into_iter()
                    .map(|(x, y)| win::root_at(x, y))
                    .collect();
                let checked =
                    policy::ready_to_send(window, foreground, &roots, win::input_idle_ms());
                let sent = match checked {
                    Ok(()) => win::send_mouse(&steps),
                    Err(_) => 0,
                };
                let after = win::foreground_pid();
                if let Some(cursor) = cursor.filter(|_| sent > 0) {
                    win::set_cursor_pos(cursor);
                }
                if let Some(previous) = before_window.filter(|w| *w != window) {
                    win::set_foreground(previous);
                }
                let guard = policy::pointer_guard(
                    cursor,
                    win::cursor_pos(),
                    before_window,
                    win::foreground_window(),
                    idle,
                );
                Ok((checked, sent, after, guard))
            })
            .await
            .map_err(|e| self.or_gone(live.stamp, e))?;
        if let Err(mut refused) = checked {
            refused.details["guard"] = guard;
            return Err(refused);
        }
        if sent != expected {
            return Err(Error::adapter_failed(format!(
                "SendInput accepted {sent} of {expected} mouse events (blocked by a higher \
                 integrity window or the secure desktop)"
            ))
            .with_details(
                json!({"reason": "input_blocked", "clicked": sent > 1, "guard": guard}),
            ));
        }
        Ok(ActOutcome {
            input_class: InputClass::GlobalInput,
            foreground_switched: policy::foreground_switched(pid, before, after),
            focus_change_observed: policy::focus_change(before, after),
            detail: json!({
                "method": "SendInput",
                "x": at.0,
                "y": at.1,
                "events": sent,
                "window": format!("0x{window:X}"),
                "guard": guard,
            }),
            state: None,
            verification: None,
        })
    }

    async fn shoot(&self, live: &Live, req: &ShotRequest) -> Result<Shot> {
        Self::check_process(live.stamp)?;
        let window = Self::session_window(live)?;
        let element = req.element;
        let dest = req.dest.clone();
        let (notes, frame, region) = live
            .uia
            .run(self.config.timeout(), "screenshot", move |world| {
                let (hwnd, rect) = match element {
                    Some(n) => {
                        let entry_window =
                            world.entry(world.generation, n, ActionOp::Raise)?.window;
                        (entry_window, Some(world.rect(world.generation, n)?))
                    }
                    None => (window, None),
                };
                let (capture, notes) = capture::shot(hwnd, rect)?;
                let bytes = png::encode_bgra(capture.width, capture.height, &capture.bgra, true);
                write_new(&dest, &bytes)?;
                let frame = win::frame_rect(hwnd).map(|r| (r.left, r.top, r.right, r.bottom));
                let region = match (rect, frame) {
                    (Some(r), Some((left, top, _, _))) => Some(Bounds {
                        x: f64::from(r.left - left),
                        y: f64::from(r.top - top),
                        w: f64::from(r.right - r.left),
                        h: f64::from(r.bottom - r.top),
                    }),
                    _ => None,
                };
                Ok((notes, frame, region))
            })
            .await
            .map_err(|e| self.or_gone(live.stamp, e))?;
        self.note(json!({"screenshot": notes}));
        Ok(Shot {
            capture: None,
            path: req.dest.clone(),
            scale: frame.map(|_| 1.0),
            window: frame.map(policy::frame_bounds),
            window_id: None,
            region,
            annotated: None,
        })
    }

    async fn frame(&self, live: &Live) -> Result<Option<Bounds>> {
        Self::check_process(live.stamp)?;
        let window = Self::session_window(live)?;
        live.uia
            .run(self.config.timeout(), "reading the window", move |_| {
                Ok(win::frame_rect(window)
                    .map(|r| policy::frame_bounds((r.left, r.top, r.right, r.bottom))))
            })
            .await
            .map_err(|e| self.or_gone(live.stamp, e))
    }

    /// Releases the session: stops the UIA thread, then closes what qracer
    /// launched (WM_CLOSE, then TerminateProcess after the quit timeout).
    async fn close(&self, live: Option<Live>, waited: bool) -> Vec<String> {
        let mut released = Vec::new();
        if waited {
            released.push("waited for a request in flight".to_owned());
        }
        let Some(live) = live else {
            return released;
        };
        let abnormal = live.uia.is_abnormal();
        live.uia.shutdown();
        released.push(if abnormal {
            "UIA thread left to finish a blocked call (session was abnormal)".to_owned()
        } else {
            "UIA thread stopped".to_owned()
        });
        let pid = live.stamp.pid;
        match live.launched {
            None => released.push(format!("pid {pid} attached, left running")),
            Some(process) => {
                let stamp = live.stamp;
                let quit = self.config.quit_timeout();
                let outcome = tokio::task::spawn_blocking(move || {
                    if identity::check(stamp, win::created(&process)).is_err() {
                        return "already exited".to_owned();
                    }
                    let asked = win::close_windows(stamp.pid);
                    if asked > 0 && win::wait_exit(&process, quit) {
                        return "closed".to_owned();
                    }
                    if win::terminate(&process) && win::wait_exit(&process, Duration::from_secs(5))
                    {
                        "terminated after the quit timeout".to_owned()
                    } else {
                        "could not be terminated".to_owned()
                    }
                })
                .await
                .unwrap_or_else(|e| format!("close task failed: {e}"));
                released.push(format!("pid {pid} launched by qracer: {outcome}"));
            }
        }
        released
    }
}

#[async_trait]
impl Adapter for WindowsAdapter {
    fn describe(&self) -> AdapterInfo {
        AdapterInfo {
            prepare_options: Default::default(),
            name: self.name.clone(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            protocol: ADAPTER_PROTOCOL_VERSION,
            capabilities: policy::capabilities(),
        }
    }

    async fn prepare(&self, req: PrepareRequest) -> Result<PrepareOutcome> {
        self.refuse_if_closing()?;
        let mut slot = self.live.lock().await;
        if slot.is_some() {
            return Err(Error::adapter_failed(
                "this windows adapter session is already prepared",
            ));
        }
        let (live, outcome) = self.prepare_live(&req).await?;
        *slot = Some(live);
        Ok(outcome)
    }

    async fn snapshot(&self, req: SnapshotRequest) -> Result<Snapshot> {
        self.refuse_if_closing()?;
        let slot = self.live.lock().await;
        self.refuse_if_closing()?;
        let live = slot.as_ref().ok_or_else(not_prepared)?;
        self.take_snapshot(live, &req).await
    }

    async fn act(&self, req: ActRequest) -> Result<ActOutcome> {
        self.refuse_if_closing()?;
        let slot = self.live.lock().await;
        self.refuse_if_closing()?;
        let live = slot.as_ref().ok_or_else(not_prepared)?;
        self.act_on(live, &req).await
    }

    async fn screenshot(&self, req: ShotRequest) -> Result<Shot> {
        self.refuse_if_closing()?;
        let slot = self.live.lock().await;
        self.refuse_if_closing()?;
        let live = slot.as_ref().ok_or_else(not_prepared)?;
        self.shoot(live, &req).await
    }

    async fn window(&self, _req: WindowRequest) -> Result<Option<Bounds>> {
        self.refuse_if_closing()?;
        let slot = self.live.lock().await;
        self.refuse_if_closing()?;
        let live = slot.as_ref().ok_or_else(not_prepared)?;
        self.frame(live).await
    }

    async fn cleanup(&self, _req: CleanupRequest) -> Result<CleanupOutcome> {
        self.closing.store(true, Ordering::SeqCst);
        let (live, waited) = match self.live.try_lock() {
            Ok(mut slot) => (slot.take(), false),
            Err(_) => (self.live.lock().await.take(), true),
        };
        Ok(CleanupOutcome {
            released: self.close(live, waited).await,
            restored: Vec::new(),
        })
    }

    fn take_diagnostics(&self) -> Option<Value> {
        let notes = std::mem::take(&mut *self.notes.lock().expect("notes lock"));
        (!notes.is_empty()).then(|| json!({"notes": notes}))
    }
}
