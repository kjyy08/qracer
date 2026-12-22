//! Pausing automation while a person uses the target app.
//!
//! A person's press, scroll, key or modifier that reaches the target app
//! pauses the session: no further input is sent to the app until a snapshot
//! that started after the last such event finished and the agent resumed
//! explicitly. Input a person gives to another app never pauses the session.
//!
//! Pointer moves, button releases and drag steps do not count on their own:
//! every interaction with the app starts with a press, a scroll or a key,
//! and a drag that started in another app may pass over the target.
//!
//! The event stream itself is read on macOS (see `guard.rs`); this module
//! only judges events and keeps the per-session state, so its rules are
//! tested on every OS.

use std::collections::BTreeMap;
use std::sync::Mutex;

use qracer_core::{Error, ErrorCode, Result};
use serde_json::{Value, json};

/// The kind of a person's input that can start an interaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserInput {
    /// Any mouse button pressed.
    Press,
    /// Scroll wheel or trackpad scroll.
    Scroll,
    /// A key pressed.
    Key,
    /// A modifier key pressed or released.
    Modifier,
}

impl UserInput {
    pub fn as_str(self) -> &'static str {
        match self {
            UserInput::Press => "press",
            UserInput::Scroll => "scroll",
            UserInput::Key => "key",
            UserInput::Modifier => "modifier",
        }
    }

    fn pointer(self) -> bool {
        matches!(self, UserInput::Press | UserInput::Scroll)
    }
}

/// One input event that did not come from this process.
#[derive(Debug, Clone, PartialEq)]
pub struct UserEvent {
    /// Increasing number of the event in this process's stream.
    pub seq: u64,
    pub kind: UserInput,
    /// Global screen point (top-left origin).
    pub at: (f64, f64),
    /// The window under the pointer, as the window server reported it.
    pub window: Option<u32>,
    /// The process the event was routed to, when the event says so.
    pub target_pid: Option<i32>,
    pub unix_ms: u64,
}

/// Which process owns the window an event happened over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Owner {
    Pid(i32),
    Unknown,
}

/// What an event is judged against.
pub struct Context<'a> {
    pub target: i32,
    /// The app with the keyboard focus, when known.
    pub frontmost: Option<i32>,
    /// The owner of the window a pointer event happened over.
    pub owner: &'a dyn Fn(&UserEvent) -> Owner,
}

/// Why `event` reached the target app, or `None` when it went to another
/// app. Unknown owners count as the target: a pause only stops qracer, it
/// never touches the person's input.
///
/// A pointer event over the target's window counts; one over another app's
/// window the event names, still open, does not, whatever process it was
/// routed to. Without such a window (none named, or the named one is gone)
/// the process it was routed to decides over the window at the point.
pub fn reaches_target(event: &UserEvent, context: &Context) -> Option<&'static str> {
    if event.kind.pointer() {
        return match (context.owner)(event) {
            Owner::Pid(pid) if pid == context.target => Some("pointer_over_target_window"),
            Owner::Pid(_) if event.window.is_some() => None,
            Owner::Pid(_) if event.target_pid == Some(context.target) => {
                Some("pointer_routed_to_target")
            }
            Owner::Pid(_) => None,
            Owner::Unknown => match event.target_pid {
                Some(pid) if pid == context.target => Some("pointer_routed_to_target"),
                Some(_) => None,
                None => Some("pointer_owner_unknown"),
            },
        };
    }
    match (event.target_pid, context.frontmost) {
        (Some(pid), _) if pid == context.target => Some("keyboard_routed_to_target"),
        (Some(_), _) => None,
        (None, Some(front)) if front == context.target => Some("keyboard_focus_on_target"),
        (None, Some(_)) => None,
        (None, None) => Some("keyboard_owner_unknown"),
    }
}

/// The evidence for the first of `events` that reached the target, with
/// how many did; `None` when none did.
pub fn judge(events: &[UserEvent], context: &Context) -> Option<Value> {
    let mut reached = events
        .iter()
        .filter_map(|event| reaches_target(event, context).map(|basis| (event, basis)));
    let (first, basis) = reached.next()?;
    let more = reached.count();
    Some(json!({
        "kind": first.kind.as_str(),
        "basis": basis,
        "seq": first.seq,
        "at": {"x": first.at.0, "y": first.at.1},
        "window": first.window,
        "unix_ms": first.unix_ms,
        "events": 1 + more,
        "frontmost": context.frontmost,
    }))
}

