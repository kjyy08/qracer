//! What isolates the programs of a sandbox: its own home and temporary
//! directories, credentials and network. Each platform enforces what it
//! can and reports the rest instead of pretending (`unsupported_isolation`).

#[cfg(any(test, not(target_os = "macos")))]
mod generic;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(any(windows, test))]
mod windows;

use std::path::{Path, PathBuf};

use qracer_core::Result;
use qracer_core::profile::{HomeMode, IsolationSpec, KeychainMode};
use qracer_core::protocol::Warning;
use serde_json::{Value, json};

use super::SandboxLayout;

/// How programs of one sandbox are started.
#[derive(Debug, Clone, Default)]
pub struct IsolationPlan {
    /// Variables set for programs that apply isolation (`HOME`, `TMPDIR`, ...).
    pub env: Vec<(String, String)>,
    /// Program and arguments the command is wrapped in (`sandbox-exec -f <profile>`).
    pub wrapper: Vec<String>,
    pub report: Value,
    pub warnings: Vec<Warning>,
    /// What [`IsolationDriver::cleanup`] removes.
    pub artifacts: Vec<PathBuf>,
}

/// A credential store's report, the variables pointing programs at it, and
/// what [`IsolationDriver::cleanup`] removes.
pub type Credentials = (Value, Vec<(String, String)>, Vec<PathBuf>);

pub trait IsolationDriver: Send + Sync {
    /// The variables that point a program at the sandbox's home.
    fn home_env(&self, layout: &SandboxLayout) -> Vec<(String, String)>;
    /// Creates the credential store of `mode`; returns its report and artifacts.
    fn prepare_credentials(
        &self,
        layout: &SandboxLayout,
        mode: KeychainMode,
    ) -> Result<Credentials>;
    /// The wrapper that restricts network and writes, with its report.
    /// Writes are allowed in the sandbox and `writable`, except in its
    /// `policy/` directory and `read_only` (hard-linked cache copies).
    fn network(
        &self,
        layout: &SandboxLayout,
        spec: &IsolationSpec,
        writable: &[PathBuf],
        read_only: &[PathBuf],
    ) -> Result<(Vec<String>, Value, Option<Warning>)>;
    /// Removes what [`Self::prepare_credentials`] created; problems as messages.
    fn cleanup(&self, artifacts: &[PathBuf]) -> Vec<String>;
}

/// The driver of this platform.
pub fn driver() -> &'static dyn IsolationDriver {
    #[cfg(target_os = "macos")]
    {
        &macos::MacosDriver
    }
    #[cfg(windows)]
    {
        &windows::WindowsDriver
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        &generic::GenericDriver
    }
}

/// Builds the plan for `spec`, creating credential stores and Seatbelt
/// profiles in the sandbox directory.
pub fn plan(
    driver: &dyn IsolationDriver,
    layout: &SandboxLayout,
    spec: &IsolationSpec,
    writable: &[PathBuf],
    read_only: &[PathBuf],
) -> Result<IsolationPlan> {
    let mut plan = IsolationPlan::default();
    if spec.home == HomeMode::Isolated {
        plan.env = driver.home_env(layout);
    }
    let (credentials, env, artifacts) = driver.prepare_credentials(layout, spec.keychain)?;
    plan.env.extend(env);
    plan.artifacts = artifacts;
    let (wrapper, network, warning) = match driver.network(layout, spec, writable, read_only) {
        Ok(network) => network,
        Err(error) => {
            driver.cleanup(&plan.artifacts);
            return Err(error);
        }
    };
    plan.wrapper = wrapper;
    plan.warnings.extend(warning);
    plan.report = json!({
        "platform": std::env::consts::OS,
        "home": {"mode": spec.home, "path": (spec.home == HomeMode::Isolated).then(|| layout.home.clone())},
        "credentials": credentials,
        "network": network,
    });
    Ok(plan)
}

/// XDG directories under `home`, used on macOS and Linux.
pub(crate) fn xdg_env(home: &Path) -> Vec<(String, String)> {
    [
        ("XDG_CONFIG_HOME", home.join(".config")),
        ("XDG_DATA_HOME", home.join(".local/share")),
        ("XDG_CACHE_HOME", home.join(".cache")),
        ("XDG_STATE_HOME", home.join(".local/state")),
    ]
    .into_iter()
    .map(|(name, path)| {
        let _ = std::fs::create_dir_all(&path);
        (name.to_owned(), path.display().to_string())
    })
    .collect()
}
