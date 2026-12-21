//! Platforms without a network restriction qracer can enforce: what they
//! cannot enforce is refused or reported (`unsupported_isolation`), never
//! faked. Linux and other Unix systems use `GenericDriver`.

use qracer_core::profile::{IsolationSpec, NetworkMode};
use qracer_core::protocol::{Warning, WarningCode};
use qracer_core::{Error, ErrorCode, Result};
use serde_json::{Value, json};
#[cfg(not(any(target_os = "macos", windows)))]
use {
    super::{Credentials, IsolationDriver, SandboxLayout, xdg_env},
    qracer_core::profile::KeychainMode,
    std::path::PathBuf,
};

pub(crate) fn unsupported(what: &str, mode: &str) -> Error {
    Error::new(
        ErrorCode::Unsupported,
        format!(
            "{what} = \"{mode}\" cannot be enforced on {}",
            std::env::consts::OS
        ),
    )
    .with_details(json!({"reason": "unsupported_isolation", "setting": what, "mode": mode}))
}

/// Network restriction this platform cannot enforce: reported, not faked.
pub(crate) fn unenforced_network(
    spec: &IsolationSpec,
) -> Result<(Vec<String>, Value, Option<Warning>)> {
    match spec.network {
        NetworkMode::Allow => Ok((Vec::new(), json!({"mode": "allow", "enforcement": "none"}), None)),
        NetworkMode::LoopbackOnly => Ok((
            Vec::new(),
            json!({"mode": "loopback-only", "enforcement": "unverified"}),
            Some(
                Warning::new(
                    WarningCode::UnsupportedIsolation,
                    format!(
                        "network = \"loopback-only\" is not enforced on {}: programs keep the network; only their process tree and paths are isolated",
                        std::env::consts::OS
                    ),
                )
                .with_details(json!({"setting": "network", "enforcement": "unverified"})),
            ),
        )),
        NetworkMode::Custom => Err(unsupported("network", "custom")),
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
pub struct GenericDriver;

#[cfg(not(any(target_os = "macos", windows)))]
impl IsolationDriver for GenericDriver {
    fn home_env(&self, layout: &SandboxLayout) -> Vec<(String, String)> {
        let mut env = vec![
            ("HOME".to_owned(), layout.home.display().to_string()),
            ("TMPDIR".to_owned(), layout.tmp_dir.display().to_string()),
        ];
        env.extend(xdg_env(&layout.home));
        env
    }

    fn prepare_credentials(
        &self,
        _layout: &SandboxLayout,
        mode: KeychainMode,
    ) -> Result<Credentials> {
        match mode {
            KeychainMode::Ephemeral => Err(unsupported("keychain", "ephemeral")),
            other => Ok((json!({"mode": other}), Vec::new(), Vec::new())),
        }
    }

    fn network(
        &self,
        _layout: &SandboxLayout,
        spec: &IsolationSpec,
        _writable: &[PathBuf],
        _read_only: &[PathBuf],
    ) -> Result<(Vec<String>, Value, Option<Warning>)> {
        unenforced_network(spec)
    }

    fn cleanup(&self, _artifacts: &[PathBuf]) -> Vec<String> {
        Vec::new()
    }
}
