use super::*;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

static ACTIVE: AtomicUsize = AtomicUsize::new(0);
const BLACK: &[u8] = &[
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 2, 0, 0, 0, 2, 8, 2, 0,
    0, 0, 253, 212, 154, 115, 0, 0, 0, 11, 73, 68, 65, 84, 120, 156, 99, 96, 64, 6, 0, 0, 14, 0, 1,
    169, 145, 115, 177, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
];

struct Permit;
impl Permit {
    fn take() -> Result<Self> {
        ACTIVE
            .compare_exchange(0, 1, Ordering::SeqCst, Ordering::SeqCst)
            .map(|_| Self)
            .map_err(|_| {
                Error::new(
                    ErrorCode::OutputLimit,
                    "one recording at a time is supported",
                )
            })
    }
}

struct RecordingDirectory {
    path: PathBuf,
    committed: bool,
}

impl RecordingDirectory {
    fn create(path: &Path) -> Result<Self> {
        std::fs::create_dir(path).map_err(io_error)?;
        let guard = Self {
            path: path.to_path_buf(),
            committed: false,
        };
        crate::private::restrict(path).map_err(io_error)?;
        Ok(guard)
    }
}

impl Drop for RecordingDirectory {
    fn drop(&mut self) {
        if !self.committed {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
}
impl Drop for Permit {
    fn drop(&mut self) {
        ACTIVE.fetch_sub(1, Ordering::SeqCst);
    }
}

pub(super) struct Recording {
    started: Instant,
    monotonic_start_ms: u64,
    timeline: Arc<Mutex<File>>,
    paused: Arc<AtomicBool>,
    privacy_epoch: Arc<AtomicU64>,
    privacy_boundary_ms: Arc<AtomicU64>,
    failed: Arc<AtomicBool>,
    dispatch: Mutex<Option<Dispatch>>,
    pointer_geometry: Arc<Mutex<Option<Bounds>>>,
    stop_at_ms: Arc<AtomicU64>,
    source: Arc<dyn qracer_core::adapter::RecordingSource>,
    stop: tokio::sync::watch::Sender<bool>,
    task: tokio::task::JoinHandle<Value>,
}

struct Dispatch {
    seq: u64,
    at_ms: u64,
    geometry: Option<Bounds>,
    privacy_epoch: u64,
    protected: bool,
}

fn normalized_pointer(x: f64, y: f64, geometry: Bounds) -> Option<(f64, f64)> {
    if ![x, y, geometry.w, geometry.h].iter().all(|v| v.is_finite())
        || geometry.w <= 0.0
        || geometry.h <= 0.0
    {
        return None;
    }
    Some((x / geometry.w, y / geometry.h))
}

fn pointer_trace(
    detail: &Value,
    geometry: Option<Bounds>,
    monotonic_start_ms: u64,
) -> (Vec<Value>, Vec<Value>) {
    let mut points = Vec::new();
    let mut omissions = Vec::new();
    let mut segment = 0u64;
    for event in detail["pointer_events"]
        .as_array()
        .or_else(|| detail["events"].as_array())
        .into_iter()
        .flatten()
    {
        if event["type"] == "eventsTruncated" {
            omissions.push(json!({
                "type":"eventsTruncated", "t_ms":event["t_ms"],
                "dropped":event["dropped"], "retained":event["retained"], "limit":event["limit"],
            }));
            segment += 1;
            continue;
        }
        let Some((x, y)) = geometry
            .and_then(|g| normalized_pointer(event["x"].as_f64()?, event["y"].as_f64()?, g))
        else {
            continue;
        };
        points.push(json!({
            "type":event["type"], "t_ms":event["t_ms"],
            "at_ms":event["monotonic_ms"].as_u64().map(|at| at.saturating_sub(monotonic_start_ms)),
            "x":x, "y":y, "segment":segment, "coordinate_space":"normalized_window",
        }));
    }
    (points, omissions)
}

fn dispatched_at(step: &StepRecord, dispatch: Option<&Dispatch>) -> Option<u64> {
    let detail = step.detail.as_ref()?;
    if step.op != "act"
        || detail["delivery"]["dispatch_invoked"] != true
        || detail["delivery"]["status"] == "not_dispatched"
        || step
            .result
            .error
            .as_ref()
            .is_some_and(|e| e.details["action_dispatched"] == false)
    {
        return None;
    }
    dispatch.filter(|d| d.seq == step.seq).map(|d| d.at_ms)
}

fn recorded_condition_status(step: &StepRecord, detail: &Value) -> &'static str {
    if step.result.error.as_ref().is_some_and(|error| {
        error.details["condition_status"] == "unverified"
            || error.details["reason"] == "observation_uncertain"
    }) {
        return "unverified";
    }
    match detail["delivery"]["condition_status"].as_str() {
        Some("met") => return "met",
        Some("not_met") => return "not_met",
        Some("unverified") => return "unverified",
        _ => {}
    }
    if let Some(condition) = &step.condition {
        if condition.met { "met" } else { "not_met" }
    } else if matches!(step.op.as_str(), "wait" | "expect")
        || step.request.get("expect").is_some_and(|v| !v.is_null())
    {
        "unverified"
    } else {
        "not_checked"
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RecordParams {
    session: SessionId,
    action: String,
    #[serde(default = "default_fps")]
    fps: u32,
    #[serde(default = "default_seconds")]
    max_seconds: u64,
    #[serde(default = "default_mb")]
    max_mb: u64,
    #[serde(default)]
    allow_system_capture: bool,
    label: Option<String>,
    kind: Option<String>,
    /// The session is protected when the recording starts: it starts with
    /// black frames, and the first frame (taken before) is never encoded.
    #[serde(skip)]
    start_protected: bool,
}
fn default_fps() -> u32 {
    10
}
fn default_seconds() -> u64 {
    180
}
fn default_mb() -> u64 {
    128
}

fn io_error(error: impl std::fmt::Display) -> Error {
    Error::adapter_failed(format!("recording I/O failed: {error}"))
}

const MAX_DIAGNOSTIC_BYTES: usize = 8192;

async fn encoder_diagnostic(mut stderr: tokio::process::ChildStderr) -> String {
    let mut saved = Vec::new();
    let mut buffer = [0u8; 4096];
    while let Ok(read) = stderr.read(&mut buffer).await {
        if read == 0 {
            break;
        }
        let keep = read.min(MAX_DIAGNOSTIC_BYTES.saturating_sub(saved.len()));
        saved.extend_from_slice(&buffer[..keep]);
    }
    String::from_utf8_lossy(&saved).into_owned()
}

fn recording_failure(
    state: &mut &'static str,
    reason: &mut &'static str,
    next: &'static str,
    failures: &mut Vec<&'static str>,
) {
    if *state == "complete" {
        *reason = next;
    }
    *state = "partial";
    failures.push(next);
}

fn exceeds_size_limit(path: &Path, max_bytes: u64) -> bool {
    std::fs::metadata(path)
        .map(|m| m.len() >= max_bytes)
        .unwrap_or(false)
}

const HELD_GAP_STATUSES: &[&str] = &[
    "scheduler_gap",
    "frame_timeout",
    "timeout",
    "no_new_frame",
    "observation_uncertain",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FrameFill {
    Source,
    Held,
    Black,
}

impl FrameFill {
    fn as_str(self) -> &'static str {
        match self {
            Self::Source => "source",
            Self::Held => "held",
            Self::Black => "black",
        }
    }
}

#[derive(Default)]
struct HeldFrame {
    png: Vec<u8>,
    epoch: u64,
}

impl HeldFrame {
    fn follow(&mut self, epoch: u64) {
        if epoch != self.epoch {
            self.epoch = epoch;
            self.png.clear();
        }
    }

    fn update(&mut self, frame_png: Vec<u8>, status: &mut String) {
        if !self.png.is_empty() && frame_png == self.png {
            if status == "frame" {
                *status = "unchanged_pixels".into();
            }
        } else {
            self.png = frame_png;
        }
    }

    fn fill(&mut self, status: &str, from_source: bool, privacy_unchanged: bool) -> FrameFill {
        let fill = if !privacy_unchanged {
            FrameFill::Black
        } else if from_source {
            FrameFill::Source
        } else if !self.png.is_empty() && HELD_GAP_STATUSES.contains(&status) {
            FrameFill::Held
        } else {
            FrameFill::Black
        };
        if fill == FrameFill::Black {
            self.png.clear();
        }
        fill
    }

    fn bytes(&self, fill: FrameFill) -> &[u8] {
        match fill {
            FrameFill::Source | FrameFill::Held => &self.png,
            FrameFill::Black => BLACK,
        }
    }
}

fn slot_private(protected: bool, boundary_mono_ms: u64, slot_mono_ms: u64) -> bool {
    protected || (boundary_mono_ms > 0 && boundary_mono_ms >= slot_mono_ms)
}

fn append(file: &Arc<Mutex<File>>, mut event: Value, started: Instant) -> Result<()> {
    event["at_ms"] = json!(started.elapsed().as_millis() as u64);
    let mut line = serde_json::to_vec(&event).map_err(io_error)?;
    line.push(b'\n');
    let mut file = file.lock().map_err(io_error)?;
    file.write_all(&line).map_err(io_error)
}

/// A source that never yields a frame, for an active recording in tests.
#[cfg(test)]
struct Idle;

#[cfg(test)]
#[async_trait::async_trait]
impl qracer_core::adapter::RecordingSource for Idle {
    async fn frame(&self) -> Result<qracer_core::adapter::RecordingFrame> {
        Err(Error::new(ErrorCode::Timeout, "idle test source"))
    }
    async fn close(&self) -> Result<()> {
        Ok(())
    }
}

impl Recording {
    /// An active recording without an encoder: it writes its timeline to
    /// `timeline` and runs until stopped. For tests of what sessions record
    /// on the timeline and refuse while recording.
    #[cfg(test)]
    pub(super) fn for_test(timeline: &Path) -> Recording {
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(timeline)
            .unwrap();
        let (stop, mut receiver) = tokio::sync::watch::channel(false);
        let task = tokio::spawn(async move {
            while !*receiver.borrow() {
                if receiver.changed().await.is_err() {
                    break;
                }
            }
            json!({"state":"complete", "reason":"stop"})
        });
        Recording {
            started: Instant::now(),
            monotonic_start_ms: qracer_core::adapter::monotonic_ms(),
            timeline: Arc::new(Mutex::new(file)),
            paused: Arc::new(AtomicBool::new(false)),
            privacy_epoch: Arc::new(AtomicU64::new(0)),
            privacy_boundary_ms: Arc::new(AtomicU64::new(0)),
            failed: Arc::new(AtomicBool::new(false)),
            dispatch: Mutex::new(None),
            pointer_geometry: Arc::new(Mutex::new(None)),
            stop_at_ms: Arc::new(AtomicU64::new(u64::MAX)),
            source: Arc::new(Idle),
            stop,
            task,
        }
    }

    /// Still capturing: not ended by a stop, a limit or a failure.
    pub(super) fn is_active(&self) -> bool {
        !self.task.is_finished()
    }

    pub(super) fn protected(&self) -> bool {
        !self.task.is_finished() && self.paused.load(Ordering::SeqCst)
    }

    /// Follows the session's protection: black frames while `on`, and a new
    /// privacy boundary at each change so no frame captured before it is
    /// used after it. Returns whether anything changed.
    pub(super) fn set_protected(&self, on: bool) -> bool {
        if self.task.is_finished() || self.paused.load(Ordering::SeqCst) == on {
            return false;
        }
        if on {
            self.paused.store(true, Ordering::SeqCst);
            self.source.set_protected(true);
        }
        self.privacy_boundary_ms
            .store(qracer_core::adapter::monotonic_ms(), Ordering::SeqCst);
        self.privacy_epoch.fetch_add(1, Ordering::SeqCst);
        if !on {
            self.paused.store(false, Ordering::SeqCst);
            self.source.set_protected(false);
        }
        true
    }
    pub(super) fn event(&self, event: Value) {
        if event["kind"] == "dispatch"
            && let Some(seq) = event["seq"].as_u64()
        {
            *self.dispatch.lock().unwrap() = Some(Dispatch {
                seq,
                at_ms: self.started.elapsed().as_millis() as u64,
                geometry: *self.pointer_geometry.lock().unwrap(),
                privacy_epoch: self.privacy_epoch.load(Ordering::SeqCst),
                protected: self.protected(),
            });
        }
        if let Err(error) = append(&self.timeline, event, self.started) {
            tracing::error!(%error, "cannot write recording timeline");
            self.failed.store(true, Ordering::SeqCst);
            let _ = self.stop.send(true);
        }
    }

    pub(super) fn step(&self, step: &StepRecord) {
        let dispatch = self.dispatch.lock().unwrap();
        let dispatch = dispatch
            .as_ref()
            .filter(|d| d.seq == step.seq && step.op == "act");
        let empty = Value::Null;
        let detail = step.detail.as_ref().unwrap_or(&empty);
        let invoked = detail["delivery"]["dispatch_invoked"] == true;
        let dispatch_at = dispatched_at(step, dispatch);
        let started_at = detail["delivery"]["requested_mono_ms"]
            .as_u64()
            .map(|t| t.saturating_sub(self.monotonic_start_ms))
            .or_else(|| {
                step.request["settle"]["elapsed_ms"]
                    .as_u64()
                    .map(|elapsed| {
                        (self.started.elapsed().as_millis() as u64).saturating_sub(elapsed)
                    })
            });
        let pointer_visible = dispatch.is_some_and(|d| {
            !d.protected && d.privacy_epoch == self.privacy_epoch.load(Ordering::SeqCst)
        }) && !self.protected();
        let geometry = dispatch.and_then(|d| d.geometry);
        let (pointer_events, input_omissions) = if pointer_visible {
            pointer_trace(detail, geometry, self.monotonic_start_ms)
        } else {
            (Vec::new(), Vec::new())
        };
        let timing = step.detail.as_ref().map(|v| &v["effect_timing"]);
        let condition_status = recorded_condition_status(step, detail);
        self.event(json!({
            "kind":"step", "seq":step.seq, "op":step.op,
            "action":step.request["op"], "scene":step.request["scene"],
            "returned":step.result.returned, "error_code":step.result.error.as_ref().map(|e| e.code),
            "input_path":step.input_path, "verification":step.verification.as_ref().map(|v| json!({"verdict":v["verdict"], "effect":v["effect"]})),
            "condition_met":step.condition.as_ref().map(|c| c.met),
            "artifacts":step.artifacts, "pointer_events":pointer_events, "input_omissions":input_omissions,
            "pointer_geometry":geometry.map(|g| json!({"width":g.w,"height":g.h})),
            "started_at_ms":started_at, "adapter_invoked_at_ms":dispatch.filter(|_| invoked).map(|d| d.at_ms),
            "dispatch_at_ms":dispatch_at, "delivery": {"dispatch_invoked":invoked, "status":detail["delivery"]["status"]},
            "condition_status":condition_status,
            "reobservation":detail["reobservation"], "pointer_redacted":!pointer_visible,
            "latency_upper_bound_ms":timing.map(|v| &v["latency_upper_bound_ms"]),
            "app_received_at_ms":Value::Null,
        }));
    }

    async fn finish(self) -> Value {
        self.stop_at_ms
            .store(self.started.elapsed().as_millis() as u64, Ordering::SeqCst);
        let _ = self.stop.send(true);
        match self.task.await {
            Ok(summary) => summary,
            Err(_) => json!({"state":"partial", "reason":"recording_task_interrupted"}),
        }
    }
}

impl SessionTable {
    pub(crate) async fn record(&self, mut params: RecordParams) -> Result<Value> {
        let handle = self.get(&params.session)?;
        let mut session = handle.lock().await;
        ensure_open(&session, &params.session)?;
        params.start_protected = session.bundle.is_protected();
        match params.action.as_str() {
            "start" => {
                if session.recording.is_some() || session.recording_summary.is_some() {
                    return Err(Error::invalid_args(
                        "this session already has a recording; use a new session",
                    ));
                }
                if !(1..=30).contains(&params.fps)
                    || !(1..=1800).contains(&params.max_seconds)
                    || !(1..=512).contains(&params.max_mb)
                {
                    return Err(Error::invalid_args(
                        "recording limits: fps 1..30, seconds 1..1800, MB 1..512",
                    ));
                }
                let permit = Permit::take()?;
                check_space(session.bundle.dir(), params.max_mb * 1024 * 1024)?;
                for program in ["ffmpeg", "ffprobe"] {
                    let mut command = Command::new(program);
                    if program == "ffmpeg" {
                        command.args(["-hide_banner", "-encoders"]);
                    } else {
                        command.arg("-version");
                    }
                    let output = tokio::time::timeout(
                        Duration::from_secs(3),
                        command.kill_on_drop(true).output(),
                    )
                    .await
                    .map_err(|_| Error::new(ErrorCode::Timeout, "encoder preflight timed out"))?
                    .map_err(|_| {
                        Error::new(
                            ErrorCode::Unsupported,
                            format!("{program} must be installed separately and available on PATH"),
                        )
                    })?;
                    if !output.status.success() {
                        return Err(Error::new(
                            ErrorCode::Unsupported,
                            "encoder preflight failed",
                        ));
                    }
                    if program == "ffmpeg"
                        && !String::from_utf8_lossy(&output.stdout)
                            .lines()
                            .any(|line| line.split_whitespace().nth(1) == Some("libx264"))
                    {
                        return Err(Error::new(
                            ErrorCode::Unsupported,
                            "ffmpeg has no libx264 encoder",
                        )
                        .with_details(json!({"reason":"encoder_unavailable"})));
                    }
                }
                let source = session
                    .adapter
                    .recording_source(params.fps, params.allow_system_capture)
                    .await?;
                let first = async {
                    let deadline = Instant::now() + Duration::from_secs(3);
                    loop {
                        match source.frame().await {
                            Ok(frame) if png_size(&frame.png).is_some() => return Ok(frame),
                            Err(error) if error.code != ErrorCode::Timeout => return Err(error),
                            _ => {}
                        }
                        if Instant::now() >= deadline {
                            return Err(Error::new(
                                ErrorCode::Timeout,
                                "recording source has no usable first frame",
                            ));
                        }
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
                .await;
                let first = match first {
                    Ok(f) => f,
                    Err(error) => {
                        let _ = source.close().await;
                        return Err(error);
                    }
                };
                let dir = session.bundle.dir().join("recordings");
                let result = start(
                    source.clone(),
                    first,
                    dir,
                    &params,
                    self.version
                        .clone()
                        .unwrap_or_else(|| env!("CARGO_PKG_VERSION").into()),
                    permit,
                )
                .await;
                match result {
                    Ok(recording) => {
                        if params.start_protected {
                            let reasons: Vec<_> = session.bundle.protection().iter().collect();
                            recording.event(json!({"kind":"sensitive-start", "reason":reasons}));
                        }
                        session.recording = Some(recording);
                        Ok(
                            json!({"state":"recording", "fps":params.fps, "max_seconds":params.max_seconds, "silent":true, "source":"target_only"}),
                        )
                    }
                    Err(error) => {
                        let _ = source.close().await;
                        Err(error)
                    }
                }
            }
            "mark" => {
                let recording = session
                    .recording
                    .as_ref()
                    .ok_or_else(|| Error::invalid_args("recording is not active"))?;
                if recording.task.is_finished() {
                    return Err(Error::invalid_args(
                        "recording already ended; use record stop to read its summary (a protection still active ends with qracer protect end)",
                    ));
                }
                let kind = params.kind.as_deref().unwrap_or("mark");
                if !["mark", "sensitive-start", "sensitive-end"].contains(&kind) {
                    return Err(Error::invalid_args("unknown mark kind"));
                }
                super::protect::check_label(params.label.as_deref())?;
                let label = params.label.as_deref();
                // Sensitive marks start and end the session's protection,
                // which outlives the recording; the timeline gets the mark
                // when the recording's state changes.
                match kind {
                    "sensitive-start" => session.start_protection(label, "record_mark"),
                    "sensitive-end" => {
                        session.finish_protection(label, "record_mark");
                    }
                    _ => recording.event(json!({"kind":kind, "label":params.label})),
                }
                let protected = session.recording.as_ref().is_some_and(|r| r.protected());
                Ok(json!({"state":if protected { "protected" } else { "recording" }}))
            }
            "status" => {
                if let Some(r) = &session.recording {
                    Ok(
                        json!({"state":if r.task.is_finished() { "finished" } else if r.paused.load(Ordering::SeqCst) { "protected" } else { "recording" }, "elapsed_ms":r.started.elapsed().as_millis()}),
                    )
                } else {
                    Ok(session
                        .recording_summary
                        .clone()
                        .unwrap_or(json!({"state":"not_started"})))
                }
            }
            "stop" => Ok(session
                .finish_recording()
                .await
                .unwrap_or(json!({"state":"not_started"}))),
            _ => Err(Error::invalid_args(
                "record action must be start, mark, status, or stop",
            )),
        }
    }
}

impl Session {
    pub(super) async fn finish_recording(&mut self) -> Option<Value> {
        if let Some(recording) = self.recording.take() {
            let summary = recording.finish().await;
            if summary["state"] != "complete" {
                self.bundle.record_missing(
                    "recordings/review.mp4",
                    "recording is partial; see recordings/summary.json",
                );
            }
            self.recording_summary = Some(summary);
        }
        self.recording_summary.clone()
    }
}

async fn start(
    source: Arc<dyn qracer_core::adapter::RecordingSource>,
    first: qracer_core::adapter::RecordingFrame,
    dir: PathBuf,
    params: &RecordParams,
    version: String,
    permit: Permit,
) -> Result<Recording> {
    let mut directory = RecordingDirectory::create(&dir)?;
    let timeline_path = dir.join("timeline.jsonl");
    let timeline = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&timeline_path)
        .map_err(io_error)?;
    crate::private::restrict(&timeline_path).map_err(io_error)?;
    let timeline = Arc::new(Mutex::new(timeline));
    let partial = dir.join("review.partial.mp4");
    let output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&partial)
        .map_err(io_error)?;
    crate::private::restrict(&partial).map_err(io_error)?;
    let (width, height) =
        png_size(&first.png).ok_or_else(|| Error::adapter_failed("recording source is not PNG"))?;
    let ratio = (1280.0 / f64::from(width.max(height))).min(1.0);
    let w = ((f64::from(width) * ratio) as u32 / 2 * 2).max(2);
    let h = ((f64::from(height) * ratio) as u32 / 2 * 2).max(2);
    let filter = format!(
        "scale={w}:{h}:force_original_aspect_ratio=decrease:flags=fast_bilinear,pad={w}:{h}:(ow-iw)/2:(oh-ih)/2:black,setsar=1"
    );
    let mut child = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-nostdin",
            "-probesize",
            "32",
            "-analyzeduration",
            "0",
            "-threads",
            "1",
            "-f",
            "image2pipe",
            "-framerate",
            &params.fps.to_string(),
            "-c:v",
            "png",
            "-i",
            "pipe:0",
            "-an",
            "-vf",
            &filter,
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-tune",
            "zerolatency",
            "-threads",
            "2",
            "-filter_threads",
            "1",
            "-pix_fmt",
            "yuv420p",
            "-g",
            &params.fps.to_string(),
            "-b:v",
            "3M",
            "-movflags",
            "frag_keyframe+empty_moov+default_base_moof",
            "-frag_duration",
            "1000000",
            "-f",
            "mp4",
            "pipe:1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::from(output))
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(io_error)?;
    let mut input = child.stdin.take().unwrap();
    let mut diagnostics = tokio::spawn(encoder_diagnostic(child.stderr.take().unwrap()));
    let started = Instant::now();
    let monotonic_start_ms = qracer_core::adapter::monotonic_ms();
    let paused = Arc::new(AtomicBool::new(params.start_protected));
    let privacy_epoch = Arc::new(AtomicU64::new(u64::from(params.start_protected)));
    let privacy_boundary_ms = Arc::new(AtomicU64::new(if params.start_protected {
        qracer_core::adapter::monotonic_ms()
    } else {
        0
    }));
    let boundary = privacy_boundary_ms.clone();
    let failed = Arc::new(AtomicBool::new(false));
    let timeline_failed = failed.clone();
    let stop_at_ms = Arc::new(AtomicU64::new(u64::MAX));
    let stop_time = stop_at_ms.clone();
    let (stop, mut receiver) = tokio::sync::watch::channel(false);
    if let Err(error) = append(
        &timeline,
        json!({"kind":"start", "utc":now(), "fps":params.fps, "width":w, "height":h, "silent":true, "clock":"daemon_monotonic", "producer_version":version}),
        started,
    ) {
        drop(input);
        let _ = tokio::time::timeout(Duration::from_secs(3), child.kill()).await;
        diagnostics.abort();
        return Err(error);
    }
    let events = timeline.clone();
    let protected = paused.clone();
    let epoch = privacy_epoch.clone();
    let (fps, max_seconds, max_bytes) =
        (params.fps, params.max_seconds, params.max_mb * 1024 * 1024);
    let origin = first.geometry;
    let pointer_geometry = Arc::new(Mutex::new(first.geometry));
    let pointer_frame = pointer_geometry.clone();
    // A recording that starts under protection tells its source right away,
    // so a paced source does not keep capturing the protected target.
    if params.start_protected {
        source.set_protected(true);
    }
    let task_source = source.clone();
    let start_protected = params.start_protected;
    let task = tokio::spawn(async move {
        let _permit = permit;
        let mut frames = 0u64;
        let mut gaps = 0u64;
        let mut dropped = 0u64;
        let mut scheduler_gaps = 0u64;
        let mut sequence = first.sequence;
        let mut held = HeldFrame::default();
        let mut held_gaps = 0u64;
        let mut state = "complete";
        let mut reason = "stop";
        // A recording that starts protected keeps none of the screen it
        // checked the source with: the frame could never be encoded (it
        // precedes the privacy boundary), so it is dropped at once.
        let mut first = (!start_protected).then_some(first);
        let tick = Duration::from_secs_f64(1.0 / f64::from(fps));
        let size_check_stride = (u64::from(fps) / 2).max(1);
        let limit = Duration::from_secs(max_seconds);
        loop {
            let due = started + tick.mul_f64(frames as f64);
            tokio::select! { _ = tokio::time::sleep_until(due.into()) => {}, _ = receiver.changed() => { break; } }
            if *receiver.borrow() {
                break;
            }
            if started.elapsed() >= limit {
                reason = "duration_limit";
                break;
            }
            if frames.is_multiple_of(size_check_stride) && exceeds_size_limit(&partial, max_bytes) {
                state = "partial";
                reason = "size_limit";
                break;
            }
            let current_epoch = epoch.load(Ordering::SeqCst);
            held.follow(current_epoch);
            let slot_ms = monotonic_start_ms + frames * 1000 / u64::from(fps);
            let private = || {
                slot_private(
                    protected.load(Ordering::SeqCst),
                    boundary.load(Ordering::SeqCst),
                    slot_ms,
                )
            };
            let mut status;
            let mut age_ms = 0;
            let mut geometry = None;
            let mut scale = None;
            let mut occlusion = None;
            let mut drawn_frame = None;
            let mut source_error_code = None;
            let mut source_received_at_ms = None;
            let mut source_captured_at_ms = None;
            let mut source_dimensions = None;
            let mut from_source = false;
            if private() {
                status = "protected".into();
            } else if Instant::now().saturating_duration_since(due) > tick {
                status = "scheduler_gap".into();
                scheduler_gaps += 1;
            } else {
                let sample = match first.take() {
                    Some(frame) => Ok(Ok(frame)),
                    None => tokio::time::timeout(tick, task_source.frame()).await,
                };
                match sample {
                    Ok(Ok(frame)) => {
                        status = frame.status;
                        let dimensions = png_size(&frame.png);
                        source_dimensions = dimensions
                            .map(|(width, height)| json!({"width":width,"height":height}));
                        age_ms = frame.age_ms;
                        *pointer_frame.lock().unwrap() = frame.geometry;
                        geometry = frame.geometry.map(|mut g| {
                            if let Some(origin) = origin {
                                g.x -= origin.x;
                                g.y -= origin.y;
                            }
                            g
                        });
                        scale = frame.scale;
                        occlusion = frame.occlusion;
                        drawn_frame = frame.drawn_frame;
                        source_received_at_ms = frame
                            .received_mono_ms
                            .map(|at| at.saturating_sub(monotonic_start_ms));
                        source_captured_at_ms = frame
                            .captured_mono_ms
                            .map(|at| at.saturating_sub(monotonic_start_ms));
                        if frame.sequence > sequence + 1 {
                            dropped += frame.sequence - sequence - 1;
                        }
                        sequence = frame.sequence;
                        if epoch.load(Ordering::SeqCst) != current_epoch
                            || private()
                            || (current_epoch > 0
                                && frame
                                    .captured_mono_ms
                                    .is_none_or(|at| at <= boundary.load(Ordering::SeqCst)))
                        {
                            status = "protected".into();
                        } else if ["frame", "source_idle", "cached_recent"]
                            .contains(&status.as_str())
                            && dimensions.is_some()
                        {
                            held.update(frame.png, &mut status);
                            from_source = true;
                        }
                    }
                    Ok(Err(error)) => {
                        source_error_code = Some(error.code);
                        status = error.details["reason"]
                            .as_str()
                            .unwrap_or(error.code.as_str())
                            .to_owned();
                        if matches!(
                            error.code,
                            ErrorCode::PermissionDenied | ErrorCode::StaleRef
                        ) {
                            state = "partial";
                            reason = "source_lost";
                        }
                    }
                    Err(_) => {
                        source_error_code = Some(ErrorCode::Timeout);
                        status = "frame_timeout".into();
                    }
                }
            }
            let gap = !["frame", "source_idle", "cached_recent", "unchanged_pixels"]
                .contains(&status.as_str());
            if gap {
                gaps += 1;
            }
            let privacy_unchanged = epoch.load(Ordering::SeqCst) == current_epoch && !private();
            let fill = held.fill(&status, from_source, privacy_unchanged);
            if fill == FrameFill::Held {
                held_gaps += 1;
            }
            let event = json!({"kind":"frame", "pts_ms":frames * 1000 / u64::from(fps), "sequence":sequence, "status":status, "source_age_ms":age_ms, "source_received_at_ms":source_received_at_ms, "source_captured_at_ms":source_captured_at_ms, "source_dimensions":source_dimensions, "geometry":geometry, "scale":scale, "occlusion":occlusion, "drawn_frame":drawn_frame, "source_error_code":source_error_code, "synthetic_gap":gap, "fill":fill.as_str()});
            if append(&events, event, started).is_err() {
                state = "partial";
                reason = "timeline_io";
                break;
            }
            if !matches!(
                tokio::time::timeout(Duration::from_secs(2), input.write_all(held.bytes(fill)))
                    .await,
                Ok(Ok(()))
            ) {
                state = "partial";
                reason = "encoder_io";
                break;
            }
            frames += 1;
            if state == "partial" {
                break;
            }
        }
        let elapsed_ms = (started.elapsed().as_millis() as u64)
            .min(stop_time.load(Ordering::SeqCst))
            .min(max_seconds * 1000);
        let expected_frames = (elapsed_ms * u64::from(fps)).div_ceil(1000);
        while state == "complete" && frames < expected_frames {
            let slot_ms = monotonic_start_ms + frames * 1000 / u64::from(fps);
            let privacy_unchanged = epoch.load(Ordering::SeqCst) == held.epoch
                && !slot_private(
                    protected.load(Ordering::SeqCst),
                    boundary.load(Ordering::SeqCst),
                    slot_ms,
                );
            let fill = held.fill("scheduler_gap", false, privacy_unchanged);
            let event = json!({"kind":"frame", "pts_ms":frames * 1000 / u64::from(fps), "sequence":sequence, "status":"scheduler_gap", "source_age_ms":Value::Null, "geometry":Value::Null, "synthetic_gap":true, "fill":fill.as_str()});
            if append(&events, event, started).is_err()
                || !matches!(
                    tokio::time::timeout(Duration::from_secs(2), input.write_all(held.bytes(fill)))
                        .await,
                    Ok(Ok(()))
                )
            {
                state = "partial";
                reason = "final_gap_io";
                break;
            }
            frames += 1;
            gaps += 1;
            scheduler_gaps += 1;
            if fill == FrameFill::Held {
                held_gaps += 1;
            }
        }
        let mut failures = if state == "partial" {
            vec![reason]
        } else {
            Vec::new()
        };
        if timeline_failed.load(Ordering::SeqCst) {
            recording_failure(&mut state, &mut reason, "timeline_io", &mut failures);
        }
        if frames == gaps {
            recording_failure(&mut state, &mut reason, "no_observed_frames", &mut failures);
        }
        if task_source.close().await.is_err() {
            recording_failure(
                &mut state,
                &mut reason,
                "source_close_failed",
                &mut failures,
            );
        }
        drop(input);
        let mut encoder_exit = None;
        match tokio::time::timeout(Duration::from_secs(5), child.wait()).await {
            Ok(Ok(exit)) => {
                encoder_exit = exit.code();
                if !exit.success() {
                    recording_failure(&mut state, &mut reason, "encoder_exit", &mut failures);
                }
            }
            _ => {
                let _ = child.kill().await;
                recording_failure(&mut state, &mut reason, "encoder_exit", &mut failures);
            }
        }
        let encoder_stderr =
            match tokio::time::timeout(Duration::from_secs(1), &mut diagnostics).await {
                Ok(Ok(text)) => text,
                _ => {
                    diagnostics.abort();
                    String::new()
                }
            };
        let duration_ms = frames * 1000 / u64::from(fps);
        if state == "complete" && exceeds_size_limit(&partial, max_bytes) {
            recording_failure(&mut state, &mut reason, "size_limit", &mut failures);
        }
        let mut validation = validate_video(&partial, duration_ms).await;
        if validation.is_err() {
            recording_failure(
                &mut state,
                &mut reason,
                "playback_validation_failed",
                &mut failures,
            );
        }
        let mut video = partial.clone();
        let mut diagnostics = json!({"encoder_exit":encoder_exit, "encoder_stderr":encoder_stderr});
        if state == "complete" {
            let completed = dir.join("review.mp4");
            let finalized = match remux_recording_video(&partial, &completed).await {
                Ok(()) => validate_video(&completed, duration_ms).await,
                Err(error) => Err(error),
            };
            match finalized {
                Ok(checked) if !exceeds_size_limit(&completed, max_bytes) => {
                    video = completed;
                    validation = Ok(checked);
                    let _ = std::fs::remove_file(&partial);
                }
                Ok(_) => {
                    let _ = std::fs::remove_file(&completed);
                    recording_failure(&mut state, &mut reason, "size_limit", &mut failures);
                }
                Err(error) => {
                    diagnostics["video_finalization_error"] = json!(error);
                    let _ = std::fs::remove_file(&completed);
                    recording_failure(
                        &mut state,
                        &mut reason,
                        "video_finalization_failed",
                        &mut failures,
                    );
                }
            }
        }
        let mut summary = json!({"state":state, "reason":reason, "failures":failures, "diagnostics":diagnostics, "video":video.file_name().unwrap_or_default().to_string_lossy(), "video_path":video, "frames":frames, "fps":fps, "duration_ms":duration_ms, "elapsed_ms":elapsed_ms, "gap_frames":gaps, "held_gap_frames":held_gaps, "source_frames_skipped":dropped, "scheduler_gap_frames":scheduler_gaps, "silent":true, "timeline":"timeline.jsonl", "playback_validation":playback_validation_summary(validation), "evidence_dir":dir.parent().map(|p| p.display().to_string())});
        if append(
            &events,
            json!({"kind":"stop", "pts_ms":duration_ms, "summary":summary}),
            started,
        )
        .is_err()
        {
            if summary["state"] == "complete" {
                summary["reason"] = json!("timeline_io");
            }
            summary["state"] = json!("partial");
            summary["failures"]
                .as_array_mut()
                .unwrap()
                .push(json!("timeline_io"));
        }
        let written = serde_json::to_vec_pretty(&summary)
            .ok()
            .and_then(|bytes| std::fs::write(dir.join("summary.json"), bytes).ok());
        if written.is_none() {
            if summary["state"] == "complete" {
                summary["reason"] = json!("summary_io");
            }
            summary["state"] = json!("partial");
            summary["failures"]
                .as_array_mut()
                .unwrap()
                .push(json!("summary_io"));
        }
        let _ = crate::private::restrict(&dir.join("summary.json"));
        summary
    });
    directory.committed = true;
    Ok(Recording {
        started,
        monotonic_start_ms,
        timeline,
        paused,
        privacy_epoch,
        privacy_boundary_ms,
        failed,
        dispatch: Mutex::new(None),
        pointer_geometry,
        stop_at_ms,
        source,
        stop,
        task,
    })
}

fn check_space(dir: &Path, max_bytes: u64) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let path = std::ffi::CString::new(dir.as_os_str().as_bytes()).map_err(io_error)?;
        let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
        if unsafe { libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) } != 0 {
            return Err(io_error(std::io::Error::last_os_error()));
        }
        let stat = unsafe { stat.assume_init() };
        let free = u128::from(stat.f_bavail).saturating_mul(u128::from(stat.f_frsize));
        if free < u128::from(max_bytes.saturating_mul(2) + 16 * 1024 * 1024) {
            return Err(Error::new(
                ErrorCode::OutputLimit,
                "insufficient free disk space for recording limit and reserve",
            ));
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let path: Vec<u16> = dir
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut free = 0u64;
        if unsafe {
            windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(
                path.as_ptr(),
                &mut free,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        } == 0
        {
            return Err(io_error(std::io::Error::last_os_error()));
        }
        if free < max_bytes.saturating_mul(2) + 16 * 1024 * 1024 {
            return Err(Error::new(
                ErrorCode::OutputLimit,
                "insufficient recording and finalization disk space",
            ));
        }
    }
    #[cfg(not(any(unix, windows)))]
    return Err(Error::new(
        ErrorCode::Unsupported,
        "recording disk-space validation is unavailable",
    ));
    Ok(())
}

async fn validate_video(path: &Path, expected_ms: u64) -> Result<Value> {
    inspect_recording_video(path, Some(expected_ms)).await
}

fn playback_sample_seconds(duration: f64, last_frame: f64) -> [f64; 3] {
    [0.0, (duration / 2.0).min(last_frame), last_frame]
        .map(|position| (position * 1000.0).floor() / 1000.0)
}

fn probe_seconds(value: &Value) -> Option<f64> {
    value
        .as_str()?
        .parse::<f64>()
        .ok()
        .filter(|seconds| seconds.is_finite())
}

fn last_frame_seconds(probe: &Value) -> Option<f64> {
    let last_timestamp = probe["packets"]
        .as_array()?
        .iter()
        .filter_map(|packet| probe_seconds(&packet["pts_time"]))
        .reduce(f64::max)?;
    let last_frame = last_timestamp - probe_seconds(&probe["format"]["start_time"])?;
    (last_frame >= 0.0).then_some(last_frame)
}

fn playback_validation_summary(validation: Result<Value>) -> Value {
    validation.unwrap_or_else(|error| json!({"error":error}))
}

fn media_tool_diagnostics(output: &std::process::Output) -> Value {
    let stderr = &output.stderr[..output.stderr.len().min(MAX_DIAGNOSTIC_BYTES)];
    json!({"exit_code":output.status.code(), "stderr":String::from_utf8_lossy(stderr)})
}

pub async fn inspect_recording_video(path: &Path, expected_ms: Option<u64>) -> Result<Value> {
    let probe = tokio::time::timeout(
        Duration::from_secs(3),
        Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "format=duration,start_time:stream=codec_name,width,height:packet=pts_time",
                "-of",
                "json",
            ])
            .arg(path)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| Error::new(ErrorCode::Timeout, "video probe timed out"))?
    .map_err(io_error)?;
    if !probe.status.success() {
        return Err(Error::adapter_failed("video probe failed")
            .with_details(json!({"diagnostics":media_tool_diagnostics(&probe)})));
    }
    let data: Value = serde_json::from_slice(&probe.stdout).map_err(io_error)?;
    if data["streams"]
        .as_array()
        .is_none_or(|streams| streams.len() != 1)
        || data["streams"][0]["codec_name"] != "h264"
        || data["streams"][0]["width"]
            .as_u64()
            .is_none_or(|v| v == 0 || v > 1280)
        || data["streams"][0]["height"]
            .as_u64()
            .is_none_or(|v| v == 0 || v > 1280)
    {
        return Err(Error::adapter_failed(
            "recording must contain one bounded H.264 video stream and no audio",
        ));
    }
    let seconds = probe_seconds(&data["format"]["duration"])
        .filter(|seconds| *seconds > 0.0)
        .ok_or_else(|| Error::adapter_failed("video has no duration"))?;
    if expected_ms.is_some_and(|expected| (seconds * 1000.0 - expected as f64).abs() > 250.0) {
        return Err(Error::adapter_failed(
            "video duration does not match the monotonic frame timeline",
        ));
    }
    let last_frame = last_frame_seconds(&data)
        .ok_or_else(|| Error::adapter_failed("video has no frame timestamps"))?;
    for position in playback_sample_seconds(seconds, last_frame) {
        let output = tokio::time::timeout(
            Duration::from_secs(3),
            Command::new("ffmpeg")
                .args([
                    "-v",
                    "error",
                    "-nostdin",
                    "-xerror",
                    "-threads",
                    "1",
                    "-ss",
                    &format!("{position:.3}"),
                ])
                .arg("-i")
                .arg(path)
                .args([
                    "-frames:v",
                    "1",
                    "-threads",
                    "1",
                    "-f",
                    "image2pipe",
                    "-c:v",
                    "png",
                    "pipe:1",
                ])
                .stdin(Stdio::null())
                .kill_on_drop(true)
                .output(),
        )
        .await
        .map_err(|_| {
            Error::new(ErrorCode::Timeout, "video seek timed out")
                .with_details(json!({"position_seconds":position}))
        })?
        .map_err(io_error)?;
        if !output.status.success() || png_size(&output.stdout).is_none() {
            return Err(Error::adapter_failed("video frame decode failed").with_details(json!({"position_seconds":position, "diagnostics":media_tool_diagnostics(&output)})));
        }
    }
    Ok(
        json!({"duration_ms":seconds * 1000.0, "first_middle_last_decode":true, "codec":data["streams"][0]["codec_name"],"width":data["streams"][0]["width"],"height":data["streams"][0]["height"]}),
    )
}

