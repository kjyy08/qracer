use super::*;
use crate::semantics::Semantics;

pub(super) fn reject_minimized(window: &CFRetained<AXUIElement>, what: &str) -> Step<()> {
    window_guard::checked(window, what, || Ok(()))
}

/// How long a drawing app may take to start a requested frame before it
/// counts as asleep.
const ASLEEP_AFTER: Duration = Duration::from_millis(300);
const WAKE_LIMIT: Duration = Duration::from_millis(1_500);
const CONNECT_LIMIT: Duration = Duration::from_secs(3);
const SEMANTICS_LIMIT: Duration = Duration::from_secs(1);
/// Each of the two dumps the drawn pointer waits for before an action.
const SEMANTICS_GEOMETRY_LIMIT: Duration = Duration::from_millis(500);
const REBUILD_LIMIT: Duration = Duration::from_secs(1);

/// Whether the target window is fully covered by other windows, and what
/// shows that the app draws all the same.
#[derive(Debug, Clone, Default)]
pub(super) struct Occlusion {
    /// No part of the window is visible: cached reads are not reused.
    pub covered: bool,
    /// The toolkit may stop drawing a covered window (Flutter).
    pauses: bool,
    window: Option<input::Window>,
    /// A frame drawn after it was asked for.
    pub drawn_frame: Option<Value>,
    unproven: Option<&'static str>,
}

impl Occlusion {
    pub fn covered_flutter(&self) -> bool {
        self.covered && self.pauses
    }

    /// The tree, screenshots and effects may show an earlier state.
    pub fn stale(&self) -> bool {
        self.covered_flutter() && self.drawn_frame.is_none()
    }

    /// Only the frame events of a covered app prove that it draws, which says
    /// nothing about its accessibility tree.
    pub fn needs_app_semantics(&self) -> bool {
        self.covered_flutter()
            && self
                .drawn_frame
                .as_ref()
                .is_some_and(|frame| frame["basis"] == "flutter_frame_event")
    }

    /// Whether what is read now shows the app after a person's input.
    pub fn counts_for_resume(&self) -> bool {
        !self.covered || self.drawn_frame.is_some()
    }

    /// Takes a tree that the tool switched off, saw empty and then filled as
    /// the proof that the app drew, unless the app's own frame events decided
    /// already. A tree that came back by itself may hold an earlier state.
    pub fn accept_rebuilt_tree(&mut self, ladder: &Value) {
        if !self.needs_rebuilt_tree() {
            return;
        }
        let filled = ["toggled", "switched_off", "emptied", "content_opened"]
            .iter()
            .all(|step| ladder[step] == true)
            && ladder["attributes"]
                .as_array()
                .is_some_and(|set| !set.is_empty() && set.iter().all(|a| a["now"] == true));
        self.set_frame(if filled {
            Ok(json!({"basis": "accessibility_tree_rebuilt", "waited_ms": ladder["waited_ms"]}))
        } else {
            Err("accessibility_tree_not_rebuilt")
        });
    }

    /// The app's frame events cannot tell, so only its rebuilt tree can.
    pub fn needs_rebuilt_tree(&self) -> bool {
        matches!(
            self.unproven,
            Some("no_frame_source" | "frame_source_unavailable")
        )
    }

    fn set_frame(&mut self, frame: std::result::Result<Value, &'static str>) {
        match frame {
            Ok(frame) => {
                self.drawn_frame = Some(frame);
                self.unproven = None;
            }
            Err(reason) => {
                self.drawn_frame = None;
                self.unproven = Some(reason);
            }
        }
    }
}

/// Makes the app behind a covered `window` draw again, without ordering or
/// moving it. Refused while the person works in that very app.
fn wake(key: u64, window: input::Window, tracker: &crate::activation::ActivationTracker) -> bool {
    let paused = intervention::with(key, |t| t.paused().is_some()).unwrap_or(false);
    if paused && guard::frontmost_now() == Some(window.pid) {
        return false;
    }
    tracker.wake(window).unwrap_or(false)
}

