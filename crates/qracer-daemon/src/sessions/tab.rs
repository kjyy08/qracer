use qracer_core::adapter::TabRequest;
use qracer_core::protocol::{TabParams, TabReply};

use super::*;

impl SessionTable {
    /// Lists the tabs and popups of a session's target and, when asked,
    /// moves the session to one of them. A move makes every earlier ref and
    /// screenshot stale: they describe a page later calls no longer reach.
    pub async fn tab(&self, params: TabParams) -> Result<TabReply> {
        let handle = self.get(&params.session)?;
        let mut session = handle.lock().await;
        ensure_open(&session, &params.session)?;
        session.finish_interrupted_action();
        let request = serde_json::to_value(&params).unwrap_or_default();
        let ts_start = now();
        let step_started = Instant::now();
        // A recording keeps capturing the page it started on, so a switch
        // would put the actions on one tab over the video of another. The
        // adapter is not called; listing stays allowed.
        let recording = session.recording.as_ref().is_some_and(|r| r.is_active());
        let result = if params.switch.is_some() && recording {
            Err(switch_while_recording())
        } else {
            session
                .adapter
                .tabs(TabRequest {
                    session: session.context.clone(),
                    state: session.state.clone(),
                    switch: params.switch.clone(),
                    focus_policy: FocusPolicy::from_allow_foreground(params.allow_foreground),
                })
                .await
        };
        if result.is_ok() && params.switch.is_some() {
            session.moved_target();
        }
        let generation = session.observation.generation();
        let timing_ms = json!({"total": step_started.elapsed().as_millis() as u64});
        let detail = match result.as_ref().ok().map(|report| json!(report)) {
            Some(mut value) => {
                if let Some(map) = value.as_object_mut() {
                    map.insert("timing_ms".into(), timing_ms.clone());
                }
                Some(value)
            }
            None => Some(json!({"timing_ms": timing_ms})),
        };
        let step = session.step(
            "tab",
            request,
            ts_start,
            &result,
            StepFields {
                generation: Some(generation),
                foreground_switched: result.as_ref().ok().map(|report| report.activated),
                detail,
                ..StepFields::default()
            },
        );
        let seq = step.seq;
        session.write(step);
        let report = result?;
        Ok(TabReply {
            session: params.session,
            tabs: report.tabs,
            active: report.active,
            activated: report.activated,
            generation,
            seq,
            timing_ms: Some(timing_ms),
        })
    }
}

/// `tab --switch` while the session records.
fn switch_while_recording() -> Error {
    Error::invalid_args(
        "the session is recording the tab it started on; stop the recording (qracer record stop) before switching tabs",
    )
    .with_details(json!({
        "reason": "tab_switch_while_recording",
        "next": ["record stop", "tab --switch"],
    }))
    .before_dispatch()
}

impl Session {
    /// Later calls reach another page: refs, the diff baseline and
    /// screenshot points of the old one must not be applied to it.
    pub(super) fn moved_target(&mut self) {
        self.observation.moved();
        self.last_tree = None;
        self.invalidate_shot();
    }
}