pub async fn remux_recording_video(source: &Path, dest: &Path) -> Result<()> {
    let output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dest)
        .map_err(io_error)?;
    crate::private::restrict(dest).map_err(io_error)?;
    drop(output);
    let result = tokio::time::timeout(
        Duration::from_secs(15),
        Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-v",
                "error",
                "-nostdin",
                "-threads",
                "1",
                "-i",
            ])
            .arg(source)
            .args([
                "-map",
                "0:v:0",
                "-an",
                "-c:v",
                "copy",
                "-movflags",
                "+faststart",
                "-map_metadata",
                "-1",
                "-y",
            ])
            .arg(dest)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .output(),
    )
    .await;
    match result {
        Ok(Ok(output)) if output.status.success() => Ok(()),
        other => {
            let _ = std::fs::remove_file(dest);
            let (code, reason) = match other {
                Ok(Ok(output)) => (
                    ErrorCode::AdapterFailed,
                    format!("remux exited {:?}", output.status.code()),
                ),
                Ok(Err(error)) => (ErrorCode::AdapterFailed, error.to_string()),
                _ => (ErrorCode::Timeout, "remux timed out".into()),
            };
            Err(Error::new(code, reason)
                .with_details(json!({"reason":"video_finalization_failed"})))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use qracer_core::adapter::{RecordingFrame, RecordingSource};

    #[test]
    fn later_validation_errors_do_not_replace_the_capture_failure() {
        let (mut state, mut reason, mut failures) = ("partial", "source_lost", vec!["source_lost"]);
        recording_failure(&mut state, &mut reason, "no_observed_frames", &mut failures);
        recording_failure(
            &mut state,
            &mut reason,
            "playback_validation_failed",
            &mut failures,
        );
        assert_eq!(reason, "source_lost");
        assert_eq!(failures.len(), 3);
    }

    #[test]
    fn same_length_png_with_different_bytes_replaces_previous_frame() {
        let mut held = HeldFrame {
            png: BLACK.to_vec(),
            epoch: 0,
        };
        let mut same = BLACK.to_vec();
        let mut status = "frame".to_owned();
        held.update(same.clone(), &mut status);
        assert_eq!(status, "unchanged_pixels");
        *same.last_mut().unwrap() ^= 0xff;
        status = "frame".to_owned();
        held.update(same.clone(), &mut status);
        assert_eq!(status, "frame");
        assert_eq!(held.png, same);
    }

    fn held_grey() -> HeldFrame {
        let mut held = HeldFrame::default();
        held.update(
            qracer_core::fake_adapter::grey_png(4, 4),
            &mut "frame".to_owned(),
        );
        held
    }

    #[test]
    fn a_collection_gap_repeats_the_last_source_frame() {
        let mut held = held_grey();
        for status in ["scheduler_gap", "frame_timeout", "timeout", "no_new_frame"] {
            assert_eq!(held.fill(status, false, true), FrameFill::Held, "{status}");
        }
        assert_eq!(held.bytes(FrameFill::Held), held.png.as_slice());
        assert_eq!(held.fill("frame", true, true), FrameFill::Source);
    }

    #[test]
    fn protected_ticks_stay_black_even_with_a_last_frame() {
        let mut held = held_grey();
        assert_eq!(held.fill("protected", false, true), FrameFill::Black);
        assert_eq!(held.fill("frame_timeout", false, false), FrameFill::Black);
        assert_eq!(held.fill("frame", true, false), FrameFill::Black);
        assert_eq!(held.bytes(FrameFill::Black), BLACK);
    }

    #[test]
    fn a_new_privacy_epoch_never_repeats_a_frame_from_before_it() {
        let mut held = held_grey();
        held.follow(1);
        assert_eq!(held.fill("protected", false, true), FrameFill::Black);
        held.follow(2);
        assert_eq!(held.fill("frame_timeout", false, true), FrameFill::Black);
        assert!(held.png.is_empty());
    }

    /// Harm if it fails: the picture blinks black each time another window
    /// covers the recorded one, or the unproven tick counts as captured.
    #[test]
    fn a_covered_window_without_a_proven_frame_is_a_held_gap() {
        let mut held = held_grey();
        assert_eq!(
            held.fill("observation_uncertain", false, true),
            FrameFill::Held
        );
    }

    #[test]
    fn gaps_before_the_first_source_frame_stay_black() {
        let mut held = HeldFrame::default();
        for status in ["scheduler_gap", "frame_timeout", "timeout", "no_new_frame"] {
            assert_eq!(held.fill(status, false, true), FrameFill::Black, "{status}");
        }
    }

    #[test]
    fn gaps_the_last_frame_would_misrepresent_stay_black() {
        let mut held = held_grey();
        for status in [
            "window_not_on_screen",
            "window_minimized",
            "black_frame",
            "blank_source",
            "stream_suspended",
            "stream_starting",
            "permission_denied",
            "stale_ref",
            "recording_source_unknown",
            "recording_stream_stopped",
            "capture_stopped_by_system",
            "internal_capture_failed",
            "adapter_failed",
        ] {
            assert_eq!(held.fill(status, false, true), FrameFill::Black, "{status}");
        }
    }

    #[test]
    fn a_gap_after_a_black_tick_stays_black_until_a_new_source_frame() {
        for missing in [
            "window_not_on_screen",
            "window_minimized",
            "blank_source",
            "black_frame",
            "permission_denied",
            "protected",
        ] {
            let mut held = held_grey();
            assert_eq!(held.fill("frame", true, true), FrameFill::Source);
            assert_eq!(held.fill(missing, false, true), FrameFill::Black);
            assert_eq!(
                held.fill("timeout", false, true),
                FrameFill::Black,
                "{missing}"
            );
            assert_eq!(held.fill("scheduler_gap", false, true), FrameFill::Black);
            held.update(
                qracer_core::fake_adapter::grey_png(4, 4),
                &mut "frame".to_owned(),
            );
            assert_eq!(held.fill("frame", true, true), FrameFill::Source);
            assert_eq!(held.fill("timeout", false, true), FrameFill::Held);
        }
    }

    #[test]
    fn a_slot_shown_inside_a_protection_stays_black_when_handled_after_it_ends() {
        let start = 10_000;
        let protection_end = start + 130;
        let slot = start + 100;
        assert!(slot_private(false, protection_end, slot));
        let mut held = held_grey();
        assert_eq!(
            held.fill("frame", true, !slot_private(false, protection_end, slot)),
            FrameFill::Black
        );
        assert!(!slot_private(false, protection_end, start + 200));
        assert!(!slot_private(false, 0, slot));
        assert!(slot_private(true, 0, slot));
    }

    #[test]
    fn final_size_limit_check_catches_exact_and_over_limit_files() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("review.mp4");
        std::fs::write(&path, vec![0u8; 16]).unwrap();
        assert!(!exceeds_size_limit(&path, 17));
        assert!(exceeds_size_limit(&path, 16));
        assert!(exceeds_size_limit(&path, 15));
    }

    #[tokio::test]
    async fn failed_start_leaves_no_directory_and_allows_the_same_destination_again() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("recordings");
        let source = Arc::new(Source {
            closed: AtomicBool::new(false),
            count: AtomicU64::new(0),
        });
        let params: RecordParams =
            serde_json::from_value(json!({"session":SessionId::generate(),"action":"start"}))
                .unwrap();
        let mut invalid = source.frame().await.unwrap();
        invalid.png.clear();
        assert!(
            start(
                source,
                invalid,
                dir.clone(),
                &params,
                "test".into(),
                Permit::take().unwrap()
            )
            .await
            .is_err()
        );
        assert!(!dir.exists());
        let _ = RecordingDirectory::create(&dir).unwrap();
        assert!(!dir.exists());
    }

    #[tokio::test]
    async fn protection_expires_when_the_recording_ends_without_an_extra_stop_request() {
        if std::env::var("QRACER_RECORDING_TESTS").as_deref() != Ok("1") {
            eprintln!("SKIPPED protection lifetime encode: set QRACER_RECORDING_TESTS=1");
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let source = Arc::new(Source {
            closed: AtomicBool::new(false),
            count: AtomicU64::new(0),
        });
        let first = source.frame().await.unwrap();
        let params: RecordParams = serde_json::from_value(
            json!({"session":SessionId::generate(),"action":"start","max_seconds":1}),
        )
        .unwrap();
        let recording = start(
            source,
            first,
            temp.path().join("recordings"),
            &params,
            "test".into(),
            Permit::take().unwrap(),
        )
        .await
        .unwrap();
        recording.paused.store(true, Ordering::SeqCst);
        tokio::time::timeout(Duration::from_secs(5), async {
            while !recording.task.is_finished() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(!recording.protected());
        recording.finish().await;
    }

    #[test]
    fn window_local_pointer_positions_do_not_subtract_the_screen_origin() {
        let frame = Bounds {
            x: 40.0,
            y: 678.0,
            w: 340.0,
            h: 362.0,
        };
        let press = normalized_pointer(270.0, 202.0, frame).unwrap();
        assert!((press.0 - 0.7941176470588235).abs() < 1e-12);
        assert!((press.1 - 0.5580110497237569).abs() < 1e-12);
        let moved = Bounds {
            x: -900.0,
            y: 1900.0,
            ..frame
        };
        assert_eq!(normalized_pointer(270.0, 202.0, moved), Some(press));
        for (x, y) in [(70.0, 105.0), (230.0, 125.0)] {
            let point = normalized_pointer(x, y, frame).unwrap();
            assert!((0.0..=1.0).contains(&point.0) && (0.0..=1.0).contains(&point.1));
        }
    }

    #[test]
    fn omitted_input_separates_pointer_paths_without_inventing_events() {
        let detail = json!({"events":[
            {"type":"leftMouseDown","x":20,"y":30,"t_ms":0,"monotonic_ms":1000},
            {"type":"eventsTruncated","dropped":23,"retained":255,"limit":256,"t_ms":20},
            {"type":"keyUp","key_code":56,"t_ms":30,"monotonic_ms":1030},
            {"type":"leftMouseUp","x":80,"y":70,"t_ms":40,"monotonic_ms":1040},
        ]});
        let geometry = Some(Bounds {
            x: 400.0,
            y: 300.0,
            w: 100.0,
            h: 100.0,
        });
        let (points, omissions) = pointer_trace(&detail, geometry, 990);
        assert_eq!(points.len(), 2);
        assert_eq!(points[0]["segment"], 0);
        assert_eq!(points[1]["segment"], 1);
        assert_eq!(points[0]["at_ms"], 10);
        assert_eq!(points[1]["at_ms"], 50);
        assert_eq!(omissions[0]["dropped"], 23);
        assert_eq!(omissions[0]["t_ms"], 20);
        assert!(omissions[0].get("x").is_none());
        let (unknown_geometry, omissions) = pointer_trace(&detail, None, 990);
        assert!(unknown_geometry.is_empty());
        assert_eq!(omissions.len(), 1);
    }

    #[test]
    fn rejected_actions_cannot_inherit_another_actions_dispatch_time() {
        let mut step: StepRecord = serde_json::from_value(json!({
            "seq":2,"ts_start":"start","ts_end":"end","session":SessionId::generate(),
            "target":{"adapter":"fake"},"op":"act","request":{},"result":{"returned":false},
            "detail":{"delivery":{"dispatch_invoked":false,"status":"not_dispatched"}}
        }))
        .unwrap();
        let dispatch = Dispatch {
            seq: 1,
            at_ms: 120,
            geometry: None,
            privacy_epoch: 0,
            protected: false,
        };
        assert_eq!(dispatched_at(&step, Some(&dispatch)), None);
        step.detail = Some(json!({"delivery":{"dispatch_invoked":true,"status":"unconfirmed"}}));
        assert_eq!(dispatched_at(&step, Some(&dispatch)), None);
        step.seq = 1;
        assert_eq!(dispatched_at(&step, Some(&dispatch)), Some(120));
        step.detail.as_mut().unwrap()["delivery"]["status"] = json!("not_dispatched");
        assert_eq!(dispatched_at(&step, Some(&dispatch)), None);
    }

    #[test]
    fn a_protected_act_keeps_its_condition_status_on_the_timeline() {
        for status in ["met", "not_met", "unverified"] {
            let mut step: StepRecord = serde_json::from_value(json!({
                "seq":2,"ts_start":"start","ts_end":"end","session":SessionId::generate(),
                "target":{"adapter":"fake"},"op":"act",
                "request":{"expect":{"find":{"name":"SYNTH-SECRET-T1ME"}}},"result":{"returned":true},
                "detail":{"delivery":{"status":"adapter_returned","condition_status":status}},
                "privacy":{"reasons":["explicit"]}
            }))
            .unwrap();
            qracer_core::privacy::sanitize_step(&mut step);
            assert!(
                !serde_json::to_string(&step)
                    .unwrap()
                    .contains("SYNTH-SECRET-T1ME")
            );
            let detail = step.detail.clone().unwrap();
            assert_eq!(recorded_condition_status(&step, &detail), status);
        }
    }

    #[test]
    fn inline_conditions_preserve_the_main_delivery_verdict_without_a_second_condition_field() {
        let step: StepRecord = serde_json::from_value(json!({
            "seq":2,"ts_start":"start","ts_end":"end","session":SessionId::generate(),
            "target":{"adapter":"fake"},"op":"act","request":{"expect":{}},"result":{"returned":true}
        })).unwrap();
        for status in ["met", "not_met", "unverified"] {
            assert_eq!(
                recorded_condition_status(&step, &json!({"delivery":{"condition_status":status}})),
                status
            );
        }
        assert_eq!(recorded_condition_status(&step, &json!({})), "unverified");
    }

    struct Source {
        closed: AtomicBool,
        count: AtomicU64,
    }

    struct FixedSource {
        received: u64,
        unknown: bool,
        closed: AtomicBool,
    }
    #[async_trait]
    impl RecordingSource for FixedSource {
        async fn frame(&self) -> Result<RecordingFrame> {
            if self.unknown {
                return Err(
                    Error::new(ErrorCode::StaleRef, "fixture source identity is unknown")
                        .with_details(json!({"reason":"recording_source_unknown"})),
                );
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
            Ok(RecordingFrame {
                png: BLACK.to_vec(),
                sequence: 1,
                age_ms: 0,
                status: "frame".into(),
                geometry: None,
                scale: None,
                occlusion: None,
                drawn_frame: None,
                received_mono_ms: Some(qracer_core::adapter::monotonic_ms()),
                captured_mono_ms: Some(self.received),
            })
        }
        async fn close(&self) -> Result<()> {
            self.closed.store(true, Ordering::SeqCst);
            Ok(())
        }
    }

    #[tokio::test]
    async fn source_identity_and_protected_receipt_boundaries_fail_closed() {
        if std::env::var("QRACER_RECORDING_TESTS").as_deref() != Ok("1") {
            eprintln!("SKIPPED source boundary encode: set QRACER_RECORDING_TESTS=1");
            return;
        }
        for unknown in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let received = qracer_core::adapter::monotonic_ms();
            let source = Arc::new(FixedSource {
                received,
                unknown,
                closed: AtomicBool::new(false),
            });
            let params: RecordParams = serde_json::from_value(
                json!({"session":SessionId::generate(), "action":"start", "max_seconds":1}),
            )
            .unwrap();
            let first = RecordingFrame {
                png: BLACK.to_vec(),
                sequence: 0,
                age_ms: 0,
                status: "frame".into(),
                geometry: None,
                scale: None,
                occlusion: None,
                drawn_frame: None,
                received_mono_ms: Some(received),
                captured_mono_ms: Some(received),
            };
            let recording = start(
                source.clone(),
                first,
                temp.path().join("recordings"),
                &params,
                "test".into(),
                Permit::take().unwrap(),
            )
            .await
            .unwrap();
            if !unknown {
                recording
                    .privacy_boundary_ms
                    .store(received + 1, Ordering::SeqCst);
                recording.privacy_epoch.store(2, Ordering::SeqCst);
            }
            tokio::time::sleep(Duration::from_millis(350)).await;
            let summary = recording.finish().await;
            assert_eq!(summary["state"], "partial");
            let raw =
                std::fs::read_to_string(temp.path().join("recordings/timeline.jsonl")).unwrap();
            let frames: Vec<Value> = raw
                .lines()
                .map(|s| serde_json::from_str::<Value>(s).unwrap())
                .filter(|v| v["kind"] == "frame")
                .collect();
            if unknown {
                assert!(raw.contains("recording_source_unknown"));
                assert!(raw.contains("stale_ref"));
            } else {
                assert!(frames.iter().all(|e| e["synthetic_gap"] == true));
                assert!(raw.contains("protected"));
            }
            assert!(source.closed.load(Ordering::SeqCst));
        }
    }

    struct FaultSource {
        count: AtomicU64,
        closed: AtomicBool,
    }
    #[async_trait]
    impl RecordingSource for FaultSource {
        async fn frame(&self) -> Result<RecordingFrame> {
            let seq = self.count.fetch_add(1, Ordering::SeqCst);
            if seq >= 6 {
                return Err(Error::new(
                    ErrorCode::PermissionDenied,
                    "fixture permission revoked",
                ));
            }
            let status = match seq {
                2 => "no_new_frame",
                3 => "black_frame",
                _ => "frame",
            };
            Ok(RecordingFrame {
                png: BLACK.to_vec(),
                sequence: seq,
                age_ms: if seq == 2 { 600 } else { 0 },
                status: status.into(),
                geometry: None,
                scale: None,
                occlusion: Some(qracer_core::adapter::RecordingOcclusion {
                    possible: seq == 1 || seq == 2,
                    overlapping_windows: usize::from(seq == 1 || seq == 2),
                    covering_windows: 0,
                    fully_covered: false,
                }),
                drawn_frame: None,
                received_mono_ms: Some(qracer_core::adapter::monotonic_ms()),
                captured_mono_ms: Some(qracer_core::adapter::monotonic_ms()),
            })
        }
        async fn close(&self) -> Result<()> {
            self.closed.store(true, Ordering::SeqCst);
            Ok(())
        }
    }

    #[tokio::test]
    async fn capture_gaps_recover_without_reusing_stale_pixels_and_revocation_keeps_partial() {
        if std::env::var("QRACER_RECORDING_TESTS").as_deref() != Ok("1") {
            eprintln!("SKIPPED recording fault encode: set QRACER_RECORDING_TESTS=1");
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let source = Arc::new(FaultSource {
            count: AtomicU64::new(0),
            closed: AtomicBool::new(false),
        });
        let params: RecordParams = serde_json::from_value(
            json!({"session":SessionId::generate(), "action":"start", "max_seconds":2}),
        )
        .unwrap();
        let first = source.frame().await.unwrap();
        let recording = start(
            source.clone(),
            first,
            temp.path().join("recordings"),
            &params,
            "test".into(),
            Permit::take().unwrap(),
        )
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(1100)).await;
        let summary = recording.finish().await;
        assert_eq!(summary["state"], "partial");
        assert_eq!(summary["reason"], "source_lost", "{summary:#}");
        assert_eq!(summary["video"], "review.partial.mp4");
        assert!(source.closed.load(Ordering::SeqCst));
        let events =
            std::fs::read_to_string(temp.path().join("recordings/timeline.jsonl")).unwrap();
        for status in [
            "no_new_frame",
            "black_frame",
            "permission_denied",
            "unchanged_pixels",
        ] {
            assert!(events.contains(status), "{events}");
        }
        let frames: Vec<Value> = events
            .lines()
            .map(|s| serde_json::from_str(s).unwrap())
            .collect();
        assert!(
            frames
                .iter()
                .any(|e| e["occlusion"]["possible"] == true && e["synthetic_gap"] == false)
        );
    }
    struct StallingSource {
        count: AtomicU64,
        frames: u64,
    }
    #[async_trait]
    impl RecordingSource for StallingSource {
        async fn frame(&self) -> Result<RecordingFrame> {
            let seq = self.count.fetch_add(1, Ordering::SeqCst);
            if seq >= self.frames {
                return Err(Error::new(ErrorCode::Timeout, "recording sampler is busy"));
            }
            let now = qracer_core::adapter::monotonic_ms();
            Ok(RecordingFrame {
                png: qracer_core::fake_adapter::grey_png(16, 16),
                sequence: seq,
                age_ms: 0,
                status: "frame".into(),
                geometry: None,
                scale: None,
                occlusion: None,
                drawn_frame: None,
                received_mono_ms: Some(now),
                captured_mono_ms: Some(now),
            })
        }
        async fn close(&self) -> Result<()> {
            Ok(())
        }
    }

    async fn decoded_brightness(video: &Path) -> Vec<u8> {
        let output = Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-i"])
            .arg(video)
            .args(["-f", "rawvideo", "-pix_fmt", "gray", "-"])
            .output()
            .await
            .unwrap();
        assert!(output.status.success());
        output
            .stdout
            .chunks(16 * 16)
            .map(|frame| (frame.iter().map(|&v| u32::from(v)).sum::<u32>() / 256) as u8)
            .collect()
    }

    #[tokio::test]
    async fn collection_gaps_hold_the_last_frame_and_protection_stays_black() {
        if std::env::var("QRACER_RECORDING_TESTS").as_deref() != Ok("1") {
            eprintln!("SKIPPED held gap encode: set QRACER_RECORDING_TESTS=1");
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let source = Arc::new(StallingSource {
            count: AtomicU64::new(0),
            frames: 3,
        });
        let params: RecordParams = serde_json::from_value(
            json!({"session":SessionId::generate(), "action":"start", "max_seconds":2}),
        )
        .unwrap();
        let first = source.frame().await.unwrap();
        let recording = start(
            source,
            first,
            temp.path().join("recordings"),
            &params,
            "test".into(),
            Permit::take().unwrap(),
        )
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert!(recording.set_protected(true));
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(recording.set_protected(false));
        tokio::time::sleep(Duration::from_millis(400)).await;
        let summary = recording.finish().await;
        let raw = std::fs::read_to_string(temp.path().join("recordings/timeline.jsonl")).unwrap();
        let frames: Vec<Value> = raw
            .lines()
            .map(|s| serde_json::from_str::<Value>(s).unwrap())
            .filter(|v| v["kind"] == "frame")
            .collect();
        let fills: Vec<&str> = frames.iter().map(|f| f["fill"].as_str().unwrap()).collect();
        let first_protected = frames
            .iter()
            .position(|f| f["status"] == "protected")
            .unwrap();
        let last_protected = frames
            .iter()
            .rposition(|f| f["status"] == "protected")
            .unwrap();
        assert!(fills[..first_protected].contains(&"source"), "{fills:?}");
        assert!(fills[..first_protected].contains(&"held"), "{fills:?}");
        assert!(
            frames[..first_protected]
                .iter()
                .filter(|f| f["fill"] == "held")
                .all(|f| f["synthetic_gap"] == true)
        );
        assert!(
            fills[first_protected..=last_protected]
                .iter()
                .all(|f| *f == "black")
        );
        assert!(
            fills[last_protected + 1..].iter().all(|f| *f == "black"),
            "{fills:?}"
        );
        let held = fills.iter().filter(|f| **f == "held").count() as u64;
        assert_eq!(summary["held_gap_frames"], held, "{summary:#}");
        let brightness = decoded_brightness(
            &temp
                .path()
                .join("recordings")
                .join(summary["video"].as_str().unwrap()),
        )
        .await;
        assert_eq!(brightness.len(), fills.len());
        for (fill, value) in fills.iter().zip(&brightness) {
            match *fill {
                "black" => assert!(*value < 20, "{fills:?} {brightness:?}"),
                _ => assert!(*value > 100, "{fills:?} {brightness:?}"),
            }
        }
    }

    #[async_trait]
    impl RecordingSource for Source {
        async fn frame(&self) -> Result<RecordingFrame> {
            let seq = self.count.fetch_add(1, Ordering::SeqCst);
            if seq == 2 {
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            Ok(RecordingFrame {
                png: BLACK.to_vec(),
                sequence: seq,
                age_ms: 0,
                status: "frame".into(),
                geometry: None,
                scale: None,
                occlusion: None,
                drawn_frame: None,
                received_mono_ms: Some(qracer_core::adapter::monotonic_ms()),
                captured_mono_ms: Some(qracer_core::adapter::monotonic_ms()),
            })
        }
        async fn close(&self) -> Result<()> {
            self.closed.store(true, Ordering::SeqCst);
            Ok(())
        }
    }

    #[tokio::test]
    async fn timed_recording_preserves_wait_gaps_protection_and_seekable_video() {
        if std::env::var("QRACER_RECORDING_TESTS").as_deref() != Ok("1") {
            eprintln!(
                "SKIPPED recording encode: set QRACER_RECORDING_TESTS=1 (needs ffmpeg and ffprobe)"
            );
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let source = Arc::new(Source {
            closed: AtomicBool::new(false),
            count: AtomicU64::new(0),
        });
        let params: RecordParams = serde_json::from_value(
            json!({"session":SessionId::generate(), "action":"start", "max_seconds":1}),
        )
        .unwrap();
        let first = source.frame().await.unwrap();
        let recording = start(
            source.clone(),
            first,
            temp.path().join("recordings"),
            &params,
            "test".into(),
            Permit::take().unwrap(),
        )
        .await
        .unwrap();
        assert!(Permit::take().is_err());
        tokio::time::sleep(Duration::from_millis(150)).await;
        recording.paused.store(true, Ordering::SeqCst);
        recording.privacy_epoch.fetch_add(1, Ordering::SeqCst);
        recording.event(json!({"kind":"sensitive-start"}));
        tokio::time::sleep(Duration::from_millis(200)).await;
        recording.paused.store(false, Ordering::SeqCst);
        recording.privacy_epoch.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(800)).await;
        let summary = recording.finish().await;
        assert_eq!(summary["state"], "complete", "{summary:#}");
        assert_eq!(summary["reason"], "duration_limit");
        assert_eq!(summary["duration_ms"], 1000);
        assert!(summary["playback_validation"]["first_middle_last_decode"] == true);
        assert!(source.closed.load(Ordering::SeqCst));
        let timeline =
            std::fs::read_to_string(temp.path().join("recordings/timeline.jsonl")).unwrap();
        assert!(timeline.contains("protected"));
        assert!(timeline.contains("frame_timeout"));
        assert!(ACTIVE.load(Ordering::SeqCst) == 0);
    }

    #[test]
    fn playback_samples_never_pass_the_last_frame() {
        for (duration, last_frame) in [
            (155.6, 155.4),
            (0.6, 0.5),
            (4.0, 3.666_667),
            (4.0, 3.888_889),
            (4.0, 3.966_667),
            (1.0, 0.0),
            (0.285_714, 0.142_857),
        ] {
            let samples = playback_sample_seconds(duration, last_frame)
                .map(|position| format!("{position:.3}").parse::<f64>().unwrap());
            assert_eq!(samples[0], 0.0);
            assert!(samples[1] <= last_frame, "{samples:?} {last_frame}");
            assert!(samples[2] <= last_frame, "{samples:?} {last_frame}");
            assert!(samples[2] > last_frame - 0.002, "{samples:?} {last_frame}");
        }
    }

    #[test]
    fn playback_validation_summary_keeps_the_failure_and_the_success_shape() {
        let passed = json!({"duration_ms":1000.0, "first_middle_last_decode":true});
        assert_eq!(playback_validation_summary(Ok(passed.clone())), passed);
        let failed = playback_validation_summary(Err(Error::new(
            ErrorCode::Timeout,
            "video seek timed out",
        )
        .with_details(json!({"position_seconds":3.7}))));
        assert_eq!(
            failed,
            json!({"error":{"code":"timeout", "message":"video seek timed out", "details":{"position_seconds":3.7}}})
        );
    }

    async fn encode_fragmented(path: &Path, fps: u32, frames: u32) {
        let output = Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-nostdin",
                "-f",
                "lavfi",
                "-i",
            ])
            .arg(format!("testsrc=size=64x64:rate={fps}"))
            .args(["-frames:v", &frames.to_string(), "-g", &fps.to_string()])
            .args([
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-tune",
                "zerolatency",
            ])
            .args(["-pix_fmt", "yuv420p", "-frag_duration", "1000000"])
            .args(["-movflags", "frag_keyframe+empty_moov+default_base_moof"])
            .arg(path)
            .output()
            .await
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }

    #[tokio::test]
    async fn playback_validation_accepts_every_frame_rate_and_short_videos() {
        if std::env::var("QRACER_RECORDING_TESTS").as_deref() != Ok("1") {
            eprintln!("SKIPPED playback validation: set QRACER_RECORDING_TESTS=1");
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let mut rejected = Vec::new();
        for fps in [1, 3, 5, 7, 8, 9, 10, 11, 15, 30] {
            for frames in [1, 2, 3, 4 * fps] {
                let partial = temp.path().join(format!("{fps}-{frames}.partial.mp4"));
                let remuxed = temp.path().join(format!("{fps}-{frames}.mp4"));
                encode_fragmented(&partial, fps, frames).await;
                remux_recording_video(&partial, &remuxed).await.unwrap();
                let duration_ms = u64::from(frames) * 1000 / u64::from(fps);
                for video in [partial, remuxed] {
                    if let Err(error) = inspect_recording_video(&video, Some(duration_ms)).await {
                        rejected.push(format!("{}: {error:?}", video.display()));
                    }
                }
            }
        }
        assert!(rejected.is_empty(), "{rejected:#?}");
    }

    async fn encode_variable_interval(dir: &Path, segments: [(u32, u32); 2]) -> PathBuf {
        let name = segments
            .map(|(fps, frames)| format!("{fps}x{frames}"))
            .join("-");
        let list = dir.join(format!("{name}.txt"));
        let mut entries = String::new();
        for (fps, frames) in segments {
            let segment = dir.join(format!("{name}.{fps}.mp4"));
            encode_fragmented(&segment, fps, frames).await;
            entries += &format!("file '{}'\n", segment.display());
        }
        std::fs::write(&list, entries).unwrap();
        let video = dir.join(format!("{name}.mp4"));
        let output = Command::new("ffmpeg")
            .args([
                "-v", "error", "-nostdin", "-f", "concat", "-safe", "0", "-i",
            ])
            .arg(&list)
            .args(["-c", "copy"])
            .arg(&video)
            .output()
            .await
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        video
    }

    #[tokio::test]
    async fn playback_validation_accepts_variable_intervals_and_a_late_start() {
        if std::env::var("QRACER_RECORDING_TESTS").as_deref() != Ok("1") {
            eprintln!("SKIPPED variable interval validation: set QRACER_RECORDING_TESTS=1");
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let mut rejected = Vec::new();
        for segments in [[(30, 15), (10, 1)], [(10, 1), (30, 15)], [(30, 15), (1, 1)]] {
            let video = encode_variable_interval(temp.path(), segments).await;
            let late = video.with_extension("late.mp4");
            let output = Command::new("ffmpeg")
                .args(["-v", "error", "-nostdin", "-i"])
                .arg(&video)
                .args(["-c", "copy", "-output_ts_offset", "5"])
                .arg(&late)
                .output()
                .await
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            for video in [video, late] {
                if let Err(error) = inspect_recording_video(&video, None).await {
                    rejected.push(format!("{}: {error:?}", video.display()));
                }
            }
        }
        assert!(rejected.is_empty(), "{rejected:#?}");
    }

    async fn record_with(
        temp: &Path,
        fps: u32,
        max_seconds: u64,
        interfere: impl AsyncFnOnce(&Path),
    ) -> Value {
        let source = Arc::new(StallingSource {
            count: AtomicU64::new(0),
            frames: u64::MAX,
        });
        let params: RecordParams = serde_json::from_value(json!({
            "session":SessionId::generate(), "action":"start", "fps":fps, "max_seconds":max_seconds
        }))
        .unwrap();
        let first = source.frame().await.unwrap();
        let dir = temp.join(format!("recordings-{fps}"));
        let recording = start(
            source,
            first,
            dir.clone(),
            &params,
            "test".into(),
            Permit::take().unwrap(),
        )
        .await
        .unwrap();
        interfere(&dir).await;
        tokio::time::sleep(Duration::from_millis(max_seconds * 1000 + 300)).await;
        let summary = recording.finish().await;
        let written: Value =
            serde_json::from_slice(&std::fs::read(dir.join("summary.json")).unwrap()).unwrap();
        assert_eq!(
            written["playback_validation"],
            summary["playback_validation"]
        );
        summary
    }

    #[tokio::test]
    async fn recordings_below_and_above_ten_fps_complete_as_review_video() {
        if std::env::var("QRACER_RECORDING_TESTS").as_deref() != Ok("1") {
            eprintln!("SKIPPED low frame rate recording: set QRACER_RECORDING_TESTS=1");
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        for fps in [1, 3, 5, 8, 9, 10, 15] {
            let summary = record_with(temp.path(), fps, 1, async |_| {}).await;
            assert_eq!(summary["state"], "complete", "{summary:#}");
            assert_eq!(summary["video"], "review.mp4", "{summary:#}");
            assert_eq!(
                summary["playback_validation"]["first_middle_last_decode"], true,
                "{summary:#}"
            );
        }
    }

    #[tokio::test]
    async fn undecodable_recording_keeps_the_decode_failure_in_the_summary() {
        if std::env::var("QRACER_RECORDING_TESTS").as_deref() != Ok("1") {
            eprintln!("SKIPPED undecodable recording: set QRACER_RECORDING_TESTS=1");
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let summary = record_with(temp.path(), 10, 3, async |dir| {
            let partial = dir.join("review.partial.mp4");
            for _ in 0..60 {
                tokio::time::sleep(Duration::from_millis(50)).await;
                let written = std::fs::read(&partial).unwrap();
                if let Some(at) = written.windows(4).position(|kind| kind == b"mdat") {
                    use std::io::{Seek, SeekFrom, Write};
                    let mut file = OpenOptions::new().write(true).open(&partial).unwrap();
                    file.seek(SeekFrom::Start(at as u64 + 4)).unwrap();
                    file.write_all(&[0xff; 64]).unwrap();
                    return;
                }
            }
            panic!("the encoder wrote no fragment");
        })
        .await;
        assert_eq!(summary["state"], "partial", "{summary:#}");
        assert_eq!(summary["reason"], "playback_validation_failed");
        let error = &summary["playback_validation"]["error"];
        assert_eq!(error["code"], "adapter_failed", "{summary:#}");
        assert_eq!(error["message"], "video frame decode failed", "{summary:#}");
        assert_eq!(error["details"]["position_seconds"], 0.0, "{summary:#}");
        assert!(
            error["details"]["diagnostics"]["stderr"]
                .as_str()
                .is_some_and(|text| !text.is_empty()),
            "{summary:#}"
        );
    }

    #[tokio::test]
    async fn failed_finalization_keeps_its_error_in_the_summary() {
        if std::env::var("QRACER_RECORDING_TESTS").as_deref() != Ok("1") {
            eprintln!("SKIPPED failed finalization: set QRACER_RECORDING_TESTS=1");
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let summary = record_with(temp.path(), 10, 1, async |dir| {
            std::fs::write(dir.join("review.mp4"), b"occupied").unwrap();
        })
        .await;
        assert_eq!(summary["state"], "partial", "{summary:#}");
        assert_eq!(summary["reason"], "video_finalization_failed");
        assert_eq!(
            summary["diagnostics"]["video_finalization_error"]["code"], "adapter_failed",
            "{summary:#}"
        );
    }
}