/// A frame the covered app started after this call, waking the app if it
/// draws none by itself; else why there is no proof.
pub(super) async fn frame_while_covered(
    key: u64,
    window: input::Window,
    tracker: &crate::activation::ActivationTracker,
    source: &mut crate::frames::FrameSource,
    address: Option<&str>,
) -> std::result::Result<Value, &'static str> {
    let unavailable = |error: Error| match error.details["reason"].as_str() {
        Some("frame_source_ambiguous") => "frame_source_ambiguous",
        _ => "frame_source_unavailable",
    };
    let connected = match address {
        Some(address) => source
            .connect(window.pid, address, CONNECT_LIMIT)
            .await
            .map_err(unavailable),
        None => Err("no_frame_source"),
    };
    if let Err(reason) = connected {
        wake(key, window, tracker);
        return Err(reason);
    }
    if let Some(frame) = source.next_frame(ASLEEP_AFTER).await.map_err(unavailable)? {
        return Ok(frame.evidence(false));
    }
    if !wake(key, window, tracker) {
        return Err("app_in_use");
    }
    source
        .next_frame(WAKE_LIMIT)
        .await
        .map_err(unavailable)?
        .map(|frame| frame.evidence(true))
        .ok_or("no_new_frame")
}

#[cfg(test)]
static COVERED_FOR_TEST: std::sync::Mutex<Vec<u64>> = std::sync::Mutex::new(Vec::new());

/// Reports session `key`'s window as fully covered (fake AX only).
#[cfg(test)]
pub(super) fn cover_for_test(key: u64, covered: bool) {
    let mut keys = COVERED_FOR_TEST.lock().unwrap();
    keys.retain(|k| *k != key);
    if covered {
        keys.push(key);
    }
}

pub(super) fn is_window_not_ready(error: &Error) -> bool {
    if matches!(
        error.details["reason"].as_str(),
        Some("no_window" | "no_such_window")
    ) {
        return true;
    }
    matches!(
        error.details["ax_error"].as_i64(),
        Some(code)
            if code == i64::from(policy::ax_code::CANNOT_COMPLETE)
                || code == i64::from(policy::ax_code::NOT_IMPLEMENTED)
                || code == i64::from(policy::ax_code::ATTRIBUTE_UNSUPPORTED)
                || code == i64::from(policy::ax_code::NO_VALUE)
    )
}

