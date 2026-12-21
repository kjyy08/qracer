//! Cleanup that must happen when a future is dropped before its work
//! completes (a request given up on by its client, a cancelled task).
//! Platform independent, so it is tested anywhere.

/// Runs `action` when dropped unless [`Self::disarm`] was called: for work
/// whose waiting future may be dropped before it completes.
pub struct OnDrop<F: FnOnce()> {
    action: Option<F>,
}

impl<F: FnOnce()> OnDrop<F> {
    pub fn new(action: F) -> OnDrop<F> {
        OnDrop {
            action: Some(action),
        }
    }

    pub fn disarm(mut self) {
        self.action = None;
    }
}

impl<F: FnOnce()> Drop for OnDrop<F> {
    fn drop(&mut self) {
        if let Some(action) = self.action.take() {
            action();
        }
    }
}

/// A value whose creation is undone (`undo` runs on it) when it is dropped
/// before [`Self::keep`]: a launched program that must not outlive a
/// prepare that failed, was cancelled or whose result nobody took.
pub struct Provisional<T> {
    value: Option<T>,
    undo: fn(&T),
}

impl<T> Provisional<T> {
    pub fn new(value: T, undo: fn(&T)) -> Provisional<T> {
        Provisional {
            value: Some(value),
            undo,
        }
    }

    pub fn get(&self) -> &T {
        self.value.as_ref().expect("a provisional value until kept")
    }

    /// The value, for good: `undo` no longer runs.
    pub fn keep(mut self) -> T {
        self.value.take().expect("a provisional value until kept")
    }
}

impl<T> Drop for Provisional<T> {
    fn drop(&mut self) {
        if let Some(value) = self.value.take() {
            (self.undo)(&value);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::mpsc;

    use super::*;

    #[test]
    fn on_drop_runs_unless_disarmed() {
        let (sender, received) = mpsc::channel();
        let armed = OnDrop::new({
            let sender = sender.clone();
            move || sender.send("dropped").unwrap()
        });
        drop(armed);
        let disarmed = OnDrop::new(move || sender.send("disarmed").unwrap());
        disarmed.disarm();
        assert_eq!(received.try_iter().collect::<Vec<_>>(), vec!["dropped"]);
    }

    static UNDONE: Mutex<Vec<u32>> = Mutex::new(Vec::new());

    fn undo(pid: &u32) {
        UNDONE.lock().unwrap().push(*pid);
    }

    /// A launch whose prepare does not complete is undone however it ends:
    /// an error, a dropped future, or a blocking task whose result is
    /// thrown away after its waiter was cancelled.
    #[test]
    fn a_provisional_value_is_undone_unless_kept() {
        let kept = Provisional::new(1, undo);
        assert_eq!(*kept.get(), 1);
        assert_eq!(kept.keep(), 1);
        drop(Provisional::new(2, undo));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            let (started, wait) = tokio::sync::oneshot::channel();
            let (finish, finished) = std::sync::mpsc::channel::<()>();
            let task = tokio::task::spawn_blocking(move || {
                let launched = Provisional::new(3, undo);
                started.send(()).unwrap();
                let _ = finished.recv();
                launched
            });
            wait.await.unwrap();
            drop(task); // the prepare was cancelled mid-launch
            finish.send(()).unwrap();
        });
        drop(runtime); // waits for the blocking task
        let mut undone = UNDONE.lock().unwrap().clone();
        undone.sort();
        assert_eq!(undone, vec![2, 3]);
    }
}