/// A paused session.
#[derive(Debug, Clone, PartialEq)]
pub struct Pause {
    /// Changes with every intervention, so an observation that started
    /// before the latest one does not count.
    pub epoch: u64,
    pub evidence: Value,
    pub interventions: u32,
    /// The snapshot generation that observed the app after the latest
    /// intervention.
    pub observed: Option<u64>,
    pub covered: Option<u64>,
}

/// The pause state of one session.
#[derive(Debug, Clone, PartialEq)]
pub struct Tracker {
    pub pid: i32,
    /// The next event sequence number not yet judged.
    cursor: u64,
    epoch: u64,
    pause: Option<Pause>,
}

impl Tracker {
    pub fn new(pid: i32, cursor: u64) -> Self {
        Tracker {
            pid,
            cursor,
            epoch: 0,
            pause: None,
        }
    }

    pub fn cursor(&self) -> u64 {
        self.cursor
    }

    pub fn advance(&mut self, next: u64) {
        self.cursor = self.cursor.max(next);
    }

    pub fn paused(&self) -> Option<&Pause> {
        self.pause.as_ref()
    }

    /// Pauses the session, or keeps it paused and forgets the observation
    /// made before this intervention.
    pub fn interrupt(&mut self, evidence: Value) {
        self.epoch += 1;
        let interventions = self.pause.as_ref().map_or(0, |p| p.interventions) + 1;
        self.pause = Some(Pause {
            epoch: self.epoch,
            evidence,
            interventions,
            observed: None,
            covered: None,
        });
    }

    /// Taken when an observation starts; pass it to [`Tracker::observed`]
    /// when it finished.
    pub fn observation_token(&self) -> u64 {
        self.epoch
    }

    /// Records that snapshot `generation`, started with `token`, observed
    /// the app. True when it counts for the pause.
    pub fn observed(&mut self, token: u64, generation: u64) -> bool {
        match self.pause.as_mut() {
            Some(pause) if pause.epoch == token => {
                pause.observed = Some(generation);
                true
            }
            _ => false,
        }
    }

    pub fn covered(&mut self, token: u64, generation: u64) {
        if let Some(pause) = self.pause.as_mut().filter(|p| p.epoch == token) {
            pause.covered = Some(generation);
        }
    }

    /// Ends the pause. Refused until a snapshot observed the app after the
    /// latest intervention; a session that is not paused stays as it is.
    pub fn resume(&mut self) -> Result<Value> {
        let Some(pause) = &self.pause else {
            return Ok(json!({"resumed": false, "paused": false}));
        };
        let Some(generation) = pause.observed else {
            let message = if pause.covered.is_some() {
                "the latest snapshot does not count because the target window was covered and no frame drawn since the person's input was proven; see its `observation_stale` warning"
            } else {
                "a person used the target app after the latest snapshot; take a snapshot, then resume"
            };
            let mut details = json!({
                "reason": "resume_needs_snapshot",
                "intervention": pause.evidence,
                "interventions": pause.interventions,
                "next": ["snapshot", "resume"],
            });
            if let Some(latest) = uncounted(pause) {
                details["latest_snapshot"] = latest;
            }
            return Err(Error::new(ErrorCode::StaleRef, message).with_details(details));
        };
        let done = json!({
            "resumed": true,
            "paused": false,
            "observed_generation": generation,
            "intervention": pause.evidence,
            "interventions": pause.interventions,
        });
        self.pause = None;
        Ok(done)
    }

    /// Refuses an action while paused, before anything is sent.
    pub fn refuse_act(&self) -> Result<()> {
        match &self.pause {
            None => Ok(()),
            Some(pause) => Err(paused_error(pause).before_dispatch()),
        }
    }
}

