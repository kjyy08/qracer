//! `run/owned.json`: the processes the daemon's adapters started for open
//! sessions, each with its start time.
//!
//! A daemon that stops normally cleans its sessions up, which empties the
//! file. A daemon that was killed leaves entries behind; the next daemon
//! for the same home ends those processes before it accepts connections.
//! It only ends a process whose pid and start time both still match the
//! entry: a pid that now belongs to another process is left alone. A
//! process group is ended as a whole while its leader matches, or while the
//! group still exists after its leader exited (the leader's pid cannot be
//! reused while the group lives). Temporary directories of an entry are
//! removed only if they are named `qracer-*` directly in the temp
//! directory, or are a sandbox directory directly in
//! `$QRACER_HOME/sandboxes/` (named by a sandbox id). Sandbox entries
//! (services, a running setup step, the managed app and a directory-only
//! entry with pid 0) carry
//! `sandbox` and `role` instead of a session; directories are removed only
//! after every running process was ended, and a directory named by an entry
//! whose process still runs is kept for every entry.
//!
//! `attached` lists the processes that sessions only attached to but may
//! leave a state in, such as the macOS adapter's synthetic activation. They
//! are never ended: their adapter kind is asked to undo that state. The list
//! is separate from `entries` so that an older daemon, which ends every
//! entry it reads, does not see them.
//!
//! A daemon killed between an adapter starting a process and the daemon
//! recording it leaves that one process unrecorded.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::registry::AdapterRegistry;
use qracer_core::adapter::OwnedProcess;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const SCHEMA_VERSION: u32 = 1;
/// Time processes get to exit after the polite signal (Unix).
const GRACE: Duration = Duration::from_secs(2);

/// One recorded process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub session: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub adapter: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<String>,
    /// `service:<id>`, `setup:<id>`, `app` or `sandbox_dir`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    pub pid: u32,
    /// Start time of `pid` in this OS's unit (see [`sys::started`]);
    /// `None` when the process had already exited when it was recorded.
    pub started: Option<u64>,
    #[serde(default)]
    pub group: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub temp_dirs: Vec<PathBuf>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Ledger {
    schema_version: u32,
    entries: Vec<Entry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    attached: Vec<Attached>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Attached {
    session: String,
    kind: String,
    pid: u32,
    started: Option<u64>,
}

impl Ledger {
    fn new() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            ..Self::default()
        }
    }
}

/// The file of one running daemon. It starts empty: [`recover`] has dealt
/// with what an earlier daemon left.
pub struct OwnedLedger {
    path: PathBuf,
    ledger: Mutex<Ledger>,
}

impl OwnedLedger {
    pub fn new(path: PathBuf) -> Self {
        OwnedLedger {
            path,
            ledger: Mutex::new(Ledger::new()),
        }
    }

    /// Records the processes `session` started.
    pub fn add(
        &self,
        session: &str,
        adapter: &str,
        kind: &str,
        processes: &[OwnedProcess],
    ) -> io::Result<()> {
        if processes.is_empty() {
            return Ok(());
        }
        let mut ledger = self.ledger.lock().expect("owned ledger lock");
        for process in processes {
            ledger.entries.push(Entry {
                session: session.to_owned(),
                adapter: adapter.to_owned(),
                kind: kind.to_owned(),
                sandbox: None,
                role: None,
                pid: process.pid,
                started: sys::started(process.pid),
                group: process.group,
                temp_dirs: process.temp_dirs.clone(),
            });
        }
        write(&self.path, &ledger)
    }

    /// Records the process that `session` attached to and may leave changed.
    pub fn add_attached(&self, session: &str, kind: &str, pid: u32) -> io::Result<()> {
        let mut ledger = self.ledger.lock().expect("owned ledger lock");
        ledger.attached.push(Attached {
            session: session.to_owned(),
            kind: kind.to_owned(),
            pid,
            started: sys::started(pid),
        });
        write(&self.path, &ledger)
    }

