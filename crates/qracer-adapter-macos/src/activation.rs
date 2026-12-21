use crate::input::{self, Window};
use qracer_core::Result;
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const ACTIVATION_SETTLE: Duration = Duration::from_millis(300);

#[derive(Debug, Default)]
struct ActivationState {
    steady: Option<Window>,
    last_window: Option<Window>,
    activations: u32,
    needs_restore: bool,
    closed: bool,
    #[cfg(test)]
    fake: bool,
}

/// Shared across async adapter calls and FIFO AX-thread jobs so a timeout,
/// user intervention, or cleanup never loses or duplicates a synthetic
/// deactivation.
#[derive(Debug, Clone, Default)]
pub struct ActivationTracker(Arc<Mutex<ActivationState>>);

impl ActivationTracker {
    #[cfg(test)]
    pub fn new_fake() -> Self {
        Self(Arc::new(Mutex::new(ActivationState {
            fake: true,
            ..Default::default()
        })))
    }

    #[cfg(test)]
    pub fn is_fake(&self) -> bool {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).fake
    }

    fn post_activation(fake: bool, window: Window, active: bool) -> Result<()> {
        let _ = fake;
        #[cfg(test)]
        if fake && crate::ax::fake::record_event("activation") {
            return Ok(());
        }
        input::synthetic_activation_post(window, active)
    }

    fn pause_after_post(fake: bool) {
        let _ = fake;
        #[cfg(test)]
        if fake {
            return;
        }
        input::synthetic_activation_pause();
    }

    pub fn steady(&self) -> Option<Window> {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).steady
    }

    pub fn last_window(&self) -> Option<Window> {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).last_window
    }

    pub fn has_pending_restore(&self) -> bool {
        let state = self.0.lock().unwrap_or_else(|p| p.into_inner());
        state.needs_restore || state.steady.is_some()
    }

    pub fn clear_steady(&self) {
        let mut state = self.0.lock().unwrap_or_else(|p| p.into_inner());
        state.steady = None;
        state.needs_restore = false;
    }

    /// Sends `AppKitDefined(1)` under the state lock and records the activation
    /// atomically unless cleanup has already closed the tracker.
    pub fn activate(&self, window: Window, steady: bool) -> Result<bool> {
        let fake = {
            let mut state = self.0.lock().unwrap_or_else(|p| p.into_inner());
            if state.closed {
                return Ok(false);
            }
            #[cfg(test)]
            let fake = state.fake;
            #[cfg(not(test))]
            let fake = false;
            Self::post_activation(fake, window, true)?;
            state.last_window = Some(window);
            state.activations += 1;
            state.needs_restore = true;
            if steady {
                state.steady = Some(window);
            }
            fake
        };
        Self::pause_after_post(fake);
        Ok(true)
    }

    /// Deactivates `window` once if still active/pending restore and not frontmost.
    /// Safe to call from any thread; idempotent so cleanup never duplicates it.
    pub fn deactivate_window(&self, window: Window, frontmost: Option<i32>) -> bool {
        let mut posted = false;
        let (ok, fake) = {
            let mut state = self.0.lock().unwrap_or_else(|p| p.into_inner());
            if !state.needs_restore && state.steady != Some(window) {
                return true;
            }
            #[cfg(test)]
            let fake = state.fake;
            #[cfg(not(test))]
            let fake = false;
            if frontmost == Some(window.pid) {
                if state.steady == Some(window) {
                    state.steady = None;
                }
                if state.last_window == Some(window) || state.steady.is_none() {
                    state.needs_restore = false;
                }
                (true, fake)
            } else {
                let ok = Self::post_activation(fake, window, false).is_ok();
                if ok {
                    posted = true;
                    if state.steady == Some(window) {
                        state.steady = None;
                    }
                    if state.last_window == Some(window) || state.steady.is_none() {
                        state.needs_restore = false;
                    }
                }
                (ok, fake)
            }
        };
        if posted {
            Self::pause_after_post(fake);
        }
        ok
    }

    /// Immediately deactivates a held steady activation (e.g. on user intervention)
    /// unless the target app is now frontmost, and clears pending cleanup restore.
    pub fn release_steady(&self, frontmost: Option<i32>) {
        let mut posted = false;
        let fake = {
            let mut state = self.0.lock().unwrap_or_else(|p| p.into_inner());
            let Some(window) = state.steady else {
                return;
            };
            #[cfg(test)]
            let fake = state.fake;
            #[cfg(not(test))]
            let fake = false;
            if frontmost == Some(window.pid) {
                state.steady = None;
                state.needs_restore = false;
            } else if Self::post_activation(fake, window, false).is_ok() {
                posted = true;
                state.steady = None;
                state.needs_restore = false;
            }
            fake
        };
        if posted {
            Self::pause_after_post(fake);
        }
    }

    /// Marks the session closing and synchronously deactivates any pending
    /// synthetic activation without waiting behind a blocked AX queue.
    pub fn restore_for_cleanup(&self, frontmost: Option<i32>) -> Option<(u32, &'static str, bool)> {
        let mut posted = false;
        let (outcome, fake) = {
            let mut state = self.0.lock().unwrap_or_else(|p| p.into_inner());
            state.closed = true;
            if !state.needs_restore && state.steady.is_none() {
                return None;
            }
            let window = state.steady.or(state.last_window)?;
            let activations = state.activations;
            #[cfg(test)]
            let fake = state.fake;
            #[cfg(not(test))]
            let fake = false;
            if frontmost == Some(window.pid) {
                state.steady = None;
                state.needs_restore = false;
                (Some((activations, "frontmost", true)), fake)
            } else {
                let ok = Self::post_activation(fake, window, false).is_ok();
                if ok {
                    posted = true;
                    state.steady = None;
                    state.needs_restore = false;
                }
                (Some((activations, "inactive", ok)), fake)
            }
        };
        if posted {
            Self::pause_after_post(fake);
        }
        outcome
    }

    #[cfg(test)]
    pub fn set_for_test(
        &self,
        last_window: Option<Window>,
        activations: u32,
        steady: Option<Window>,
    ) {
        let mut state = self.0.lock().unwrap_or_else(|p| p.into_inner());
        state.last_window = last_window;
        state.activations = activations;
        state.steady = steady;
        state.needs_restore = last_window.is_some() && (activations > 0 || steady.is_some());
        state.closed = false;
    }
}

