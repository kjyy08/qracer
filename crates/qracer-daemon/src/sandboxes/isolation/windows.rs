//! Windows: `USERPROFILE`, `APPDATA`, `LOCALAPPDATA`, `TEMP` and `TMP` in
//! the sandbox; programs keep `WINDOWS_BASE_ENV` (`SystemRoot` ...), and
//! their process tree lives in a job object. Credential Manager and DPAPI
//! belong to the logged-on user, so `keychain = "ephemeral"` is refused;
//! `env-override` points the app at its own store. Without administrator
//! rights no firewall rule can be added, so `network = "loopback-only"` is
//! reported as unverified rather than enforced.

use std::path::PathBuf;

use qracer_core::Result;
use qracer_core::profile::{IsolationSpec, KeychainMode};
use qracer_core::protocol::Warning;
use serde_json::{Value, json};

use super::generic::{unenforced_network, unsupported};
use super::{Credentials, IsolationDriver, SandboxLayout};

pub struct WindowsDriver;

/// The profile variables of a Windows program, all inside the sandbox.
pub fn profile_env(layout: &SandboxLayout) -> Vec<(String, String)> {
    let roaming = layout.home.join("AppData").join("Roaming");
    let local = layout.home.join("AppData").join("Local");
    for dir in [&roaming, &local] {
        let _ = std::fs::create_dir_all(dir);
    }
    let tmp = layout.tmp_dir.display().to_string();
    vec![
        ("USERPROFILE".to_owned(), layout.home.display().to_string()),
        ("HOME".to_owned(), layout.home.display().to_string()),
        ("APPDATA".to_owned(), roaming.display().to_string()),
        ("LOCALAPPDATA".to_owned(), local.display().to_string()),
        ("TEMP".to_owned(), tmp.clone()),
        ("TMP".to_owned(), tmp),
    ]
}

impl IsolationDriver for WindowsDriver {
    fn home_env(&self, layout: &SandboxLayout) -> Vec<(String, String)> {
        profile_env(layout)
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

#[cfg(test)]
mod tests {
    use qracer_core::profile::NetworkMode;
    use qracer_core::sandbox::SandboxId;

    use super::*;

    /// Harm if it fails: a Windows app writes its settings into the real
    /// user profile, or isolation it cannot enforce is reported as enforced.
    #[test]
    fn windows_programs_get_profile_folders_inside_the_sandbox_and_honest_reports() {
        let dir = tempfile::tempdir().unwrap();
        let layout = SandboxLayout::new(dir.path(), &SandboxId::generate());
        layout.create().unwrap();
        let env = profile_env(&layout);
        for (name, value) in &env {
            assert!(
                value.starts_with(&layout.run_dir.display().to_string()),
                "{name}={value}"
            );
        }
        let names: Vec<&str> = env.iter().map(|(n, _)| n.as_str()).collect();
        for name in ["USERPROFILE", "APPDATA", "LOCALAPPDATA", "TEMP", "TMP"] {
            assert!(names.contains(&name), "{name}");
        }
        let error = WindowsDriver
            .prepare_credentials(&layout, KeychainMode::Ephemeral)
            .unwrap_err();
        assert_eq!(error.details["reason"], "unsupported_isolation");
        let spec = IsolationSpec {
            network: NetworkMode::LoopbackOnly,
            ..IsolationSpec::default()
        };
        let (wrapper, report, warning) = WindowsDriver.network(&layout, &spec, &[], &[]).unwrap();
        assert!(wrapper.is_empty());
        assert_eq!(report["enforcement"], "unverified");
        assert!(warning.is_some());
    }
}