    /// Records a process (or, with pid 0, only a directory) of `sandbox`.
    pub fn add_sandbox(
        &self,
        sandbox: &str,
        role: &str,
        pid: u32,
        group: bool,
        temp_dirs: Vec<PathBuf>,
    ) -> io::Result<()> {
        let mut ledger = self.ledger.lock().expect("owned ledger lock");
        ledger.entries.push(Entry {
            session: String::new(),
            adapter: String::new(),
            kind: "sandbox".into(),
            sandbox: Some(sandbox.to_owned()),
            role: Some(role.to_owned()),
            pid,
            started: if pid == 0 { None } else { sys::started(pid) },
            group,
            temp_dirs,
        });
        write(&self.path, &ledger)
    }

    /// Forgets the entries of `sandbox` with `role`, or all of them.
    pub fn remove_sandbox(&self, sandbox: &str, role: Option<&str>) -> io::Result<()> {
        let mut ledger = self.ledger.lock().expect("owned ledger lock");
        let before = ledger.entries.len();
        ledger.entries.retain(|entry| {
            entry.sandbox.as_deref() != Some(sandbox)
                || role.is_some_and(|role| entry.role.as_deref() != Some(role))
        });
        if ledger.entries.len() == before {
            return Ok(());
        }
        write(&self.path, &ledger)
    }

    /// Forgets the processes of `session` once its cleanup succeeded.
    pub fn remove(&self, session: &str) -> io::Result<()> {
        let mut ledger = self.ledger.lock().expect("owned ledger lock");
        let before = ledger.entries.len();
        let attached = ledger.attached.len();
        ledger
            .entries
            .retain(|entry| entry.sandbox.is_some() || entry.session != session);
        ledger.attached.retain(|entry| entry.session != session);
        if ledger.entries.len() == before && ledger.attached.len() == attached {
            return Ok(());
        }
        write(&self.path, &ledger)
    }
}

/// Replaces the file at once (write a sibling, then rename).
fn write(path: &Path, ledger: &Ledger) -> io::Result<()> {
    let text = serde_json::to_vec_pretty(ledger).map_err(io::Error::other)?;
    let staged = path.with_extension("json.tmp");
    std::fs::write(&staged, text)?;
    std::fs::rename(&staged, path)
}

/// The entries in `path`; none if the file does not exist.
#[cfg(test)]
pub fn read(path: &Path) -> io::Result<Vec<Entry>> {
    read_ledger(path).map(|ledger| ledger.entries)
}

fn read_ledger(path: &Path) -> io::Result<Ledger> {
    let text = match std::fs::read(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Ledger::new()),
        Err(error) => return Err(error),
    };
    let ledger: Ledger =
        serde_json::from_slice(&text).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    if ledger.schema_version != SCHEMA_VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("schema_version {} is not supported", ledger.schema_version),
        ));
    }
    Ok(ledger)
}

/// What an entry's pid is now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Now {
    /// The recorded process is still running.
    Ours,
    /// Its leader exited but its process group still has members.
    OrphanGroup,
    /// Nothing of it runs any more.
    Gone,
    /// The pid belongs to a different process now.
    Reused,
}

/// Whether `pid` still is the process that was recorded with `started`.
fn is_same_process(pid: u32, started: Option<u64>) -> bool {
    started.is_some() && started == sys::started(pid)
}

fn classify(entry: &Entry) -> Now {
    match (entry.started, sys::started(entry.pid)) {
        (Some(recorded), Some(current)) if recorded == current => Now::Ours,
        (_, Some(_)) => Now::Reused,
        (Some(_), None) if entry.group && sys::group_exists(entry.pid) => Now::OrphanGroup,
        (_, None) => Now::Gone,
    }
}

fn running(entry: &Entry) -> bool {
    match classify(entry) {
        Now::Ours | Now::OrphanGroup => true,
        Now::Gone | Now::Reused => false,
    }
}

