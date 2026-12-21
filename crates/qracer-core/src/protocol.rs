//! Wire protocol shared by the CLI, the daemon and external adapters.
//!
//! Frames are single-line JSON objects. A request is
//! `{"id":n,"method":"snapshot","params":{...}}` and a response is either
//! `{"id":n,"ok":true,"data":{...}}` or
//! `{"id":n,"ok":false,"error":{"code":"stale_ref","message":"...","details":{}}}`.

use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;

mod reply;
mod warning;

pub use reply::*;
pub use warning::{Warning, WarningCode};

/// Version of the CLI ↔ daemon protocol. Bumped on incompatible changes.
pub const PROTOCOL_VERSION: u32 = 2;

/// Version of the protocol spoken with external adapter executables.
pub const ADAPTER_PROTOCOL_VERSION: u32 = 2;

pub const MIN_ADAPTER_PROTOCOL_VERSION: u32 = 1;

pub fn adapter_protocol_supported(version: u32) -> bool {
    (MIN_ADAPTER_PROTOCOL_VERSION..=ADAPTER_PROTOCOL_VERSION).contains(&version)
}

/// Upper bound for one frame (request or response line), in bytes.
pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

/// Machine-readable error codes. Serialized in `snake_case`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    InvalidArgs,
    MapInvalid,
    SessionNotFound,
    StaleRef,
    Unsupported,
    PermissionDenied,
    FocusRequired,
    Timeout,
    AdapterFailed,
    OutputLimit,
    DaemonUnavailable,
    VersionMismatch,
    UntrustedAdapterConfig,
    UntrustedProfile,
    ProfileTemplateDrifted,
    SandboxNotFound,
    SandboxFailed,
}

impl ErrorCode {
    pub const ALL: [ErrorCode; 17] = [
        ErrorCode::InvalidArgs,
        ErrorCode::MapInvalid,
        ErrorCode::SessionNotFound,
        ErrorCode::StaleRef,
        ErrorCode::Unsupported,
        ErrorCode::PermissionDenied,
        ErrorCode::FocusRequired,
        ErrorCode::Timeout,
        ErrorCode::AdapterFailed,
        ErrorCode::OutputLimit,
        ErrorCode::DaemonUnavailable,
        ErrorCode::VersionMismatch,
        ErrorCode::UntrustedAdapterConfig,
        ErrorCode::UntrustedProfile,
        ErrorCode::ProfileTemplateDrifted,
        ErrorCode::SandboxNotFound,
        ErrorCode::SandboxFailed,
    ];

    /// The wire name, e.g. `stale_ref`.
    pub fn as_str(self) -> &'static str {
        match self {
            ErrorCode::InvalidArgs => "invalid_args",
            ErrorCode::MapInvalid => "map_invalid",
            ErrorCode::SessionNotFound => "session_not_found",
            ErrorCode::StaleRef => "stale_ref",
            ErrorCode::Unsupported => "unsupported",
            ErrorCode::PermissionDenied => "permission_denied",
            ErrorCode::FocusRequired => "focus_required",
            ErrorCode::Timeout => "timeout",
            ErrorCode::AdapterFailed => "adapter_failed",
            ErrorCode::OutputLimit => "output_limit",
            ErrorCode::DaemonUnavailable => "daemon_unavailable",
            ErrorCode::VersionMismatch => "version_mismatch",
            ErrorCode::UntrustedAdapterConfig => "untrusted_adapter_config",
            ErrorCode::UntrustedProfile => "untrusted_profile",
            ErrorCode::ProfileTemplateDrifted => "profile_template_drifted",
            ErrorCode::SandboxNotFound => "sandbox_not_found",
            ErrorCode::SandboxFailed => "sandbox_failed",
        }
    }

    /// CLI exit code: 1 execution failure, 2 usage/validation, 3 daemon connection.
    pub fn exit_code(self) -> i32 {
        match self {
            ErrorCode::InvalidArgs
            | ErrorCode::MapInvalid
            | ErrorCode::UntrustedAdapterConfig
            | ErrorCode::UntrustedProfile
            | ErrorCode::ProfileTemplateDrifted => 2,
            ErrorCode::DaemonUnavailable | ErrorCode::VersionMismatch => 3,
            _ => 1,
        }
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The error type used across qracer, and its wire form.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, thiserror::Error)]
#[error("{code}: {message}")]
pub struct Error {
    pub code: ErrorCode,
    pub message: String,
    #[serde(default = "empty_object")]
    pub details: Value,
}

fn empty_object() -> Value {
    Value::Object(Default::default())
}

