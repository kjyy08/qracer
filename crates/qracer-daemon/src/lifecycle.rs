use crate::home::Home;
use serde::{Deserialize, Serialize};
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

const MAX_STATE_BYTES: u64 = 64 * 1024;
static PANIC_HOOK_INSTALLED: OnceLock<()> = OnceLock::new();
static PANIC_HOOK_ACTIVE: AtomicBool = AtomicBool::new(false);
static PANIC_LOG_HOME: Mutex<Option<Home>> = Mutex::new(None);
static LAST_PANIC_LOCATION: Mutex<Option<String>> = Mutex::new(None);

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
    #[serde(skip)]
    previous_unclean: Option<PreviousDaemon>,
}

/// The daemon that ran before this one and ended without recording a stop.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PreviousDaemon {
    pub pid: u32,
    pub version: String,
    pub started_at: String,
    pub exit: &'static str,
}

fn schema_version() -> u32 {
    1
}

impl Lifecycle {
    pub(crate) fn start(home: &Home, version: &str) -> Self {
        let mut previous_unclean = None;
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
                        previous_unclean = Some(PreviousDaemon {
                            pid: previous.pid,
                            version: previous.version,
                            started_at: previous.started_at,
                            exit: "unclean",
                        });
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
            previous_unclean,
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

/// Guards the daemon's lifecycle state across normal shutdown and fatal
/// unwinds. Recovered task panics (caught by `JoinSet`) do NOT drop this
/// guard, so `daemon-state.json` stays `"running"` while the daemon lives;
/// only a fatal unwind of the server loop itself marks `exit_reason: "panic"`.
pub(crate) struct LifecycleGuard {
    lifecycle: Lifecycle,
    home: Home,
    version: String,
    stopped: bool,
}

impl LifecycleGuard {
    pub(crate) fn start(home: Home, version: String) -> Self {
        let lifecycle = Lifecycle::start(&home, &version);
        Self {
            lifecycle,
            home,
            version,
            stopped: false,
        }
    }

    pub(crate) fn previous_unclean(&self) -> Option<PreviousDaemon> {
        self.lifecycle.previous_unclean.clone()
    }

    pub(crate) fn stop(&mut self, reason: &str, open_sessions: usize) {
        if self.stopped {
            return;
        }
        self.stopped = true;
        self.lifecycle.stop(&self.home, reason, open_sessions);
    }
}

impl Drop for LifecycleGuard {
    fn drop(&mut self) {
        if !self.stopped && std::thread::panicking() {
            let location = LAST_PANIC_LOCATION
                .try_lock()
                .ok()
                .and_then(|slot| slot.clone())
                .unwrap_or_else(|| "unknown".to_owned());
            record_panic(&self.home, &self.version, &location);
        }
    }
}

/// Records a fatal daemon panic to `run/daemon-state.json` atomically with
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
            previous_unclean: None,
        });
    state.state = "stopped".into();
    state.ended_at = Some(jiff::Timestamp::now().to_string());
    state.exit_reason = Some("panic".into());
    state.panic_location = Some(location.to_owned());
    let Ok(bytes) = serde_json::to_vec(&state) else {
        return;
    };
    let _ = home.write_private(&home.daemon_state_path(), &bytes);
}

/// Appends one minimal, lock-free panic line directly to `daemon.log` without
/// invoking `tracing` (safe even when a panic originated inside a logger).
pub(crate) fn append_panic_log(home: &Home, thread: &str, location: &str) {
    let line = format!(
        "daemon_panic pid={} thread={} location={}\n",
        std::process::id(),
        thread,
        location
    );
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(home.log_path())
    {
        let _ = file.write_all(line.as_bytes());
    }
}

