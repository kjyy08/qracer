//! Accessibility change notifications, used only to drop cached reads.
//!
//! A session's `AXObserver` is created and registered on the AX thread
//! (one registration on the app element covers its descendants) and its
//! run-loop source is scheduled on the `qracer-ax-watch` thread, which only
//! runs that run loop. The callback reduces each notification to the hash
//! of its element and whether it changes structure, and appends that to
//! the session's feed. No AX object is used on the watch thread beyond
//! hashing the one the notification carries.
//!
//! Notifications never advance the observation generation: a feed only
//! tells the next walk which cached reads it may not reuse.

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicPtr, AtomicU64, Ordering};
use std::sync::{Mutex, mpsc};
use std::time::Instant;

use objc2_application_services::AXObserver;
use objc2_core_foundation::{CFHash, CFRunLoop, CFRunLoopSource, kCFRunLoopDefaultMode};

use super::*;

/// Notifications that change only the element they name.
pub const ELEMENT_NOTIFICATIONS: [&str; 4] = [
    "AXValueChanged",
    "AXTitleChanged",
    "AXSelectedTextChanged",
    "AXElementBusyChanged",
];

/// Notifications after which no cached read of the session is reused:
/// elements appear or go, geometry moves, or a state that other elements
/// share (focus, selection) changes without a notification for each.
pub const STRUCTURAL_NOTIFICATIONS: [&str; 24] = [
    "AXCreated",
    "AXUIElementDestroyed",
    "AXLayoutChanged",
    "AXMoved",
    "AXResized",
    "AXWindowCreated",
    "AXWindowMoved",
    "AXWindowResized",
    "AXWindowMiniaturized",
    "AXWindowDeminiaturized",
    "AXSheetCreated",
    "AXDrawerCreated",
    "AXMenuOpened",
    "AXMenuClosed",
    "AXFocusedUIElementChanged",
    "AXFocusedWindowChanged",
    "AXMainWindowChanged",
    "AXSelectedChildrenChanged",
    "AXSelectedRowsChanged",
    "AXSelectedColumnsChanged",
    "AXSelectedCellsChanged",
    "AXRowCountChanged",
    "AXRowExpanded",
    "AXRowCollapsed",
];

/// Without these a change could go unseen, so reuse stays off when the app
/// refuses any of them.
pub const REQUIRED: [&str; 6] = [
    "AXValueChanged",
    "AXTitleChanged",
    "AXCreated",
    "AXUIElementDestroyed",
    "AXLayoutChanged",
    "AXFocusedUIElementChanged",
];

/// Element hashes kept per session between two walks; more counts as a
/// structural change.
const FEED_LIMIT: usize = 512;

/// What changed in a session since its last walk.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Feed {
    pub changed: Vec<u64>,
    pub structural: bool,
    pub last: Option<Instant>,
    /// No read is reused before this time.
    pub hold: Option<Instant>,
    /// Monotonic observer generation owning this feed (`0` for manual test feeds).
    owner: u64,
}

static FEEDS: Mutex<Option<HashMap<u64, Feed>>> = Mutex::new(None);
static NEXT_OBSERVER_ID: AtomicU64 = AtomicU64::new(1);

fn with_feeds<T>(f: impl FnOnce(&mut HashMap<u64, Feed>) -> T) -> T {
    let mut feeds = FEEDS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    f(feeds.get_or_insert_with(HashMap::new))
}

/// Starts the feed of a session whose observer is registered; its first
/// walk reuses nothing. Only such sessions have a feed.
#[cfg(test)]
pub fn start_feed(key: u64) {
    start_feed_for(key, 0);
}

fn start_feed_for(key: u64, owner: u64) {
    with_feeds(|feeds| {
        feeds.insert(
            key,
            Feed {
                structural: true,
                owner,
                ..Feed::default()
            },
        );
    });
}

/// Records one change of session `key`; `None` is a structural change.
/// A session without a feed (no observer) keeps none.
pub fn record(key: u64, element: Option<u64>) {
    with_feeds(|feeds| {
        let Some(feed) = feeds.get_mut(&key) else {
            return;
        };
        feed.last = Some(Instant::now());
        match element {
            Some(hash) if !feed.structural && feed.changed.len() < FEED_LIMIT => {
                feed.changed.push(hash)
            }
            _ => {
                feed.structural = true;
                feed.changed.clear();
            }
        }
    });
}

/// Takes what changed since the last call. A session without a feed
/// reports a structural change, so it reuses nothing.
pub fn drain(key: u64) -> Feed {
    with_feeds(|feeds| {
        let Some(feed) = feeds.get_mut(&key) else {
            return Feed {
                structural: true,
                ..Feed::default()
            };
        };
        let (owner, last, hold) = (feed.owner, feed.last, feed.hold);
        let taken = std::mem::take(feed);
        feed.owner = owner;
        feed.last = last;
        feed.hold = hold.filter(|until| *until > Instant::now());
        taken
    })
}

