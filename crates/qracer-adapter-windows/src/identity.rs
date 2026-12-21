//! Which process a session is attached to: its pid and its creation time
//! (`GetProcessTimes`, a FILETIME), so a pid reused by another process is
//! never mistaken for the target.

use qracer_core::{Error, ErrorCode};
use serde_json::json;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessStamp {
    pub pid: u32,
    /// Creation time as a FILETIME (100 ns ticks since 1601).
    pub created: u64,
}

/// The current creation time of `stamp.pid` (`None`: no such process, or
/// it exited) against the stamp.
pub fn check(stamp: ProcessStamp, current: Option<u64>) -> Result<(), Error> {
    match current {
        Some(created) if created == stamp.created => Ok(()),
        Some(_) => Err(Error::new(
            ErrorCode::StaleRef,
            format!(
                "pid {} belongs to another process now: the target exited",
                stamp.pid
            ),
        )
        .with_details(json!({"reason": "target_exited", "pid": stamp.pid}))),
        None => Err(Error::new(
            ErrorCode::StaleRef,
            format!("the target (pid {}) has exited", stamp.pid),
        )
        .with_details(json!({"reason": "target_exited", "pid": stamp.pid}))),
    }
}

/// Image paths compare without case and with either separator, as the
/// Windows file system does.
pub fn same_image(a: &str, b: &str) -> bool {
    let norm = |p: &str| p.replace('/', "\\").to_lowercase();
    norm(a) == norm(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stamp_matches_only_its_own_process() {
        let stamp = ProcessStamp {
            pid: 40,
            created: 133_000,
        };
        check(stamp, Some(133_000)).unwrap();
        let reused = check(stamp, Some(133_001)).unwrap_err();
        assert_eq!(reused.code, ErrorCode::StaleRef);
        assert!(reused.message.contains("another process"));
        assert_eq!(check(stamp, None).unwrap_err().code, ErrorCode::StaleRef);
    }

    #[test]
    fn image_paths_compare_like_the_file_system() {
        assert!(same_image(
            r"C:\Windows\System32\notepad.exe",
            "c:/windows/system32/NOTEPAD.EXE"
        ));
        assert!(!same_image(r"C:\a.exe", r"C:\b.exe"));
    }
}
