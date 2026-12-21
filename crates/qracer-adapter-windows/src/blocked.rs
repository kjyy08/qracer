//! Bookkeeping of UIA threads that a session gave up on while they were
//! still inside a call (a hung program). Such a thread counts as blocked
//! from the moment the session gives up until the thread itself exits;
//! while [`MAX_BLOCKED`] threads are blocked, no new session starts, so
//! threads never pile up. Platform independent, so it is tested anywhere.

use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

/// No new session starts while this many threads are blocked.
pub const MAX_BLOCKED: usize = 4;

/// The number of blocked threads (one per process: the daemon's).
pub struct Blocked {
    count: AtomicUsize,
}

/// One thread: whether it has exited and whether it is counted as blocked
/// (then it uncounts itself when it exits).
#[derive(Debug, Default)]
pub struct ThreadState {
    inner: Mutex<State>,
}

#[derive(Debug, Default)]
struct State {
    exited: bool,
    counted: bool,
}

impl Blocked {
    pub const fn new() -> Blocked {
        Blocked {
            count: AtomicUsize::new(0),
        }
    }

    pub fn count(&self) -> usize {
        self.count.load(Ordering::SeqCst)
    }

    /// Whether a new session may start a thread.
    pub fn admits_new_thread(&self) -> bool {
        self.count() < MAX_BLOCKED
    }

    /// A session gave up on the thread of `state`: counted at once, once,
    /// unless the thread has already exited.
    pub fn gave_up(&self, state: &ThreadState) {
        let mut state = state.inner.lock().expect("thread state lock");
        if !state.exited && !state.counted {
            state.counted = true;
            self.count.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// The thread of `state` is exiting (called by the thread itself).
    pub fn exited(&self, state: &ThreadState) {
        let mut state = state.inner.lock().expect("thread state lock");
        state.exited = true;
        if state.counted {
            state.counted = false;
            self.count.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

impl Default for Blocked {
    fn default() -> Blocked {
        Blocked::new()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::mpsc;

    use super::*;

    #[test]
    fn a_thread_counts_once_from_giving_up_until_it_exits() {
        let blocked = Blocked::new();
        let state = ThreadState::default();
        blocked.gave_up(&state);
        // Giving up again (timeout, then cleanup) does not count twice.
        blocked.gave_up(&state);
        assert_eq!(blocked.count(), 1);
        blocked.exited(&state);
        assert_eq!(blocked.count(), 0);
        // A thread that has exited is never counted again.
        blocked.gave_up(&state);
        assert_eq!(blocked.count(), 0);
    }

    #[test]
    fn a_thread_that_exits_first_is_not_counted() {
        let blocked = Blocked::new();
        let state = ThreadState::default();
        blocked.exited(&state);
        blocked.gave_up(&state);
        assert_eq!(blocked.count(), 0);
    }

    /// Sessions that time out count before anyone cleans them up, so the
    /// limit holds while they are still open.
    #[test]
    fn the_limit_holds_before_any_cleanup() {
        let blocked = Arc::new(Blocked::new());
        let mut releases = Vec::new();
        let mut threads = Vec::new();
        for _ in 0..MAX_BLOCKED {
            assert!(blocked.admits_new_thread());
            let state = Arc::new(ThreadState::default());
            let (release, wait) = mpsc::channel::<()>();
            let (thread_blocked, thread_state) = (Arc::clone(&blocked), Arc::clone(&state));
            threads.push(std::thread::spawn(move || {
                let _ = wait.recv(); // "inside a hung UIA call"
                thread_blocked.exited(&thread_state);
            }));
            blocked.gave_up(&state); // the session's wait timed out
            releases.push(release);
        }
        assert_eq!(blocked.count(), MAX_BLOCKED);
        assert!(!blocked.admits_new_thread());
        drop(releases); // the hung calls return
        for thread in threads {
            thread.join().unwrap();
        }
        assert_eq!(blocked.count(), 0);
        assert!(blocked.admits_new_thread());
    }
}