/// Whether session `key` has a feed.
#[cfg(test)]
pub(crate) fn has_feed(key: u64) -> bool {
    with_feeds(|feeds| feeds.contains_key(&key))
}

/// Drops session `key`'s feed (cleanup, a dropped adapter or observer).
pub fn forget_feed(key: u64) {
    with_feeds(|feeds| {
        feeds.remove(&key);
    });
}

/// Drops session `key`'s feed only if it still belongs to `owner`.
fn forget_feed_if(key: u64, owner: u64) {
    with_feeds(|feeds| {
        if feeds.get(&key).is_some_and(|feed| feed.owner == owner) {
            feeds.remove(&key);
        }
    });
}

/// The handle code outside the AX thread uses to drop a session's cached
/// reads, for instance after choosing another window or losing it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChangeFeed {
    key: u64,
}

impl ChangeFeed {
    pub fn new(key: u64) -> Self {
        ChangeFeed { key }
    }

    /// The next walk of the session reuses nothing it read before.
    pub fn invalidate(&self) {
        record(self.key, None);
    }

    /// Drops every cached read and reuses none for `period`, while the
    /// effects of an action may still be arriving ahead of their
    /// notifications.
    pub fn invalidate_for(&self, period: Duration) {
        record(self.key, None);
        let until = Instant::now() + period;
        with_feeds(|feeds| {
            if let Some(feed) = feeds.get_mut(&self.key) {
                feed.hold = Some(feed.hold.map_or(until, |held| held.max(until)));
            }
        });
    }
}

/// The hash a notification's element and a walked element share when they
/// are the same element.
pub fn hash_of(element: &AXUIElement) -> u64 {
    let cf: &CFType = element;
    CFHash(Some(cf)) as u64
}

unsafe extern "C-unwind" fn changed(
    _observer: NonNull<AXObserver>,
    element: NonNull<AXUIElement>,
    notification: NonNull<CFString>,
    refcon: *mut c_void,
) {
    // SAFETY: both are valid for the duration of the callback.
    let (element, notification) = unsafe { (element.as_ref(), notification.as_ref()) };
    let name = notification.to_string();
    let element = ELEMENT_NOTIFICATIONS
        .contains(&name.as_str())
        .then(|| hash_of(element));
    record(refcon as u64, element);
}

static WATCH_LOOP: AtomicPtr<CFRunLoop> = AtomicPtr::new(std::ptr::null_mut());
static WAKE: Mutex<Option<mpsc::Sender<()>>> = Mutex::new(None);

/// The watch thread's run loop, starting the thread on first use.
fn watch_loop() -> Option<&'static CFRunLoop> {
    let mut wake = WAKE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if wake.is_none() {
        let (sender, woken) = mpsc::channel::<()>();
        let (ready, started) = mpsc::channel();
        std::thread::Builder::new()
            .name("qracer-ax-watch".to_owned())
            .spawn(move || {
                let Some(run_loop) = CFRunLoop::current() else {
                    let _ = ready.send(false);
                    return;
                };
                WATCH_LOOP.store(CFRetained::into_raw(run_loop).as_ptr(), Ordering::Release);
                let _ = ready.send(true);
                // `run` returns once no source is left; wait for the next
                // session's source instead of spinning.
                while woken.recv().is_ok() {
                    while woken.try_recv().is_ok() {}
                    CFRunLoop::run();
                }
            })
            .ok()?;
        if !started
            .recv_timeout(Duration::from_secs(2))
            .unwrap_or(false)
        {
            return None;
        }
        *wake = Some(sender);
    }
    let run_loop = NonNull::new(WATCH_LOOP.load(Ordering::Acquire))?;
    // SAFETY: the run loop was retained into the static and is never released.
    Some(unsafe { run_loop.as_ref() })
}

fn wake_watch_thread() {
    if let Some(wake) = WAKE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .as_ref()
    {
        let _ = wake.send(());
    }
}

/// A session's registered observer. Dropping it stops its notifications.
pub struct Observer {
    _observer: CFRetained<AXObserver>,
    source: CFRetained<CFRunLoopSource>,
    pub key: u64,
    pub pid: i32,
    owner: u64,
    pub registered: Vec<&'static str>,
    pub refused: Vec<(&'static str, i32)>,
}

impl Observer {
    /// Whether every notification in [`REQUIRED`] was accepted.
    pub fn complete(&self) -> bool {
        REQUIRED.iter().all(|name| self.registered.contains(name))
    }

    pub fn status(&self) -> serde_json::Value {
        serde_json::json!({
            "notifications": self.registered.len(),
            "refused": self.refused.iter().map(|(n, c)| serde_json::json!({"name": n, "ax_error": c})).collect::<Vec<_>>(),
            "reuse": self.complete(),
        })
    }