struct PanicHookGuard(&'static AtomicBool);

impl Drop for PanicHookGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Installs a process-wide panic hook for the daemon (once per process) that
/// appends a single minimal `daemon_panic` line directly to `daemon.log`
/// under a re-entrancy guard (`AtomicBool`), without calling `tracing` and
/// without falsely marking a still-running daemon as `"stopped"`.
pub(crate) fn install_panic_hook(home: Home, _version: String) {
    if let Ok(mut slot) = PANIC_LOG_HOME.lock() {
        *slot = Some(home);
    }
    PANIC_HOOK_INSTALLED.get_or_init(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if PANIC_HOOK_ACTIVE
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                let _reset = PanicHookGuard(&PANIC_HOOK_ACTIVE);
                let location = info
                    .location()
                    .map(|loc| format!("{}:{}:{}", loc.file(), loc.line(), loc.column()))
                    .unwrap_or_else(|| "unknown".to_owned());
                let thread = std::thread::current()
                    .name()
                    .unwrap_or("unnamed")
                    .to_owned();
                if let Ok(mut last) = LAST_PANIC_LOCATION.try_lock() {
                    *last = Some(location.clone());
                }
                let target_home = PANIC_LOG_HOME.try_lock().ok().and_then(|slot| slot.clone());
                if let Some(target_home) = target_home {
                    append_panic_log(&target_home, &thread, &location);
                }
            }
            previous(info);
        }));
    });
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

    static PANIC_HOOK_TEST_LOCK: Mutex<()> = Mutex::new(());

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

    #[test]
    fn caught_thread_panic_logs_without_marking_running_daemon_stopped() {
        let _lock = PANIC_HOOK_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let home = Home::new(dir.path());
        home.ensure_dirs().unwrap();
        let _guard = LifecycleGuard::start(home.clone(), "0.3.0 (test)".into());
        install_panic_hook(home.clone(), "0.3.0 (test)".into());

        // Simulate a worker/connection task panic caught by JoinSet/thread join.
        let joined = std::thread::spawn(|| {
            panic!("simulated connection task panic");
        })
        .join();
        assert!(joined.is_err());

        // Daemon is still running: daemon-state.json MUST remain "running".
        let bytes = std::fs::read(home.daemon_state_path()).unwrap();
        let state: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            state["state"], "running",
            "caught task panic must not mark a live daemon stopped: {state}"
        );
        assert!(
            state.get("exit_reason").is_none(),
            "caught task panic must not set exit_reason: {state}"
        );

        // Minimal panic record must have been appended to daemon.log without tracing.
        let log = std::fs::read_to_string(home.log_path()).unwrap();
        assert!(
            log.contains("daemon_panic"),
            "daemon.log must contain minimal panic entry: {log}"
        );
    }

    #[test]
    fn fatal_lifecycle_unwind_marks_daemon_stopped_with_panic_reason() {
        let _lock = PANIC_HOOK_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let home = Home::new(dir.path());
        home.ensure_dirs().unwrap();
        install_panic_hook(home.clone(), "0.3.0 (test)".into());

        let home_for_thread = home.clone();
        let joined = std::thread::spawn(move || {
            let _guard = LifecycleGuard::start(home_for_thread, "0.3.0 (test)".into());
            panic!("fatal server loop panic");
        })
        .join();
        assert!(joined.is_err());

        let bytes = std::fs::read(home.daemon_state_path()).unwrap();
        let state: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(state["state"], "stopped");
        assert_eq!(state["exit_reason"], "panic");
        assert!(state["panic_location"].as_str().is_some());
    }

    #[test]
    fn concurrent_same_pid_writes_and_panics_do_not_collide_or_corrupt_state() {
        let _lock = PANIC_HOOK_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let home = Home::new(dir.path());
        home.ensure_dirs().unwrap();
        let _lifecycle = Lifecycle::start(&home, "0.3.0 (test)");
        install_panic_hook(home.clone(), "0.3.0 (test)".into());

        // 1. Concurrent panicking threads under the installed panic hook
        let panic_barrier = std::sync::Arc::new(std::sync::Barrier::new(4));
        let panic_handles: Vec<_> = (0..4)
            .map(|idx| {
                let b = panic_barrier.clone();
                std::thread::spawn(move || {
                    b.wait();
                    panic!("concurrent panic #{idx}");
                })
            })
            .collect();
        for handle in panic_handles {
            assert!(handle.join().is_err());
        }
        // State stays "running" because all 4 panics were caught on worker threads.
        let running: serde_json::Value =
            serde_json::from_slice(&std::fs::read(home.daemon_state_path()).unwrap()).unwrap();
        assert_eq!(running["state"], "running");

        // 2. Concurrent write_private + record_panic within the same PID
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
        let mut handles = Vec::new();
        for idx in 0..8 {
            let h = home.clone();
            let b = barrier.clone();
            handles.push(std::thread::spawn(move || {
                b.wait();
                let payload = format!(r#"{{"worker":{idx}}}"#);
                h.write_private(&h.run_dir().join("concurrent.json"), payload.as_bytes())
                    .expect("concurrent write_private must not collide on tmp filename");
                record_panic(&h, "0.3.0 (test)", &format!("worker.rs:{idx}:1"));
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }

        let bytes = std::fs::read(home.daemon_state_path()).unwrap();
        let state: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(state["state"], "stopped");
        assert_eq!(state["exit_reason"], "panic");
        let leftovers: Vec<_> = std::fs::read_dir(home.run_dir())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "leftover tmp files: {leftovers:?}");
    }

    #[cfg(unix)]
    #[test]
    fn panic_hook_and_record_panic_handle_write_failures_gracefully() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let home = Home::new(dir.path());
        home.ensure_dirs().unwrap();
        let _lifecycle = Lifecycle::start(&home, "0.3.0 (test)");

        let logs_dir = home.log_path().parent().unwrap().to_path_buf();
        std::fs::set_permissions(home.run_dir(), std::fs::Permissions::from_mode(0o500)).unwrap();
        std::fs::set_permissions(&logs_dir, std::fs::Permissions::from_mode(0o500)).unwrap();

        // Must not panic or abort when run/ and logs/ are unwritable.
        record_panic(&home, "0.3.0 (test)", "readonly.rs:1:1");
        append_panic_log(&home, "readonly-thread", "readonly.rs:1:1");

        std::fs::set_permissions(home.run_dir(), std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(&logs_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
}
