use std::path::PathBuf;
use std::time::Duration;

use qracer_core::{Error, Result};
use serde::Deserialize;
use serde_json::Value;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VmConfig {
    pub socket: PathBuf,
    pub uuid: String,
    pub guest_os: GuestOs,
    #[serde(default = "timeout_ms")]
    pub timeout_ms: u64,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GuestOs {
    Windows,
    Macos,
}

impl GuestOs {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Windows => "windows",
            Self::Macos => "macos",
        }
    }
}

fn timeout_ms() -> u64 {
    2_000
}

impl VmConfig {
    pub fn parse(value: Value) -> Result<Self> {
        let config: Self = serde_json::from_value(value)
            .map_err(|e| Error::invalid_args(format!("VM adapter config: {e}")))?;
        if !config.socket.is_absolute() {
            return Err(Error::invalid_args(
                "VM socket must be an absolute local Unix socket path",
            ));
        }
        if !valid_uuid(&config.uuid) {
            return Err(Error::invalid_args(
                "VM uuid must be a nonzero lowercase UUID",
            ));
        }
        if !(50..=5_000).contains(&config.timeout_ms) {
            return Err(Error::invalid_args(
                "VM timeout_ms must be between 50 and 5000",
            ));
        }
        Ok(config)
    }

    pub fn timeout(&self) -> Duration {
        Duration::from_millis(self.timeout_ms)
    }

    pub fn check_target(&self, target: &Value) -> Result<()> {
        let expected = format!("vm={}", self.uuid);
        if target.as_str() == Some(expected.as_str()) {
            return Ok(());
        }
        Err(
            Error::invalid_args("prepare must explicitly select the configured VM UUID")
                .with_details(
                    serde_json::json!({"reason": "vm_target_mismatch", "expected": expected}),
                ),
        )
    }
}

fn valid_uuid(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(i, b)| {
            if [8, 13, 18, 23].contains(&i) {
                b == b'-'
            } else {
                b.is_ascii_digit() || (b'a'..=b'f').contains(&b)
            }
        })
        && value.bytes().any(|b| b != b'0' && b != b'-')
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn requires_local_path_explicit_identity_and_known_fields() {
        let base = json!({"socket":"/tmp/guest.sock", "uuid":"550e8400-e29b-41d4-a716-446655440000", "guest_os":"windows"});
        let config = VmConfig::parse(base.clone()).unwrap();
        assert!(
            config
                .check_target(&json!(format!("vm={}", config.uuid)))
                .is_ok()
        );
        for target in [Value::Null, json!("pid=1"), json!({"vm":config.uuid})] {
            assert!(config.check_target(&target).is_err());
        }
        for (key, value) in [
            ("socket", json!("tcp://localhost:4444")),
            ("uuid", json!("00000000-0000-0000-0000-000000000000")),
            ("guest_os", json!("host")),
            ("timeout_ms", json!(0)),
            ("host", json!("remote")),
        ] {
            let mut bad = base.clone();
            bad[key] = value;
            assert!(VmConfig::parse(bad).is_err(), "{key}");
        }
    }
}
