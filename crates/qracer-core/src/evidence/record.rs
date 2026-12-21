//! Records written into an evidence bundle: one step line, the summary and
//! the manifest entries.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::adapter::{InputClass, InputMode};
use crate::protocol::{Error, ErrorCode};
use crate::session::SessionId;

/// What was driven in this session.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetRecord {
    pub adapter: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

/// Whether the adapter call returned normally, and the error if not.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StepResult {
    pub returned: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<Error>,
}

impl StepResult {
    pub fn ok() -> Self {
        StepResult {
            returned: true,
            error: None,
        }
    }

    pub fn failed(error: Error) -> Self {
        StepResult {
            returned: false,
            error: Some(error),
        }
    }
}

/// Outcome of a condition checked in this step.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConditionRecord {
    pub expectation: Value,
    pub met: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<u64>,
}

/// One line of `steps.jsonl`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StepRecord {
    pub seq: u64,
    pub ts_start: String,
    pub ts_end: String,
    pub session: SessionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feature_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scene_id: Option<String>,
    pub target: TargetRecord,
    pub op: String,
    pub request: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub producer: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<u64>,
    pub result: StepResult,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_class: Option<InputClass>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_path: Option<InputMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub foreground_switched: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focus_change_observed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub condition: Option<ConditionRecord>,
    /// Paths relative to the bundle directory.
    #[serde(default)]
    pub artifacts: Vec<String>,
    /// Adapter diagnostics such as truncated stderr of an external adapter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostics: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shot: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_profile: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restored: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<Value>,
    /// Why privacy rules applied to this step and which fields they withheld.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub privacy: Option<crate::privacy::StepPrivacy>,
}

/// Did every step return normally?
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReturnedStatus {
    All,
    Partial,
    None,
}

/// Were the checked conditions met?
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConditionStatus {
    Met,
    Unmet,
    NotChecked,
}

/// Was every expected artifact written?
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceStatus {
    Complete,
    Partial,
    Missing,
}

/// An artifact that should exist but does not, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MissingItem {
    pub item: String,
    pub reason: String,
}

/// Step counts. Unsupported, skipped and failed steps are counted separately
/// and never as returned.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Counts {
    pub steps: u64,
    pub returned: u64,
    /// Failed with `unsupported` or `permission_denied`.
    pub unsupported: u64,
    /// Not attempted because of the focus policy (`focus_required`).
    pub skipped: u64,
    /// Any other failure.
    pub failed: u64,
    pub conditions_met: u64,
    pub conditions_unmet: u64,
    pub artifacts: u64,
    /// Steps stored under privacy rules (see `privacy` of each step).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub privacy_applied: u64,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

impl Counts {
    pub(crate) fn add(&mut self, step: &StepRecord) {
        self.steps += 1;
        match step.result.error.as_ref().map(|e| e.code) {
            None => self.returned += 1,
            Some(ErrorCode::Unsupported | ErrorCode::PermissionDenied) => self.unsupported += 1,
            Some(ErrorCode::FocusRequired) => self.skipped += 1,
            Some(_) => self.failed += 1,
        }
        if let Some(condition) = &step.condition {
            if condition.met {
                self.conditions_met += 1;
            } else {
                self.conditions_unmet += 1;
            }
        }
        self.artifacts += step.artifacts.len() as u64;
        if step.privacy.as_ref().is_some_and(|p| !p.is_empty()) {
            self.privacy_applied += 1;
        }
    }

    pub fn returned_status(&self) -> ReturnedStatus {
        if self.steps > 0 && self.returned == self.steps {
            ReturnedStatus::All
        } else if self.returned == 0 {
            ReturnedStatus::None
        } else {
            ReturnedStatus::Partial
        }
    }

    pub fn condition_status(&self) -> ConditionStatus {
        if self.conditions_unmet > 0 {
            ConditionStatus::Unmet
        } else if self.conditions_met > 0 {
            ConditionStatus::Met
        } else {
            ConditionStatus::NotChecked
        }
    }
}

/// `summary.json`, written when the bundle is finalized.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Summary {
    pub session: SessionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feature_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scene_id: Option<String>,
    pub target: TargetRecord,
    pub started_at: String,
    pub finished_at: String,
    pub returned: ReturnedStatus,
    pub conditions: ConditionStatus,
    pub evidence: EvidenceStatus,
    pub counts: Counts,
    /// Failed steps per error code.
    pub errors: BTreeMap<ErrorCode, u64>,
    pub missing: Vec<MissingItem>,
    /// Reminder that hashes prove file identity only.
    pub note: String,
}

/// One entry of `manifest.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestEntry {
    pub path: String,
    pub bytes: u64,
    pub sha256: String,
}
