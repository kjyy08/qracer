//! Keeps a covered Flutter window drawing while it is recorded, and tells
//! which samples show frames drawn since it was covered.

use super::*;
use std::sync::Arc;

const PERIOD: Duration = Duration::from_millis(250);
/// How long one proven frame vouches for the samples after it.
const PROOF_AGE: Duration = Duration::from_secs(1);

#[derive(Debug, Default)]
struct Proofs {
    covered_since: Option<Instant>,
    frame: Option<(Instant, u64)>,
    unproven: Option<&'static str>,
}

impl Proofs {
    /// Records whether the window is covered now. True for a new cover.
    fn cover(&mut self, covered: bool, now: Instant) -> bool {
        if !covered {
            *self = Proofs::default();
            return false;
        }
        let new = self.covered_since.is_none();
        self.covered_since.get_or_insert(now);
        new
    }

    /// The frame that proves a covered window drew lately, `None` for a
    /// visible one; else why a sample taken now may show an earlier state.
    fn sample(&self, now: Instant) -> std::result::Result<Option<u64>, &'static str> {
        let Some(covered_since) = self.covered_since else {
            return Ok(None);
        };
        match self.frame {
            Some((asked, number))
                if asked >= covered_since && now.duration_since(asked) <= PROOF_AGE =>
            {
                Ok(Some(number))
            }
            _ => Err(self.unproven.unwrap_or("no_new_frame")),
        }
    }
}

/// The window a watch follows and how it reaches the app that owns it.
pub(super) struct Watched {
    pub key: u64,
    pub window: input::Window,
    pub activation: crate::activation::ActivationTracker,
    pub address: Option<String>,
}

pub(super) struct DrawingWatch {
    proofs: Arc<Mutex<Proofs>>,
    covered: Arc<tokio::sync::Notify>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for DrawingWatch {
    fn drop(&mut self) {
        self.stop();
    }
}

impl DrawingWatch {
    /// Returns after the first look, so that a window covered from the start
    /// draws before it is captured.
    pub async fn start(watched: Watched) -> Self {
        let proofs = Arc::new(Mutex::new(Proofs::default()));
        let covered = Arc::new(tokio::sync::Notify::new());
        let mut source = crate::frames::FrameSource::default();
        look(&watched, &proofs, &mut source).await;
        let (state, wake) = (proofs.clone(), covered.clone());
        let task = tokio::spawn(async move {
            loop {
                let _ = tokio::time::timeout(PERIOD, wake.notified()).await;
                look(&watched, &state, &mut source).await;
            }
        });
        Self {
            proofs,
            covered,
            task,
        }
    }

    pub fn stop(&self) {
        self.task.abort();
    }

    /// Judges a sample that was just taken; see [`Proofs::sample`].
    pub fn sample(&self, covered: bool) -> std::result::Result<Option<u64>, &'static str> {
        let now = Instant::now();
        let mut proofs = self.proofs.lock().unwrap_or_else(|p| p.into_inner());
        if proofs.cover(covered, now) {
            self.covered.notify_one();
        }
        proofs.sample(now)
    }
}

async fn look(watched: &Watched, proofs: &Mutex<Proofs>, source: &mut crate::frames::FrameSource) {
    let (pid, number) = (watched.window.pid, watched.window.number as u32);
    let covered = tokio::task::spawn_blocking(move || {
        capture::overlay_scene(pid, number, None).is_some_and(|scene| {
            let above: Vec<_> = scene.above.iter().map(|w| w.frame).collect();
            capture::fully_covered(scene.frame, &above)
        })
    })
    .await
    .unwrap_or(false);
    let asked = Instant::now();
    proofs
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .cover(covered, asked);
    if !covered {
        return;
    }
    let frame = occlusion::frame_while_covered(
        watched.key,
        watched.window,
        &watched.activation,
        source,
        watched.address.as_deref(),
    )
    .await;
    let mut proofs = proofs.lock().unwrap_or_else(|p| p.into_inner());
    match frame {
        Ok(frame) => {
            proofs.frame = frame["number"].as_u64().map(|number| (asked, number));
            proofs.unproven = None;
        }
        Err(reason) => {
            proofs.frame = None;
            proofs.unproven = Some(reason);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(start: Instant, ms: u64) -> Instant {
        start + Duration::from_millis(ms)
    }

    /// Harm if it fails: a recording passes the frozen picture of a covered
    /// window as what the app showed.
    #[test]
    fn a_covered_sample_counts_only_with_a_frame_asked_for_since_the_cover() {
        let start = Instant::now();
        let mut proofs = Proofs::default();
        assert!(!proofs.cover(false, start));
        assert_eq!(proofs.sample(start), Ok(None));

        proofs.frame = Some((start, 7));
        assert!(proofs.cover(true, at(start, 100)), "a new cover");
        assert_eq!(proofs.sample(at(start, 100)), Err("no_new_frame"));
        assert!(!proofs.cover(true, at(start, 200)), "the same cover");

        proofs.frame = Some((at(start, 150), 8));
        assert_eq!(proofs.sample(at(start, 200)), Ok(Some(8)));
        assert_eq!(proofs.sample(at(start, 1_151)), Err("no_new_frame"));

        proofs.frame = None;
        proofs.unproven = Some("no_frame_source");
        assert_eq!(proofs.sample(at(start, 1_200)), Err("no_frame_source"));

        proofs.cover(false, at(start, 1_300));
        assert_eq!(proofs.sample(at(start, 1_300)), Ok(None));
    }
}