pub struct ActivationGuard {
    window: Option<Window>,
    settle: Duration,
    acknowledged: bool,
    keep: bool,
    check_frontmost_on_drop: bool,
    tracker: Option<ActivationTracker>,
}

impl ActivationGuard {
    pub fn immediate(window: Option<Window>) -> Result<Self> {
        if let Some(window) = window {
            input::synthetic_activation(window, true)?;
        }
        Ok(Self {
            window,
            settle: Duration::ZERO,
            acknowledged: false,
            keep: false,
            check_frontmost_on_drop: false,
            tracker: None,
        })
    }

    /// Activates `window` if given, recording it in `tracker` atomically so a
    /// short-timeout cleanup still restores it synchronously before returning.
    pub fn track(
        window: Option<Window>,
        steady: bool,
        tracker: Option<ActivationTracker>,
    ) -> Result<Self> {
        let active_window = match (window, &tracker) {
            (Some(window), Some(tracker)) => {
                if tracker.activate(window, steady)? {
                    Some(window)
                } else {
                    None
                }
            }
            (Some(window), None) => {
                input::synthetic_activation(window, true)?;
                Some(window)
            }
            (None, _) => None,
        };
        Ok(Self {
            window: active_window,
            settle: ACTIVATION_SETTLE,
            acknowledged: false,
            keep: false,
            check_frontmost_on_drop: steady,
            tracker,
        })
    }

    /// Guards an already-held steady activation without re-sending
    /// `AppKitDefined(1)`; if not kept on success (e.g. interrupted by a person),
    /// drops by immediately deactivating the window when it is not frontmost.
    pub fn held(window: Window, tracker: Option<ActivationTracker>) -> Self {
        Self {
            window: Some(window),
            settle: Duration::ZERO,
            acknowledged: true,
            keep: false,
            check_frontmost_on_drop: true,
            tracker,
        }
    }

    pub fn acknowledge(&mut self) {
        self.acknowledged = true;
    }

    pub fn keep_active(&mut self) {
        self.keep = true;
    }
}

impl Drop for ActivationGuard {
    fn drop(&mut self) {
        if self.keep {
            return;
        }
        if let Some(window) = self.window {
            let frontmost = if self.check_frontmost_on_drop {
                crate::guard::frontmost_now()
            } else {
                None
            };
            let skip_frontmost = frontmost == Some(window.pid);
            if !skip_frontmost && !self.acknowledged && !self.settle.is_zero() {
                std::thread::sleep(self.settle);
            }
            if let Some(tracker) = &self.tracker {
                tracker.deactivate_window(window, frontmost);
            } else if !skip_frontmost {
                let _ = input::synthetic_activation(window, false);
            }
        }
    }
}