impl Error {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Error {
            code,
            message: message.into(),
            details: empty_object(),
        }
    }

    pub fn with_details(mut self, details: Value) -> Self {
        self.details = details;
        self
    }

    pub fn before_dispatch(mut self) -> Self {
        if !self.details.is_object() {
            self.details = serde_json::json!({"original_details": self.details});
        }
        self.details["action_dispatched"] = Value::Bool(false);
        self.details["phase"] = Value::String("pre_action_validation".into());
        self.details["retry"] = Value::String("correct_request_before_dispatch".into());
        self
    }

    pub fn invalid_args(message: impl Into<String>) -> Self {
        Error::new(ErrorCode::InvalidArgs, message)
    }

    pub fn adapter_failed(message: impl Into<String>) -> Self {
        Error::new(ErrorCode::AdapterFailed, message)
    }
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

/// One request frame.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Request {
    pub id: u64,
    pub method: String,
    #[serde(default = "empty_object")]
    pub params: Value,
}

/// One response frame.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Response {
    pub id: u64,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<Error>,
}

impl Response {
    pub fn success(id: u64, data: Value) -> Self {
        Response {
            id,
            ok: true,
            data: Some(data),
            error: None,
        }
    }

    pub fn failure(id: u64, error: Error) -> Self {
        Response {
            id,
            ok: false,
            data: None,
            error: Some(error),
        }
    }

    /// Converts the frame into the data or the error it carries.
    pub fn into_result(self) -> Result<Value> {
        if self.ok {
            Ok(self.data.unwrap_or(Value::Null))
        } else {
            Err(self.error.unwrap_or_else(|| {
                Error::adapter_failed("response has ok=false but no error object")
            }))
        }
    }
}

/// Parameters of the `hello` handshake.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Hello {
    pub client_version: String,
    pub protocol: u32,
}

/// Daemon answer to `hello`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HelloReply {
    pub daemon_version: String,
    pub protocol: u32,
    pub pid: u32,
    pub sessions: usize,
    #[serde(default)]
    pub sandboxes: usize,
}

/// What a client does after the handshake.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandshakeAction {
    /// Versions match; send requests.
    Proceed,
    /// Versions differ and no session is open; shut the daemon down and start a new one.
    Restart,
    /// Versions differ while sessions are open; fail with `version_mismatch`.
    Refuse,
}

/// Decides how a client of `client_version` treats a daemon that answered `reply`.
pub fn handshake_action(client_version: &str, reply: &HelloReply) -> HandshakeAction {
    if reply.protocol == PROTOCOL_VERSION && reply.daemon_version == client_version {
        HandshakeAction::Proceed
    } else if reply.sessions == 0 && reply.sandboxes == 0 {
        HandshakeAction::Restart
    } else {
        HandshakeAction::Refuse
    }
}

/// Which adapter a session uses: the name the user gave, its kind and the
/// kind-specific configuration (for `external`, the `[adapters.<name>]` table).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AdapterSpec {
    pub name: String,
    pub kind: String,
    #[serde(default)]
    pub config: Value,
}

/// `prepare` parameters.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrepareParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checks: Option<PrepareChecks>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feature_map: Option<Value>,
    pub adapter: AdapterSpec,
    #[serde(default)]
    pub target: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feature_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scene_id: Option<String>,
    /// Absolute evidence root; the daemon default is `$QRACER_HOME/evidence`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_dir: Option<std::path::PathBuf>,
    /// Keep retrying while the app is not running yet, then wait for its
    /// window, for up to this many milliseconds (at most `MAX_WITHIN_MS`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_for_app_ms: Option<u64>,
    /// Settings the CLI took from the command line, the project file or
    /// the user config, with where each came from; kept in the evidence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub defaults: Option<Value>,
    /// Drive the native windows of the process an open session started; the
    /// daemon fills the target's `pid` and links both evidence bundles.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link_session: Option<crate::session::SessionId>,
    /// Bind the session to this running sandbox: its target and checks are used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<crate::sandbox::SandboxId>,
    /// Start a sandbox owned by the new session (`qracer prepare --profile`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox_up: Option<SandboxUpParams>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrepareChecks {
    #[serde(default)]
    pub observation: bool,
    #[serde(default)]
    pub connections: Vec<std::net::SocketAddr>,
    #[serde(default)]
    pub files: Vec<std::path::PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub http: Vec<HttpCheck>,
    #[serde(default)]
    pub expect: Option<crate::condition::Expectation>,
    #[serde(default)]
    pub target_identity: Option<String>,
}

