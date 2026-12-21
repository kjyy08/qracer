use crate::home::Home;
use serde::{Deserialize, Serialize};
use std::io::{self, Read};
use std::path::Path;

const MAX_STATE_BYTES: u64 = 64 * 1024;

#[derive(Serialize, Deserialize)]
pub(crate) struct Lifecycle {
    #[serde(default = "schema_version")]
    schema_version: u32,
    pid: u32,
    version: String,
    started_at: String,
    #[serde(default)]
    parent_pid: Option<u32>,
    state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ended_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    exit_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    open_sessions_at_exit: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    panic_location: Option<String>,
}

fn schema_version() -> u32 {
    1
}

impl Lifecycle {
    pub(crate) fn start(home: &Home, version: &str) -> Self {
        match read_state(&home.daemon_state_path()) {
            Ok(bytes) => match serde_json::from_slice::<Self>(&bytes) {
                Ok(previous)
                    if previous.schema_version == 1
                        && matches!(previous.state.as_str(), "running" | "stopped") =>
                {
                    if previous.state == "running" && pid_is_gone(previous.pid) {
                        tracing::warn!(
                            event = "previous_daemon_unclean_exit",
                            previous_pid = previous.pid,
                            previous_started_at = %previous.started_at,
                            previous_version = %previous.version,
                            previous_parent_pid = ?previous.parent_pid,
                            "previous_daemon_unclean_exit"
                        );
                    }
                }
                _ => tracing::warn!(
                    event = "daemon_state_unreadable",
                    "ignoring invalid or unsupported daemon state"
                ),
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                tracing::warn!(%error, event = "daemon_state_unreadable", "cannot read daemon state")
            }
        }
        let state = Self {
            schema_version: 1,
            pid: std::process::id(),
            version: version.to_owned(),
            started_at: jiff::Timestamp::now().to_string(),
            parent_pid: parent_pid(),
            state: "running".into(),
            ended_at: None,
            exit_reason: None,
            open_sessions_at_exit: None,
            panic_location: None,
        };
        state.persist(home);
        state
    }

    pub(crate) fn stop(&mut self, home: &Home, reason: &str, open_sessions: usize) {
        self.state = "stopped".into();
        self.ended_at = Some(jiff::Timestamp::now().to_string());
        self.exit_reason = Some(reason.into());
        self.open_sessions_at_exit = Some(open_sessions);
        self.persist(home);
        tracing::info!(
            event = "daemon_stopped",
            pid = self.pid,
            exit_reason = reason,
            open_sessions_at_exit = open_sessions,
            "daemon stopped"
        );
    }

    fn persist(&self, home: &Home) {
        let bytes = serde_json::to_vec(self).expect("daemon state serializes");
        if let Err(error) = home.write_private(&home.daemon_state_path(), &bytes) {
            tracing::warn!(%error, event = "daemon_state_write_failed", "cannot write daemon state");
        }
    }
}

/// Records a daemon panic to `run/daemon-state.json` atomically with
/// `exit_reason: "panic"` and the panic source location (no user text).
pub(crate) fn record_panic(home: &Home, version: &str, location: &str) {
    let mut state = read_state(&home.daemon_state_path())
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Lifecycle>(&bytes).ok())
        .filter(|prev| prev.pid == std::process::id())
        .unwrap_or_else(|| Lifecycle {
            schema_version: 1,
            pid: std::process::id(),
            version: version.to_owned(),
            started_at: jiff::Timestamp::now().to_string(),
            parent_pid: parent_pid(),
            state: "running".into(),
            ended_at: None,
            exit_reason: None,
            open_sessions_at_exit: None,
            panic_location: None,
        });
    state.state = "stopped".into();
    state.ended_at = Some(jiff::Timestamp::now().to_string());
    state.exit_reason = Some("panic".into());
    state.panic_location = Some(location.to_owned());
    state.persist(home);
}

/// Installs a process-wide panic hook for the daemon that logs structured
/// `daemon_panic` diagnostics to `daemon.log` and records `exit_reason: "panic"`
/// in `run/daemon-state.json`, then chains to the previous panic hook.
pub(crate) fn install_panic_hook(home: Home, version: String) {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let location = info
            .location()
            .map(|loc| format!("{}:{}:{}", loc.file(), loc.line(), loc.column()))
            .unwrap_or_else(|| "unknown".to_owned());
        let thread = std::thread::current()
            .name()
            .unwrap_or("unnamed")
            .to_owned();
        tracing::error!(
            event = "daemon_panic",
            pid = std::process::id(),
            thread = %thread,
            location = %location,
            "daemon panicked"
        );
        record_panic(&home, &version, &location);
        previous(info);
    }));
}

fn read_state(path: &Path) -> io::Result<Vec<u8>> {
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "daemon state must be a regular file no larger than 64 KiB",
        )
    };
    let metadata = std::fs::symlink_metadata(path)?;
    if !metadata.file_type().is_file() || metadata.len() > MAX_STATE_BYTES {
        return Err(invalid());
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x0020_0000);
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.file_type().is_file() || metadata.len() > MAX_STATE_BYTES {
        return Err(invalid());
    }
    let mut bytes = Vec::new();
    file.take(MAX_STATE_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_STATE_BYTES {
        return Err(invalid());
    }
    Ok(bytes)
}

#[cfg(unix)]
fn parent_pid() -> Option<u32> {
    u32::try_from(unsafe { libc::getppid() }).ok()
}

#[cfg(not(unix))]
fn parent_pid() -> Option<u32> {
    None
}

#[cfg(unix)]
fn pid_is_gone(pid: u32) -> bool {
    let Ok(pid) = i32::try_from(pid) else {
        return false;
    };
    pid > 0
        && unsafe { libc::kill(pid, 0) } != 0
        && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

#[cfg(windows)]
fn pid_is_gone(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_INVALID_PARAMETER};
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    if pid == 0 {
        return false;
    }
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return std::io::Error::last_os_error().raw_os_error()
            == Some(ERROR_INVALID_PARAMETER as i32);
    }
    unsafe {
        CloseHandle(handle);
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_panic_writes_stopped_panic_state_to_daemon_state_json() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home::new(dir.path());
        home.ensure_dirs().unwrap();
        let _lifecycle = Lifecycle::start(&home, "0.4.0 (test)");

        record_panic(
            &home,
            "0.4.0 (test)",
            "crates/qracer-daemon/src/server.rs:42:1",
        );

        let bytes = std::fs::read(home.daemon_state_path()).unwrap();
        let state: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(state["schema_version"], 1);
        assert_eq!(state["state"], "stopped");
        assert_eq!(state["exit_reason"], "panic");
        assert!(state["ended_at"].as_str().is_some());
        assert_eq!(
            state["panic_location"],
            "crates/qracer-daemon/src/server.rs:42:1"
        );
    }
}