    #[cfg(test)]
    pub(crate) fn owner_id(&self) -> u64 {
        self.owner
    }
}

impl Drop for Observer {
    fn drop(&mut self) {
        // Thread-safe: removes the source from the watch thread's run loop.
        self.source.invalidate();
        forget_feed_if(self.key, self.owner);
    }
}

/// Registers for change notifications of app `pid` on behalf of session
/// `key`. Runs on the AX thread.
pub fn observe(key: u64, pid: i32) -> std::result::Result<Observer, String> {
    let run_loop = watch_loop().ok_or("the watch thread did not start")?;
    let mut out: *mut AXObserver = std::ptr::null_mut();
    // SAFETY: `changed` matches the callback type; `out` is a valid out pointer.
    let error = unsafe { AXObserver::create(pid, Some(changed), NonNull::from(&mut out)) };
    check(error).map_err(|code| format!("AXObserverCreate failed ({code})"))?;
    // SAFETY: a +1 reference written by a Create function.
    let observer =
        unsafe { owned(out.cast_const()) }.ok_or("AXObserverCreate returned no observer")?;
    let app = application(pid);
    let mut registered = Vec::new();
    let mut refused = Vec::new();
    for name in ELEMENT_NOTIFICATIONS
        .iter()
        .chain(&STRUCTURAL_NOTIFICATIONS)
    {
        let notification = CFString::from_static_str(name);
        // SAFETY: valid observer, element and name; the refcon is only
        // read back as a number.
        let error = unsafe { observer.add_notification(&app, &notification, key as *mut c_void) };
        match error.0 {
            0 => registered.push(*name),
            code => refused.push((*name, code)),
        }
    }
    // SAFETY: a valid observer.
    let source = unsafe { observer.run_loop_source() };
    // SAFETY: framework constant.
    run_loop.add_source(Some(&source), unsafe { kCFRunLoopDefaultMode });
    let owner = NEXT_OBSERVER_ID.fetch_add(1, Ordering::Relaxed);
    start_feed_for(key, owner);
    wake_watch_thread();
    Ok(Observer {
        _observer: observer,
        source,
        key,
        pid,
        owner,
        registered,
        refused,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_feed_names_changed_elements_until_too_many_or_a_structural_change() {
        let key = u64::MAX - 7;
        assert!(drain(key).structural, "a session never fed reuses nothing");
        assert_eq!(drain(key).changed, Vec::<u64>::new());
        start_feed(key);
        assert!(drain(key).structural, "a new feed reads everything first");
        record(key, Some(1));
        record(key, Some(2));
        let feed = drain(key);
        assert_eq!((feed.changed, feed.structural), (vec![1, 2], false));
        assert!(feed.last.is_some());
        assert!(
            drain(key).last.is_some(),
            "the last change time outlives a drain"
        );
        for hash in 0..=FEED_LIMIT as u64 {
            record(key, Some(hash));
        }
        let feed = drain(key);
        assert!(feed.structural && feed.changed.is_empty());
        record(key, Some(3));
        ChangeFeed::new(key).invalidate();
        record(key, Some(4));
        assert!(drain(key).structural);
        ChangeFeed::new(key).invalidate_for(Duration::from_secs(60));
        assert!(drain(key).hold.is_some());
        assert!(
            drain(key).hold.is_some(),
            "a hold lasts until it ends, not one walk"
        );
        forget_feed(key);
    }

    #[test]
    fn only_a_watched_session_keeps_a_feed_and_forgetting_it_removes_it() {
        let key = u64::MAX - 8;
        // A session without an observer (another toolkit, a refused
        // registration): changes, invalidations and walks leave nothing.
        record(key, Some(1));
        ChangeFeed::new(key).invalidate();
        ChangeFeed::new(key).invalidate_for(Duration::from_secs(60));
        assert!(drain(key).structural);
        assert!(!has_feed(key));
        start_feed(key);
        ChangeFeed::new(key).invalidate_for(Duration::from_secs(60));
        assert!(has_feed(key));
        forget_feed(key);
        assert!(!has_feed(key));
    }

    /// Harm if it fails: dropping a replaced observer clears a newer observer's
    /// active feed, or draining a feed resets its owner so drop leaks the feed.
    #[test]
    fn feed_ownership_survives_drain_and_ignores_stale_observer_drop() {
        let key = u64::MAX - 9;
        start_feed_for(key, 10);
        start_feed_for(key, 11);
        forget_feed_if(key, 10);
        assert!(has_feed(key), "stale observer must not remove newer feed");
        let _ = drain(key);
        forget_feed_if(key, 11);
        assert!(
            !has_feed(key),
            "owning observer must still clean up its feed after drain"
        );
    }
}