/// Ends what the entries in `path` left running, has `registry` undo what
/// was left in attached processes and empties the file.
/// Returns one record per entry for the daemon's status and log.
/// Directories of entries are removed once every process was dealt with,
/// so a directory is never pulled from under a process still ending.
pub async fn recover(path: &Path, sandboxes_dir: &Path, registry: &AdapterRegistry) -> Vec<Value> {
    let Ledger {
        entries, attached, ..
    } = match read_ledger(path) {
        Ok(ledger) => ledger,
        Err(error) => {
            // Keep the unreadable file for a person to look at.
            let aside = path.with_extension("json.unreadable");
            let _ = std::fs::rename(path, &aside);
            tracing::warn!(%error, file = %aside.display(), "cannot read the owned process record");
            return vec![json!({
                "error": format!("cannot read {}: {error}", path.display()),
                "moved_to": aside,
            })];
        }
    };
    if entries.is_empty() && attached.is_empty() {
        return Vec::new();
    }
    let mut results = Vec::new();
    let mut ending = Vec::new();
    let mut settled = Vec::new();
    for entry in entries {
        match classify(&entry) {
            Now::Ours | Now::OrphanGroup => {
                sys::end(&entry, false);
                ending.push(entry);
            }
            Now::Gone => settled.push((entry, "already_gone")),
            // Never touched: the pid is another process now.
            Now::Reused => settled.push((entry, "pid_reused_left_alone")),
        }
    }
    let deadline = Instant::now() + GRACE;
    while ending.iter().any(running) && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let mut ended = Vec::new();
    for entry in ending {
        let outcome = if running(&entry) {
            sys::end(&entry, true);
            tokio::time::sleep(Duration::from_millis(100)).await;
            if running(&entry) {
                "still_running".to_owned()
            } else {
                "killed".to_owned()
            }
        } else {
            "ended".to_owned()
        };
        ended.push((entry, outcome));
    }
    let held = Held::from(&ended);
    let settled = settled
        .into_iter()
        .map(|(entry, outcome)| (entry, outcome.to_owned()));
    for (entry, outcome) in ended.into_iter().chain(settled) {
        results.push(finish(entry, outcome, &held, sandboxes_dir).await);
    }
    for Attached {
        session,
        kind,
        pid,
        started,
    } in attached
    {
        let (outcome, restored) = if is_same_process(pid, started) {
            let restored = registry.restore_attached(&kind, pid).await;
            ("attached_left_running", restored)
        } else {
            ("already_gone", None)
        };
        results.push(json!({
            "session": session,
            "kind": kind,
            "pid": pid,
            "outcome": outcome,
            "restored": restored,
        }));
    }
    if let Err(error) = write(path, &Ledger::new()) {
        tracing::warn!(%error, "cannot empty the owned process record");
    }
    for result in &results {
        tracing::info!(%result, "recovered a process an earlier daemon started");
    }
    results
}

/// What processes that still run after recovery use: their directories
/// and their sandboxes.
struct Held {
    dirs: Vec<PathBuf>,
    sandboxes: Vec<String>,
}

impl Held {
    fn from(ended: &[(Entry, String)]) -> Self {
        let running = || {
            ended
                .iter()
                .filter(|(_, outcome)| outcome == "still_running")
                .map(|(entry, _)| entry)
        };
        Held {
            dirs: running()
                .flat_map(|entry| entry.temp_dirs.clone())
                .collect(),
            sandboxes: running()
                .filter_map(|entry| entry.sandbox.clone())
                .collect(),
        }
    }

    fn keeps(&self, entry: &Entry, dir: &PathBuf) -> bool {
        self.dirs.contains(dir)
            || entry
                .sandbox
                .as_ref()
                .is_some_and(|sandbox| self.sandboxes.contains(sandbox))
    }
}

