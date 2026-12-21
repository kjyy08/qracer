//! Adapter that delegates each operation to an external executable.
//!
//! Every operation runs the configured program once (absolute path, fixed
//! arguments, no shell, only the configured environment) with one JSON
//! request on stdin:
//!
//! ```json
//! {"qracer_adapter_protocol":2,"op":"snapshot","session":{...},"state":<opaque>,"params":{...}}
//! ```
//!
//! and expects one JSON response on stdout: `{"ok":true,"data":{...}}` or
//! `{"ok":false,"error":{"code":"...","message":"...","details":{}}}`. The
//! first use runs `describe` to check the protocol version and read the
//! capability table.

pub mod config;
mod process;

use std::sync::Mutex;

use async_trait::async_trait;
use qracer_core::adapter::{
    ActOutcome, ActRequest, Adapter, AdapterInfo, Bounds, CleanupOutcome, CleanupRequest,
    PrepareOutcome, PrepareRequest, SessionContext, Shot, ShotRequest, Snapshot, SnapshotRequest,
    WindowRequest,
};
use qracer_core::protocol::{
    ADAPTER_PROTOCOL_VERSION, MIN_ADAPTER_PROTOCOL_VERSION, adapter_protocol_supported,
};
use qracer_core::{Error, ErrorCode, Result};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

pub use config::ExternalAdapterConfig;

use process::{RunFailure, RunOutput};

pub const KIND: &str = "external";

/// One adapter instance per session; it remembers the diagnostics of its
/// latest call.
pub struct ExternalAdapter {
    name: String,
    config: ExternalAdapterConfig,
    info: AdapterInfo,
    diagnostics: Mutex<Option<Value>>,
}

/// Response frame of an adapter executable.
#[derive(Deserialize)]
struct AdapterResponse {
    ok: bool,
    #[serde(default)]
    data: Option<Value>,
    #[serde(default)]
    error: Option<Error>,
}

impl ExternalAdapter {
    /// Checks the configuration, runs `describe` and verifies the protocol version.
    pub async fn start(name: &str, config: Value) -> Result<Self> {
        let config = ExternalAdapterConfig::from_value(name, config)?;
        let mut adapter = ExternalAdapter {
            name: name.to_owned(),
            config,
            info: AdapterInfo {
                prepare_options: Default::default(),
                name: name.to_owned(),
                version: String::new(),
                protocol: 0,
                capabilities: qracer_core::adapter::Capabilities {
                    snapshot: qracer_core::adapter::Support::Unsupported,
                    screenshot: qracer_core::adapter::Support::Unsupported,
                    actions: Default::default(),
                    permission_details: Default::default(),
                    unsupported_details: Default::default(),
                    partial_details: Default::default(),
                    default_input: Default::default(),
                    batch: qracer_core::adapter::Support::Unsupported,
                },
            },
            diagnostics: Mutex::new(None),
        };
        let info: AdapterInfo = adapter
            .call("describe", None, &Value::Null, json!({}))
            .await?;
        if !adapter_protocol_supported(info.protocol) {
            return Err(Error::adapter_failed(format!(
                "adapter {name} speaks protocol {}, expected {MIN_ADAPTER_PROTOCOL_VERSION} to {ADAPTER_PROTOCOL_VERSION}",
                info.protocol
            ))
            .with_details(json!({
                "expected": [MIN_ADAPTER_PROTOCOL_VERSION, ADAPTER_PROTOCOL_VERSION],
                "actual": info.protocol,
                "diagnostics": adapter.take_diagnostics(),
            })));
        }
        adapter.info = info;
        Ok(adapter)
    }

    async fn call<T: DeserializeOwned>(
        &self,
        op: &str,
        session: Option<&SessionContext>,
        state: &Value,
        params: Value,
    ) -> Result<T> {
        let protocol = if op == "describe" {
            MIN_ADAPTER_PROTOCOL_VERSION
        } else {
            self.info.protocol
        };
        let mut request = json!({
            "qracer_adapter_protocol": protocol,
            "op": op,
            "session": session,
            "state": state,
            "params": params,
        });
        if op == "describe" {
            request["qracer_adapter_protocol_max"] = json!(ADAPTER_PROTOCOL_VERSION);
        }
        let input = serde_json::to_vec(&request).expect("request serializes");
        let result = process::run(&self.config, &input).await;
        let diagnostics = diagnostics(op, &result);
        *self.diagnostics.lock().expect("diagnostics lock") = Some(diagnostics.clone());
        let output = result.map_err(|failure| {
            failure
                .error
                .with_details(json!({"adapter": self.name, "diagnostics": diagnostics}))
        })?;
        parse_response(&self.name, op, &output, &diagnostics)
    }

