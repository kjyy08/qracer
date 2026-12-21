//! Which process a session is bound to. A pid alone can be reused after the
//! app quits, so a session records the pid together with the process start
//! time and refuses refs once either changed.

use qracer_core::{Error, ErrorCode};
use serde::{Deserialize, Serialize};
use serde_json::json;

/// A process as the session first saw it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessStamp {
    pub pid: i32,
    /// Start time in microseconds since the Unix epoch.
    pub started_us: u64,
}

/// Why a recorded process no longer is the target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gone {
    /// No process with that pid.
    Exited,
    /// The pid belongs to a process started at another time.
    PidReused,
}

impl Gone {
    pub fn reason(self) -> &'static str {
        match self {
            Gone::Exited => "app_exited",
            Gone::PidReused => "pid_reused",
        }
    }

    /// `stale_ref`: refs of the session point into a process that is gone.
    pub fn error(self, stamp: ProcessStamp) -> Error {
        let what = match self {
            Gone::Exited => "has quit",
            Gone::PidReused => "has quit and its pid now belongs to another process",
        };
        Error::new(
            ErrorCode::StaleRef,
            format!(
                "the target app (pid {}) {what}; prepare a new session",
                stamp.pid
            ),
        )
        .with_details(json!({"reason": self.reason(), "pid": stamp.pid}))
    }
}

/// Compares the recorded stamp with the start time now found for its pid
/// (`None` when the pid does not exist).
pub fn check(recorded: ProcessStamp, started_now: Option<u64>) -> Result<(), Gone> {
    match started_now {
        None => Err(Gone::Exited),
        Some(started) if started != recorded.started_us => Err(Gone::PidReused),
        Some(_) => Ok(()),
    }
}

/// The pid in `lsappinfo info` output: `"pid"=1234`, or `pid = 1234 ...`
/// when lsappinfo prints the full record. Only the whole word `pid` counts,
/// so `ppid=` or `parentpid=` are skipped.
pub fn lsappinfo_pid(text: &str) -> Option<i32> {
    text.match_indices("pid").find_map(|(at, _)| {
        let before = text[..at].chars().next_back();
        if before.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_') {
            return None;
        }
        let rest = text[at + 3..].trim_start_matches(['"', ' ']);
        let rest = rest.strip_prefix('=')?.trim_start();
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        digits.parse().ok().filter(|pid| *pid > 0)
    })
}

/// Start time of `pid`, or `None` when no such process exists.
#[cfg(target_os = "macos")]
pub fn started_us(pid: i32) -> Option<u64> {
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: proc_pidinfo writes at most `size` bytes into `info`.
    let written =
        unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size) };
    if written != size {
        return None;
    }
    Some(info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec)
}

/// The stamp of a running `pid`.
#[cfg(target_os = "macos")]
pub fn stamp(pid: i32) -> Option<ProcessStamp> {
    started_us(pid).map(|started_us| ProcessStamp { pid, started_us })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_pid_from_lsappinfo_output() {
        assert_eq!(lsappinfo_pid("\"pid\"=1234\n"), Some(1234));
        assert_eq!(
            lsappinfo_pid(
                "[ NULL ]  [ NULL ]\n    bundleID=[ NULL ]\n    pid = 17888 !cgsConnection type=[ NULL ]  Arch=!!none"
            ),
            Some(17888)
        );
        assert_eq!(lsappinfo_pid("bundle path=[ NULL ]"), None);
        assert_eq!(lsappinfo_pid(""), None);
        assert_eq!(lsappinfo_pid("\"pid\"=0"), None);
        // A parent pid before the pid is not the pid.
        assert_eq!(lsappinfo_pid("ppid=1 \"pid\"=4321"), Some(4321));
        assert_eq!(lsappinfo_pid("parentpid = 77 pid = 88"), Some(88));
        assert_eq!(lsappinfo_pid("ppid=1"), None);
    }

    #[test]
    fn same_pid_and_start_time_is_the_same_process() {
        let recorded = ProcessStamp {
            pid: 501,
            started_us: 1_000,
        };
        assert_eq!(check(recorded, Some(1_000)), Ok(()));
        assert_eq!(check(recorded, None), Err(Gone::Exited));
        assert_eq!(check(recorded, Some(2_000)), Err(Gone::PidReused));
    }

    #[test]
    fn gone_processes_make_refs_stale() {
        let stamp = ProcessStamp {
            pid: 7,
            started_us: 1,
        };
        let error = Gone::PidReused.error(stamp);
        assert_eq!(error.code, ErrorCode::StaleRef);
        assert_eq!(error.details["reason"], "pid_reused");
        assert_eq!(error.details["pid"], 7);
        assert_eq!(Gone::Exited.error(stamp).details["reason"], "app_exited");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn own_process_has_a_stable_stamp() {
        let pid = std::process::id() as i32;
        let first = stamp(pid).unwrap();
        assert_eq!(stamp(pid), Some(first));
        assert!(first.started_us > 0);
        // A process that ran and exited no longer has a stamp.
        let mut child = std::process::Command::new("/usr/bin/true").spawn().unwrap();
        let child_pid = child.id() as i32;
        child.wait().unwrap();
        assert_eq!(started_us(child_pid), None);
    }
}
