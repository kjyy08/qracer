//! The process tree of a started program, ended as a whole.
//!
//! Unix: the child starts a new process group; ending it sends the group a
//! signal, then SIGKILL after a grace period, so grandchildren do not
//! outlive it. Windows: the child starts suspended, is put in a job object
//! with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` (a failed assignment kills it)
//! and only then resumed, so no grandchild can start outside the job.

use std::ffi::OsString;
use std::time::Duration;
#[cfg(unix)]
use std::time::Instant;

use tokio::process::{Child, Command};

/// Time between SIGTERM and SIGKILL.
#[cfg(unix)]
const GRACE: Duration = Duration::from_secs(2);

/// Variables passed on from qracer's environment to programs it starts on
/// Windows, unless their config sets them: without `SystemRoot` Winsock and
/// other system DLLs fail to load, and `TEMP`/`TMP` are where programs put
/// temporary files. Nothing is passed on Unix.
pub const WINDOWS_BASE_ENV: [&str; 5] = ["SystemRoot", "SystemDrive", "windir", "TEMP", "TMP"];

/// The variables of [`WINDOWS_BASE_ENV`] that `lookup` finds, when `windows`.
pub fn base_env(
    windows: bool,
    lookup: impl Fn(&str) -> Option<OsString>,
) -> Vec<(&'static str, OsString)> {
    if !windows {
        return Vec::new();
    }
    WINDOWS_BASE_ENV
        .iter()
        .filter_map(|name| lookup(name).map(|value| (*name, value)))
        .collect()
}

/// The polite signal a process group gets before SIGKILL (Unix only).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StopSignal {
    #[default]
    Terminate,
    Interrupt,
    Hangup,
    Quit,
}

impl StopSignal {
    /// `SIGTERM`, `SIGINT`, `SIGHUP` or `SIGQUIT`, with or without the `SIG` prefix.
    pub fn parse(name: &str) -> Option<StopSignal> {
        match name.trim_start_matches("SIG") {
            "TERM" => Some(StopSignal::Terminate),
            "INT" => Some(StopSignal::Interrupt),
            "HUP" => Some(StopSignal::Hangup),
            "QUIT" => Some(StopSignal::Quit),
            _ => None,
        }
    }

    #[cfg(unix)]
    fn number(self) -> libc::c_int {
        match self {
            StopSignal::Terminate => libc::SIGTERM,
            StopSignal::Interrupt => libc::SIGINT,
            StopSignal::Hangup => libc::SIGHUP,
            StopSignal::Quit => libc::SIGQUIT,
        }
    }
}

/// The child's process group (it was started with `process_group(0)`).
/// Dropping it before [`ProcessTree::terminate`] finished kills the whole
/// group, so a cancelled call leaves no grandchildren behind. Used by
/// everything that starts processes: the external adapter, the web
/// adapter's Chrome and the daemon's sandbox services.
#[cfg(unix)]
pub struct ProcessTree {
    pgid: Option<libc::pid_t>,
}

#[cfg(unix)]
impl ProcessTree {
    /// Makes the child the leader of a new process group.
    pub fn configure(command: &mut Command) {
        command.process_group(0);
    }

    /// The group of `child`, which was spawned from a command passed to
    /// [`Self::configure`]. Never fails on Unix.
    pub fn adopt(child: &mut Child) -> std::io::Result<Self> {
        Ok(ProcessTree {
            // A PID that does not fit, or 0, would make killpg hit other groups.
            pgid: child
                .id()
                .and_then(|pid| libc::pid_t::try_from(pid).ok())
                .filter(|pgid| *pgid > 0),
        })
    }

    fn group_exists(pgid: libc::pid_t) -> bool {
        // SAFETY: signal 0 only checks for existence; pgid > 0 (see `new`).
        unsafe { libc::killpg(pgid, 0) == 0 }
    }

    fn signal(pgid: libc::pid_t, signal: libc::c_int) {
        // SAFETY: plain killpg(2) on the group this module created; pgid > 0 (see `new`).
        unsafe {
            libc::killpg(pgid, signal);
        }
    }

    /// The process group id, which is the child's pid.
    pub fn pid(&self) -> Option<u32> {
        self.pgid.and_then(|pgid| u32::try_from(pgid).ok())
    }

