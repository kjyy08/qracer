//! `[adapters.<name>]` with `kind = "external"`.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use qracer_core::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExternalAdapterConfig {
    /// Absolute path of the executable. No PATH search and no shell.
    pub program: PathBuf,
    /// Fixed arguments.
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
    #[serde(default = "default_max_stdout")]
    pub max_stdout_bytes: usize,
    #[serde(default = "default_max_stderr")]
    pub max_stderr_bytes: usize,
    /// The only environment variables the process gets.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

fn default_timeout_ms() -> u64 {
    30_000
}

fn default_max_stdout() -> usize {
    8 * 1024 * 1024
}

fn default_max_stderr() -> usize {
    64 * 1024
}

impl ExternalAdapterConfig {
    /// Parses and checks the configuration of adapter `name`.
    pub fn from_value(name: &str, value: Value) -> Result<Self> {
        let config: ExternalAdapterConfig = serde_json::from_value(value)
            .map_err(|e| Error::invalid_args(format!("[adapters.{name}]: {e}")))?;
        if !config.program.is_absolute() {
            return Err(Error::invalid_args(format!(
                "[adapters.{name}] program {} must be an absolute path",
                config.program.display()
            )));
        }
        if !config.program.is_file() {
            return Err(Error::invalid_args(format!(
                "[adapters.{name}] program {} does not exist",
                config.program.display()
            )));
        }
        if config.timeout_ms == 0 || config.max_stdout_bytes == 0 {
            return Err(Error::invalid_args(format!(
                "[adapters.{name}] timeout_ms and max_stdout_bytes must be positive"
            )));
        }
        Ok(config)
    }

    pub fn timeout(&self) -> Duration {
        Duration::from_millis(self.timeout_ms)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use qracer_core::ErrorCode;
    use serde_json::json;

    fn existing() -> String {
        std::env::current_exe().unwrap().display().to_string()
    }

    #[test]
    fn applies_defaults() {
        let config =
            ExternalAdapterConfig::from_value("x", json!({"program": existing()})).unwrap();
        assert_eq!(config.timeout_ms, 30_000);
        assert_eq!(config.max_stdout_bytes, 8_388_608);
        assert_eq!(config.max_stderr_bytes, 65_536);
        assert!(config.env.is_empty());
    }

    #[test]
    fn rejects_relative_missing_and_unknown() {
        for value in [
            json!({"program": "adapter"}),
            json!({"program": "/nonexistent/qracer-adapter"}),
            json!({"program": existing(), "shell": true}),
            json!({"program": existing(), "timeout_ms": 0}),
        ] {
            let error = ExternalAdapterConfig::from_value("x", value.clone()).unwrap_err();
            assert_eq!(error.code, ErrorCode::InvalidArgs, "{value}");
        }
    }
}
