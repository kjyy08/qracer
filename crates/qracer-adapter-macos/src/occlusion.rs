use super::*;

pub(super) fn reject_minimized(window: &CFRetained<AXUIElement>, what: &str) -> Step<()> {
    window_guard::checked(window, what, || Ok(()))
}

/// Whether the target window is fully covered by other windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) struct Occlusion {
    /// No part of the window is visible: cached reads are not reused and
    /// a snapshot does not count for resuming after a person's input.
    pub covered: bool,
    /// Covered, and the toolkit may stop drawing then (Flutter): the tree,
    /// screenshots and effects may be stale.
    pub stale: bool,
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
    /// windows and dead processes still fail immediately.
    pub(super) async fn check_occlusion_for_prepare(
        &self,
        live: &Live,
    ) -> Result<Option<Occlusion>> {
        match self.check_occlusion(live).await {
            Ok(occlusion) => Ok(Some(occlusion)),
            Err(error) if is_window_not_ready(&error) => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub(super) async fn check_occlusion(&self, live: &Live) -> Result<Occlusion> {
        let stamp = live.app.stamp;
        let selector = live.target.window.clone();
        let bound_window_id = live.bound_window_id;
        let pauses = live.toolkit.pauses_when_occluded();
        #[cfg(test)]
        let test_covered = COVERED_FOR_TEST.lock().unwrap().contains(&self.key);
        let covered = ax::run(
            self.config.timeout(),
            "checking the target window",
            move |_| {
                let app = ax::application(stamp.pid);
                let window = match target_window_bound(&app, selector.as_ref(), bound_window_id) {
                    Ok(window) => window,
                    Err(_) if !pauses => return Ok(false),
                    Err(error) => return Err(error),
                };
                reject_minimized(&window, "checking the target window")?;
                #[cfg(test)]
                if !pauses && ax::fake::with(|_| ()).is_some() {
                    return Ok(test_covered);
                }
                let frame = window_frame(&window)?;
                let number =
                    ax::window_id(&window).or_else(|| capture::window_number(stamp.pid, frame));
                let screens: Vec<_> = capture::screens_with_scale()
                    .into_iter()
                    .map(|(rect, _)| bounds(rect))
                    .collect();
                let covers: Vec<_> = number
                    .map(capture::covers_above)
                    .unwrap_or_default()
                    .into_iter()
                    .map(bounds)
                    .collect();
                Ok(visibility::visible_area(&bounds(frame), &screens, &covers) == 0.0)
            },
        )
        .await?
        .map_err(|f| self.resolve(stamp, f))?;
        let occlusion = Occlusion {
            covered,
            stale: covered && pauses,
        };
        if occlusion.stale {
            self.note(json!({
                "window_occluded": "flutter_frames_may_pause",
                "stale": true,
                "visible_area": 0.0,
                "note": "the window is fully covered; the freshness of its frames and AX tree is unverified",
            }));
        } else if covered {
            self.note(json!({
                "window_occluded": "covered",
                "stale": false,
                "visible_area": 0.0,
                "note": "the window is fully covered; cached accessibility reads are not reused and a snapshot does not count for resuming",
            }));
        }
        Ok(occlusion)
    }
}