    /// The request minus the fields sent separately.
    fn params(value: impl serde::Serialize) -> Value {
        let mut value = serde_json::to_value(value).expect("request serializes");
        if let Some(object) = value.as_object_mut() {
            object.remove("session");
            object.remove("state");
        }
        value
    }
}

fn diagnostics(op: &str, result: &Result<RunOutput, RunFailure>) -> Value {
    let (stderr, truncated, duration, exit_code) = match result {
        Ok(output) => (
            &output.stderr,
            output.stderr_truncated,
            output.duration,
            output.exit_code,
        ),
        Err(failure) => (
            &failure.stderr,
            failure.stderr_truncated,
            failure.duration,
            None,
        ),
    };
    json!({
        "op": op,
        "exit_code": exit_code,
        "duration_ms": duration.as_millis() as u64,
        "stderr": String::from_utf8_lossy(stderr),
        "stderr_truncated": truncated,
    })
}

fn parse_response<T: DeserializeOwned>(
    name: &str,
    op: &str,
    output: &RunOutput,
    diagnostics: &Value,
) -> Result<T> {
    let failed = |message: String| {
        Error::adapter_failed(message)
            .with_details(json!({"adapter": name, "diagnostics": diagnostics}))
    };
    let response: AdapterResponse = serde_json::from_slice(&output.stdout).map_err(|e| {
        failed(format!(
            "adapter {name} wrote no valid JSON response for {op} (exit code {:?}): {e}",
            output.exit_code
        ))
    })?;
    if !response.ok {
        let mut error = response.error.ok_or_else(|| {
            failed(format!(
                "adapter {name} failed {op} without an error object"
            ))
        })?;
        if error.details.is_null() || error.details == json!({}) {
            error.details = json!({"adapter": name, "diagnostics": diagnostics});
        }
        return Err(error);
    }
    let data = response.data.unwrap_or(Value::Null);
    serde_json::from_value(data)
        .map_err(|e| failed(format!("adapter {name} returned bad {op} data: {e}")))
}

#[async_trait]
impl Adapter for ExternalAdapter {
    fn describe(&self) -> AdapterInfo {
        self.info.clone()
    }

    async fn prepare(&self, req: PrepareRequest) -> Result<PrepareOutcome> {
        let mut outcome: PrepareOutcome = self
            .call(
                "prepare",
                Some(&req.session),
                &Value::Null,
                Self::params(&req),
            )
            .await?;
        // An external program may not name processes for the daemon to end
        // after a crash: it could name any of the user's processes.
        outcome.owned.clear();
        Ok(outcome)
    }

    async fn snapshot(&self, req: SnapshotRequest) -> Result<Snapshot> {
        self.call(
            "snapshot",
            Some(&req.session),
            &req.state,
            Self::params(&req),
        )
        .await
    }

    async fn act(&self, req: ActRequest) -> Result<ActOutcome> {
        self.call("act", Some(&req.session), &req.state, Self::params(&req))
            .await
    }

    async fn screenshot(&self, req: ShotRequest) -> Result<Shot> {
        let shot: Shot = self
            .call(
                "screenshot",
                Some(&req.session),
                &req.state,
                Self::params(&req),
            )
            .await?;
        if !shot.path.is_absolute() {
            return Err(Error::adapter_failed(format!(
                "adapter {} returned a relative screenshot path {}",
                self.name,
                shot.path.display()
            )));
        }
        Ok(shot)
    }

    async fn cleanup(&self, req: CleanupRequest) -> Result<CleanupOutcome> {
        self.call(
            "cleanup",
            Some(&req.session),
            &req.state,
            Self::params(&req),
        )
        .await
    }

    async fn window(&self, req: WindowRequest) -> Result<Option<Bounds>> {
        if self.info.protocol < 2 {
            return Ok(None);
        }
        #[derive(Deserialize)]
        struct Answer {
            #[serde(default)]
            window: Option<Bounds>,
        }
        match self
            .call::<Answer>("window", Some(&req.session), &req.state, json!({}))
            .await
        {
            Ok(answer) => Ok(answer.window),
            Err(error) if error.code == ErrorCode::Unsupported => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn take_diagnostics(&self) -> Option<Value> {
        self.diagnostics.lock().expect("diagnostics lock").take()
    }
}