impl MacosAdapter {
    /// Like [`Self::check_occlusion`], but returns `Ok(None)` when a starting
    /// app has not created its window (or checked in to AX) yet, so `prepare`
    /// can hand off to `wait_for_app` instead of failing early. Minimized
    /// windows and dead processes still fail immediately. The caller notes the
    /// result once the app's accessibility is switched on.
    pub(super) async fn check_occlusion_for_prepare(
        &self,
        live: &Live,
    ) -> Result<Option<Occlusion>> {
        match self.read_occlusion(live).await {
            Ok(mut occlusion) => {
                self.prove_drawing(live, &mut occlusion).await;
                Ok(Some(occlusion))
            }
            Err(error) if is_window_not_ready(&error) => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub(super) async fn check_occlusion(&self, live: &Live) -> Result<Occlusion> {
        let mut occlusion = self.read_occlusion(live).await?;
        self.prove_drawing(live, &mut occlusion).await;
        self.note_occlusion(&occlusion);
        Ok(occlusion)
    }

    pub(super) async fn read_occlusion(&self, live: &Live) -> Result<Occlusion> {
        let stamp = live.app.stamp;
        let selector = live.target.window.clone();
        let bound_window_id = live.bound_window_id;
        let pauses = live.toolkit.pauses_when_occluded();
        #[cfg(test)]
        let test_covered = COVERED_FOR_TEST.lock().unwrap().contains(&self.key);
        let (covered, window) = ax::run(
            self.config.timeout(),
            "checking the target window",
            move |_| {
                let app = ax::application(stamp.pid);
                let window = match target_window_bound(&app, selector.as_ref(), bound_window_id) {
                    Ok(window) => window,
                    Err(_) if !pauses => return Ok((false, None)),
                    Err(error) => return Err(error),
                };
                reject_minimized(&window, "checking the target window")?;
                let numbered = |number: u32| input::Window {
                    pid: stamp.pid,
                    number: number as isize,
                };
                #[cfg(test)]
                if ax::fake::with(|_| ()).is_some() {
                    return Ok((test_covered, ax::window_id(&window).map(numbered)));
                }
                let frame = window_frame(&window)?;
                let number =
                    ax::window_id(&window).or_else(|| capture::window_number(stamp.pid, frame));
                let covers = number.map(capture::covers_above).unwrap_or_default();
                Ok((capture::fully_covered(frame, &covers), number.map(numbered)))
            },
        )
        .await?
        .map_err(|f| self.resolve(stamp, f))?;
        Ok(Occlusion {
            covered,
            pauses,
            window,
            ..Occlusion::default()
        })
    }

    /// Before an action: a covered app is made to draw, so that it handles
    /// the input like a visible one. The proof follows the action.
    pub(super) fn wake_covered(&self, live: &Live, occlusion: &Occlusion) {
        if occlusion.covered_flutter()
            && let Some(window) = occlusion.window
        {
            wake(self.key, window, &live.activation);
        }
    }

    pub(super) async fn prove_drawing(&self, live: &Live, occlusion: &mut Occlusion) {
        if !occlusion.covered_flutter() {
            return;
        }
        let Some(window) = occlusion.window else {
            occlusion.set_frame(Err("window_number_unknown"));
            return;
        };
        let address = Self::capture_address(live).unwrap_or(None);
        let frame = frame_while_covered(
            self.key,
            window,
            &live.activation,
            &mut *live.frames.lock().await,
            address.as_deref(),
        )
        .await;
        occlusion.set_frame(frame);
    }

    /// The app's own semantics, to compare the accessibility tree with. Asked
    /// for read-only: the app is neither activated nor made to draw.
    pub(super) async fn app_semantics(&self, live: &Live) -> Option<Semantics> {
        if live.toolkit != Toolkit::Flutter {
            return None;
        }
        let address = Self::capture_address(live).ok()??;
        let mut source = live.frames.lock().await;
        source
            .connect(live.app.stamp.pid, &address, CONNECT_LIMIT)
            .await
            .ok()?;
        source.semantics(SEMANTICS_LIMIT).await
    }

    /// Where the app itself places its semantics nodes, for the drawn
    /// pointer. Asked for read-only, like [`Self::app_semantics`].
    pub(super) async fn app_semantics_geometry(
        &self,
        live: &Live,
    ) -> Option<crate::semantics_geometry::SemanticsGeometry> {
        if live.toolkit != Toolkit::Flutter {
            return None;
        }
        let address = Self::capture_address(live).ok()??;
        let mut source = live.frames.lock().await;
        source
            .connect(live.app.stamp.pid, &address, CONNECT_LIMIT)
            .await
            .ok()?;
        source.semantics_geometry(SEMANTICS_GEOMETRY_LIMIT).await
    }

    /// Without the app's own frame events: a Flutter tree that was dropped
    /// and filled again was built by a frame drawn since. The rebuild voids
    /// earlier element refs, so only a snapshot may ask for it.
    pub(super) async fn prove_by_rebuilt_tree(
        &self,
        live: &mut Live,
        occlusion: &mut Occlusion,
    ) -> Result<()> {
        if !occlusion.needs_rebuilt_tree() {
            return Ok(());
        }
        let names = live.toolkit.ladder();
        match self.ladder(live, names, true, REBUILD_LIMIT).await {
            Err(error) if error.details["reason"] == "window_minimized" => return Err(error),
            Err(_) => occlusion.set_frame(Err("accessibility_tree_not_rebuilt")),
            Ok(ladder) => occlusion.accept_rebuilt_tree(&ladder),
        }
        Ok(())
    }

    pub(super) fn note_occlusion(&self, occlusion: &Occlusion) {
        if occlusion.stale() {
            self.note(json!({
                "window_occluded": "flutter_frames_may_pause",
                "stale": true,
                "visible_area": 0.0,
                "unproven": occlusion.unproven,
                "note": "the window is fully covered and no frame drawn since was observed; its frames and AX tree may show an earlier state",
            }));
        } else if occlusion.covered_flutter() {
            self.note(json!({
                "window_occluded": "covered",
                "stale": false,
                "visible_area": 0.0,
                "drawn_frame": occlusion.drawn_frame,
                "note": "the window is fully covered, and the app drew a new frame for this observation",
            }));
        } else if occlusion.covered {
            self.note(json!({
                "window_occluded": "covered",
                "stale": false,
                "visible_area": 0.0,
                "note": "the window is fully covered; cached accessibility reads are not reused and a snapshot does not count for resuming",
            }));
        }
    }
}
