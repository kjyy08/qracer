use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{Error, Warning};
use crate::adapter::{ActionOp, AdapterInfo, Bounds, InputClass, TargetIdentity, TargetProfile};
use crate::evidence::Summary;
use crate::session::{SessionId, ShotPoint};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WaitForAppReport {
    pub attempts: u32,
    pub waited_ms: u64,
    pub limit_ms: u64,
    pub window_ready: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PrepareReply {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preflight: Option<Value>,
    pub session: SessionId,
    pub adapter: AdapterInfo,
    pub target: TargetIdentity,
    pub evidence_dir: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_profile: Option<TargetProfile>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_for_app: Option<WaitForAppReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prepare_defaults: Option<Value>,
    /// The sandbox the session is bound to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<crate::sandbox::SandboxSummary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<Warning>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timing_ms: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SnapshotReply {
    pub session: SessionId,
    pub generation: u64,
    pub truncated: bool,
    pub content_nodes: usize,
    pub menubar_nodes: usize,
    pub artifacts: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff: Option<Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<Warning>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timing_ms: Option<Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SettleLimitScope {
    ReobservationWindow,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettleReport {
    pub attempts: u32,
    pub elapsed_ms: u64,
    pub within_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_scope: Option<SettleLimitScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observation_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overrun_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConditionReply {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostics: Option<crate::condition::ConditionDiagnostic>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_at: Option<String>,
    #[serde(default)]
    pub met: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched: Option<Vec<String>>,
    pub generation: u64,
    pub settle: SettleReport,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<Error>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
}

impl ConditionReply {
    pub fn is_met(&self) -> bool {
        self.met == Some(true)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WaitReply {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reobservation: Option<Value>,
    pub session: SessionId,
    #[serde(flatten)]
    pub condition: ConditionReply,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<Warning>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timing_ms: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActReply {
    pub session: SessionId,
    pub op: ActionOp,
    pub input_class: InputClass,
    pub foreground_switched: bool,
    pub focus_change_observed: Option<bool>,
    pub detail: Value,
    pub generation: u64,
    #[serde(default, rename = "ref", skip_serializing_if = "Option::is_none")]
    pub element_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<ShotPoint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<ShotPoint>,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub resolved: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expect: Option<ConditionReply>,
    pub verification: Value,
    pub seq: u64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub require_effect: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_path: Option<crate::adapter::InputMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<Warning>,
}

impl ActReply {
    pub fn verdict(&self) -> Option<&str> {
        self.verification["verdict"].as_str()
    }

    pub fn effect(&self) -> Option<&str> {
        self.verification["effect"].as_str()
    }

    pub fn effect_missing(&self) -> bool {
        self.require_effect
            && self.verdict() != Some("verified")
            && self.effect() != Some("changed")
    }
}

/// `act_batch` reply: one `act` step for the whole batch.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActBatchReply {
    pub session: SessionId,
    pub seq: u64,
    pub count: usize,
    pub dispatched_count: usize,
    /// What each delivered entry did and when, in milliseconds from the
    /// start of the batch.
    pub steps: Vec<Value>,
    pub input_class: InputClass,
    pub foreground_switched: bool,
    pub focus_change_observed: Option<bool>,
    pub detail: Value,
    pub generation: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expect: Option<ConditionReply>,
    pub verification: Value,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub require_effect: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<Warning>,
}

impl ActBatchReply {
    pub fn verdict(&self) -> Option<&str> {
        self.verification["verdict"].as_str()
    }

    pub fn effect(&self) -> Option<&str> {
        self.verification["effect"].as_str()
    }

    pub fn effect_missing(&self) -> bool {
        self.require_effect
            && self.verdict() != Some("verified")
            && self.effect() != Some("changed")
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ShotMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture: Option<crate::adapter::CaptureInfo>,
    pub id: String,
    pub width: u32,
    pub height: u32,
    pub scale: Option<f64>,
    pub window: Option<Bounds>,
    pub region: Option<Bounds>,
    pub taken_at: String,
    pub generation: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unchanged_since: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub annotated: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ShotReply {
    pub session: SessionId,
    pub path: String,
    pub bytes: u64,
    pub sha256: String,
    #[serde(flatten)]
    pub meta: ShotMeta,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copied_to: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<Warning>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timing_ms: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TabReply {
    pub session: SessionId,
    pub tabs: Vec<crate::adapter::TabInfo>,
    pub active: String,
    #[serde(default)]
    pub activated: bool,
    /// Observation generation after the call. A switch raises it, so refs and
    /// screenshots taken before are stale.
    pub generation: u64,
    pub seq: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timing_ms: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CleanupEntry {
    pub session: SessionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recording: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_dir: Option<String>,
    #[serde(default)]
    pub summary: Option<Summary>,
    #[serde(default)]
    pub already_closed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub released: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub restored: Vec<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<Error>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_error: Option<Error>,
    /// The sandbox this session owned, ended with it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<crate::sandbox::SandboxDownEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timing_ms: Option<Value>,
}

impl CleanupEntry {
    pub fn closed(session: SessionId, evidence_dir: String, summary: Option<Summary>) -> Self {
        CleanupEntry {
            session,
            recording: None,
            evidence_dir: Some(evidence_dir),
            summary,
            already_closed: false,
            released: None,
            restored: Vec::new(),
            error: None,
            evidence_error: None,
            sandbox: None,
            timing_ms: None,
        }
    }

    pub fn failed(session: SessionId, error: Error) -> Self {
        CleanupEntry {
            evidence_dir: None,
            error: Some(error),
            ..CleanupEntry::closed(session, String::new(), None)
        }
    }

    pub fn has_error(&self) -> bool {
        self.error.is_some() || self.evidence_error.is_some()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CleanupReply {
    pub sessions: Vec<CleanupEntry>,
}

/// `resume`: whether a pause ended. `supported: false` when the adapter
/// never pauses for a person's input.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResumeReply {
    pub session: SessionId,
    pub supported: bool,
    pub resumed: bool,
    pub paused: bool,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub detail: Value,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<Warning>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timing_ms: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionStatus {
    pub session: SessionId,
    pub adapter: String,
    pub generation: u64,
    pub evidence_dir: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StatusReply {
    pub running: bool,
    pub pid: u32,
    pub version: String,
    pub protocol: u32,
    pub home: std::path::PathBuf,
    pub idle_timeout_secs: u64,
    pub uptime_secs: u64,
    pub sessions: Vec<SessionStatus>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sandboxes: Vec<crate::sandbox::SandboxSummary>,
    pub recovered: Vec<Value>,
}