/// Removes the entry's temporary directories unless a process that uses
/// them still runs.
async fn finish(entry: Entry, outcome: String, held: &Held, sandboxes_dir: &Path) -> Value {
    let mut dirs = Vec::new();
    for dir in &entry.temp_dirs {
        let status = if held.keeps(&entry, dir) {
            "kept: a process using it still runs".to_owned()
        } else {
            match removable(dir).or_else(|temp| sandbox_dir(dir, sandboxes_dir).map_err(|_| temp)) {
                Ok(()) => remove_dir(dir).await,
                Err(reason) => format!("kept: {reason}"),
            }
        };
        dirs.push(json!({"path": dir, "status": status}));
    }
    json!({
        "session": entry.session,
        "sandbox": entry.sandbox,
        "role": entry.role,
        "adapter": entry.adapter,
        "kind": entry.kind,
        "pid": entry.pid,
        "group": entry.group,
        "outcome": outcome,
        "temp_dirs": dirs,
    })
}

/// Only `qracer-*` directories directly in the temp directory, never a
/// symlink.
fn removable(dir: &Path) -> Result<(), String> {
    if !dir.is_absolute() {
        return Err("not an absolute path".into());
    }
    let named = dir
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with("qracer-"));
    if !named {
        return Err("not named qracer-*".into());
    }
    let canonical = |path: &Path| std::fs::canonicalize(path).ok();
    let temp = canonical(&std::env::temp_dir());
    if temp.is_none() || dir.parent().and_then(canonical) != temp {
        return Err("not directly in the temp directory".into());
    }
    match std::fs::symlink_metadata(dir) {
        Ok(meta) if !meta.is_dir() => Err("not a directory".into()),
        _ => Ok(()),
    }
}

/// Only a directory named by a sandbox id directly in `sandboxes_dir`,
/// never a symlink.
fn sandbox_dir(dir: &Path, sandboxes_dir: &Path) -> Result<(), String> {
    let named = dir
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| qracer_core::sandbox::SandboxId::parse(name).is_ok());
    if !dir.is_absolute() || !named {
        return Err("not a sandbox directory".into());
    }
    let canonical = |path: &Path| std::fs::canonicalize(path).ok();
    let root = canonical(sandboxes_dir);
    if root.is_none() || dir.parent().and_then(canonical) != root {
        return Err("not directly in the sandboxes directory".into());
    }
    match std::fs::symlink_metadata(dir) {
        Ok(meta) if !meta.is_dir() => Err("not a directory".into()),
        _ => Ok(()),
    }
}

async fn remove_dir(dir: &Path) -> String {
    // Helper processes that just exited may still be flushing files.
    let mut last = String::new();
    for _ in 0..10 {
        match std::fs::remove_dir_all(dir) {
            Ok(()) => return "removed".into(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return "already_gone".into();
            }
            Err(error) => last = error.to_string(),
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    format!("kept: {last}")
}

#[cfg(unix)]
mod sys {
    use super::Entry;

    /// Microseconds since the epoch at which `pid` started.
    #[cfg(target_os = "macos")]
    pub fn started(pid: u32) -> Option<u64> {
        let pid = i32::try_from(pid).ok().filter(|pid| *pid > 0)?;
        // SAFETY: plain data, filled by proc_pidinfo below.
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
        // SAFETY: proc_pidinfo writes at most `size` bytes into `info`.
        let written = unsafe {
            libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size)
        };
        if written != size {
            return None;
        }
        Some(info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec)
    }

    /// Clock ticks after boot at which `pid` started.
    #[cfg(target_os = "linux")]
    pub fn started(pid: u32) -> Option<u64> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        super::stat_start_time(&stat)
    }

    /// No start time on other systems: nothing is ever ended there.
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    pub fn started(_pid: u32) -> Option<u64> {
        None
    }

    pub fn group_exists(pgid: u32) -> bool {
        let Ok(pgid) = i32::try_from(pgid) else {
            return false;
        };
        // SAFETY: signal 0 only checks; pgid > 1 so it never names every
        // process or init's group.
        pgid > 1 && unsafe { libc::killpg(pgid, 0) } == 0
    }

    /// SIGTERM, or SIGKILL with `force`, to the process or its group.
    pub fn end(entry: &Entry, force: bool) {
        let Ok(pid) = i32::try_from(entry.pid) else {
            return;
        };
        if pid <= 1 {
            return;
        }
        let signal = if force { libc::SIGKILL } else { libc::SIGTERM };
        // SAFETY: plain kill(2)/killpg(2) on a pid the caller matched
        // against its recorded start time (or a group that still exists
        // after its recorded leader exited); pid > 1.
        unsafe {
            if entry.group {
                libc::killpg(pid, signal);
            } else {
                libc::kill(pid, signal);
            }
        }
    }
}