fn paused_error(pause: &Pause) -> Error {
    let mut details = json!({
        "reason": "user_intervention_paused",
        "intervention": pause.evidence,
        "interventions": pause.interventions,
        "observed_generation": pause.observed,
        "next": if pause.observed.is_some() { json!(["resume"]) } else { json!(["snapshot", "resume"]) },
    });
    if let Some(latest) = uncounted(pause) {
        details["latest_snapshot"] = latest;
    }
    Error::adapter_failed(
        "automation is paused because a person used the target app; take a snapshot, then run qracer resume",
    )
    .with_details(details)
}

fn uncounted(pause: &Pause) -> Option<Value> {
    match (pause.observed, pause.covered) {
        (None, Some(generation)) => Some(json!({
            "generation": generation,
            "counts_for_resume": false,
            "basis": "window_covered",
        })),
        _ => None,
    }
}

/// A person used the target app while qracer was sending input; the
/// sender stopped. The caller adds whether anything was sent.
pub fn interrupted_error(evidence: &Value) -> Error {
    Error::adapter_failed(
        "a person used the target app while qracer was sending input; the rest was not sent",
    )
    .with_details(json!({
        "reason": "user_intervention",
        "intervention": evidence,
        "next": ["snapshot", "resume"],
    }))
}

/// A person used the target app right after the action was sent, so its
/// effect cannot be told apart from theirs.
pub fn after_action_error(evidence: &Value) -> Error {
    Error::adapter_failed(
        "a person used the target app right after the action was sent; its result cannot be attributed",
    )
    .with_details(json!({
        "reason": "user_intervention",
        "intervention": evidence,
        "action_dispatched": true,
        "phase": "after_action",
        "retry": "observe_only",
        "next": ["snapshot", "resume"],
    }))
}

/// Session key → its tracker, shared by the async side and the thread that
/// sends input.
static SESSIONS: Mutex<BTreeMap<u64, Tracker>> = Mutex::new(BTreeMap::new());

fn sessions() -> std::sync::MutexGuard<'static, BTreeMap<u64, Tracker>> {
    SESSIONS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Starts tracking session `key` for app `pid`; events before `cursor` are
/// never judged.
pub fn register(key: u64, pid: i32, cursor: u64) {
    sessions().insert(key, Tracker::new(pid, cursor));
}

pub fn forget(key: u64) {
    sessions().remove(&key);
}

/// Runs `f` on the tracker of session `key`, if it is tracked.
pub fn with<T>(key: u64, f: impl FnOnce(&mut Tracker) -> T) -> Option<T> {
    sessions().get_mut(&key).map(f)
}

/// The evidence of a pause of any session on app `pid`.
pub fn pid_paused(pid: i32) -> Option<Value> {
    sessions()
        .values()
        .filter(|t| t.pid == pid)
        .find_map(|t| t.pause.as_ref().map(|p| p.evidence.clone()))
}

/// The error for input to a paused app outside a gated action: any of the
/// app's sessions being paused is enough.
pub fn pid_paused_error(pid: i32) -> Option<Error> {
    sessions()
        .values()
        .filter(|t| t.pid == pid)
        .find_map(|t| t.pause.as_ref().map(paused_error))
}

#[cfg(test)]
mod tests {
    use super::*;

    const TARGET: i32 = 400;
    const OTHER: i32 = 500;

    fn event(kind: UserInput, window: Option<u32>, target_pid: Option<i32>) -> UserEvent {
        UserEvent {
            seq: 7,
            kind,
            at: (10.0, 20.0),
            window,
            target_pid,
            unix_ms: 1,
        }
    }

    fn owners(event: &UserEvent) -> Owner {
        match event.window {
            Some(1) => Owner::Pid(TARGET),
            Some(2) => Owner::Pid(OTHER),
            _ => Owner::Unknown,
        }
    }

