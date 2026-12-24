//! The macOS adapter: one instance per session.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use objc2_application_services::AXUIElement;
use objc2_core_foundation::{CFBoolean, CFRetained, CFString, CFType, CGPoint, CGRect, CGSize};
use qracer_core::adapter::{
    ActOutcome, ActRequest, ActTarget, ActionOp, Adapter, AdapterInfo, Bounds, CleanupOutcome,
    CleanupRequest, FingerprintRequest, InputClass, InputMode, OwnedProcess, PrepareOutcome,
    PrepareRequest, ResumeRequest, Scope, ScrollBy, Shot, ShotRequest, Snapshot, SnapshotRequest,
    Support, TargetIdentity, TargetProfile, Verification, WindowPoint, WindowRequest,
};
use qracer_core::protocol::ADAPTER_PROTOCOL_VERSION;
use qracer_core::{Error, ErrorCode, Result};
use serde_json::{Value, json};

use crate::apps::{self, App};
use crate::ax::{self, Elements, World};
use crate::capture::{self, WindowSpec};
use crate::config::{MacosAdapterConfig, Target, WindowSelector};
use crate::identity::{self, ProcessStamp};
use crate::input::{self, Button};
use crate::overlay::{self, Mark};
use crate::policy::{self, Permission};
use crate::semantics_geometry::{AxStep, SemanticsGeometry};
use crate::toolkit::{self, Toolkit};
use crate::tree::{self, Budget, Cut, RawNode};
use crate::{guard, intervention, keys, visibility};

/// Session keys for the AX thread's element tables.
static NEXT_KEY: AtomicU64 = AtomicU64::new(1);

const KEY_PACE: Duration = Duration::from_millis(40);
const TYPED_VALUE_WAIT: Duration = Duration::from_millis(1_000);
const WINDOW_LIST_WAIT: Duration = Duration::from_millis(600);

const LADDER_POLL: Duration = Duration::from_millis(100);
const LADDER_LIMIT: Duration = Duration::from_secs(3);
const GENERIC_LADDER: &[&str] = &["AXManualAccessibility"];
const PRINT_NODES: u32 = 2_000;
const PRINT_DEPTH: u32 = 40;
const PRINT_TIME: Duration = Duration::from_millis(300);
const PROBE_NODES: u32 = 300;
const PROBE_DEPTH: u32 = 16;
const PROBE_TIME: Duration = Duration::from_millis(400);
const KEYING_SETTLE: Duration = Duration::from_millis(120);

#[path = "adapter/batch.rs"]
mod batch;
#[cfg(test)]
#[path = "adapter/batch_tests.rs"]
mod batch_tests;
#[path = "adapter/drawing_watch.rs"]
mod drawing_watch;
#[cfg(test)]
#[path = "adapter/entry_tests.rs"]
mod entry_tests;
#[path = "occlusion.rs"]
mod occlusion;
#[cfg(test)]
#[path = "adapter/occlusion_tests.rs"]
mod occlusion_tests;
#[path = "snapshot.rs"]
mod snapshot;
#[path = "adapter/text.rs"]
mod text;
#[cfg(test)]
#[path = "adapter/text_tests.rs"]
mod text_tests;
#[path = "window_guard.rs"]
mod window_guard;

pub struct MacosAdapter {
    name: String,
    config: MacosAdapterConfig,
    key: u64,
    live: tokio::sync::Mutex<Option<Live>>,
    /// Set by cleanup: new requests are refused from then on.
    closing: std::sync::Arc<AtomicBool>,
    notes: Mutex<Vec<Value>>,
}

struct Live {
    app: App,
    target: Target,
    /// `CGWindowID` pinned when `target.window` is first resolved, preventing
    /// silent misidentification if sibling windows open or reorder.
    bound_window_id: Option<u32>,
    toolkit: Toolkit,
    laddered: bool,
    ladder_opened: bool,
    occlusion_checked: bool,
    cursor_positioned: bool,
    recovery_tried: bool,
    healthy_nodes: tree::NodeHistory,
    attributes: Vec<(String, Option<bool>)>,
    activation: crate::activation::ActivationTracker,
    cursor: Option<overlay::Overlay>,
    last_pointer: Option<(f64, f64)>,
    capture: std::sync::Arc<Mutex<capture::CaptureSession>>,
    frames: tokio::sync::Mutex<crate::frames::FrameSource>,
    /// Drops the session's cached AX reads; code that rebinds or loses the
    /// target window calls `invalidate()` on it.
    changes: ax::watch::ChangeFeed,
}

impl Live {
    /// Whether walks may reuse cached AX reads: only for AppKit apps, whose
    /// notifications are complete enough, and never for a covered window.
    fn reuses_reads(&self, stale: bool) -> bool {
        self.toolkit == Toolkit::AppKit && !stale
    }
}

/// How long after an action no cached read is reused: the core looks for
/// its effect within about this long, and the effect may arrive before its
/// notification.
const ACT_SETTLE: Duration = Duration::from_millis(1_500);

/// Invalidates a session's cached reads when an action ends, however it
/// ends.
struct InvalidateAfter(ax::watch::ChangeFeed);

impl Drop for InvalidateAfter {
    fn drop(&mut self) {
        self.0.invalidate_for(ACT_SETTLE);
    }
}

use crate::policy::without_field_values;

/// A failed step on the AX thread: an AXError code (mapped on the async
/// side, after checking the process) or a finished error.
#[derive(Debug)]
enum Failure {
    Ax(i32, String),
    Other(Error),
}

impl From<Error> for Failure {
    fn from(error: Error) -> Self {
        Failure::Other(error)
    }
}

type Step<T> = std::result::Result<T, Failure>;

fn ax_step(what: &str) -> impl FnOnce(i32) -> Failure + '_ {
    move |code| Failure::Ax(code, what.to_owned())
}

fn bounds(rect: CGRect) -> Bounds {
    Bounds {
        x: rect.origin.x,
        y: rect.origin.y,
        w: rect.size.width,
        h: rect.size.height,
    }
}

fn tree_problem(
    live: &mut Live,
    root: &tree::RawNode,
    scope: Scope,
    complete: bool,
) -> Option<&'static str> {
    if tree::window_content_is_empty(root) {
        return Some("empty_window");
    }
    if !live.toolkit.tree_can_collapse() {
        return None;
    }
    if let Some(reason) = tree::collapse(root) {
        return Some(reason);
    }
    let count = tree::node_count(root);
    if complete {
        if live.healthy_nodes.dropped(scope, count).is_some() {
            if live.recovery_tried {
                live.healthy_nodes.reset(scope, count);
                live.healthy_nodes.observe(root);
            }
            return Some("node_count_dropped");
        }
        live.healthy_nodes.record(scope, count);
        live.healthy_nodes.observe(root);
    }
    None
}

/// Whether the tree below `root` shows usable content; `None` when it
/// cannot be read.
fn tree_is_open(root: &CFRetained<AXUIElement>, collapsible: bool) -> Option<bool> {
    let mut budget = Budget::new(PROBE_NODES, PROBE_DEPTH, PROBE_TIME);
    let walk = ax::walk(root, &mut budget, Scope::Content).ok()?;
    Some(
        !(tree::window_content_is_empty(&walk.root)
            || collapsible && tree::collapse(&walk.root).is_some()),
    )
}

fn check_toggleable(element: &AXUIElement, role: Option<&str>, what: &str) -> Step<()> {
    let subrole = ax::text_attribute(element, "AXSubrole").ok().flatten();
    if matches!(role, Some("AXCheckBox" | "AXRadioButton"))
        || matches!(subrole.as_deref(), Some("AXSwitch" | "AXToggle"))
    {
        return Ok(());
    }
    Err(Failure::Other(
        Error::adapter_failed(format!(
            "{what}: the element is not a checkbox, radio button or switch"
        ))
        .with_details(json!({"reason": "not_toggleable", "role": role})),
    ))
}

fn checked_value(element: &AXUIElement) -> Option<i64> {
    ax::attribute(element, "AXValue")
        .ok()
        .flatten()
        .and_then(|v| {
            v.downcast_ref::<objc2_core_foundation::CFNumber>()
                .and_then(|n| n.as_i64())
        })
}

/// The drawn pointer's move for an action.
#[derive(Debug, Clone, Copy)]
struct Travel {
    target: overlay::Target,
    from: Option<(f64, f64)>,
    at: (f64, f64),
    started: Instant,
    duration: Duration,
}