#[cfg(windows)]
mod sys {
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, STILL_ACTIVE};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        PROCESS_TERMINATE, TerminateProcess,
    };

    use super::Entry;

    struct Process(HANDLE);

    impl Drop for Process {
        fn drop(&mut self) {
            // SAFETY: the handle came from OpenProcess and is closed once.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }

    fn open(pid: u32, access: u32) -> Option<Process> {
        // SAFETY: plain OpenProcess; a null handle means failure.
        let handle = unsafe { OpenProcess(access, 0, pid) };
        (!handle.is_null()).then_some(Process(handle))
    }

    /// Creation time (FILETIME) of a process that has not exited.
    fn creation(process: &Process) -> Option<u64> {
        let mut code = 0u32;
        // SAFETY: a process handle with query access and an out pointer.
        if unsafe { GetExitCodeProcess(process.0, &mut code) } == 0 || code != STILL_ACTIVE as u32 {
            return None;
        }
        let zero = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let mut times = [zero; 4];
        let [created, exited, kernel, user] = &mut times;
        // SAFETY: a process handle with query access and four out pointers.
        if unsafe { GetProcessTimes(process.0, created, exited, kernel, user) } == 0 {
            return None;
        }
        Some(u64::from(created.dwHighDateTime) << 32 | u64::from(created.dwLowDateTime))
    }

    /// Creation time of `pid` as a FILETIME value.
    pub fn started(pid: u32) -> Option<u64> {
        creation(&open(pid, PROCESS_QUERY_LIMITED_INFORMATION)?)
    }

    /// Process groups are Unix only; the web adapter's job object ends
    /// Chrome with the daemon on Windows.
    pub fn group_exists(_pgid: u32) -> bool {
        false
    }

    /// Terminates the process if it is still the recorded one. Windows has
    /// no polite signal for an arbitrary process, so this does not wait
    /// for `force`.
    pub fn end(entry: &Entry, _force: bool) {
        let Some(process) = open(
            entry.pid,
            PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION,
        ) else {
            return;
        };
        // Checked again on the handle that terminates, so a pid reused in
        // between is never hit.
        if entry.started.is_some() && creation(&process) == entry.started {
            // SAFETY: a process handle with terminate access.
            unsafe {
                TerminateProcess(process.0, 1);
            }
        }
    }
}

/// The start time (field 22) from a Linux `/proc/<pid>/stat` line. The
/// command name in field 2 may hold spaces and parentheses.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn stat_start_time(stat: &str) -> Option<u64> {
    let after_name = &stat[stat.rfind(')')? + 1..];
    // Fields from 3 (state) on; the start time is field 22.
    after_name.split_whitespace().nth(22 - 3)?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(pid: u32, started: Option<u64>) -> Entry {
        Entry {
            session: "s-1".into(),
            adapter: "web".into(),
            kind: "web".into(),
            sandbox: None,
            role: None,
            pid,
            started,
            group: false,
            temp_dirs: Vec::new(),
        }
    }

    #[test]
    fn reads_the_start_time_from_a_linux_stat_line() {
        let fields: Vec<String> = (3..=30).map(|n| n.to_string()).collect();
        let line = format!("4242 (we ird) (name)) {}", fields.join(" "));
        assert_eq!(stat_start_time(&line), Some(22));
        assert_eq!(stat_start_time("4242 (short) S 1"), None);
        assert_eq!(stat_start_time("no parenthesis"), None);
    }

    #[test]
    fn the_ledger_records_and_forgets_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("owned.json");
        let ledger = OwnedLedger::new(path.clone());
        let me = std::process::id();
        let process = |pid| OwnedProcess {
            pid,
            group: true,
            temp_dirs: vec![PathBuf::from("/tmp/qracer-x")],
        };
        ledger.add("a", "web", "web", &[process(me)]).unwrap();
        ledger.add("b", "mac", "macos", &[process(me)]).unwrap();
        ledger.add("c", "fake", "fake", &[]).unwrap();
        let entries = read(&path).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].session, "a");
        assert_eq!(entries[1].kind, "macos");
        assert!(entries[0].group);
        if cfg!(any(target_os = "macos", target_os = "linux", windows)) {
            assert!(entries[0].started.is_some(), "{entries:?}");
        }
        ledger.remove("a").unwrap();
        ledger.remove("nobody").unwrap();
        let entries = read(&path).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].session, "b");
        ledger.remove("b").unwrap();
        assert!(read(&path).unwrap().is_empty());
        ledger.add_attached("d", "macos", me).unwrap();
        assert!(read(&path).unwrap().is_empty(), "an entry is ended");
        assert_eq!(read_ledger(&path).unwrap().attached[0].pid, me);
        ledger.remove("d").unwrap();
        assert!(read_ledger(&path).unwrap().attached.is_empty());
        assert!(!path.with_extension("json.tmp").exists());
    }

    async fn recover_entries(path: &Path, sandboxes_dir: &Path) -> Vec<Value> {
        recover(path, sandboxes_dir, &AdapterRegistry::new()).await
    }

    struct Restoring(Mutex<Vec<u32>>);

    #[async_trait::async_trait]
    impl crate::registry::AdapterFactory for Restoring {
        async fn create(
            &self,
            _spec: &qracer_core::protocol::AdapterSpec,
        ) -> qracer_core::Result<std::sync::Arc<dyn qracer_core::adapter::Adapter>> {
            unreachable!()
        }

        async fn restore_attached(&self, pid: u32) -> Option<Value> {
            self.0.lock().unwrap().push(pid);
            Some(json!({"kind": "synthetic_activation", "ok": true}))
        }
    }

    /// Harm if it fails: an app a person works in is ended, or it stays
    /// activated behind their windows after the daemon was killed.
    #[tokio::test]
    async fn what_a_killed_daemon_left_in_an_attached_process_is_undone_without_ending_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("owned.json");
        let me = std::process::id();
        let factory = std::sync::Arc::new(Restoring(Mutex::default()));
        let mut registry = AdapterRegistry::new();
        registry.register("macos", factory.clone());

        OwnedLedger::new(path.clone())
            .add_attached("s-1", "macos", me)
            .unwrap();
        let recovered = recover(&path, dir.path(), &registry).await;
        assert_eq!(recovered[0]["outcome"], "attached_left_running");
        assert_eq!(recovered[0]["restored"]["ok"], true);
        assert_eq!(*factory.0.lock().unwrap(), [me]);
        assert!(recover(&path, dir.path(), &registry).await.is_empty());

        let mut reused = Ledger::new();
        reused.attached.push(Attached {
            session: "s-2".into(),
            kind: "macos".into(),
            pid: me,
            started: Some(1),
        });
        write(&path, &reused).unwrap();
        let recovered = recover(&path, dir.path(), &registry).await;
        assert_eq!(recovered[0]["outcome"], "already_gone");
        assert_eq!(*factory.0.lock().unwrap(), [me], "another process got it");
    }

    #[test]
    fn missing_and_unreadable_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("owned.json");
        assert!(read(&path).unwrap().is_empty());
        std::fs::write(&path, "{not json").unwrap();
        assert!(read(&path).is_err());
        std::fs::write(&path, r#"{"schema_version": 9, "entries": []}"#).unwrap();
        assert!(read(&path).is_err());
    }

    #[test]
    fn only_qracer_directories_in_the_temp_directory_are_removable() {
        let inside = tempfile::Builder::new()
            .prefix("qracer-test-")
            .tempdir()
            .unwrap();
        removable(inside.path()).unwrap();
        let other = tempfile::Builder::new().prefix("other-").tempdir().unwrap();
        assert!(removable(other.path()).unwrap_err().contains("qracer-*"));
        let nested = inside.path().join("qracer-nested");
        std::fs::create_dir(&nested).unwrap();
        assert!(removable(&nested).unwrap_err().contains("temp directory"));
        assert!(removable(Path::new("qracer-relative")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_named_like_a_profile_is_not_removable() {
        let target = tempfile::tempdir().unwrap();
        let link = std::env::temp_dir().join(format!("qracer-link-{}", std::process::id()));
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(target.path(), &link).unwrap();
        let refused = removable(&link);
        std::fs::remove_file(&link).unwrap();
        assert!(refused.unwrap_err().contains("not a directory"));
    }

    #[test]
    fn this_process_is_ours_only_with_its_own_start_time() {
        let me = std::process::id();
        let Some(started) = sys::started(me) else {
            return; // no start times on this system
        };
        assert_eq!(classify(&entry(me, Some(started))), Now::Ours);
        assert_eq!(classify(&entry(me, Some(started + 1))), Now::Reused);
        assert_eq!(classify(&entry(me, None)), Now::Reused);
    }

    /// A child in its own process group, reaped by a thread once it exits.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn sleeper(group: bool) -> u32 {
        use std::os::unix::process::CommandExt;
        let mut command = std::process::Command::new("sleep");
        command.arg("60");
        if group {
            command.process_group(0);
        }
        let mut child = command.spawn().unwrap();
        let pid = child.id();
        std::thread::spawn(move || child.wait());
        pid
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn gone(pid: u32) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if sys::started(pid).is_none() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    async fn recovery_ends_matching_processes_and_leaves_reused_pids_alone() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("owned.json");
        let single = sleeper(false);
        let grouped = sleeper(true);
        let stranger = sleeper(false);
        let profile = tempfile::Builder::new()
            .prefix("qracer-recovery-")
            .tempdir()
            .unwrap()
            .keep();
        let foreign = tempfile::Builder::new()
            .prefix("not-ours-")
            .tempdir()
            .unwrap();
        let mut grouped_entry = entry(grouped, sys::started(grouped));
        grouped_entry.group = true;
        grouped_entry.temp_dirs = vec![profile.clone(), foreign.path().to_path_buf()];
        let reused = entry(stranger, sys::started(stranger).map(|s| s + 1));
        let entries = vec![
            entry(single, sys::started(single)),
            grouped_entry,
            reused,
            entry(u32::MAX - 1, Some(1)),
        ];
        let ledger = Ledger {
            entries,
            ..Ledger::new()
        };
        write(&path, &ledger).unwrap();

        let results = recover_entries(&path, home.path()).await;
        let outcome = |pid: u32| {
            results
                .iter()
                .find(|r| r["pid"] == pid)
                .map(|r| r["outcome"].as_str().unwrap().to_owned())
                .unwrap()
        };
        assert!(gone(single), "{results:?}");
        assert!(gone(grouped), "{results:?}");
        assert_eq!(outcome(single), "ended");
        assert_eq!(outcome(grouped), "ended");
        assert_eq!(outcome(stranger), "pid_reused_left_alone");
        assert_eq!(outcome(u32::MAX - 1), "already_gone");
        assert!(sys::started(stranger).is_some(), "a reused pid was ended");
        assert!(!profile.exists(), "{results:?}");
        assert!(foreign.path().exists(), "{results:?}");
        assert!(read(&path).unwrap().is_empty());
        assert!(recover_entries(&path, home.path()).await.is_empty());
        // SAFETY: plain kill of this test's own child.
        unsafe {
            libc::kill(stranger as i32, libc::SIGKILL);
        }
    }

    /// Harm if it fails: services of a sandbox outlive a killed daemon, or
    /// recovery deletes a directory that is not a sandbox's.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    async fn recovery_ends_sandbox_services_then_removes_only_sandbox_directories() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("owned.json");
        let sandboxes = home.path().join("sandboxes");
        let id = qracer_core::sandbox::SandboxId::generate();
        let run_dir = sandboxes.join(id.as_str());
        std::fs::create_dir_all(run_dir.join("logs")).unwrap();
        let outside = home.path().join("not-a-sandbox");
        std::fs::create_dir_all(&outside).unwrap();
        let service = sleeper(true);
        let ledger = OwnedLedger::new(path.clone());
        ledger
            .add_sandbox(
                id.as_str(),
                "sandbox_dir",
                0,
                false,
                vec![run_dir.clone(), outside.clone()],
            )
            .unwrap();
        ledger
            .add_sandbox(
                id.as_str(),
                "service:api",
                service,
                true,
                vec![run_dir.clone()],
            )
            .unwrap();
        ledger.add("s-1", "fake", "fake", &[]).unwrap();
        assert_eq!(read(&path).unwrap().len(), 2);
        drop(ledger);

        let results = recover_entries(&path, &sandboxes).await;
        assert!(gone(service), "{results:?}");
        assert!(!run_dir.exists(), "{results:?}");
        assert!(outside.exists(), "{results:?}");
        let api = results.iter().find(|r| r["role"] == "service:api").unwrap();
        assert_eq!(api["outcome"], "ended");
        assert_eq!(api["sandbox"], id.as_str());
        assert!(read(&path).unwrap().is_empty());
    }

    /// Harm if it fails: recovery removes a sandbox folder while one of
    /// its processes survived the kill and still writes in it.
    #[tokio::test]
    async fn a_process_that_still_runs_keeps_its_sandbox_directory() {
        let home = tempfile::tempdir().unwrap();
        let sandboxes = home.path().join("sandboxes");
        let id = qracer_core::sandbox::SandboxId::generate();
        let run_dir = sandboxes.join(id.as_str());
        std::fs::create_dir_all(&run_dir).unwrap();
        let mut service = entry(4_000_000, Some(1));
        service.sandbox = Some(id.to_string());
        service.role = Some("service:api".into());
        let mut dir = entry(0, None);
        dir.sandbox = Some(id.to_string());
        dir.role = Some("sandbox_dir".into());
        dir.temp_dirs = vec![run_dir.clone()];
        let ended = vec![(service, "still_running".to_owned())];
        let held = Held::from(&ended);
        let result = finish(dir.clone(), "already_gone".into(), &held, &sandboxes).await;
        assert!(run_dir.exists(), "{result}");
        let nothing = Held::from(&[]);
        finish(dir, "already_gone".into(), &nothing, &sandboxes).await;
        assert!(!run_dir.exists());
    }

    #[test]
    fn the_ledger_forgets_sandbox_entries_by_role_or_whole() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = OwnedLedger::new(dir.path().join("owned.json"));
        ledger
            .add_sandbox("A1", "sandbox_dir", 0, false, Vec::new())
            .unwrap();
        ledger
            .add_sandbox("A1", "service:db", std::process::id(), true, Vec::new())
            .unwrap();
        ledger
            .add_sandbox("B2", "app", std::process::id(), true, Vec::new())
            .unwrap();
        ledger.remove("A1").unwrap();
        assert_eq!(
            read(&dir.path().join("owned.json")).unwrap().len(),
            3,
            "sessions never remove sandbox entries"
        );
        ledger.remove_sandbox("A1", Some("service:db")).unwrap();
        assert_eq!(read(&dir.path().join("owned.json")).unwrap().len(), 2);
        ledger.remove_sandbox("A1", None).unwrap();
        let left = read(&dir.path().join("owned.json")).unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].sandbox.as_deref(), Some("B2"));
    }

    #[tokio::test]
    async fn an_unreadable_record_is_moved_aside() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("owned.json");
        std::fs::write(&path, "garbage").unwrap();
        let results = recover_entries(&path, home.path()).await;
        assert_eq!(results.len(), 1);
        assert!(results[0]["error"].is_string());
        assert!(!path.exists());
        assert!(path.with_extension("json.unreadable").exists());
    }
}
