//! Sandboxes: running instances of a profile. The daemon owns each one: its
//! loopback ports, its directory `$QRACER_HOME/sandboxes/<id>/`, the cache
//! copies in it, its services and the app it started.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::protocol::{Error, Result, Warning};
use crate::session::SessionId;

/// Opaque sandbox identifier (a ULID).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SandboxId(String);

impl SandboxId {
    pub fn generate() -> Self {
        SandboxId(ulid::Ulid::generate().to_string())
    }

    /// Accepts 1 to 64 ASCII letters and digits, so an id is always a safe
    /// directory name.
    pub fn parse(text: &str) -> Result<Self> {
        if !text.is_empty() && text.len() <= 64 && text.bytes().all(|b| b.is_ascii_alphanumeric()) {
            Ok(SandboxId(text.to_owned()))
        } else {
            Err(Error::invalid_args(format!(
                "invalid sandbox id {text:?}: expected 1-64 characters of [A-Za-z0-9]"
            )))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for SandboxId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Who ends a sandbox.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxOwnership {
    /// Started by `qracer prepare --profile`; ends with that session's cleanup.
    Session,
    /// Started by `qracer sandbox up`; ends with `qracer sandbox down` or its `ttl_secs`.
    #[default]
    Explicit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxState {
    Ready,
    /// A service or the app exited after the sandbox was ready.
    Degraded,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProcessStatus {
    pub id: String,
    /// `service` or `app`.
    pub role: String,
    pub pid: Option<u32>,
    /// `running`, `ready` or `exited`.
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    pub log: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CacheReport {
    pub id: String,
    pub fingerprint: String,
    /// `hit`, `prepared` or `skipped` (`--clean-cache`).
    pub status: String,
    pub mount_mode: String,
    /// The mode used: `reflink` falls back to `copy` where cloning fails.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_mount_mode: Option<String>,
    pub dir: PathBuf,
    pub source: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SandboxSummary {
    pub id: SandboxId,
    pub profile: String,
    pub adapter: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub ownership: SandboxOwnership,
    pub state: SandboxState,
    pub workspace: PathBuf,
    pub run_dir: PathBuf,
    pub ports: BTreeMap<String, u16>,
    pub caches: Vec<CacheReport>,
    pub services: Vec<ProcessStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app: Option<ProcessStatus>,
    /// The adapter target rendered from `[app] target_template`.
    #[serde(default)]
    pub target: Value,
    pub isolation: Value,
    #[serde(default)]
    pub sessions: Vec<SessionId>,
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<Warning>,
}

/// What ending one sandbox did.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SandboxDownEntry {
    pub id: SandboxId,
    pub profile: String,
    /// Processes in the order they were stopped (app first).
    pub stopped: Vec<String>,
    /// The sandbox directory, when its logs were kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kept: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub problems: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SandboxDownReply {
    pub sandboxes: Vec<SandboxDownEntry>,
}

/// A sandbox directory left after its sandbox ended (`keep-logs`, `keep-on-failure`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KeptSandbox {
    pub id: String,
    pub path: PathBuf,
    pub modified: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SandboxListReply {
    pub sandboxes: Vec<SandboxSummary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub kept: Vec<KeptSandbox>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LogExcerpt {
    pub name: String,
    pub path: PathBuf,
    pub text: String,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SandboxLogsReply {
    pub sandbox: SandboxId,
    pub logs: Vec<LogExcerpt>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_safe_directory_names() {
        let id = SandboxId::generate();
        assert_eq!(SandboxId::parse(id.as_str()).unwrap(), id);
        for bad in ["", "../x", "a/b", "a-b", "x".repeat(65).as_str()] {
            assert!(SandboxId::parse(bad).is_err(), "{bad}");
        }
    }
}