    /// Ends every process of the group: SIGTERM, grace period, SIGKILL; then reaps the child.
    pub async fn terminate(&mut self, child: &mut Child) {
        self.terminate_within(child, StopSignal::Terminate, GRACE)
            .await;
    }

    /// Ends every process of the group: `signal`, up to `grace`, SIGKILL; then reaps the child.
    pub async fn terminate_within(
        &mut self,
        child: &mut Child,
        signal: StopSignal,
        grace: Duration,
    ) {
        if let Some(pgid) = self.pgid {
            // Reap the leader first so a zombie does not keep the group alive.
            let _ = child.try_wait();
            if Self::group_exists(pgid) {
                Self::signal(pgid, signal.number());
                let deadline = Instant::now() + grace;
                loop {
                    let _ = child.try_wait();
                    if !Self::group_exists(pgid) {
                        break;
                    }
                    if Instant::now() >= deadline {
                        Self::signal(pgid, libc::SIGKILL);
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }
        }
        let _ = child.kill().await;
        let _ = child.wait().await;
        // Everything is gone and reaped; nothing is left for Drop.
        self.pgid = None;
    }
}

#[cfg(unix)]
impl Drop for ProcessTree {
    fn drop(&mut self) {
        if let Some(pgid) = self.pgid {
            Self::signal(pgid, libc::SIGKILL);
        }
    }
}

/// The child's job object. Dropping it closes the job, which kills every
/// process in it (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`).
#[cfg(windows)]
pub struct ProcessTree {
    job: windows_job::Job,
    pid: Option<u32>,
}

#[cfg(windows)]
impl ProcessTree {
    /// Starts the child suspended, so it runs no code before it is in the job.
    pub fn configure(command: &mut Command) {
        const CREATE_SUSPENDED: u32 = 0x0000_0004;
        command.creation_flags(CREATE_SUSPENDED);
    }

    /// Puts `child` (spawned from a command passed to [`Self::configure`])
    /// in a new job and resumes it. If any step fails the child is killed
    /// and the error returned; it never runs outside the job.
    pub fn adopt(child: &mut Child) -> std::io::Result<Self> {
        let contained = (|| {
            let job = windows_job::Job::new()?;
            let handle = child
                .raw_handle()
                .ok_or_else(|| std::io::Error::other("the child has already exited"))?;
            job.assign(handle)?;
            let pid = child
                .id()
                .ok_or_else(|| std::io::Error::other("the child has already exited"))?;
            windows_job::resume(pid)?;
            Ok((job, pid))
        })();
        match contained {
            Ok((job, pid)) => Ok(ProcessTree {
                job,
                pid: Some(pid),
            }),
            Err(error) => {
                let _ = child.start_kill();
                Err(error)
            }
        }
    }

    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    pub async fn terminate(&mut self, child: &mut Child) {
        self.job.terminate();
        let _ = child.kill().await;
        let _ = child.wait().await;
    }

    /// Windows has no polite signal for a process tree: the job is terminated at once.
    pub async fn terminate_within(
        &mut self,
        child: &mut Child,
        _signal: StopSignal,
        _grace: Duration,
    ) {
        self.terminate(child).await;
    }
}

#[cfg(windows)]
mod windows_job {
    use std::io;
    use std::os::windows::io::RawHandle;

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
    };
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject, TerminateJobObject,
    };
    use windows_sys::Win32::System::Threading::{OpenThread, ResumeThread, THREAD_SUSPEND_RESUME};