fn refused(reason: &str, message: String) -> Failure {
    Failure::Other(Error::adapter_failed(message).with_details(json!({"reason": reason})))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FinishPreparePlan {
    toolkit_changed: bool,
    bind_window: bool,
    run_ladder: bool,
    needs_occlusion: bool,
    metadata_updated: bool,
}

impl FinishPreparePlan {
    fn should_refresh(self) -> bool {
        self.toolkit_changed
            || self.bind_window
            || self.run_ladder
            || self.needs_occlusion
            || self.metadata_updated
    }
}

fn finish_prepare_plan(
    previous: Toolkit,
    detected: Toolkit,
    laddered: bool,
    ladder_opened: bool,
    occlusion_checked: bool,
    needs_bind: bool,
    metadata_updated: bool,
) -> FinishPreparePlan {
    let toolkit_changed = detected != previous;
    let run_ladder =
        !detected.ladder().is_empty() && (!laddered || !ladder_opened || toolkit_changed);
    FinishPreparePlan {
        toolkit_changed,
        bind_window: needs_bind,
        run_ladder,
        needs_occlusion: !occlusion_checked,
        metadata_updated,
    }
}

fn ladder_succeeded(result: &Value) -> bool {
    result["content_opened"] == true
        && result["attributes"].as_array().is_some_and(|attrs| {
            attrs
                .iter()
                .all(|a| a["now"] == true || a["set_error"].is_null())
        })
}

impl MacosAdapter {
    pub fn new(name: &str, config: Value) -> Result<Self> {
        Ok(MacosAdapter {
            name: name.to_owned(),
            config: MacosAdapterConfig::from_value(config)?,
            key: NEXT_KEY.fetch_add(1, Ordering::Relaxed),
            live: tokio::sync::Mutex::new(None),
            closing: std::sync::Arc::new(AtomicBool::new(false)),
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

    /// `stale_ref` when the session's process quit or its pid was reused.
    fn check_process(stamp: ProcessStamp) -> Result<()> {
        identity::check(stamp, identity::started_us(stamp.pid)).map_err(|gone| gone.error(stamp))
    }

    fn resolve(&self, stamp: ProcessStamp, failure: Failure) -> Error {
        match failure {
            Failure::Other(error) => error,
            Failure::Ax(code, what) => match Self::check_process(stamp) {
                Err(gone) => gone,
                Ok(()) => policy::ax_failure(code, &what, &apps::executable()),
            },
        }
    }

    fn require_accessibility() -> Result<()> {
        if apps::accessibility_trusted() {
            Ok(())
        } else {
            Err(Permission::Accessibility.denied(&apps::executable()))
        }
    }

    async fn bind_window_id(&self, pid: i32, selector: Option<&WindowSelector>) -> Option<u32> {
        let selector = selector?.clone();
        ax::run(
            self.config.timeout(),
            "binding the target window",
            move |_| {
                let app = ax::application(pid);
                find_window(&app, &selector)
                    .ok()
                    .and_then(|win| ax::window_id(&win))
            },
        )
        .await
        .ok()
        .flatten()
    }

    async fn position_cursor(&self, live: &mut Live) {
        let Some(cursor) = live.cursor.as_mut() else {
            return;
        };
        let (key, pid, selector, bound_window_id) = (
            self.key,
            live.app.stamp.pid,
            live.target.window.clone(),
            live.bound_window_id,
        );
        if let Ok(Some((target, point))) = ax::run(
            self.config.timeout(),
            "placing the virtual pointer",
            move |world| {
                pointer_position(
                    world,
                    PointerQuery {
                        key,
                        generation: 0,
                        pid,
                        selector: selector.as_ref(),
                        bound_window_id,
                        target: None,
                        aim: None,
                        semantics: None,
                    },
                )
            },
        )
        .await
        {
            cursor.move_to(target, point);
            live.cursor_positioned = true;
        }
    }

    async fn setup_ax_reads(&self, live: &Live) -> Value {
        if live.reuses_reads(false) {
            let (key, pid) = (self.key, live.app.stamp.pid);
            ax::run(
                self.config.timeout(),
                "watching accessibility changes",
                move |world| world.watch(key, pid),
            )
            .await
            .unwrap_or_else(|error| json!({"reuse": false, "error": error.message}))
        } else {
            let key = self.key;
            let _ = ax::run(
                self.config.timeout(),
                "clearing accessibility observer",
                move |world| world.unwatch(key),
            )
            .await;
            json!({"reuse": false, "reason": "toolkit", "toolkit": live.toolkit.as_str()})
        }
    }

    fn build_prepare_outcome(
        &self,
        live: &Live,
        detected: &toolkit::Detected,
        watch: Option<&str>,
        reads: Value,
        ladder_result: Option<Value>,
    ) -> PrepareOutcome {
        let identity = live
            .app
            .bundle_id
            .clone()
            .unwrap_or_else(|| format!("pid:{}", live.app.stamp.pid));
        let state = json!({
            "pid": live.app.stamp.pid,
            "started_us": live.app.stamp.started_us,
            "bundle_id": live.app.bundle_id,
            "name": live.app.name,
            "launched": live.app.launched,
            "bound_window_id": live.bound_window_id,
            "macos": apps::os_version(),
            "toolkit": detected.toolkit.as_str(),
        });
        let owned = if live.app.launched {
            vec![OwnedProcess {
                pid: live.app.stamp.pid as u32,
                group: false,
                temp_dirs: Vec::new(),
            }]
        } else {
            Vec::new()
        };
        let mut traits = detected.toolkit.traits();
        traits["modifier_encoding"] = input::modifier_encoding(detected.toolkit);
        traits["input_watch"] = json!(watch);
        traits["user_intervention"] = json!({"pauses_on": watch, "resume": "snapshot_then_resume"});
        traits["ax_reads"] = reads;
        traits["observation"] = json!({"default":"accessibility", "pixels":"probe_on_explicit_request", "system_capture":"explicit_only"});
        if let Some(result) = ladder_result {
            traits["accessibility_ladder_result"] = result;
        }
        let profile = TargetProfile {
            toolkit: detected.toolkit.as_str().to_owned(),
            evidence: detected.evidence.clone(),
            capabilities: Some(policy::capabilities(
                true,
                apps::screen_capture_allowed(),
                &apps::executable(),
                self.config.input,
            )),
            traits,
        };
        PrepareOutcome {
            target: TargetIdentity {
                identity,
                version: live.app.version.clone(),
            },
            state,
            owned,
            profile: Some(profile),
        }
    }

    async fn wait_until_ready(&self, app: &App, target: &Target) -> Result<()> {
        let pid = app.stamp.pid;
        let timeout = self.config.ax_timeout();
        ax::run(
            timeout + Duration::from_secs(1),
            "setting the AX timeout",
            move |world| world.set_timeout(timeout),
        )
        .await?;
        if !app.launched {
            return Ok(());
        }
        // A launched app answers AX only after it finished launching; wait
        // for its windows (briefly, since some apps have none).
        let wait_windows = if target.window.is_some() {
            self.config.launch_timeout()
        } else {
            self.config.launch_timeout().min(Duration::from_secs(5))
        };
        let deadline = Instant::now() + self.config.launch_timeout();
        let windows_deadline = Instant::now() + wait_windows;
        loop {
            let windows = ax::run(self.config.timeout(), "waiting for the app", move |_| {
                let element = ax::application(pid);
                match ax::text_attribute(&element, "AXRole") {
                    Ok(Some(_)) => {
                        Some(ax::elements_attribute(&element, "AXWindows").map_or(0, |w| w.len()))
                    }
                    _ => None,
                }
            })
            .await?;
            let now = Instant::now();
            match windows {
                Some(n) if n > 0 || now >= windows_deadline => return Ok(()),
                None if now >= deadline => {
                    Self::check_process(app.stamp)?;
                    return Err(Error::new(
                        ErrorCode::Timeout,
                        format!(
                            "the launched app (pid {pid}) did not answer accessibility requests within {} ms",
                            self.config.launch_timeout_ms
                        ),
                    )
                    .with_details(json!({"reason": "app_not_responding", "pid": pid})));
                }
                _ => {}
            }
            Self::check_process(app.stamp)?;
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Judges the input people gave since the session last looked and
    /// pauses it if some reached the app. Reads the frontmost app only when
    /// a key event does not say where it went.
    async fn watch_person(&self, frontmost: Option<i32>) -> Option<Value> {
        let frontmost = match frontmost {
            Some(pid) => Some(pid),
            None if guard::keys_need_frontmost(self.key) => apps::frontmost_pid().await,
            None => None,
        };
        guard::poll_session(self.key, frontmost)
    }

    /// A failed action whose error read the field back may hold what a
    /// person typed meanwhile. If a person used the app, a sent action
    /// fails as their intervention and no read-back value is kept.
    async fn unless_person(&self, mut error: Error) -> Error {
        if error.details["reason"]
            .as_str()
            .is_some_and(|reason| reason.starts_with("user_intervention"))
        {
            return error;
        }
        self.watch_person(None).await;
        let paused = intervention::with(self.key, |t| t.paused().map(|p| p.evidence.clone()));
        let Some(evidence) = paused.flatten() else {
            return error;
        };
        let mut failure = without_field_values(std::mem::take(&mut error.details));
        if failure["action_dispatched"] == false {
            error.details = failure;
            return error;
        }
        failure["message"] = json!(error.message);
        let mut overlapped = intervention::after_action_error(&evidence);
        overlapped.details["failure"] = failure;
        overlapped
    }

    async fn frontmost_for_deactivation(&self, live: &Live) -> Option<i32> {
        let _ = live;
        #[cfg(test)]
        if live.activation.is_fake() {
            return Some(std::process::id() as i32);
        }
        if let Some(pid) = guard::frontmost_now() {
            return Some(pid);
        }
        tokio::time::timeout(self.config.timeout(), apps::frontmost_pid())
            .await
            .ok()
            .flatten()
    }

    /// Immediately deactivates a held steady synthetic activation (e.g. after
    /// user intervention) without queueing behind the AX thread, unless the
    /// target app is now frontmost.
    async fn release_steady_activation(&self, live: &Live) {
        if live.activation.steady().is_none() {
            return;
        }
        let frontmost = self.frontmost_for_deactivation(live).await;
        live.activation.release_steady(frontmost);
    }

    async fn reading(&self, target_pid: i32, target_window: Option<u32>) -> policy::Reading {
        let key_focus = ax::run(
            self.config.timeout(),
            "reading the keyboard focus",
            |world| world.frontmost_pid(),
        )
        .await
        .ok()
        .flatten();
        if let Ok(Some(reading)) = tokio::task::spawn_blocking(move || {
            guard::try_read_for_target_in_process(key_focus, target_pid, target_window)
        })
        .await
        {
            return reading;
        }
        let frontmost = apps::frontmost_pid_lsappinfo().await;
        tokio::task::spawn_blocking(move || {
            guard::read_for_target(frontmost, key_focus, target_pid, target_window)
        })
        .await
        .unwrap_or_default()
    }

    async fn ladder(
        &self,
        live: &mut Live,
        names: &'static [&'static str],
        toggle: bool,
        limit: Duration,
    ) -> Result<Value> {
        let stamp = live.app.stamp;
        let selector = live.target.window.clone();
        let bound_window_id = live.bound_window_id;
        let collapsible = live.toolkit.tree_can_collapse();
        let (set, switched_off, emptied) = ax::run(
            self.config.timeout() + LADDER_POLL,
            "switching on the app's accessibility",
            move |_| {
                let app = ax::application(stamp.pid);
                let scope = match selector.as_ref() {
                    Some(selector) => find_window_bound(&app, selector, bound_window_id)?,
                    None => app.clone(),
                };
                window_guard::checked(&scope, "switching accessibility attributes", || {
                    let originals: Vec<Option<bool>> = names
                        .iter()
                        .map(|name| ax::bool_attribute(&app, name).ok().flatten())
                        .collect();
                    // Flutter answers these writes with an error although it
                    // applies them, so only reading back tells.
                    let switched_off = toggle.then(|| {
                        for name in names {
                            let _ = ax::set_attribute(&app, name, CFBoolean::new(false));
                        }
                        std::thread::sleep(LADDER_POLL);
                        names
                            .iter()
                            .all(|name| ax::bool_attribute(&app, name) == Ok(Some(false)))
                    });
                    let emptied = tree_is_open(&scope, collapsible).map(|open| !open);
                    let set = names
                        .iter()
                        .zip(originals)
                        .map(|(name, original)| {
                            let error = ax::set_attribute(&app, name, CFBoolean::new(true)).err();
                            let now = ax::bool_attribute(&app, name).ok().flatten();
                            ((*name).to_owned(), original, error, now)
                        })
                        .collect::<Vec<_>>();
                    Ok((set, switched_off, emptied))
                })
            },
        )
        .await?
        .map_err(|failure| self.resolve(stamp, failure))?;
        for (name, original, _, _) in &set {
            if !live.attributes.iter().any(|(n, _)| n == name) {
                live.attributes.push((name.clone(), *original));
            }
        }
        live.laddered = true;
        let started = Instant::now();
        let mut polls = 0;
        let opened = loop {
            polls += 1;
            let window = live.target.window.clone();
            let bound_window_id = live.bound_window_id;
            let healthy = ax::run(
                self.config.timeout(),
                "waiting for the accessibility tree",
                move |_| -> Step<Option<bool>> {
                    let app = ax::application(stamp.pid);
                    let root = match &window {
                        Some(selector) => {
                            match find_window_bound(&app, selector, bound_window_id) {
                                Ok(root) => root,
                                Err(_) => return Ok(None),
                            }
                        }
                        None => app,
                    };
                    window_guard::checked(&root, "probing accessibility content", || Ok(()))?;
                    Ok(tree_is_open(&root, collapsible))
                },
            )
            .await?
            .map_err(|failure| self.resolve(stamp, failure))?;
            if healthy == Some(true) {
                break true;
            }
            if started.elapsed() >= limit {
                break false;
            }
            tokio::time::sleep(LADDER_POLL).await;
        };
        Ok(json!({
            "attributes": set
                .iter()
                .map(|(name, original, error, now)| {
                    json!({"name": name, "original": original, "set_error": error, "now": now})
                })
                .collect::<Vec<_>>(),
            "toggled": toggle,
            "switched_off": switched_off,
            "emptied": emptied,
            "content_opened": opened,
            "waited_ms": started.elapsed().as_millis() as u64,
            "polls": polls,
        }))
    }

    fn refresh_pointer(&self, live: &mut Live) {
        if live.cursor.as_mut().is_some_and(|cursor| !cursor.refresh()) {
            self.note(json!({"cursor_overlay_failed": "the overlay process stopped"}));
            live.cursor = None;
        }
    }

    /// Sends the drawn pointer toward the action's point and returns its
    /// travel; nothing is drawn for `key`. `human` aims at what a person
    /// would click for the action (the item of `select`, the arrow of
    /// `increment`). `moves`: the action is sent as pointer or keyboard
    /// input, which goes where the accessibility frame says.
    async fn point_for_action(
        &self,
        live: &mut Live,
        req: &ActRequest,
        human: bool,
        moves: bool,
    ) -> Option<Travel> {
        live.cursor.as_ref()?;
        if req.op == ActionOp::Key {
            self.refresh_pointer(live);
            return None;
        }
        let (key, generation, target, pid) =
            (self.key, req.generation, req.target, live.app.stamp.pid);
        let selector = live.target.window.clone();
        let bound_window_id = live.bound_window_id;
        let aim = human.then(|| (req.op, req.value.clone()));
        let semantics = match follows_app_geometry(req.op, req.target, moves) {
            true => self.app_semantics_geometry(live).await,
            false => None,
        };
        let position = ax::run(
            self.config.timeout(),
            "locating the virtual pointer",
            move |world| {
                pointer_position(
                    world,
                    PointerQuery {
                        key,
                        generation,
                        pid,
                        selector: selector.as_ref(),
                        bound_window_id,
                        target: Some(target),
                        aim: aim.as_ref().map(|(op, value)| (*op, value.as_deref())),
                        semantics: semantics.as_ref(),
                    },
                )
            },
        )
        .await
        .ok()
        .flatten();
        let Some((target, at)) = position else {
            self.refresh_pointer(live);
            return None;
        };
        let cursor = live.cursor.as_mut().unwrap();
        let from = cursor
            .position()
            .filter(|(previous, _)| *previous == target)
            .map(|(_, point)| point);
        let started = Instant::now();
        let Some(duration) = cursor.move_to_bounded(target, at, self.config.cursor_travel_ms)
        else {
            self.note(json!({"cursor_overlay_failed": "the overlay process stopped"}));
            live.cursor = None;
            return None;
        };
        live.last_pointer = Some(req.to.map_or(at, |to| (to.x, to.y)));
        Some(Travel {
            target,
            from,
            at,
            started,
            duration,
        })
    }

    /// The old order for input that does not follow the drawn pointer: wait
    /// for the pointer to arrive, then mark the click.
    async fn mark_after_travel(
        &self,
        live: &mut Live,
        req: &ActRequest,
        travel: Option<Travel>,
        duration: Duration,
    ) {
        let (Some(travel), Some(cursor)) = (travel, live.cursor.as_mut()) else {
            return;
        };
        if !travel.duration.is_zero() {
            tokio::time::sleep(travel.duration + overlay::FRAME).await;
        }
        let (target, at) = (travel.target, travel.at);
        if req.op != ActionOp::Scroll && req.op.takes_point() {
            cursor.show(Mark::Click(target, at.0, at.1));
        }
        if req.op == ActionOp::Drag {
            let end = req.to.map_or(at, |to| (to.x, to.y));
            cursor.show(Mark::DragFor(target, end.0, end.1, duration));
        }
    }

    /// What an action needs, checked before anything is sent.
    fn entry_plan(&self, req: &ActRequest) -> Result<EntryPlan> {
        let table = policy::capabilities(true, true, &apps::executable(), self.config.input);
        let declared = table
            .actions
            .get(&req.op)
            .copied()
            .ok_or_else(|| Error::new(ErrorCode::Unsupported, "unsupported action"))?;
        if declared.support == Support::Unsupported {
            return Err(table.unsupported(
                req.op.as_str(),
                format!("the {} action is not supported", req.op.as_str()),
            ));
        }
        let value = req.value.as_deref();
        if req.op.takes_value() && value.is_none() {
            return Err(Error::invalid_args(format!(
                "the {} action needs --value",
                req.op.as_str()
            )));
        }
        if req.op == ActionOp::Drag && req.to.is_none() {
            return Err(Error::invalid_args("the drag action needs --to"));
        }
        let pointer = req.op.takes_point();
        let options = if pointer {
            crate::pointer_plan::PointerOptions::parse(value)
                .map_err(|error| input::dispatch_failure(error, false))?
        } else {
            crate::pointer_plan::PointerOptions::default()
        };
        if !pointer {
            req.element()?;
        }
        let chord = match req.op {
            ActionOp::Key => Some(
                keys::parse(value.unwrap_or_default())
                    .map_err(|error| input::dispatch_failure(error, false))?,
            ),
            _ => None,
        };
        if req.op == ActionOp::ReplaceText && req.input == InputMode::Human && !req.fallback {
            return Err(Error::adapter_failed(
                "replace-text selects through accessibility, and --no-fallback forbids that",
            )
            .with_details(
                json!({"reason": "human_path_unavailable", "cause": "selection_is_semantic"}),
            )
            .before_dispatch());
        }
        Ok(EntryPlan {
            declared,
            options,
            chord,
        })
    }

    async fn act_on(&self, live: &mut Live, req: &ActRequest) -> Result<ActOutcome> {
        let stamp = live.app.stamp;
        let plan = self.entry_plan(req)?;
        Self::check_process(stamp)?;
        let occ_started = Instant::now();
        let mut occlusion = self.read_occlusion(live).await?;
        let occlusion_ms = occ_started.elapsed().as_millis() as u64;
        let target_window = live
            .bound_window_id
            .or_else(|| live.activation.last_window().map(|w| w.number as u32));
        let guard_before_started = Instant::now();
        let before = self.reading(stamp.pid, target_window).await;
        let guard_before_ms = guard_before_started.elapsed().as_millis() as u64;
        if self.watch_person(before.frontmost).await.is_some() {
            live.changes.invalidate();
            self.release_steady_activation(live).await;
        }
        if let Some(refused) = intervention::with(self.key, |t| t.refuse_act()) {
            refused?;
        }
        self.wake_covered(live, &occlusion);
        let _invalidate = InvalidateAfter(live.changes);
        let op = req.op;
        let was_steady_flutter =
            live.toolkit == Toolkit::Flutter && live.activation.steady().is_some();
        let deliver_started = Instant::now();
        let baseline = WindowOrderBaseline {
            reading: before.clone(),
            started: deliver_started,
        };
        let (mut detail, path, fallback_reason) = self
            .deliver_entry(
                live,
                req,
                plan,
                occlusion.covered_flutter(),
                req.observe_effect,
                Some(baseline),
            )
            .await?;
        let deliver_ms = deliver_started.elapsed().as_millis() as u64;
        let input_class = input_class_of(path, &detail);
        let already_steady_flutter = policy::is_already_steady_flutter(
            live.toolkit,
            was_steady_flutter,
            live.activation.steady().is_some(),
        );
        let settle = policy::effective_focus_settle(
            self.config.focus_settle_ms,
            input_class,
            already_steady_flutter,
        );
        let settle_started = Instant::now();
        tokio::join!(
            tokio::time::sleep(settle),
            self.prove_drawing(live, &mut occlusion)
        );
        self.note_occlusion(&occlusion);
        let stale = occlusion.stale();
        let focus_settle_ms = settle_started.elapsed().as_millis() as u64;
        let target_window_after = live
            .bound_window_id
            .or_else(|| live.activation.last_window().map(|w| w.number as u32))
            .or(target_window);
        let guard_after_started = Instant::now();
        let after = self.reading(stamp.pid, target_window_after).await;
        let guard_after_ms = guard_after_started.elapsed().as_millis() as u64;
        // Before the focus guard: a person who clicked the app moved the
        // focus, not qracer.
        if self.watch_person(after.frontmost).await.is_some() {
            self.release_steady_activation(live).await;
        }
        let paused = intervention::with(self.key, |t| t.paused().map(|p| p.evidence.clone()));
        if let Some(evidence) = paused.flatten() {
            let mut error = intervention::after_action_error(&evidence);
            error.details["detail"] = without_field_values(detail);
            return Err(error);
        }
        let disturbance =
            policy::disturbance(stamp.pid, &before, &after, guard::coverage()).for_op(op);
        if let Some(samples) = detail
            .get_mut("window_order_samples")
            .and_then(Value::as_array_mut)
        {
            samples.push(json!(policy::WindowOrderSample::from_reading(
                "after_settle",
                None,
                deliver_started.elapsed().as_millis() as u64,
                stamp.pid,
                &before,
                &after,
            )));
        }
        detail["guard"] = disturbance.evidence.clone();
        detail["adapter_timing_ms"] = json!({
            "occlusion_check": occlusion_ms,
            "guard_before": guard_before_ms,
            "deliver": deliver_ms,
            "focus_settle": focus_settle_ms,
            "guard_after": guard_after_ms,
        });
        if let Err(error) = disturbance.check_after_dispatch(op, detail.clone()) {
            self.note(json!({"focus_guard": disturbance.evidence, "op": op}));
            return Err(error);
        }
        if stale {
            detail["stale"] = json!(true);
        }
        if let Some(frame) = &occlusion.drawn_frame {
            detail["drawn_frame"] = frame.clone();
        }
        let mut verification = match detail.get("value_after").and_then(Value::as_str) {
            Some(after) if !stale && detail["verified"] == true => Verification {
                value_after: Some(after.to_owned()),
                ..Verification::verified("value_read_back")
            },
            _ if !stale && detail["read_back"] == "matched" => {
                Verification::verified("value_read_back")
            }
            _ => Verification::unknown(),
        };
        if !stale && detail["effect_observation_basis"] == "accessibility_window_changed" {
            verification.effect = Some(qracer_core::adapter::Effect::Changed);
            verification.effect_basis = vec!["fingerprint:window".to_owned()];
        }
        verification.global_input_events = disturbance.global_events;
        verification.focus_changed = match (before.frontmost, after.frontmost) {
            (Some(b), Some(a)) => Some(b != a),
            _ => None,
        };
        Ok(ActOutcome {
            input_class,
            foreground_switched: disturbance.front_switched,
            focus_change_observed: verification.focus_changed,
            detail,
            state: None,
            verification: Some(verification),
            input_path: Some(path),
            fallback_reason,
        })
    }

    /// Sends one action that [`Self::entry_plan`] accepted and returns its
    /// detail, the input path it took and why, if it fell back. Without
    /// `observe_effect` a pointer action does not wait to see the window
    /// change unless the app needs that wait to take the input.
    async fn deliver_entry(
        &self,
        live: &mut Live,
        req: &ActRequest,
        plan: EntryPlan,
        covered_flutter: bool,
        observe_effect: bool,
        window_order_baseline: Option<WindowOrderBaseline>,
    ) -> Result<(Value, InputMode, Option<String>)> {
        let stamp = live.app.stamp;
        let EntryPlan {
            declared,
            options,
            chord,
        } = plan;
        let value = req.value.clone();
        let pointer = req.op.takes_point();
        let human_element = !pointer
            && req.input == InputMode::Human
            && (declared.human.is_some() || req.op == ActionOp::TypeText);
        let moves = human_element
            || pointer && (req.input == InputMode::Human || req.op == ActionOp::Hover);
        let travel = self.point_for_action(live, req, human_element, moves).await;
        let (key, generation, op) = (self.key, req.generation, req.op);
        let selector = live.target.window.clone();
        let bound_window_id = live.bound_window_id;
        let toolkit = live.toolkit;
        let tracker = live.activation.clone();
        let synthetic_active = tracker.steady();
        let (detail, _activation, path, fallback_reason) = if moves {
            let (pressed, released) = tokio::sync::oneshot::channel();
            let approach = Approach {
                from: travel.and_then(|t| t.from),
                started: travel.map_or_else(Instant::now, |t| t.started),
                duration: travel.map_or(Duration::ZERO, |t| t.duration),
                pressed: Some(pressed),
            };
            let (target, to, scroll, fallback) = (req.target, req.to, req.scroll, req.fallback);
            let job_tracker = tracker.clone();
            let job = ax::run(self.config.timeout(), "the pointer action", move |world| {
                let _gate = input::DeliveryGate::open(key, stamp.pid);
                if human_element {
                    let element = match target {
                        ActTarget::Element { element } => element,
                        ActTarget::Point { .. } => {
                            return Err(Failure::Other(Error::invalid_args(
                                "the action needs an element ref",
                            )));
                        }
                    };
                    human_sync(
                        world,
                        HumanJob {
                            key,
                            generation,
                            pid: stamp.pid,
                            element,
                            op,
                            value,
                            selector,
                            toolkit,
                            covered_flutter,
                            synthetic_active,
                            tracker: Some(job_tracker),
                            approach: Some(approach),
                            fallback,
                            observe_effect,
                            window_order_baseline,
                        },
                    )
                } else {
                    pointer_sync(
                        world,
                        PointerJob {
                            key,
                            generation,
                            pid: stamp.pid,
                            selector,
                            bound_window_id,
                            target,
                            op,
                            to,
                            scroll,
                            options,
                            toolkit,
                            covered_flutter,
                            synthetic_active,
                            tracker: Some(job_tracker),
                            approach: Some(approach),
                            observe_effect,
                        },
                    )
                    .map(|(detail, activation)| HumanDone {
                        detail,
                        activation,
                        path: InputMode::Human,
                        fallback_reason: None,
                    })
                }
            });
            let cursor = &mut live.cursor;
            let marks = async {
                if released.await.is_err() {
                    return;
                }
                let (Some(travel), Some(cursor)) = (travel, cursor.as_mut()) else {
                    return;
                };
                let (target, at) = (travel.target, travel.at);
                cursor.show(Mark::Click(target, at.0, at.1));
                if op == ActionOp::Drag {
                    tokio::time::sleep(input::DRAG_HOLD).await;
                    let end = to.map_or(at, |to| (to.x, to.y));
                    cursor.show(Mark::DragFor(target, end.0, end.1, options.duration));
                }
            };
            let (done, ()) = tokio::join!(job, marks);
            let done = match done?.map_err(|f| self.resolve(stamp, f)) {
                Ok(done) => done,
                Err(error) => {
                    let error = self.unless_person(error).await;
                    if error.details["reason"]
                        .as_str()
                        .is_some_and(|r| r.starts_with("user_intervention"))
                    {
                        self.release_steady_activation(live).await;
                    }
                    return Err(error);
                }
            };
            (
                done.detail,
                done.activation,
                done.path,
                done.fallback_reason,
            )
        } else if pointer {
            self.mark_after_travel(live, req, travel, options.duration)
                .await;
            let (target, to, scroll) = (req.target, req.to, req.scroll);
            let job_tracker = tracker.clone();
            let pointed = ax::run(self.config.timeout(), "the pointer action", move |world| {
                let _gate = input::DeliveryGate::open(key, stamp.pid);
                pointer_sync(
                    world,
                    PointerJob {
                        key,
                        generation,
                        pid: stamp.pid,
                        selector,
                        bound_window_id,
                        target,
                        op,
                        to,
                        scroll,
                        options,
                        toolkit,
                        covered_flutter,
                        synthetic_active,
                        tracker: Some(job_tracker),
                        approach: None,
                        observe_effect,
                    },
                )
            })
            .await?
            .map_err(|f| self.resolve(stamp, f));
            let (detail, activation) = match pointed {
                Ok(pointed) => pointed,
                Err(error) => {
                    let error = self.unless_person(error).await;
                    if error.details["reason"]
                        .as_str()
                        .is_some_and(|r| r.starts_with("user_intervention"))
                    {
                        self.release_steady_activation(live).await;
                    }
                    return Err(error);
                }
            };
            (detail, activation, InputMode::Human, None)
        } else {
            if let Some(travel) = travel.filter(|t| !t.duration.is_zero()) {
                tokio::time::sleep(travel.duration + overlay::FRAME).await;
            }
            let element = req.element()?;
            let input = req.input;
            let job_tracker = tracker.clone();
            let (result, sent) = ax::run(self.config.timeout(), "the action", move |world| {
                let gate = input::DeliveryGate::open(key, stamp.pid);
                let result = act_sync_with_baseline(
                    world,
                    ElementAction {
                        key,
                        generation,
                        element,
                        op,
                        value: value.as_deref(),
                        chord: chord.as_ref(),
                        pid: stamp.pid,
                        toolkit,
                        input,
                        synthetic_active,
                        tracker: Some(job_tracker),
                        window_order_baseline,
                    },
                );
                (result, gate.sent())
            })
            .await?;
            // A focus, value or event that reached the app before the
            // failure makes it a partial action, not one never sent.
            let result = result
                .map_err(|f| self.resolve(stamp, f))
                .map_err(|error| match sent {
                    0 => error,
                    _ => input::dispatch_failure(error, true),
                });
            let (detail, activation) = match result {
                Ok(done) => done,
                Err(error) => {
                    let error = self.unless_person(error).await;
                    if error.details["reason"]
                        .as_str()
                        .is_some_and(|r| r.starts_with("user_intervention"))
                    {
                        self.release_steady_activation(live).await;
                    }
                    return Err(error);
                }
            };
            // A selection made through accessibility is never reported as
            // mouse and keyboard input, even when the text is typed.
            let path = if declared.input_class == InputClass::Semantic
                || op == ActionOp::ReplaceText
                || detail["ax_attribute"] == "AXSelectedText"
            {
                InputMode::Semantic
            } else {
                InputMode::Human
            };
            let reason = (op == ActionOp::ReplaceText && input == InputMode::Human)
                .then(|| "selection_by_accessibility".to_owned());
            (detail, activation, path, reason)
        };
        if path == InputMode::Semantic
            && let (Some(travel), Some(cursor)) = (travel, live.cursor.as_mut())
        {
            cursor.show(Mark::Semantic(travel.target, travel.at.0, travel.at.1));
        }
        Ok((detail, path, fallback_reason))
    }

    /// The app's own debugging endpoint: configured, or advertised in its
    /// arguments.
    fn capture_address(live: &Live) -> Result<Option<String>> {
        Ok(
            match (
                &live.target.capture_endpoint,
                &live.target.capture_endpoint_file,
            ) {
                (Some(url), _) => Some(url.clone()),
                (None, Some(path)) => crate::observation::read_endpoint_file(path)?,
                (None, None) => {
                    crate::observation::discover_endpoint(&apps::arguments(live.app.stamp.pid))
                }
            },
        )
    }

    async fn shoot(&self, live: &Live, req: &ShotRequest) -> Result<Shot> {
        let stamp = live.app.stamp;
        Self::check_process(stamp)?;
        self.check_occlusion(live).await?;
        let endpoint = Self::capture_address(live)?;
        if req.element.is_some() && endpoint.is_some() {
            return Err(Error::new(
                ErrorCode::Unsupported,
                "app-internal images use renderer coordinates; element cropping is unavailable",
            )
            .with_details(json!({
                "reason": "internal_crop_unavailable",
                "system_capture_attempted": false,
                "hint": "take the shot without --ref for the whole app-internal image, and read \
                         the element's frame from the latest snapshot",
            })));
        }
        if endpoint.is_some() {
            let pid = stamp.pid;
            let count = ax::run(
                self.config.timeout(),
                "binding renderer capture",
                move |_| {
                    ax::elements_attribute(&ax::application(pid), "AXWindows")
                        .map(|windows| windows.len())
                },
            )
            .await?
            .map_err(|code| {
                policy::ax_failure(code, "binding renderer capture", &apps::executable())
            })?;
            if count > 1 && live.target.capture_target.is_none() {
                return Err(Error::new(ErrorCode::Unsupported, "multiple native windows cannot be mapped safely to renderer pixels")
                    .with_details(json!({"reason":"internal_window_mapping_unavailable", "system_capture_attempted":false})));
            }
        }
        let geometry_before = if endpoint.is_some() && live.toolkit == Toolkit::Flutter {
            self.internal_geometry(stamp.pid).await?
        } else {
            None
        };
        if let Some(mut image) = crate::observation::capture(
            stamp.pid,
            endpoint.as_deref(),
            live.target.capture_target.as_deref(),
            self.config.timeout(),
        )
        .await?
        {
            let geometry = if image.viewport && geometry_before.is_some() {
                let after = self.internal_geometry(stamp.pid).await?;
                geometry_before
                    .filter(|before| Some(*before) == after)
                    .and_then(|(window, content, id)| {
                        let pixels = qracer_core::evidence::png_size(&image.png)?;
                        let (scale, region) =
                            crate::pointer_plan::renderer_geometry(window, content, pixels)?;
                        Some((window, scale, region, id))
                    })
            } else {
                None
            };
            if geometry.is_some() {
                image.info.coordinate_space = "window".to_owned();
            }
            write_new(&req.dest, &image.png)?;
            self.note(json!({"capture_route": image.info}));
            return Ok(Shot {
                path: req.dest.clone(),
                capture: Some(image.info),
                scale: geometry.map(|(_, scale, _, _)| scale),
                window: geometry.map(|(window, _, _, _)| window),
                window_id: geometry.map(|(_, _, _, id)| id),
                region: geometry.map(|(_, _, region, _)| region),
                annotated: None,
            });
        }
        let capture_info = crate::observation::require_system_permission(req.allow_system_capture)?;
        if !apps::screen_capture_allowed() {
            return Err(Permission::ScreenRecording.denied(&apps::executable()));
        }
        let key = self.key;
        let element = req.element;
        let window = live.target.window.clone();
        let bound_window_id = live.bound_window_id;
        let fallback_without_ax = req.element.is_none() && live.target.window.is_none();
        let spec = ax::run(
            self.config.timeout(),
            "finding the window",
            move |world| -> Step<_> {
                let app = ax::application(stamp.pid);
                let (window, crop) = match element {
                    Some(element) => {
                        let el = world.latest_element(key, element)?;
                        let crop = ax::frame(&el)
                            .map_err(ax_step("reading the element frame"))?
                            .ok_or_else(|| {
                                Failure::Other(
                                    Error::adapter_failed("the element has no frame to capture")
                                        .with_details(json!({"reason": "no_frame"})),
                                )
                            })?;
                        (window_of(&el, "finding the element's window")?, Some(crop))
                    }
                    None => (
                        target_window_bound(&app, window.as_ref(), bound_window_id)?,
                        None,
                    ),
                };
                occlusion::reject_minimized(&window, "capturing the window")?;
                let frame = window_frame(&window)?;
                let title = ax::text_attribute(&window, "AXTitle")
                    .map_err(ax_step("reading the window title"))?;
                Ok((
                    WindowSpec {
                        pid: stamp.pid,
                        frame,
                        title,
                        window_id: ax::window_id(&window),
                    },
                    crop,
                ))
            },
        )
        .await?
        .map_err(|f| self.resolve(stamp, f));
        let (spec, crop) = match spec {
            Ok(spec) => spec,
            Err(error)
                if fallback_without_ax
                    && matches!(
                        error.details["reason"].as_str(),
                        Some("no_window" | "not_supported_by_element")
                    ) =>
            {
                (capture::single_window_spec(stamp.pid)?, None)
            }
            Err(error) => return Err(error),
        };
        if let Some(number) = spec
            .window_id
            .or_else(|| capture::window_number(stamp.pid, spec.frame))
        {
            let overlays: Vec<_> = capture::child_windows(stamp.pid, number)
                .into_iter()
                .filter(|(_, frame)| {
                    frame.origin.x < spec.frame.origin.x + spec.frame.size.width
                        && frame.origin.y < spec.frame.origin.y + spec.frame.size.height
                        && frame.origin.x + frame.size.width > spec.frame.origin.x
                        && frame.origin.y + frame.size.height > spec.frame.origin.y
                })
                .map(|(number, frame)| json!({"number": number, "frame": bounds(frame)}))
                .collect();
            if !overlays.is_empty() {
                self.note(json!({"window_layers": overlays}));
            }
        }
        let limit = self.config.timeout();
        let executable = apps::executable();
        let window_id = spec.window_id;
        let mark = live.last_pointer.filter(|_| self.config.annotate_shots);
        self.note(json!({"capture_route": capture_info}));
        let capture = live.capture.clone();
        let captured = tokio::task::spawn_blocking(move || {
            capture::capture(
                &spec,
                crop,
                mark,
                limit,
                &executable,
                &mut capture.lock().unwrap(),
            )
        })
        .await
        .map_err(|_| Error::adapter_failed("the system capture thread failed"))?
        .map_err(|mut error| {
            error.details["system_capture_attempted"] = json!(true);
            error.details["system_capture_notice"] = json!(crate::observation::OS_NOTICE);
            error
        })?;
        for note in captured.notes {
            self.note(note);
        }
        self.note(json!({"image": {"width": captured.width, "height": captured.height}}));
        write_new(&req.dest, &captured.png)?;
        let annotated = match &captured.annotated {
            Some(png) => {
                let path = req.annotated_dest();
                write_new(&path, png)?;
                Some(path)
            }
            None => None,
        };
        Ok(Shot {
            capture: Some(capture_info),
            path: req.dest.clone(),
            scale: Some(captured.scale),
            window: Some(bounds(captured.window)),
            window_id,
            region: captured.region.map(bounds),
            annotated,
        })
    }

    async fn internal_geometry(&self, pid: i32) -> Result<Option<(Bounds, Bounds, u32)>> {
        ax::run(
            self.config.timeout(),
            "binding Flutter viewport",
            move |_| {
                let app = ax::application(pid);
                let windows = ax::elements_attribute(&app, "AXWindows")?;
                if windows.len() != 1 {
                    return Ok(None);
                }
                let window = &windows[0];
                let Some(id) = ax::window_id(window) else {
                    return Ok(None);
                };
                let Some(frame) = ax::frame(window)? else {
                    return Ok(None);
                };
                let frame = bounds(frame);
                let mut contents = Vec::new();
                for child in ax::elements_attribute(window, "AXChildren")? {
                    if ax::text_attribute(&child, "AXRole")?.as_deref() != Some("AXGroup") {
                        continue;
                    }
                    if let Some(content) = ax::frame(&child)? {
                        let content = bounds(content);
                        let titlebar = content.y - frame.y;
                        if (content.x - frame.x).abs() <= 0.5
                            && (content.w - frame.w).abs() <= 0.5
                            && (0.0..=128.0).contains(&titlebar)
                            && (content.y + content.h - frame.y - frame.h).abs() <= 0.5
                            && !contents.contains(&content)
                        {
                            contents.push(content);
                        }
                    }
                }
                Ok((contents.len() == 1).then(|| (frame, contents[0], id)))
            },
        )
        .await?
        .map_err(|code| policy::ax_failure(code, "binding Flutter viewport", &apps::executable()))
    }

    async fn restore(&self, live: &Live) -> Vec<Value> {
        let mut restored = Vec::new();
        let stamp = live.app.stamp;
        let limit = self.config.timeout();
        if !apps::alive(stamp) {
            return restored;
        }
        // Synchronously deactivate any pending synthetic activation without
        // queueing behind a blocked AX thread, guaranteeing deactivation
        // completes before cleanup returns even under short timeouts.
        let frontmost = if live.activation.has_pending_restore() {
            self.frontmost_for_deactivation(live).await
        } else {
            None
        };
        if let Some((activations, state, ok)) = live.activation.restore_for_cleanup(frontmost) {
            restored.push(json!({
                "kind": "synthetic_activation",
                "activations": activations,
                "state": state,
                "ok": ok,
            }));
        }
        let attributes = live.attributes.clone();
        let selector = live.target.window.clone();
        let bound_window_id = live.bound_window_id;
        if !attributes.is_empty() {
            let results = ax::run(limit, "restoring accessibility attributes", move |_| {
                let app = ax::application(stamp.pid);
                let scope = match selector.as_ref() {
                    Some(selector) => find_window_bound(&app, selector, bound_window_id)?,
                    None => app.clone(),
                };
                window_guard::checked(&scope, "restoring accessibility attributes", || {
                    Ok(attributes
                        .into_iter()
                        .map(|(name, original)| {
                            let value = original.unwrap_or(false);
                            let set = ax::set_attribute(&app, &name, CFBoolean::new(value)).is_ok();
                            let now = ax::bool_attribute(&app, &name).ok().flatten();
                            (name, original.is_some(), value, set, now)
                        })
                        .collect::<Vec<_>>())
                })
            })
            .await;
            match results {
                Ok(Ok(results)) => {
                    for (name, known, value, set, now) in results {
                        restored.push(json!({
                            "kind": "ax_attribute",
                            "name": name,
                            "value": value,
                            "original_known": known,
                            "ok": now.map_or(set, |now| now == value),
                            "now": now,
                        }));
                    }
                }
                Ok(Err(failure)) => restored.push(json!({
                    "kind": "ax_attribute", "ok": false,
                    "error": self.resolve(stamp, failure),
                })),
                Err(error) => restored.push(json!({
                    "kind": "ax_attribute",
                    "ok": false,
                    "error": error.message,
                })),
            }
        }
        restored
    }

    async fn close(&self, mut live: Option<Live>, waited: bool) -> (Vec<String>, Vec<Value>) {
        intervention::forget(self.key);
        ax::watch::forget_feed(self.key);
        let mut released = Vec::new();
        if waited {
            released.push("waited for the request that was in flight".to_owned());
        }
        let restored = match &live {
            Some(live) => self.restore(live).await,
            None => Vec::new(),
        };
        if let Some(cursor) = live.as_mut().and_then(|l| l.cursor.take()) {
            let pid = cursor.pid();
            let closed = tokio::task::spawn_blocking(move || cursor.close())
                .await
                .unwrap_or(false);
            released.push(format!(
                "cursor overlay (pid {pid}): {}",
                if closed { "closed" } else { "did not exit" }
            ));
        }
        if let Some(live) = &live {
            let capture = live.capture.clone();
            let result = tokio::task::spawn_blocking(move || capture.lock().unwrap().close()).await;
            released.push(match result {
                Ok(Ok(())) => "capture stream stopped and output removed".into(),
                Ok(Err(error)) => format!("capture stream cleanup failed: {}", error.message),
                Err(error) => format!("capture stream cleanup failed: {error}"),
            });
        }
        let key = self.key;
        match ax::run(
            self.config.timeout(),
            "releasing AX elements",
            move |world| {
                world.pending.remove(&key);
                world.caches.remove(&key);
                world.sessions.remove(&key).map_or(0, |t| t.list.len())
            },
        )
        .await
        {
            Ok(0) => {}
            Ok(count) => released.push(format!("{count} cached AX elements")),
            Err(_) => {
                ax::forget(key);
                released.push("AX elements: release queued (the AX thread was busy)".to_owned());
            }
        }
        if let Some(live) = live {
            if live.app.launched {
                released.push(apps::quit(live.app.stamp, self.config.quit_timeout()).await);
            } else {
                released.push(format!(
                    "left the attached app (pid {}) running",
                    live.app.stamp.pid
                ));
            }
        }
        (released, restored)
    }
}

/// An adapter dropped without cleanup (a failed prepare, a daemon shutting
/// down, a panic), or whose cleanup could not reach the AX thread in time,
/// must not leave its AX elements in the AX thread's table for the life of
/// the process. The removal is queued without waiting; a cleanup that ran
/// already removed the table, and removing it twice is harmless.
impl Drop for MacosAdapter {
    fn drop(&mut self) {
        intervention::forget(self.key);
        ax::watch::forget_feed(self.key);
        ax::forget(self.key);
    }
}

/// Writes `bytes` to a new file at `path` (refuses to overwrite).
fn write_new(path: &PathBuf, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|e| Error::adapter_failed(format!("cannot create {}: {e}", path.display())))?;
    file.write_all(bytes)
        .map_err(|e| Error::adapter_failed(format!("cannot write {}: {e}", path.display())))
}

fn not_prepared() -> Error {
    Error::new(
        ErrorCode::SessionNotFound,
        "the macos adapter has no app (it was cleaned up or never prepared)",
    )
}

impl World {
    /// An element of the latest snapshot, whatever its generation.
    fn latest_element(&self, key: u64, element: u32) -> Result<CFRetained<AXUIElement>> {
        let generation = self
            .sessions
            .get(&key)
            .map(|t| t.generation)
            .unwrap_or_default();
        self.element(key, generation, element)
    }
}

fn find_window(app: &AXUIElement, selector: &WindowSelector) -> Step<CFRetained<AXUIElement>> {
    find_window_bound(app, selector, None)
}

fn find_window_bound(
    app: &AXUIElement,
    selector: &WindowSelector,
    bound_window_id: Option<u32>,
) -> Step<CFRetained<AXUIElement>> {
    let windows = ax::elements_attribute(app, "AXWindows").map_err(ax_step("listing windows"))?;
    if let Some(id) = bound_window_id {
        if let Some(window) = windows.iter().find(|w| ax::window_id(w) == Some(id)) {
            return Ok(window.clone());
        }
        if matches!(selector, WindowSelector::Index(_)) {
            return Err(Failure::Other(
                Error::new(
                    ErrorCode::StaleRef,
                    format!("the bound window (window_id {id}) is gone"),
                )
                .with_details(json!({"reason": "window_gone", "window_id": id})),
            ));
        }
    }
    let found = match selector {
        WindowSelector::Index(i) => i
            .checked_sub(1)
            .and_then(|i| windows.get(i as usize))
            .cloned(),
        WindowSelector::Title(title) => windows
            .iter()
            .find(|w| {
                ax::text_attribute(w, "AXTitle").ok().flatten().as_deref() == Some(title.as_str())
            })
            .cloned(),
    };
    found.ok_or_else(|| {
        let titles: Vec<String> = windows
            .iter()
            .map(|w| {
                ax::text_attribute(w, "AXTitle")
                    .ok()
                    .flatten()
                    .unwrap_or_default()
            })
            .collect();
        Failure::Other(
            Error::adapter_failed(format!("the app has no window {selector:?}"))
                .with_details(json!({"reason": "no_such_window", "windows": titles})),
        )
    })
}

fn main_window(app: &AXUIElement) -> Step<CFRetained<AXUIElement>> {
    for name in ["AXMainWindow", "AXFocusedWindow"] {
        if let Some(window) =
            ax::element_attribute(app, name).map_err(ax_step("finding the main window"))?
        {
            return Ok(window);
        }
    }
    ax::elements_attribute(app, "AXWindows")
        .map_err(ax_step("listing windows"))?
        .into_iter()
        .next()
        .ok_or_else(|| {
            Failure::Other(
                Error::adapter_failed("the app has no window to capture")
                    .with_details(json!({"reason": "no_window"})),
            )
        })
}

fn not_supported(what: &str, actions: &[String]) -> Failure {
    Failure::Other(
        Error::adapter_failed(format!("{what}: the element does not support this"))
            .with_details(json!({"reason": "not_supported_by_element", "actions": actions})),
    )
}

/// Performs `action` if the element lists it.
fn perform_listed(element: &AXUIElement, action: &str, what: &str) -> Step<()> {
    let actions = ax::action_names(element).map_err(ax_step(what))?;
    if !actions.iter().any(|a| a == action) {
        return Err(not_supported(what, &actions));
    }
    ax_write(|| ax::perform(element, action))?.map_err(ax_step(what))
}

/// An accessibility write an action makes: refused like posted input while
/// a person uses the app, and once tried it counts as sent.
fn ax_write<T>(write: impl FnOnce() -> ax::AxResult<T>) -> Step<ax::AxResult<T>> {
    input::admit_ax_write().map_err(Failure::Other)?;
    let result = write();
    input::ax_written();
    Ok(result)
}

fn set_attribute(element: &AXUIElement, name: &str, value: &CFType, what: &str) -> Step<()> {
    ax_write(|| ax::set_attribute(element, name, value))?.map_err(ax_step(what))
}

fn set_focus(element: &AXUIElement, what: &str) -> Step<bool> {
    if !ax::settable(element, "AXFocused").map_err(ax_step(what))? {
        return Ok(false);
    }
    set_attribute(element, "AXFocused", CFBoolean::new(true), what)?;
    Ok(true)
}

/// Text that identifies an element for `select`: title, description or
/// string value.
fn label(element: &AXUIElement) -> Option<String> {
    ["AXTitle", "AXDescription", "AXValue"]
        .into_iter()
        .find_map(|name| ax::text_attribute(element, name).ok().flatten())
        .map(|t| t.trim().to_owned())
        .filter(|t| !t.is_empty())
}

/// `select`: picks the item labelled `value` among the element's
/// descendants (tabs, radio buttons, list and table rows, outline items).
fn select(element: &AXUIElement, value: &str) -> Step<Value> {
    let what = "select";
    let target = select_item(element, value)?;
    window_guard::checked(&target, what, || Ok(()))?;
    if ax::settable(&target, "AXSelected").map_err(ax_step(what))? {
        set_attribute(&target, "AXSelected", CFBoolean::new(true), what)?;
        return Ok(json!({"selected": value, "by": "AXSelected"}));
    }
    perform_listed(&target, "AXPress", what)?;
    Ok(json!({"selected": value, "by": "AXPress"}))
}

/// The item labelled `value` below the element (its row, for a cell of a
/// table or outline).
fn select_item(element: &AXUIElement, value: &str) -> Step<CFRetained<AXUIElement>> {
    const MAX_VISITED: usize = 500;
    const MAX_DEPTH: u32 = 4;
    let what = "select";
    let mut queue: VecDeque<(
        CFRetained<AXUIElement>,
        u32,
        Option<CFRetained<AXUIElement>>,
    )> = VecDeque::new();
    for child in ax::elements_attribute(element, "AXChildren").map_err(ax_step(what))? {
        queue.push_back((child, 1, None));
    }
    let mut seen = Vec::new();
    let mut visited = 0;
    while let Some((candidate, depth, row)) = queue.pop_front() {
        visited += 1;
        if visited > MAX_VISITED {
            break;
        }
        let role = ax::text_attribute(&candidate, "AXRole").ok().flatten();
        let row = if role.as_deref() == Some("AXRow") {
            Some(candidate.clone())
        } else {
            row
        };
        let text = label(&candidate);
        if text.as_deref() == Some(value) {
            return Ok(row.clone().unwrap_or_else(|| candidate.clone()));
        }
        if let Some(text) = text
            && seen.len() < 50
            && !seen.contains(&text)
        {
            seen.push(text);
        }
        if depth < MAX_DEPTH {
            for child in ax::elements_attribute(&candidate, "AXChildren").unwrap_or_default() {
                queue.push_back((child, depth + 1, row.clone()));
            }
        }
    }
    Err(Failure::Other(
        Error::adapter_failed(format!("select: no item labelled {value:?} below the element"))
            .with_details(json!({
                "reason": "no_such_option",
                "options": seen,
                "hint": "a pop-up button lists its items only while its menu is open: use show-menu, snapshot, then press the item",
            })),
    ))
}

/// The window of `element` (itself when it is one). Falls back to walking
/// `AXParent` (bounded) for menu/sheet/popover items whose `AXWindow` is unset.
fn window_of(element: &CFRetained<AXUIElement>, what: &str) -> Step<CFRetained<AXUIElement>> {
    let role = ax::text_attribute(element, "AXRole").map_err(ax_step(what))?;
    if role.as_deref() == Some("AXWindow") {
        return Ok(element.clone());
    }
    if let Some(window) = ax::element_attribute(element, "AXWindow").map_err(ax_step(what))? {
        return Ok(window);
    }
    let expected_pid = ax::pid_of(element);
    let mut current = ax::element_attribute(element, "AXParent").ok().flatten();
    for _ in 0..16 {
        let Some(parent) = current else {
            break;
        };
        if expected_pid.is_some() && ax::pid_of(&parent) != expected_pid {
            break;
        }
        if ax::text_attribute(&parent, "AXRole")
            .ok()
            .flatten()
            .as_deref()
            == Some("AXWindow")
        {
            return Ok(parent);
        }
        if let Some(window) = ax::element_attribute(&parent, "AXWindow").ok().flatten()
            && (expected_pid.is_none() || ax::pid_of(&window) == expected_pid)
        {
            return Ok(window);
        }
        current = ax::element_attribute(&parent, "AXParent").ok().flatten();
    }
    Err(Failure::Other(
        Error::adapter_failed("the element is not inside a window")
            .with_details(json!({"reason": "not_in_window"})),
    ))
}

fn target_window_bound(
    app: &CFRetained<AXUIElement>,
    selector: Option<&WindowSelector>,
    bound_window_id: Option<u32>,
) -> Step<CFRetained<AXUIElement>> {
    match selector {
        Some(selector) => find_window_bound(app, selector, bound_window_id),
        None => main_window(app),
    }
}

struct PointerQuery<'a> {
    key: u64,
    generation: u64,
    pid: i32,
    selector: Option<&'a WindowSelector>,
    bound_window_id: Option<u32>,
    target: Option<ActTarget>,
    aim: Option<(ActionOp, Option<&'a str>)>,
    /// The app's own placement of its semantics nodes, trusted over an
    /// element's accessibility frame when the two trees line up.
    semantics: Option<&'a SemanticsGeometry>,
}

fn pointer_position(
    world: &mut World,
    query: PointerQuery<'_>,
) -> Option<(overlay::Target, (f64, f64))> {
    let PointerQuery {
        key,
        generation,
        pid,
        selector,
        bound_window_id,
        target,
        aim,
        semantics,
    } = query;
    let (window, point) = match target {
        Some(ActTarget::Element { element }) => {
            let element = world.element(key, generation, element).ok()?;
            let element = aim
                .and_then(|(op, value)| human::aim_of(&element, op, value))
                .unwrap_or(element);
            let window = window_of(&element, "locating the virtual pointer").ok()?;
            let frame = window_frame(&window).ok()?;
            let rect = match semantics.and_then(|g| semantics_frame(g, &element, &window, frame)) {
                Some(rect) => rect,
                None => ax::frame(&element).ok()??,
            };
            (
                window,
                (
                    rect.origin.x + rect.size.width / 2.0 - frame.origin.x,
                    rect.origin.y + rect.size.height / 2.0 - frame.origin.y,
                ),
            )
        }
        Some(ActTarget::Point { point }) => {
            let app = ax::application(pid);
            let window = if let Some(number) = point.window_id {
                ax::elements_attribute(&app, "AXWindows")
                    .ok()?
                    .into_iter()
                    .find(|window| ax::window_id(window) == Some(number))?
            } else {
                target_window_bound(&app, selector, bound_window_id).ok()?
            };
            let frame = window_frame(&window).ok()?;
            if crate::pointer_plan::shot_geometry_changed(bounds(frame), point) {
                return None;
            }
            (window, (point.x, point.y))
        }
        None => {
            let window =
                target_window_bound(&ax::application(pid), selector, bound_window_id).ok()?;
            let frame = window_frame(&window).ok()?;
            (window, (frame.size.width / 2.0, frame.size.height / 2.0))
        }
    };
    let number = window_number(pid, &window).ok()?.number as u32;
    Some((
        overlay::Target {
            pid,
            window: number,
        },
        point,
    ))
}

/// Whether the drawn pointer of an action follows the app's own geometry
/// instead of the accessibility frame: only for an accessibility action on an
/// element, since pointer and keyboard input go where the frame says.
fn follows_app_geometry(op: ActionOp, target: ActTarget, moves: bool) -> bool {
    matches!(target, ActTarget::Element { .. }) && !moves && !op.takes_point()
}

/// Where a Flutter app itself places `element`, in screen points; `None`
/// unless the element sits in the group holding the window's Flutter view and
/// the path down to it lines up with the app's semantics tree.
fn semantics_frame(
    geometry: &SemanticsGeometry,
    element: &CFRetained<AXUIElement>,
    window: &AXUIElement,
    window_frame: CGRect,
) -> Option<CGRect> {
    let mut chain = vec![element.clone()];
    loop {
        let parent = ax::element_attribute(chain.last()?, "AXParent").ok()??;
        if ax::same_element(&parent, window) {
            break;
        }
        // A snapshot reaches no element below its walk's depth.
        if chain.len() > PRINT_DEPTH as usize {
            return None;
        }
        chain.push(parent);
    }
    let view = chain.pop()?;
    let view_frame = ax::frame(&view).ok()??;
    if !tree::holds_flutter_view(bounds(window_frame), bounds(view_frame)) {
        return None;
    }
    let mut path = Vec::with_capacity(chain.len());
    let mut parent = view;
    for child in chain.into_iter().rev() {
        let children = ax::elements_attribute(&parent, "AXChildren").ok()?;
        let index = children
            .iter()
            .position(|candidate| ax::same_element(candidate, &child))?;
        path.push(AxStep {
            index,
            children: children.len(),
        });
        parent = child;
    }
    let element_children = ax::elements_attribute(element, "AXChildren").ok()?.len();
    let texts: Vec<String> = ["AXTitle", "AXDescription", "AXValue"]
        .into_iter()
        .filter_map(|name| ax::text_attribute(element, name).ok().flatten())
        .collect();
    let texts: Vec<&str> = texts.iter().map(String::as_str).collect();
    let rect = geometry.locate(
        &path,
        element_children,
        &texts,
        (view_frame.size.width, view_frame.size.height),
    )?;
    Some(CGRect::new(
        CGPoint::new(view_frame.origin.x + rect.x, view_frame.origin.y + rect.y),
        CGSize::new(rect.w, rect.h),
    ))
}

fn window_frame(window: &AXUIElement) -> Step<CGRect> {
    ax::frame(window)
        .map_err(ax_step("reading the window frame"))?
        .ok_or_else(|| refused("no_frame", "the window has no frame".to_owned()))
}

#[derive(Clone)]
struct WalkJob {
    key: u64,
    generation: u64,
    pid: i32,
    window: Option<WindowSelector>,
    bound_window_id: Option<u32>,
    limits: (u32, u32, Duration),
    scope: Scope,
    pending: bool,
    /// Reuse the session's cached reads nothing changed since.
    reuse: bool,
}

/// A walk's tree, its cuts, the AX errors of skipped elements, and how it
/// used the session's cache (null when it did not).
type Walked = (RawNode, Vec<Cut>, Vec<i32>, Value);

/// How a walk used its session's cache, for the evidence.
fn reads_note(mode: Option<(ax::Reuse, Option<&'static str>)>, reads: ax::ReadStats) -> Value {
    match mode {
        None => Value::Null,
        Some((mode, off)) => json!({
            "mode": mode.as_str(),
            "read": reads.read,
            "reused": reads.reused,
            "rechecked": reads.rechecked,
            "mismatched": reads.mismatched,
            "off": off,
        }),
    }
}

/// Walks `root` through session `key`'s cache when `reuse` is set and the
/// session is watched, otherwise reads everything.
fn walk_reusing(
    world: &mut World,
    key: u64,
    reuse: bool,
    root: &CFRetained<AXUIElement>,
    extras: Vec<CFRetained<AXUIElement>>,
    budget: &mut Budget,
    scope: Scope,
) -> ax::AxResult<(ax::Walk, Value)> {
    match world.begin_reuse(key) {
        Some((cache, mode)) => {
            // A walk that may not reuse (covered window, paused session,
            // recovery) still reads everything afresh into the cache.
            let mode = match mode {
                ax::Reuse::On if !reuse => ax::Reuse::Fill,
                mode => mode,
            };
            let walk = ax::walk_cached(root, extras, budget, scope, Some((&mut *cache, mode)))?;
            let note = reads_note(Some((mode, cache.off())), walk.reads);
            Ok((walk, note))
        }
        None => ax::walk_with_extras(root, extras, budget, scope).map(|walk| (walk, Value::Null)),
    }
}

/// Same-PID transient popover, menu, sheet, or dialog roots strictly related to
/// `root` when a session is scoped to a single window. Never collects other
/// apps' windows or sibling windows' dialogs/menus.
fn related_window_extras(
    app: &AXUIElement,
    root: &CFRetained<AXUIElement>,
    pid: i32,
) -> Vec<CFRetained<AXUIElement>> {
    let mut extras = Vec::new();
    let owned_by_root = |element: &CFRetained<AXUIElement>| -> bool {
        if ax::element_attribute(element, "AXParent")
            .ok()
            .flatten()
            .is_some_and(|parent| parent == *root)
        {
            return true;
        }
        if ax::element_attribute(element, "AXWindow")
            .ok()
            .flatten()
            .is_some_and(|win| win == *root)
        {
            return true;
        }
        window_of(element, "checking related window ownership")
            .ok()
            .is_some_and(|win| win == *root)
    };
    if let Ok(Some(menu)) = ax::element_attribute(app, "AXShownMenuUIElement")
        && ax::pid_of(&menu) == Some(pid)
        && menu != *root
        && owned_by_root(&menu)
    {
        extras.push(menu);
    }
    if let Ok(windows) = ax::elements_attribute(app, "AXWindows") {
        for candidate in windows {
            if candidate == *root || ax::pid_of(&candidate) != Some(pid) {
                continue;
            }
            if owned_by_root(&candidate) {
                extras.push(candidate);
            }
        }
    }
    extras
}

fn walk_into(world: &mut World, job: &WalkJob) -> Step<Walked> {
    let WalkJob {
        key,
        generation,
        pid,
        ref window,
        bound_window_id,
        limits: (max_nodes, max_depth, time),
        scope,
        pending,
        reuse,
    } = *job;
    if !pending {
        world.sessions.remove(&key);
    }
    let app = ax::application(pid);
    let (root, extras) = match window {
        Some(selector) => {
            let win = find_window_bound(&app, selector, bound_window_id)?;
            let extras = related_window_extras(&app, &win, pid);
            (win, extras)
        }
        None => (app, Vec::new()),
    };
    window_guard::checked(&root, "reading the snapshot", || Ok(()))?;
    let mut budget = Budget::new(max_nodes, max_depth, time);
    let (walk, reads) = walk_reusing(
        world,
        key,
        reuse && !pending,
        &root,
        extras,
        &mut budget,
        scope,
    )
    .map_err(ax_step("reading the app's accessibility tree"))?;
    let table = Elements {
        generation,
        list: walk.elements,
    };
    if pending {
        world.pending.insert(key, table);
    } else {
        world.sessions.insert(key, table);
    }
    Ok((walk.root, budget.cuts().to_vec(), walk.skipped, reads))
}

fn window_number(pid: i32, window: &AXUIElement) -> Step<input::Window> {
    if let Some(number) = ax::window_id(window) {
        return Ok(input::Window {
            pid,
            number: number as isize,
        });
    }
    let deadline = Instant::now() + WINDOW_LIST_WAIT;
    loop {
        let frame = window_frame(window)?;
        if let Some(number) = capture::window_number(pid, frame) {
            return Ok(input::Window {
                pid,
                number: number as isize,
            });
        }
        if Instant::now() >= deadline {
            return Err(refused(
                "window_not_found",
                "the window server does not list the target window".to_owned(),
            ));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[derive(Debug, Clone)]
pub(in crate::adapter) struct WindowOrderBaseline {
    pub reading: policy::Reading,
    pub started: Instant,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(in crate::adapter) struct ActivationEffect {
    /// Window newly activated during this action (for cleanup audit).
    pub used: Option<input::Window>,
    /// Session-level steady synthetic activation held after this action.
    pub steady: Option<input::Window>,
}

impl ActivationEffect {
    pub(in crate::adapter) fn unchanged(steady: Option<input::Window>) -> Self {
        Self { used: None, steady }
    }
}

struct ElementAction<'a> {
    key: u64,
    generation: u64,
    element: u32,
    op: ActionOp,
    value: Option<&'a str>,
    chord: Option<&'a keys::Chord>,
    pid: i32,
    toolkit: Toolkit,
    input: InputMode,
    synthetic_active: Option<input::Window>,
    tracker: Option<crate::activation::ActivationTracker>,
    window_order_baseline: Option<WindowOrderBaseline>,
}

struct KeyDelivery<'a> {
    el: &'a CFRetained<AXUIElement>,
    what: &'a str,
    op: ActionOp,
    text: &'a str,
    chord: Option<&'a keys::Chord>,
    pid: i32,
    toolkit: Toolkit,
    app_frontmost: bool,
    input: InputMode,
    confirm: TextConfirm,
    synthetic_active: Option<input::Window>,
    tracker: Option<crate::activation::ActivationTracker>,
    window_order_baseline: Option<WindowOrderBaseline>,
}

#[allow(clippy::too_many_arguments)]
fn act_sync(
    world: &mut World,
    key: u64,
    generation: u64,
    element: u32,
    op: ActionOp,
    value: Option<&str>,
    chord: Option<&keys::Chord>,
    pid: i32,
    toolkit: Toolkit,
    input: InputMode,
    synthetic_active: Option<input::Window>,
    tracker: Option<crate::activation::ActivationTracker>,
) -> Step<(Value, ActivationEffect)> {
    act_sync_with_baseline(
        world,
        ElementAction {
            key,
            generation,
            element,
            op,
            value,
            chord,
            pid,
            toolkit,
            input,
            synthetic_active,
            tracker,
            window_order_baseline: None,
        },
    )
}

fn act_sync_with_baseline(
    world: &mut World,
    action: ElementAction<'_>,
) -> Step<(Value, ActivationEffect)> {
    let ElementAction {
        key,
        generation,
        element,
        op,
        value,
        chord,
        pid,
        toolkit,
        input,
        synthetic_active,
        tracker,
        window_order_baseline,
    } = action;
    let el = world.element(key, generation, element)?;
    let what = format!("{} on e{element}", op.as_str());
    let what = what.as_str();
    window_guard::checked(&el, what, || {
        let role = ax::text_attribute(&el, "AXRole").map_err(ax_step(what))?;
        let semantic = |action: &str| -> Step<(Value, ActivationEffect)> {
            perform_listed(&el, action, what)?;
            Ok((
                json!({"ax_action": action}),
                ActivationEffect::unchanged(synthetic_active),
            ))
        };
        let done = |detail: Value| Ok((detail, ActivationEffect::unchanged(synthetic_active)));
        match op {
            ActionOp::Press => semantic("AXPress"),
            ActionOp::Confirm => semantic("AXConfirm"),
            ActionOp::Cancel => semantic("AXCancel"),
            ActionOp::ShowMenu => semantic("AXShowMenu"),
            ActionOp::Increment => semantic("AXIncrement"),
            ActionOp::Decrement => semantic("AXDecrement"),
            ActionOp::ScrollIntoView => semantic("AXScrollToVisible"),
            ActionOp::Focus => {
                if !set_focus(&el, what)? {
                    return Err(not_supported(
                        what,
                        &ax::action_names(&el).unwrap_or_default(),
                    ));
                }
                if let Some(tracker) = &tracker {
                    tracker.renew_after_focus();
                }
                done(json!({"ax_attribute": "AXFocused"}))
            }
            ActionOp::SetValue => {
                let value = value.unwrap_or_default();
                if !toolkit.ax_text_reaches_app() {
                    return Err(Failure::Other(
                    Error::new(
                        ErrorCode::Unsupported,
                        format!(
                            "{what}: a {} app does not take text set through accessibility (the field shows it, the app never sees it); use key cmd+a and type-text instead",
                            toolkit.as_str()
                        ),
                    )
                    .with_details(json!({
                        "reason": "ax_value_not_app_state",
                        "toolkit": toolkit.as_str(),
                    })),
                ));
                }
                if !ax::settable(&el, "AXValue").map_err(ax_step(what))? {
                    return Err(refused(
                        "not_editable",
                        format!("{what}: the element's value cannot be set"),
                    ));
                }
                let text = CFString::from_str(value);
                set_attribute(&el, "AXValue", &text, what)?;
                let actual = ax::text_attribute(&el, "AXValue").map_err(ax_step(what))?;
                if actual.as_deref() != Some(value) {
                    return Err(Failure::Other(
                        Error::adapter_failed(format!(
                            "{what}: the element did not keep the value"
                        ))
                        .with_details(json!({"reason": "value_rejected", "actual": actual})),
                    ));
                }
                done(json!({
                    "ax_attribute": "AXValue",
                    "value": actual,
                    "value_after": actual,
                    "verified": true,
                }))
            }
            ActionOp::Toggle => {
                check_toggleable(&el, role.as_deref(), what)?;
                perform_listed(&el, "AXPress", what)?;
                done(json!({"ax_action": "AXPress", "value": checked_value(&el)}))
            }
            ActionOp::Select => done(select(&el, value.unwrap_or_default())?),
            ActionOp::SelectText | ActionOp::ReplaceText => {
                let app_frontmost = world.frontmost_pid() == Some(pid);
                text::run(
                    &el,
                    what,
                    op,
                    value,
                    pid,
                    toolkit,
                    input,
                    app_frontmost,
                    synthetic_active,
                    tracker,
                    window_order_baseline,
                )
            }
            ActionOp::TypeText | ActionOp::Key => post_keys_with_baseline(KeyDelivery {
                el: &el,
                what,
                op,
                text: value.unwrap_or_default(),
                chord,
                pid,
                toolkit,
                app_frontmost: world.frontmost_pid() == Some(pid),
                input,
                confirm: TextConfirm::ChangedAndContains,
                synthetic_active,
                tracker,
                window_order_baseline,
            }),
            ActionOp::Raise => Err(Failure::Other(Error::new(
                ErrorCode::Unsupported,
                "raising a macOS window is unsupported",
            ))),
            ActionOp::Click
            | ActionOp::DoubleClick
            | ActionOp::RightClick
            | ActionOp::Drag
            | ActionOp::Scroll
            | ActionOp::Hover => Err(Failure::Other(Error::adapter_failed(format!(
                "internal: {} is not an element action",
                op.as_str()
            )))),
        }
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TextConfirm {
    ChangedAndContains,
    CallerVerifies,
    /// The caller has focused the element and selected text in it, so it is
    /// not focused again: that could move the selection.
    CallerVerifiesFocused,
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn post_keys(
    el: &CFRetained<AXUIElement>,
    what: &str,
    op: ActionOp,
    text: &str,
    chord: Option<&keys::Chord>,
    pid: i32,
    toolkit: Toolkit,
    app_frontmost: bool,
    input: InputMode,
    confirm: TextConfirm,
    synthetic_active: Option<input::Window>,
    tracker: Option<crate::activation::ActivationTracker>,
) -> Step<(Value, ActivationEffect)> {
    post_keys_with_baseline(KeyDelivery {
        el,
        what,
        op,
        text,
        chord,
        pid,
        toolkit,
        app_frontmost,
        input,
        confirm,
        synthetic_active,
        tracker,
        window_order_baseline: None,
    })
}

fn post_keys_with_baseline(delivery: KeyDelivery<'_>) -> Step<(Value, ActivationEffect)> {
    let KeyDelivery {
        el,
        what,
        op,
        text,
        chord,
        pid,
        toolkit,
        app_frontmost,
        input,
        confirm,
        synthetic_active,
        tracker,
        window_order_baseline,
    } = delivery;
    let _encoding = input::ModifierEncodingGuard::new(toolkit);
    let steady_active = tracker
        .as_ref()
        .and_then(|t| t.steady())
        .or(synthetic_active);
    if app_frontmost && let Some(tracker) = &tracker {
        tracker.clear_steady();
    }
    let had_focus = confirm == TextConfirm::CallerVerifiesFocused
        || ax::bool_attribute(el, "AXFocused").ok().flatten() == Some(true);
    let focused = had_focus || set_focus(el, what)?;
    if op == ActionOp::TypeText
        && input == InputMode::Semantic
        && focused
        && toolkit.ax_text_reaches_app()
        && ax::settable(el, "AXSelectedText").unwrap_or(false)
    {
        let before = ax::text_attribute(el, "AXValue").ok().flatten();
        let written =
            ax_write(|| ax::set_attribute(el, "AXSelectedText", &CFString::from_str(text)))?;
        // Keys are a second attempt only when the app said it cannot take
        // this write at all and the field is as it was. Anything else may
        // already hold the text, or take it later.
        let refused = matches!(
            written,
            Err(policy::ax_code::ATTRIBUTE_UNSUPPORTED
                | policy::ax_code::ILLEGAL_ARGUMENT
                | policy::ax_code::NOT_IMPLEMENTED)
        ) && ax::text_attribute(el, "AXValue").ok().flatten() == before;
        if !refused {
            let deadline = Instant::now() + TYPED_VALUE_WAIT;
            loop {
                let after = ax::text_attribute(el, "AXValue").ok().flatten();
                if after != before && after.as_deref().is_some_and(|a| a.contains(text)) {
                    return Ok((
                        json!({
                            "focused_first": true,
                            "delivery": "inserted at the text cursor (AXSelectedText)",
                            "ax_attribute": "AXSelectedText",
                            "value_after": after,
                            "verified": true,
                        }),
                        ActivationEffect::unchanged(if app_frontmost {
                            None
                        } else {
                            steady_active
                        }),
                    ));
                }
                // Inserting nothing has nothing to confirm.
                if text.is_empty() && written.is_ok() {
                    return Ok((
                        json!({
                            "focused_first": true,
                            "delivery": "inserted at the text cursor (AXSelectedText)",
                            "ax_attribute": "AXSelectedText",
                        }),
                        ActivationEffect::unchanged(if app_frontmost {
                            None
                        } else {
                            steady_active
                        }),
                    ));
                }
                if Instant::now() >= deadline {
                    return Err(Failure::Other(
                        Error::adapter_failed("typed text was not confirmed in the target field")
                            .with_details(json!({
                                "reason": "text_not_verified", "action_dispatched": true,
                                "retry": "observe_only",
                                "value_unchanged": after == before,
                                "ax_error": written.err(),
                            })),
                    ));
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
    let activation = if toolkit.needs_synthetic_activation(app_frontmost) {
        let window = window_of(el, what)?;
        Some(window_number(pid, &window)?)
    } else {
        None
    };
    let target_window = activation
        .map(|w| w.number as u32)
        .or_else(|| window_of(el, what).ok().and_then(|w| ax::window_id(&w)));
    let total_keys = if chord.is_some() {
        1
    } else {
        input::plan_type_text_strokes(text).len()
    };
    let (baseline_reading, sample_started) = match window_order_baseline {
        Some(baseline) => (baseline.reading, baseline.started),
        None => (
            guard::read_window_order_sample(pid, target_window, guard::frontmost_now()),
            Instant::now(),
        ),
    };
    let mut sampler =
        policy::WindowOrderSampler::new(pid, baseline_reading, sample_started, total_keys);
    let after_focus_reading =
        guard::read_window_order_sample(pid, target_window, sampler.baseline_frontmost());
    sampler.record("after_focus", None, &after_focus_reading);
    let steady = toolkit.steady_background_activation() && activation.is_some();
    let already_active = steady && steady_active == activation;
    let activate_now = if already_active { None } else { activation };
    let before = ax::text_attribute(el, "AXValue").ok().flatten();
    let held = tracker.clone().filter(|_| steady && !had_focus);
    let mut activation_guard = if already_active {
        crate::activation::ActivationGuard::held(activation.unwrap(), tracker)
    } else {
        crate::activation::ActivationGuard::track(activate_now, steady, tracker)?
    };
    let renewed = held.is_some_and(|held| held.renew_after_focus());
    if activate_now.is_some() || renewed {
        let reading =
            guard::read_window_order_sample(pid, target_window, sampler.baseline_frontmost());
        sampler.record("after_activation", None, &reading);
    }
    let pace = if toolkit.synthetic_activation() {
        KEY_PACE
    } else {
        Duration::ZERO
    };
    let dispatched_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let dispatched = Instant::now();
    let recording = input::EventRecording::start_with_overlay(None);
    let sent = match chord {
        Some(chord) => input::key(pid, chord).inspect(|()| {
            if sampler.should_probe_key(0) {
                let reading = guard::read_window_order_sample(
                    pid,
                    target_window,
                    sampler.baseline_frontmost(),
                );
                sampler.record("after_key", Some(0), &reading);
            }
        }),
        None => input::type_text(pid, text, pace, |index| {
            if sampler.should_probe_key(index) {
                let reading = guard::read_window_order_sample(
                    pid,
                    target_window,
                    sampler.baseline_frontmost(),
                );
                sampler.record("after_key", Some(index), &reading);
            }
        }),
    };
    if let Err(mut error) = sent {
        drop(activation_guard);
        let events = recording.finish();
        let dispatched = activate_now.is_some()
            || !events.is_empty()
            || error.details["action_dispatched"] == true;
        error = input::dispatch_failure(error, dispatched);
        error.details["events"] = json!(events);
        error.details["window_order_samples"] = json!(sampler.finish());
        return Err(Failure::Other(error));
    }
    let mut detail = json!({
        "focused_first": focused,
        "input_source": keys::input_source(),
        "modifier_encoding": input::modifier_encoding(toolkit),
        "delivery": "keyboard events posted to the app's process (CGEventPostToPid) from a private event source",
        "synthetic_activation": activation.is_some(),
        "dispatch_started_at_unix_ms": dispatched_at,
        "events": recording.finish(),
        "note": "check the result with a snapshot or --expect",
    });
    if op == ActionOp::TypeText && confirm == TextConfirm::ChangedAndContains && !text.is_empty() {
        let deadline = Instant::now() + TYPED_VALUE_WAIT;
        loop {
            let after = ax::text_attribute(el, "AXValue").ok().flatten();
            if after != before && after.as_deref().is_some_and(|a| a.contains(text)) {
                if toolkit == Toolkit::Flutter && activate_now.is_some() {
                    activation_guard.acknowledge();
                    detail["activation_acknowledged"] = json!(true);
                }
                let reading = guard::read_window_order_sample(
                    pid,
                    target_window,
                    sampler.baseline_frontmost(),
                );
                sampler.record("after_confirm", None, &reading);
                detail["value_observed_at_unix_ms"] = json!(
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis()
                );
                detail["effect_latency_ms"] = json!(dispatched.elapsed().as_millis());
                detail["value_after"] = json!(after);
                detail["verified"] = json!(true);
                detail["note"] =
                    json!("the field's value, as the app reports it, shows the typed text");
                break;
            }
            if Instant::now() >= deadline {
                let reading = guard::read_window_order_sample(
                    pid,
                    target_window,
                    sampler.baseline_frontmost(),
                );
                sampler.record("after_confirm", None, &reading);
                return Err(Failure::Other(
                    Error::adapter_failed("typed text was not confirmed in the target field")
                        .with_details(json!({
                            "reason": "text_not_verified", "action_dispatched": true,
                            "value_before": before, "value_after": after,
                            "dispatch_started_at_unix_ms": dispatched_at,
                            "verification_elapsed_ms": dispatched.elapsed().as_millis(),
                            "window_order_samples": sampler.finish(),
                        })),
                ));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    detail["window_order_samples"] = json!(sampler.finish());
    if steady {
        activation_guard.keep_active();
    }
    drop(activation_guard);
    Ok((
        detail,
        ActivationEffect {
            used: activate_now,
            steady: if steady { activation } else { None },
        },
    ))
}

fn type_text_for_replace(
    world: &mut World,
    job: &HumanJob,
    text: &str,
) -> Step<(Value, ActivationEffect)> {
    let el = world.element(job.key, job.generation, job.element)?;
    let app_frontmost = world.frontmost_pid() == Some(job.pid);
    let what = format!("set-value on e{}", job.element);
    window_guard::checked(&el, &what, || {
        post_keys_with_baseline(KeyDelivery {
            el: &el,
            what: &what,
            op: ActionOp::TypeText,
            text,
            chord: None,
            pid: job.pid,
            toolkit: job.toolkit,
            app_frontmost,
            input: InputMode::Human,
            confirm: TextConfirm::CallerVerifies,
            synthetic_active: job.synthetic_active,
            tracker: job.tracker.clone(),
            window_order_baseline: job.window_order_baseline.clone(),
        })
    })
}

/// What [`MacosAdapter::entry_plan`] found an action needs.
struct EntryPlan {
    declared: qracer_core::adapter::ActionCapability,
    options: crate::pointer_plan::PointerOptions,
    chord: Option<keys::Chord>,
}

/// Semantic for an accessibility path unless the text went in as keys.
fn input_class_of(path: InputMode, detail: &Value) -> InputClass {
    if path == InputMode::Semantic && detail["text_delivery"] != "keyboard" {
        InputClass::Semantic
    } else {
        InputClass::TargetedInput
    }
}

struct PointerJob {
    key: u64,
    generation: u64,
    pid: i32,
    selector: Option<WindowSelector>,
    bound_window_id: Option<u32>,
    target: ActTarget,
    op: ActionOp,
    to: Option<WindowPoint>,
    scroll: Option<ScrollBy>,
    options: crate::pointer_plan::PointerOptions,
    toolkit: Toolkit,
    covered_flutter: bool,
    synthetic_active: Option<input::Window>,
    tracker: Option<crate::activation::ActivationTracker>,
    approach: Option<Approach>,
    /// Waits for the window to change after the input; a batch skips this
    /// unless the app needs it to take the input.
    observe_effect: bool,
}

#[path = "pointer/deliver.rs"]
mod pointer_delivery;
use pointer_delivery::{Approach, pointer_sync};
#[path = "pointer/human.rs"]
mod human;
use human::{HumanDone, HumanJob, human_sync};

#[async_trait]
impl Adapter for MacosAdapter {
    fn routes_shot_points_by_window_id(&self) -> bool {
        true
    }

    fn identity_pattern(&self, value: &Value) -> qracer_core::adapter::IdentityPattern {
        use qracer_core::adapter::IdentityPattern;
        let mut fields = value.as_object().cloned().unwrap_or_default();
        if let Ok(target) = Target::parse(value) {
            use crate::config::AppSelector;
            match target.app {
                AppSelector::BundleId(id) => {
                    fields.insert("bundle_id".into(), json!(id));
                }
                AppSelector::Pid(pid) => {
                    fields.insert("pid".into(), json!(pid));
                }
                AppSelector::Path(path) => {
                    fields.insert("app".into(), json!(path));
                    if let Ok(id) = apps::bundle_id_of_path(&path) {
                        fields.insert("bundle_id".into(), json!(id));
                    }
                }
            }
            if let Some(selector) = target.window {
                fields.insert(
                    "window".into(),
                    match selector {
                        WindowSelector::Index(index) => json!(index),
                        WindowSelector::Title(title) => json!(title),
                    },
                );
            }
        }
        IdentityPattern::Any(vec![
            IdentityPattern::from_target(value),
            IdentityPattern::from_target(&Value::Object(fields)),
        ])
    }

    fn diagnose(
        &self,
        value: &Value,
        session: &qracer_core::session::SessionId,
    ) -> Vec<qracer_core::adapter::Diagnostic> {
        crate::diagnostics::warnings_of(value, session)
            .into_iter()
            .map(qracer_core::adapter::Diagnostic::Warning)
            .collect()
    }

    fn describe(&self) -> AdapterInfo {
        AdapterInfo {
            prepare_options: Default::default(),
            name: self.name.clone(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            protocol: ADAPTER_PROTOCOL_VERSION,
            capabilities: policy::capabilities(
                apps::accessibility_trusted(),
                apps::screen_capture_allowed(),
                &apps::executable(),
                self.config.input,
            ),
        }
    }

    async fn prepare(&self, req: PrepareRequest) -> Result<PrepareOutcome> {
        self.refuse_if_closing()?;
        apps::check_os()?;
        let target = Target::parse(&req.target)?;
        if let Some(endpoint) = &target.capture_endpoint {
            crate::observation::endpoint(endpoint)?;
        }
        Self::require_accessibility()?;
        let mut slot = self.live.lock().await;
        if slot.is_some() {
            return Err(Error::adapter_failed(
                "this macos adapter session is already prepared",
            ));
        }
        let app = apps::open(&target, &self.config).await?;
        window_guard::prepare_result(
            self.wait_until_ready(&app, &target).await,
            app.launched,
            async || {
                apps::quit(app.stamp, self.config.quit_timeout()).await;
            },
        )
        .await?;
        if app.launched && self.config.hidden {
            self.note(json!({
                "hidden_launch": true,
                "note": "launched hidden (open -j): its windows are not on screen, so screenshots fail; set hidden = false in the adapter config to capture",
            }));
        }
        let watch = tokio::task::spawn_blocking(guard::coverage)
            .await
            .ok()
            .flatten();
        let detected = toolkit::detect(apps::bundle_path(app.stamp.pid).as_deref());
        let bound_window_id = self
            .bind_window_id(app.stamp.pid, target.window.as_ref())
            .await;
        let mut live = Live {
            app,
            target,
            bound_window_id,
            toolkit: detected.toolkit,
            laddered: false,
            ladder_opened: false,
            occlusion_checked: false,
            cursor_positioned: false,
            recovery_tried: false,
            healthy_nodes: tree::NodeHistory::default(),
            attributes: Vec::new(),
            activation: crate::activation::ActivationTracker::default(),
            cursor: None,
            last_pointer: None,
            capture: Default::default(),
            frames: Default::default(),
            changes: ax::watch::ChangeFeed::new(self.key),
        };
        let mut occlusion = window_guard::prepare_result(
            self.check_occlusion_for_prepare(&live).await,
            live.app.launched,
            async || {
                apps::quit(live.app.stamp, self.config.quit_timeout()).await;
            },
        )
        .await?;
        live.occlusion_checked = occlusion.is_some();
        if self.config.cursor_overlay {
            match overlay::Overlay::start(
                &apps::executable(),
                self.config.cursor_overlay_in_recordings,
            ) {
                Ok(cursor) => {
                    self.note(
                        json!({"cursor_overlay": {"pid": cursor.pid(), "windows": cursor.windows}}),
                    );
                    live.cursor = Some(cursor);
                    self.position_cursor(&mut live).await;
                }
                Err(error) => self.note(json!({"cursor_overlay_failed": error.to_string()})),
            }
        }
        intervention::register(self.key, live.app.stamp.pid, guard::user_cursor());
        let reads = self.setup_ax_reads(&live).await;
        let mut ladder_result = None;
        let ladder = detected.toolkit.ladder();
        if live.occlusion_checked && !ladder.is_empty() {
            let toggle = occlusion
                .as_ref()
                .is_some_and(occlusion::Occlusion::needs_rebuilt_tree);
            match self.ladder(&mut live, ladder, toggle, LADDER_LIMIT).await {
                Ok(result) => {
                    live.ladder_opened = ladder_succeeded(&result);
                    if let Some(occlusion) = &mut occlusion {
                        occlusion.accept_rebuilt_tree(&result);
                    }
                    ladder_result = Some(result);
                }
                Err(error) if error.details["reason"] == "window_minimized" => {
                    return window_guard::prepare_result(
                        Err(error),
                        live.app.launched,
                        async || {
                            apps::quit(live.app.stamp, self.config.quit_timeout()).await;
                        },
                    )
                    .await;
                }
                Err(error) => self.note(json!({"accessibility_ladder_failed": error.message})),
            }
        }
        if let Some(occlusion) = &occlusion {
            self.note_occlusion(occlusion);
        }
        let outcome = self.build_prepare_outcome(&live, &detected, watch, reads, ladder_result);
        *slot = Some(live);
        Ok(outcome)
    }

    async fn finish_prepare(&self, _req: WindowRequest) -> Result<Option<PrepareOutcome>> {
        self.refuse_if_closing()?;
        let mut slot = self.live.lock().await;
        self.refuse_if_closing()?;
        let live = slot.as_mut().ok_or_else(not_prepared)?;
        Self::check_process(live.app.stamp)?;
        let mut metadata_updated = false;
        if live.app.bundle_id.is_none() || live.app.name.is_none() || live.app.version.is_none() {
            let (bundle_id, name, version) = apps::describe(live.app.stamp.pid);
            if live.app.bundle_id.is_none() && bundle_id.is_some() {
                live.app.bundle_id = bundle_id;
                metadata_updated = true;
            }
            if live.app.name.is_none() && name.is_some() {
                live.app.name = name;
                metadata_updated = true;
            }
            if live.app.version.is_none() && version.is_some() {
                live.app.version = version;
                metadata_updated = true;
            }
        }
        let detected = toolkit::detect(apps::bundle_path(live.app.stamp.pid).as_deref());
        let plan = finish_prepare_plan(
            live.toolkit,
            detected.toolkit,
            live.laddered,
            live.ladder_opened,
            live.occlusion_checked,
            live.target.window.is_some() && live.bound_window_id.is_none(),
            metadata_updated,
        );
        if !live.cursor_positioned && live.cursor.is_some() {
            self.position_cursor(live).await;
        }
        if !plan.should_refresh() {
            return Ok(None);
        }
        live.toolkit = detected.toolkit;
        if plan.bind_window {
            live.bound_window_id = self
                .bind_window_id(live.app.stamp.pid, live.target.window.as_ref())
                .await;
        }
        if !live.cursor_positioned && live.cursor.is_some() {
            self.position_cursor(live).await;
        }
        let mut occlusion = self.read_occlusion(live).await?;
        self.prove_drawing(live, &mut occlusion).await;
        live.occlusion_checked = true;
        let reads = self.setup_ax_reads(live).await;
        let mut ladder_result = None;
        if plan.run_ladder {
            let toggle = live.laddered && !plan.toolkit_changed || occlusion.needs_rebuilt_tree();
            match self
                .ladder(live, detected.toolkit.ladder(), toggle, LADDER_LIMIT)
                .await
            {
                Ok(result) => {
                    live.ladder_opened = ladder_succeeded(&result);
                    occlusion.accept_rebuilt_tree(&result);
                    ladder_result = Some(result);
                }
                Err(error) if error.details["reason"] == "window_minimized" => return Err(error),
                Err(error) => self.note(json!({"accessibility_ladder_failed": error.message})),
            }
        }
        self.note_occlusion(&occlusion);
        let watch = tokio::task::spawn_blocking(guard::coverage)
            .await
            .ok()
            .flatten();
        Ok(Some(self.build_prepare_outcome(
            live,
            &detected,
            watch,
            reads,
            ladder_result,
        )))
    }

    async fn attached_process(&self) -> Option<u32> {
        let slot = self.live.lock().await;
        let live = slot.as_ref().filter(|live| !live.app.launched)?;
        Some(live.app.stamp.pid as u32)
    }

    async fn snapshot(&self, req: SnapshotRequest) -> Result<Snapshot> {
        self.refuse_if_closing()?;
        let mut slot = self.live.lock().await;
        // A cleanup may have started while this request waited for the lock.
        self.refuse_if_closing()?;
        let live = slot.as_mut().ok_or_else(not_prepared)?;
        self.take_snapshot(live, &req).await
    }

    async fn act(&self, req: ActRequest) -> Result<ActOutcome> {
        self.refuse_if_closing()?;
        let mut slot = self.live.lock().await;
        // A cleanup may have started while this request waited for the lock.
        self.refuse_if_closing()?;
        let live = slot.as_mut().ok_or_else(not_prepared)?;
        self.act_on(live, &req).await
    }

    async fn act_batch(
        &self,
        req: qracer_core::batch::ActBatchRequest,
    ) -> Result<qracer_core::batch::ActBatchOutcome> {
        self.refuse_if_closing()?;
        let mut slot = self.live.lock().await;
        self.refuse_if_closing()?;
        let live = slot.as_mut().ok_or_else(not_prepared)?;
        self.batch_on(live, &req).await
    }

    async fn recording_source(
        &self,
        fps: u32,
        allow_system_capture: bool,
    ) -> Result<std::sync::Arc<dyn qracer_core::adapter::RecordingSource>> {
        self.refuse_if_closing()?;
        if !allow_system_capture {
            return Err(Error::new(ErrorCode::Unsupported, "window recording requires --allow-system-capture; app-internal recording is not supported")
                .with_details(json!({"reason":"recording_system_capture_required", "system_capture_attempted":false, "notice":crate::observation::OS_NOTICE})));
        }
        if !apps::screen_capture_allowed() {
            return Err(Permission::ScreenRecording.denied(&apps::executable()));
        }
        let slot = self.live.lock().await;
        self.refuse_if_closing()?;
        let live = slot.as_ref().ok_or_else(not_prepared)?;
        let stamp = live.app.stamp;
        Self::check_process(stamp)?;
        let selector = live.target.window.clone();
        // The window the session is bound to, even after its siblings were
        // reordered: never a sibling that took its index.
        let bound_window_id = live.bound_window_id;
        let recording_all_windows = selector.is_none();
        let spec = ax::run(
            self.config.timeout(),
            "binding recording window",
            move |_| -> Step<_> {
                let app = ax::application(stamp.pid);
                if selector.is_none() {
                    window_guard::checked(&app, "recording application windows", || Ok(()))?;
                }
                let window = target_window_bound(&app, selector.as_ref(), bound_window_id)?;
                occlusion::reject_minimized(&window, "recording the window")?;
                Ok(WindowSpec {
                    pid: stamp.pid,
                    frame: window_frame(&window)?,
                    title: None,
                    window_id: ax::window_id(&window),
                })
            },
        )
        .await?
        .map_err(|f| self.resolve(stamp, f))?;
        let id = spec
            .window_id
            .or_else(|| capture::window_number(stamp.pid, spec.frame))
            .ok_or_else(|| Error::adapter_failed("recording requires an unambiguous window id"))?;
        let spec = WindowSpec {
            window_id: Some(id),
            ..spec
        };
        let drawing = if live.toolkit.pauses_when_occluded() {
            Some(
                drawing_watch::DrawingWatch::start(drawing_watch::Watched {
                    key: self.key,
                    window: input::Window {
                        pid: stamp.pid,
                        number: id as isize,
                    },
                    activation: live.activation.clone(),
                    address: Self::capture_address(live).unwrap_or(None),
                })
                .await,
            )
        } else {
            None
        };
        let capture = std::sync::Arc::new(Mutex::new(capture::CaptureSession::default()));
        let started = capture.clone();
        tokio::task::spawn_blocking(move || {
            let mut session = started.lock().unwrap();
            session.recording_target(stamp.pid, id, fps);
            capture::capture(
                &spec,
                None,
                None,
                std::time::Duration::from_secs(2),
                &apps::executable(),
                &mut session,
            )
            .map(|_| ())
        })
        .await
        .map_err(|e| Error::adapter_failed(e.to_string()))??;
        if let Err(error) = self.refuse_if_closing() {
            let closing = capture.clone();
            let _ = tokio::task::spawn_blocking(move || closing.lock().unwrap().close()).await;
            return Err(error);
        }
        Ok(std::sync::Arc::new(MacosRecording {
            all_windows: recording_all_windows,
            closed: std::sync::Arc::new(AtomicBool::new(false)),
            adapter_closing: self.closing.clone(),
            capture,
            drawing,
            stamp,
            window: id,
            sampling: std::sync::Arc::new(tokio::sync::Semaphore::new(1)),
        }))
    }

    async fn screenshot(&self, req: ShotRequest) -> Result<Shot> {
        self.refuse_if_closing()?;
        let slot = self.live.lock().await;
        // A cleanup may have started while this request waited for the lock.
        self.refuse_if_closing()?;
        let live = slot.as_ref().ok_or_else(not_prepared)?;
        let result = self.shoot(live, &req).await;
        if result.is_err() {
            let capture = live.capture.clone();
            if let Err(error) = tokio::task::spawn_blocking(move || capture.lock().unwrap().close())
                .await
                .map_err(|error| Error::adapter_failed(error.to_string()))
                .and_then(|result| result)
            {
                self.note(json!({"capture_cleanup_failed": error.message}));
            }
        }
        result
    }

    async fn window(&self, _req: WindowRequest) -> Result<Option<Bounds>> {
        self.refuse_if_closing()?;
        let slot = self.live.lock().await;
        self.refuse_if_closing()?;
        let live = slot.as_ref().ok_or_else(not_prepared)?;
        let stamp = live.app.stamp;
        let selector = live.target.window.clone();
        let bound_window_id = live.bound_window_id;
        let frame = ax::run(
            self.config.timeout(),
            "reading the window frame",
            move |_| -> Step<CGRect> {
                let app = ax::application(stamp.pid);
                let window = target_window_bound(&app, selector.as_ref(), bound_window_id)?;
                window_guard::checked(&window, "reading the window frame", || {
                    window_frame(&window)
                })
            },
        )
        .await?
        .map_err(|f| self.resolve(stamp, f))?;
        Ok(Some(bounds(frame)))
    }

    async fn fingerprint(&self, req: FingerprintRequest) -> Result<Option<Value>> {
        self.refuse_if_closing()?;
        let slot = self.live.lock().await;
        self.refuse_if_closing()?;
        let Some(live) = slot.as_ref() else {
            return Ok(None);
        };
        self.read_fingerprint(live, &req).await.map(Some)
    }

    async fn resume(&self, _req: ResumeRequest) -> Result<Option<Value>> {
        self.refuse_if_closing()?;
        let mut slot = self.live.lock().await;
        self.refuse_if_closing()?;
        let live = slot.as_mut().ok_or_else(not_prepared)?;
        // A quit app or a reused pid has nothing to resume.
        Self::check_process(live.app.stamp)?;
        // Input given since the latest snapshot needs a new one first.
        if self.watch_person(None).await.is_some() {
            live.changes.invalidate();
            self.release_steady_activation(live).await;
        }
        let mut done = intervention::with(self.key, |t| t.resume())
            .unwrap_or_else(|| Ok(json!({"resumed": false, "paused": false})))?;
        if done["resumed"] == true {
            // What the person changed is read afresh.
            live.changes.invalidate();
            self.release_steady_activation(live).await;
        }
        done["input_watch"] = json!(guard::user_watch());
        Ok(Some(done))
    }

    async fn cleanup(&self, _req: CleanupRequest) -> Result<CleanupOutcome> {
        // 1. Refuse new requests. 2. Note and wait for one in flight.
        self.closing.store(true, Ordering::SeqCst);
        let (live, waited) = match self.live.try_lock() {
            Ok(mut slot) => (slot.take(), false),
            Err(_) => (self.live.lock().await.take(), true),
        };
        let (released, restored) = self.close(live, waited).await;
        Ok(CleanupOutcome { released, restored })
    }

    fn take_diagnostics(&self) -> Option<Value> {
        let notes = std::mem::take(&mut *self.notes.lock().expect("notes lock"));
        (!notes.is_empty()).then(|| json!({"notes": notes}))
    }
}

struct MacosRecording {
    all_windows: bool,
    closed: std::sync::Arc<AtomicBool>,
    adapter_closing: std::sync::Arc<AtomicBool>,
    capture: std::sync::Arc<Mutex<capture::CaptureSession>>,
    drawing: Option<drawing_watch::DrawingWatch>,
    stamp: ProcessStamp,
    window: u32,
    sampling: std::sync::Arc<tokio::sync::Semaphore>,
}

#[async_trait]
impl qracer_core::adapter::RecordingSource for MacosRecording {
    async fn frame(&self) -> Result<qracer_core::adapter::RecordingFrame> {
        if self.closed.load(Ordering::SeqCst) || self.adapter_closing.load(Ordering::SeqCst) {
            return Err(
                Error::new(ErrorCode::StaleRef, "recording source is closed")
                    .with_details(json!({"reason":"recording_stream_stopped"})),
            );
        }
        MacosAdapter::check_process(self.stamp)?;
        let permit = self
            .sampling
            .clone()
            .try_acquire_owned()
            .map_err(|_| Error::new(ErrorCode::Timeout, "recording sampler is busy"))?;
        if self.all_windows {
            let pid = self.stamp.pid;
            ax::run(
                std::time::Duration::from_millis(200),
                "checking recording application scope",
                move |_| {
                    window_guard::checked(
                        &ax::application(pid),
                        "recording application windows",
                        || Ok(()),
                    )
                },
            )
            .await?
            .map_err(|failure| match failure {
                Failure::Other(error) => error,
                Failure::Ax(code, what) => policy::ax_failure(code, &what, &apps::executable()),
            })?;
        }
        let capture = self.capture.clone();
        let closed = self.closed.clone();
        let adapter_closing = self.adapter_closing.clone();
        let (pid, window) = (self.stamp.pid, self.window);
        let mut frame = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let mut capture = capture.lock().unwrap();
            if closed.load(Ordering::SeqCst) || adapter_closing.load(Ordering::SeqCst) {
                return Err(Error::new(
                    ErrorCode::StaleRef,
                    "recording source is closed",
                ));
            }
            capture.recording_frame(pid, window)
        })
        .await
        .map_err(|e| Error::adapter_failed(e.to_string()))??;
        if let Some(drawing) = &self.drawing {
            let covered = frame.occlusion.is_some_and(|o| o.fully_covered);
            frame.drawn_frame = drawing.sample(covered).map_err(|unproven| {
                Error::adapter_failed(
                    "the recorded window is fully covered and no frame drawn since was observed",
                )
                .with_details(json!({
                    "reason": "observation_uncertain",
                    "retry": "observe_only",
                    "unproven": unproven,
                }))
            })?;
        }
        Ok(frame)
    }
    async fn close(&self) -> Result<()> {
        self.closed.store(true, Ordering::SeqCst);
        if let Some(drawing) = &self.drawing {
            drawing.stop();
        }
        let capture = self.capture.clone();
        tokio::task::spawn_blocking(move || capture.lock().unwrap().close())
            .await
            .map_err(|e| Error::adapter_failed(e.to_string()))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Harm if it fails: a pointer action sent with `--input semantic` is
    /// still clicked at the accessibility frame, so its ring lands on the
    /// app's own rectangle while the click misses it (measured: 332.5 pt).
    #[test]
    fn only_accessibility_actions_on_elements_follow_the_app_geometry() {
        let element = ActTarget::Element { element: 7 };
        assert!(follows_app_geometry(ActionOp::Press, element, false));
        assert!(!follows_app_geometry(ActionOp::Press, element, true));
        for op in [
            ActionOp::Click,
            ActionOp::DoubleClick,
            ActionOp::RightClick,
            ActionOp::Drag,
            ActionOp::Scroll,
            ActionOp::Hover,
        ] {
            assert!(!follows_app_geometry(op, element, false), "{op:?}");
        }
    }

    #[test]
    fn path_targets_match_the_recorded_adapter_pattern() {
        let adapter = MacosAdapter::new("test", json!({})).unwrap();
        let pattern = adapter.identity_pattern(&json!("app=/Applications/Fixture.app"));
        assert!(pattern.matches(&json!({"app": "/Applications/Fixture.app"})));
        assert!(!pattern.matches(&json!({"app": "/Applications/Other.app"})));
    }

    async fn has_table(key: u64) -> bool {
        ax::run(Duration::from_secs(5), "test", move |world| {
            world.sessions.contains_key(&key)
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn dropping_an_adapter_releases_its_ax_elements() {
        // No AX call is made, so this needs no Accessibility permission.
        let adapter = MacosAdapter::new("mac", json!({})).unwrap();
        let key = adapter.key;
        ax::run(Duration::from_secs(5), "test", move |world| {
            world.sessions.insert(
                key,
                Elements {
                    generation: 1,
                    list: Vec::new(),
                },
            );
        })
        .await
        .unwrap();
        assert!(has_table(key).await);
        drop(adapter);
        // The removal was queued before this job, and the queue is FIFO.
        assert!(!has_table(key).await, "the dropped adapter's table is left");
    }

    /// Harm if it fails: `finish_prepare` skips re-running the Flutter AX ladder
    /// after the app window becomes ready when initial prepare misdetected AppKit
    /// or ran the ladder before the window opened.
    #[test]
    fn finish_prepare_plan_refreshes_on_toolkit_change_or_unopened_ladder() {
        let switched = finish_prepare_plan(
            Toolkit::AppKit,
            Toolkit::Flutter,
            false,
            false,
            true,
            false,
            false,
        );
        assert!(switched.should_refresh());
        assert!(switched.toolkit_changed);
        assert!(switched.run_ladder);

        let retry_ladder = finish_prepare_plan(
            Toolkit::Flutter,
            Toolkit::Flutter,
            true,
            false,
            true,
            false,
            false,
        );
        assert!(retry_ladder.should_refresh());
        assert!(retry_ladder.run_ladder);

        let deferred_occlusion = finish_prepare_plan(
            Toolkit::AppKit,
            Toolkit::AppKit,
            false,
            false,
            false,
            false,
            false,
        );
        assert!(deferred_occlusion.should_refresh());
        assert!(deferred_occlusion.needs_occlusion);

        let already_ready = finish_prepare_plan(
            Toolkit::Flutter,
            Toolkit::Flutter,
            true,
            true,
            true,
            false,
            false,
        );
        assert!(!already_ready.should_refresh());
        assert!(!already_ready.run_ladder);
        assert!(!already_ready.needs_occlusion);

        assert!(ladder_succeeded(&json!({
            "content_opened": true,
            "attributes": [{"name": "AXEnhancedUserInterface", "set_error": null, "now": true}]
        })));
        assert!(ladder_succeeded(&json!({
            "content_opened": true,
            "attributes": [{"name": "AXEnhancedUserInterface", "set_error": -25208, "now": true}]
        })));
        assert!(!ladder_succeeded(&json!({
            "content_opened": false,
            "attributes": [{"name": "AXEnhancedUserInterface", "set_error": null, "now": true}]
        })));
        assert!(!ladder_succeeded(&json!({
            "content_opened": true,
            "attributes": [{"name": "AXEnhancedUserInterface", "set_error": -25204, "now": null}]
        })));
    }
}