/// An HTTP GET to a loopback URL whose status must be one of `expect_status`
/// (default: any 2xx).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HttpCheck {
    pub url: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub expect_status: Vec<u16>,
}

/// `sandbox_up` parameters (also the `sandbox_up` of `prepare`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SandboxUpParams {
    pub profile: String,
    /// Absolute path of the project working tree (`${workspace}`).
    pub workspace: std::path::PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub vars: std::collections::BTreeMap<String, String>,
    /// Cache ids not to put in this sandbox, or `all`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub clean_cache: Vec<String>,
    /// Fail instead of warning when the project template drifted.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub strict_template: bool,
    /// Keep the sandbox directory when starting fails.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub keep_on_failure: bool,
    #[serde(default)]
    pub ownership: crate::sandbox::SandboxOwnership,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SandboxDownParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<crate::sandbox::SandboxId>,
    #[serde(default)]
    pub all: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub keep_logs: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SandboxListParams {
    /// Also list directories kept after their sandbox ended.
    #[serde(default)]
    pub all: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SandboxStatusParams {
    pub sandbox: crate::sandbox::SandboxId,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SandboxLogsParams {
    pub sandbox: crate::sandbox::SandboxId,
    /// A service id or `app`; default every log.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
    /// Last N lines of each log.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tail: Option<usize>,
}

/// Marks a request sent by `qracer map run` so that its step record names
/// the scene step it belongs to (`request.scene` in `steps.jsonl`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SceneMark {
    pub id: String,
    /// 1-based step of the scene file.
    pub step: u32,
    /// Observation of `--dry-run`: never evidence that the scene passed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dry_run: bool,
    /// `seq` of the act this fallback stands in for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_of: Option<u64>,
    /// `qracer --version` of the CLI that ran the scene.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qracer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub def: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steps: Option<u32>,
}

/// `snapshot` parameters.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SnapshotParams {
    pub session: crate::session::SessionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_nodes: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub depth: Option<u32>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub diff: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<crate::adapter::Scope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scene: Option<SceneMark>,
}

/// `act` parameters.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    pub session: crate::session::SessionId,
    #[serde(rename = "ref", default, skip_serializing_if = "Option::is_none")]
    pub element_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<crate::session::ShotPoint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<crate::session::ShotPoint>,
    pub op: crate::adapter::ActionOp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(default)]
    pub allow_foreground: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expect: Option<crate::condition::Expectation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub within_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub require_effect: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scroll: Option<crate::adapter::ScrollBy>,
    /// `None`: the adapter's default input path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<crate::adapter::InputMode>,
    /// On the human path, fail instead of running semantically.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_fallback: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scene: Option<SceneMark>,
}

/// `act_batch` parameters: several inputs sent as one action.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActBatchParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    pub session: crate::session::SessionId,
    pub actions: Vec<crate::batch::BatchAction>,
    #[serde(default)]
    pub allow_foreground: bool,
    /// The input path of entries that do not name one; `None`: the
    /// adapter's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<crate::adapter::InputMode>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_fallback: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expect: Option<crate::condition::Expectation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub within_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub require_effect: bool,
}

impl ActBatchParams {
    /// Decodes `act_batch` parameters; a refused entry names its reason
    /// and index ([`crate::batch::parse_actions`]).
    pub fn decode(params: Value) -> Result<Self> {
        if let Some(actions) = params.get("actions").filter(|a| a.is_array()) {
            crate::batch::parse_actions(actions)?;
        }
        decode_params("act_batch", params).map_err(|mut error| {
            error.message = crate::batch::without_quoted(&error.message);
            error
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WaitParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<u64>,
    pub session: crate::session::SessionId,
    pub expect: crate::condition::Expectation,
    pub within_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scene: Option<SceneMark>,
}

pub const MAX_WITHIN_MS: u64 = 120_000;

/// `shot` parameters.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ShotParams {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_system_capture: bool,
    pub session: crate::session::SessionId,
    #[serde(rename = "ref", default, skip_serializing_if = "Option::is_none")]
    pub element_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scene: Option<SceneMark>,
}

/// `resume` parameters.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResumeParams {
    pub session: crate::session::SessionId,
}

/// `cleanup` parameters: one session or all of them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CleanupParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<crate::session::SessionId>,
    #[serde(default)]
    pub all: bool,
}

/// `tab` parameters: list the session's tabs and popups, or switch to one.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TabParams {
    pub session: crate::session::SessionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub switch: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_foreground: bool,
}