    /// Resumes every thread of the suspended process `pid` (a process
    /// created suspended has exactly one). Fails if none was resumed.
    pub fn resume(pid: u32) -> io::Result<()> {
        // SAFETY: a thread snapshot of the whole system; closed below.
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
        if snapshot == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let snapshot = Job(snapshot);
        let mut entry = THREADENTRY32 {
            dwSize: std::mem::size_of::<THREADENTRY32>() as u32,
            ..Default::default()
        };
        let mut resumed = 0;
        // SAFETY: a snapshot handle and an entry whose dwSize is set.
        let mut more = unsafe { Thread32First(snapshot.0, &mut entry) } != 0;
        while more {
            if entry.th32OwnerProcessID == pid {
                // SAFETY: plain OpenThread; the handle is closed by `Job`'s Drop.
                let thread = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID) };
                if !thread.is_null() {
                    let thread = Job(thread);
                    // SAFETY: a thread handle with THREAD_SUSPEND_RESUME.
                    if unsafe { ResumeThread(thread.0) } != u32::MAX {
                        resumed += 1;
                    }
                }
            }
            // SAFETY: as for Thread32First.
            more = unsafe { Thread32Next(snapshot.0, &mut entry) } != 0;
        }
        if resumed == 0 {
            return Err(io::Error::other(format!(
                "found no thread of process {pid} to resume"
            )));
        }
        Ok(())
    }

    /// A job object that kills its processes when terminated or closed (and
    /// the owner of other kernel handles here: Drop closes the handle).
    pub struct Job(HANDLE);

    // SAFETY: a job handle may be used from any thread.
    unsafe impl Send for Job {}
    unsafe impl Sync for Job {}

    impl Job {
        pub fn new() -> io::Result<Self> {
            // SAFETY: null attributes and name create an anonymous job.
            let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            let job = Job(handle);
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            // SAFETY: `info` is a valid JOBOBJECT_EXTENDED_LIMIT_INFORMATION of the given size.
            let ok = unsafe {
                SetInformationJobObject(
                    job.0,
                    JobObjectExtendedLimitInformation,
                    (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(job)
        }

        pub fn assign(&self, process: RawHandle) -> io::Result<()> {
            // SAFETY: both handles are valid for the duration of the call.
            if unsafe { AssignProcessToJobObject(self.0, process as HANDLE) } == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }

        pub fn terminate(&self) {
            // SAFETY: the job handle is valid until drop.
            unsafe {
                TerminateJobObject(self.0, 1);
            }
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            // SAFETY: the handle is owned by this value and closed once.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

#[cfg(test)]
mod env_tests {
    use super::*;

    #[test]
    fn windows_programs_get_only_the_base_variables_qracer_has() {
        let lookup = |name: &str| match name {
            "SystemRoot" => Some(OsString::from(r"C:\Windows")),
            "TEMP" => Some(OsString::from(r"C:\Temp")),
            "PATH" | "USERPROFILE" => Some(OsString::from("x")),
            _ => None,
        };
        assert_eq!(
            base_env(true, lookup),
            vec![
                ("SystemRoot", OsString::from(r"C:\Windows")),
                ("TEMP", OsString::from(r"C:\Temp")),
            ]
        );
        assert!(base_env(false, lookup).is_empty(), "nothing on Unix");
    }

    #[test]
    fn stop_signals_are_named_with_or_without_the_prefix() {
        assert_eq!(StopSignal::parse("SIGTERM"), Some(StopSignal::Terminate));
        assert_eq!(StopSignal::parse("INT"), Some(StopSignal::Interrupt));
        assert_eq!(StopSignal::parse("SIGKILL"), None);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::process::Stdio;

    use super::*;

    fn alive(pid: libc::pid_t) -> bool {
        // SAFETY: signal 0 only checks for existence.
        unsafe { libc::kill(pid, 0) == 0 }
    }

    /// Harm if it fails: a service that ignores SIGTERM keeps running after
    /// its sandbox is torn down.
    #[tokio::test]
    async fn a_group_that_ignores_the_polite_signal_is_killed_after_the_grace() {
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", "trap '' TERM; /bin/sleep 60 & wait"])
            .stdin(Stdio::null())
            .kill_on_drop(true);
        ProcessTree::configure(&mut command);
        let mut child = command.spawn().unwrap();
        let mut tree = ProcessTree::adopt(&mut child).unwrap();
        let pgid = tree.pid().unwrap() as libc::pid_t;
        tokio::time::sleep(Duration::from_millis(200)).await;
        let started = Instant::now();
        tree.terminate_within(
            &mut child,
            StopSignal::Terminate,
            Duration::from_millis(300),
        )
        .await;
        assert!(started.elapsed() < Duration::from_secs(5));
        // SAFETY: signal 0 only checks for existence.
        assert!(unsafe { libc::killpg(pgid, 0) } != 0, "the group survived");
        assert!(!alive(pgid));
    }
}
