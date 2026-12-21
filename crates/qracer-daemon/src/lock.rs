//! The daemon lock on `run/daemon.lock`.
//!
//! The holder writes its PID into the file, and other processes read it
//! while the lock is held (`daemon status`, tests, the CLI's stop wait).
//! Unix: `flock`, which is advisory, so reading is never blocked. Windows:
//! `LockFileEx` locks byte ranges and a read of a locked range fails, so the
//! lock covers one byte far past the end of the file, never the PID.

use std::fs::File;
use std::io;

/// Takes the exclusive lock without waiting. `Ok(false)` when another open
/// handle (in this or another process) holds it.
pub fn try_lock(file: &File) -> io::Result<bool> {
    imp::try_lock(file)
}

/// Releases a lock taken with [`try_lock`] on the same handle. Closing the
/// handle releases it too.
pub fn unlock(file: &File) {
    imp::unlock(file);
}

#[cfg(not(windows))]
mod imp {
    use std::fs::{File, TryLockError};
    use std::io;

    pub fn try_lock(file: &File) -> io::Result<bool> {
        match file.try_lock() {
            Ok(()) => Ok(true),
            Err(TryLockError::WouldBlock) => Ok(false),
            Err(TryLockError::Error(error)) => Err(error),
        }
    }

    pub fn unlock(file: &File) {
        let _ = file.unlock();
    }
}

#[cfg(windows)]
mod imp {
    use std::fs::File;
    use std::io;
    use std::os::windows::io::AsRawHandle;

    use windows_sys::Win32::Foundation::{ERROR_IO_PENDING, ERROR_LOCK_VIOLATION, HANDLE};
    use windows_sys::Win32::Storage::FileSystem::{
        LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx, UnlockFileEx,
    };
    use windows_sys::Win32::System::IO::{OVERLAPPED, OVERLAPPED_0, OVERLAPPED_0_0};

    /// The locked byte: offset 2^62, far past any PID text.
    const OFFSET_HIGH: u32 = 0x4000_0000;

    fn at_lock_byte() -> OVERLAPPED {
        OVERLAPPED {
            Anonymous: OVERLAPPED_0 {
                Anonymous: OVERLAPPED_0_0 {
                    Offset: 0,
                    OffsetHigh: OFFSET_HIGH,
                },
            },
            ..Default::default()
        }
    }

    pub fn try_lock(file: &File) -> io::Result<bool> {
        let mut overlapped = at_lock_byte();
        // SAFETY: a valid file handle and OVERLAPPED; the handle is
        // synchronous, so the call completes before it returns.
        let ok = unsafe {
            LockFileEx(
                file.as_raw_handle() as HANDLE,
                LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
                0,
                1,
                0,
                &mut overlapped,
            )
        };
        if ok != 0 {
            return Ok(true);
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error().map(|code| code as u32) {
            Some(ERROR_LOCK_VIOLATION) | Some(ERROR_IO_PENDING) => Ok(false),
            _ => Err(error),
        }
    }

    pub fn unlock(file: &File) {
        let mut overlapped = at_lock_byte();
        // SAFETY: as in `try_lock`; unlocking a range that is not locked
        // only fails.
        unsafe {
            UnlockFileEx(file.as_raw_handle() as HANDLE, 0, 1, 0, &mut overlapped);
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::home::Home;

    #[test]
    fn pid_stays_readable_while_the_lock_is_held() {
        let temp = tempfile::tempdir().unwrap();
        let home = Home::new(temp.path());
        home.ensure_dirs().unwrap();
        let lock = crate::server::acquire_lock(&home)
            .unwrap()
            .expect("the first lock");
        // Another handle reads the PID and sees the lock held.
        assert_eq!(home.recorded_pid(), Some(std::process::id()));
        assert!(crate::client::lock_held(&home));
        assert!(
            crate::server::acquire_lock(&home).unwrap().is_none(),
            "a second daemon must not get the lock"
        );
        assert_eq!(home.recorded_pid(), Some(std::process::id()));
        drop(lock);
        // A test that starts a process at the same time forks a child that
        // holds a copy of every open file (and so of the flock) until it
        // execs; the lock is free once that copy closes.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while crate::client::lock_held(&home) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            !crate::client::lock_held(&home),
            "the lock was not released"
        );
    }
}