/// Decodes request parameters, mapping failures to `invalid_args`.
pub fn decode_params<T: serde::de::DeserializeOwned>(method: &str, params: Value) -> Result<T> {
    serde_json::from_value(params)
        .map_err(|error| Error::invalid_args(format!("bad {method} parameters: {error}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn legacy_settle_reports_keep_unrecorded_timing_unknown() {
        let legacy = json!({"attempts": 1, "elapsed_ms": 5, "within_ms": 0});
        let report: SettleReport = serde_json::from_value(legacy.clone()).unwrap();
        assert_eq!(report.limit_scope, None);
        assert_eq!(report.observation_ms, None);
        assert_eq!(report.overrun_ms, None);
        assert_eq!(serde_json::to_value(report).unwrap(), legacy);
    }

    #[test]
    fn prepare_rejects_unknown_top_level_fields() {
        let valid =
            json!({"adapter": {"name": "fake", "kind": "fake"}, "target": {"extension_key": true}});
        assert!(serde_json::from_value::<PrepareParams>(valid.clone()).is_ok());
        for key in ["wake", "typo"] {
            let mut unknown = valid.clone();
            unknown[key] = json!("corner");
            assert!(
                serde_json::from_value::<PrepareParams>(unknown).is_err(),
                "{key}"
            );
        }
    }

    #[test]
    fn error_codes_serialize_to_their_wire_names() {
        for code in ErrorCode::ALL {
            let encoded = serde_json::to_value(code).unwrap();
            assert_eq!(encoded, json!(code.as_str()));
            let decoded: ErrorCode = serde_json::from_value(encoded).unwrap();
            assert_eq!(decoded, code);
        }
        assert_eq!(
            serde_json::to_string(&ErrorCode::StaleRef).unwrap(),
            "\"stale_ref\""
        );
    }

    #[test]
    fn exit_codes_follow_cli_contract() {
        assert_eq!(ErrorCode::InvalidArgs.exit_code(), 2);
        assert_eq!(ErrorCode::MapInvalid.exit_code(), 2);
        assert_eq!(ErrorCode::DaemonUnavailable.exit_code(), 3);
        assert_eq!(ErrorCode::VersionMismatch.exit_code(), 3);
        assert_eq!(ErrorCode::StaleRef.exit_code(), 1);
        assert_eq!(ErrorCode::FocusRequired.exit_code(), 1);
        assert_eq!(ErrorCode::UntrustedProfile.exit_code(), 2);
        assert_eq!(ErrorCode::ProfileTemplateDrifted.exit_code(), 2);
        assert_eq!(ErrorCode::SandboxNotFound.exit_code(), 1);
        assert_eq!(ErrorCode::SandboxFailed.exit_code(), 1);
    }

    #[test]
    fn failure_response_has_documented_shape() {
        let response = Response::failure(7, Error::new(ErrorCode::StaleRef, "old generation"));
        let encoded = serde_json::to_value(&response).unwrap();
        assert_eq!(
            encoded,
            json!({"id":7,"ok":false,"error":{"code":"stale_ref","message":"old generation","details":{}}})
        );
    }

    #[test]
    fn success_response_round_trips() {
        let line = r#"{"id":3,"ok":true,"data":{"generation":2}}"#;
        let response: Response = serde_json::from_str(line).unwrap();
        assert_eq!(response.into_result().unwrap(), json!({"generation":2}));
    }

    #[test]
    fn request_without_params_gets_empty_object() {
        let request: Request = serde_json::from_str(r#"{"id":1,"method":"status"}"#).unwrap();
        assert_eq!(request.params, json!({}));
    }

    #[test]
    fn handshake_restarts_only_without_sessions() {
        let mut reply = HelloReply {
            daemon_version: "0.1.0".into(),
            protocol: PROTOCOL_VERSION,
            pid: 1,
            sessions: 0,
            sandboxes: 0,
        };
        assert_eq!(handshake_action("0.1.0", &reply), HandshakeAction::Proceed);
        assert_eq!(handshake_action("0.2.0", &reply), HandshakeAction::Restart);
        reply.sandboxes = 1;
        assert_eq!(handshake_action("0.2.0", &reply), HandshakeAction::Refuse);
        reply.sandboxes = 0;
        reply.sessions = 2;
        assert_eq!(handshake_action("0.2.0", &reply), HandshakeAction::Refuse);
        reply.daemon_version = "0.2.0".into();
        reply.protocol = PROTOCOL_VERSION + 1;
        assert_eq!(handshake_action("0.2.0", &reply), HandshakeAction::Refuse);
    }
}