    fn context(frontmost: Option<i32>) -> Context<'static> {
        Context {
            target: TARGET,
            frontmost,
            owner: &owners,
        }
    }

    #[test]
    fn input_to_another_app_never_pauses_the_target() {
        let other = context(Some(OTHER));
        for kind in [UserInput::Press, UserInput::Scroll] {
            assert_eq!(reaches_target(&event(kind, Some(2), None), &other), None);
        }
        for kind in [UserInput::Key, UserInput::Modifier] {
            assert_eq!(reaches_target(&event(kind, None, None), &other), None);
            assert_eq!(
                reaches_target(&event(kind, None, Some(OTHER)), &context(Some(TARGET))),
                None,
                "the routed process wins over a stale frontmost reading"
            );
        }
        let events = [
            event(UserInput::Press, Some(2), None),
            event(UserInput::Key, None, None),
        ];
        assert_eq!(judge(&events, &other), None);
    }

    #[test]
    fn input_that_reaches_the_target_is_named_with_its_basis() {
        let front = context(Some(TARGET));
        assert_eq!(
            reaches_target(
                &event(UserInput::Press, Some(1), None),
                &context(Some(OTHER))
            ),
            Some("pointer_over_target_window"),
            "a click on the target counts even while another app is frontmost"
        );
        assert_eq!(
            reaches_target(&event(UserInput::Key, None, None), &front),
            Some("keyboard_focus_on_target")
        );
        assert_eq!(
            reaches_target(
                &event(UserInput::Modifier, None, Some(TARGET)),
                &context(None)
            ),
            Some("keyboard_routed_to_target")
        );
        let events = [
            event(UserInput::Press, Some(2), None),
            UserEvent {
                seq: 9,
                ..event(UserInput::Scroll, Some(1), None)
            },
            UserEvent {
                seq: 10,
                ..event(UserInput::Key, None, None)
            },
        ];
        let evidence = judge(&events, &front).unwrap();
        assert_eq!(evidence["seq"], 9);
        assert_eq!(evidence["kind"], "scroll");
        assert_eq!(evidence["events"], 2);
    }

    fn owners_with_point(event: &UserEvent) -> Owner {
        match event.window {
            None => Owner::Pid(OTHER),
            Some(_) => owners(event),
        }
    }

    /// Harm if it fails: a click on another app right after the target was frontmost pauses the session.
    #[test]
    fn a_pointer_on_another_apps_open_window_never_counts_for_a_stale_routed_pid() {
        // The target was frontmost; the person clicked another app's window.
        for kind in [UserInput::Press, UserInput::Scroll] {
            assert_eq!(
                reaches_target(&event(kind, Some(2), Some(TARGET)), &context(Some(TARGET))),
                None,
                "{kind:?}"
            );
        }
    }

    /// Harm if it fails: a person's click that closed a target window goes unnoticed and qracer keeps acting.
    #[test]
    fn a_pointer_routed_to_the_target_counts_when_its_window_is_gone() {
        assert_eq!(
            reaches_target(
                &event(UserInput::Press, Some(3), Some(TARGET)),
                &context(Some(OTHER))
            ),
            Some("pointer_routed_to_target")
        );
        assert_eq!(
            reaches_target(
                &event(UserInput::Press, Some(3), Some(OTHER)),
                &context(Some(OTHER))
            ),
            None
        );
    }

    /// Harm if it fails: a person's click on the target while another app is frontmost goes unnoticed.
    #[test]
    fn a_pointer_on_the_targets_inactive_window_counts() {
        for routed in [None, Some(OTHER)] {
            assert_eq!(
                reaches_target(
                    &event(UserInput::Press, Some(1), routed),
                    &context(Some(OTHER))
                ),
                Some("pointer_over_target_window"),
                "{routed:?}"
            );
        }
    }

    /// Harm if it fails: an event routed to the target without a window number goes unnoticed.
    #[test]
    fn without_a_window_number_the_routed_pid_wins_over_the_window_at_the_point() {
        let context = Context {
            target: TARGET,
            frontmost: Some(OTHER),
            owner: &owners_with_point,
        };
        assert_eq!(
            reaches_target(&event(UserInput::Press, None, Some(TARGET)), &context),
            Some("pointer_routed_to_target")
        );
        assert_eq!(
            reaches_target(&event(UserInput::Press, None, Some(OTHER)), &context),
            None
        );
    }

    #[test]
    fn any_paused_session_of_an_app_stops_input_to_it() {
        let pid = 0x7fff_fe10;
        let (first, second) = (u64::MAX - 400, u64::MAX - 401);
        register(first, pid, 0);
        register(second, pid, 0);
        assert!(pid_paused(pid).is_none() && pid_paused_error(pid).is_none());
        // Whichever of the two comes first, the paused one is found.
        for key in [first, second] {
            with(key, |t| t.interrupt(json!({"kind": "press"})));
            assert_eq!(pid_paused(pid).unwrap()["kind"], "press", "{key}");
            assert_eq!(
                pid_paused_error(pid).unwrap().details["reason"],
                "user_intervention_paused"
            );
            with(key, |t| {
                t.observed(t.observation_token(), 1);
                t.resume().unwrap();
            });
            assert!(pid_paused(pid).is_none());
        }
        forget(first);
        forget(second);
    }

    #[test]
    fn unknown_owners_pause_rather_than_guess() {
        assert_eq!(
            reaches_target(&event(UserInput::Press, None, None), &context(Some(OTHER))),
            Some("pointer_owner_unknown")
        );
        assert_eq!(
            reaches_target(&event(UserInput::Key, None, None), &context(None)),
            Some("keyboard_owner_unknown")
        );
        assert_eq!(
            reaches_target(&event(UserInput::Press, None, Some(OTHER)), &context(None)),
            None
        );
    }

    #[test]
    fn a_pause_holds_until_a_later_snapshot_and_an_explicit_resume() {
        let mut tracker = Tracker::new(TARGET, 0);
        assert!(tracker.refuse_act().is_ok());
        assert_eq!(tracker.resume().unwrap()["resumed"], false);

        let before = tracker.observation_token();
        tracker.interrupt(json!({"kind": "press"}));
        let refused = tracker.refuse_act().unwrap_err();
        assert_eq!(refused.details["reason"], "user_intervention_paused");
        assert_eq!(refused.details["action_dispatched"], false);
        assert_eq!(refused.details["next"], json!(["snapshot", "resume"]));

        assert!(
            !tracker.observed(before, 3),
            "a snapshot that started before the intervention does not count"
        );
        let early = tracker.resume().unwrap_err();
        assert_eq!(early.code, ErrorCode::StaleRef);
        assert_eq!(early.details["reason"], "resume_needs_snapshot");
        assert!(early.details.get("latest_snapshot").is_none());
        assert!(tracker.refuse_act().is_err());

        tracker.covered(before, 3);
        assert!(tracker.paused().unwrap().covered.is_none());
        tracker.covered(tracker.observation_token(), 4);
        let covered = tracker.resume().unwrap_err();
        assert_eq!(covered.details["reason"], "resume_needs_snapshot");
        assert_eq!(
            covered.details["latest_snapshot"],
            json!({"generation": 4, "counts_for_resume": false, "basis": "window_covered"})
        );
        assert!(
            covered.message.contains("window was covered"),
            "{}",
            covered.message
        );
        assert_eq!(
            tracker.refuse_act().unwrap_err().details["latest_snapshot"]["basis"],
            "window_covered"
        );

        let token = tracker.observation_token();
        tracker.interrupt(json!({"kind": "key"}));
        assert!(tracker.paused().unwrap().covered.is_none());
        assert!(
            !tracker.observed(token, 4),
            "a second intervention during the snapshot voids it"
        );
        let token = tracker.observation_token();
        assert!(tracker.observed(token, 5));
        assert_eq!(
            tracker.refuse_act().unwrap_err().details["next"],
            json!(["resume"]),
            "observing alone does not resume"
        );
        let resumed = tracker.resume().unwrap();
        assert_eq!(resumed["observed_generation"], 5);
        assert_eq!(resumed["interventions"], 2);
        assert!(tracker.refuse_act().is_ok());
    }

    #[test]
    fn a_paused_app_is_refused_for_every_session_on_it() {
        register(u64::MAX - 1, TARGET + 1000, 5);
        assert!(pid_paused(TARGET + 1000).is_none());
        with(u64::MAX - 1, |t| t.interrupt(json!({"kind": "press"})));
        assert_eq!(pid_paused(TARGET + 1000).unwrap()["kind"], "press");
        assert!(pid_paused_error(TARGET + 1000).is_some());
        assert!(pid_paused(TARGET + 1001).is_none());
        forget(u64::MAX - 1);
        assert!(pid_paused(TARGET + 1000).is_none());
    }
}
