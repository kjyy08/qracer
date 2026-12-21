//! Protection intervals of a session, independent of recording.
//!
//! While a session is protected, new PNG captures are refused, an active
//! recording encodes black frames, and steps and snapshots are stored under
//! the privacy rules of `qracer_core::privacy`. Protection starts with
//! `protect start` (or `record mark --kind sensitive-start`), or by itself
//! when a private browsing window is seen, and lasts until `protect end`
//! or the end of the session, whether a recording is running or not.

use super::*;
use qracer_core::privacy::{self, Reason};

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProtectParams {
    session: SessionId,
    action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    label: Option<String>,
}

/// What this session knows about private browsing windows.
#[derive(Debug, Default)]
pub(super) struct PrivateWindow {
    /// A private window was seen and the warning was given.
    seen: bool,
    /// `protect end` ended a protection a private window had started: the
    /// user chose to go on, so the window does not protect again.
    released: bool,
}

/// Labels of protection marks are opaque ids, never free text.
pub(super) fn check_label(label: Option<&str>) -> Result<()> {
    if label.is_some_and(|s| {
        s.is_empty()
            || s.len() > 64
            || !s
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
    }) {
        return Err(Error::invalid_args(
            "mark labels must be opaque ids of at most 64 ASCII letters, digits, -, _, .",
        ));
    }
    Ok(())
}

impl Session {
    /// Records a `protect` step. The start is recorded before the session is
    /// protected, so the diagnostics collected until then stay; the end is
    /// recorded while it still is, so what the adapter collected during the
    /// interval (console text, for example) is withheld with it.
    fn record_protect(&mut self, action: &str, label: Option<&str>, via: &str) {
        let request =
            json!({"session": self.context.id, "action": action, "label": label, "via": via});
        let done: Result<()> = Ok(());
        self.record("protect", request, now(), &done, StepFields::default());
    }

    /// `protect start` and `record mark --kind sensitive-start`.
    /// An action left unfinished before either is recorded first, under the
    /// protection it was sent with.
    pub(super) fn start_protection(&mut self, label: Option<&str>, via: &str) {
        self.finish_interrupted_action();
        self.record_protect("start", label, via);
        self.begin_protection(Reason::Explicit, label);
    }

    /// `protect end` and `record mark --kind sensitive-end`.
    pub(super) fn finish_protection(&mut self, label: Option<&str>, via: &str) -> Vec<Reason> {
        self.finish_interrupted_action();
        self.record_protect("end", label, via);
        self.end_protection(label)
    }

    /// Starts protecting the session for `reason`.
    fn begin_protection(&mut self, reason: Reason, label: Option<&str>) {
        self.bundle.protect(reason);
        if let Some(recording) = &self.recording
            && recording.set_protected(true)
        {
            recording.event(json!({"kind":"sensitive-start", "label":label, "reason":reason}));
        }
    }

    /// Ends every protection and returns the reasons that were active.
    fn end_protection(&mut self, label: Option<&str>) -> Vec<Reason> {
        let released: Vec<Reason> = self.bundle.release().into_iter().collect();
        if released.contains(&Reason::PrivateWindow) {
            self.private_window.released = true;
        }
        if let Some(recording) = &self.recording
            && recording.set_protected(false)
        {
            recording.event(json!({"kind":"sensitive-end", "label":label}));
        }
        released
    }

    /// Protects the session when `root` shows a private browsing window,
    /// unless the user already ended such a protection. Warns once.
    pub(super) fn check_private_window(&mut self, root: &Node) {
        if !privacy::shows_private_window(root) {
            return;
        }
        let protect = !self.private_window.released;
        if !self.private_window.seen {
            self.private_window.seen = true;
            let mut warning = Warning::new(
                WarningCode::PrivateWindow,
                if protect {
                    "a private browsing window is open: the session is protected (no new PNG, black recording frames, text withheld from the evidence)"
                } else {
                    "a private browsing window is open, and protection was ended for it"
                },
            )
            .with_reason("private_window");
            if protect {
                warning = warning.with_hint(
                    "if this window holds nothing sensitive, run qracer protect end to go on unprotected",
                );
            }
            self.warnings.push(warning);
        }
        if protect {
            self.begin_protection(Reason::PrivateWindow, None);
        }
    }

    fn protection_reasons(&self) -> Vec<Reason> {
        self.bundle.protection().iter().copied().collect()
    }
}

impl SessionTable {
    pub(crate) async fn protect(&self, params: ProtectParams) -> Result<Value> {
        let handle = self.get(&params.session)?;
        let mut session = handle.lock().await;
        ensure_open(&session, &params.session)?;
        check_label(params.label.as_deref())?;
        let label = params.label.as_deref();
        let recording_protected =
            |session: &Session| session.recording.as_ref().is_some_and(|r| r.protected());
        let reply = match params.action.as_str() {
            "start" => {
                session.start_protection(label, "protect");
                json!({"state":"protected", "reasons":session.protection_reasons(), "recording_protected":recording_protected(&session)})
            }
            "end" => {
                let released = session.finish_protection(label, "protect");
                json!({"state":"unprotected", "released":released, "recording_protected":recording_protected(&session)})
            }
            "status" => {
                let reasons = session.protection_reasons();
                return Ok(json!({
                    "state": if reasons.is_empty() { "unprotected" } else { "protected" },
                    "reasons": reasons,
                    "recording_protected": recording_protected(&session),
                    "private_window": {"seen": session.private_window.seen, "released": session.private_window.released},
                }));
            }
            _ => {
                return Err(Error::invalid_args(
                    "protect action must be start, end, or status",
                ));
            }
        };
        Ok(reply)
    }
}
