//! The external adapter against the fixture executable in
//! tests/fixtures/fake-external-adapter.rs (built as an example).

use std::path::PathBuf;
use std::time::{Duration, Instant};

use qracer_adapter_external::ExternalAdapter;
use qracer_core::ErrorCode;
use qracer_core::adapter::{
    ActRequest, ActTarget, ActionOp, Adapter, Bounds, CleanupRequest, FocusPolicy, PrepareRequest,
    SessionContext, ShotPointTarget, ShotRequest, SnapshotRequest, WindowRequest,
};
use qracer_core::session::SessionId;
use serde_json::{Value, json};

fn fixture() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let dir = exe.parent().unwrap().parent().unwrap();
    let path = dir.join("examples").join(format!(
        "fake-external-adapter{}",
        std::env::consts::EXE_SUFFIX
    ));
    assert!(
        path.is_file(),
        "fixture not built at {}; examples are built by a plain `cargo test -p <crate>` or by `cargo build --examples`",
        path.display()
    );
    path
}

fn config(args: &[&str], extra: Value) -> Value {
    let mut config = json!({
        "program": fixture(),
        "args": args,
        "timeout_ms": 5000,
    });
    for (key, value) in extra.as_object().unwrap() {
        config[key] = value.clone();
    }
    config
}

fn session() -> SessionContext {
    SessionContext {
        id: SessionId::parse("T1").unwrap(),
        feature_id: None,
        scene_id: None,
    }
}

fn snapshot_request(state: Value) -> SnapshotRequest {
    SnapshotRequest {
        session: session(),
        state,
        generation: 1,
        max_nodes: None,
        depth: None,
        scope: None,
    }
}

#[cfg(unix)]
fn alive(pid: i32) -> bool {
    // SAFETY: signal 0 only checks for existence.
    unsafe { libc::kill(pid, 0) == 0 }
}

#[cfg(unix)]
fn wait_gone(pid: i32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if !alive(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    !alive(pid)
}

/// Adapter timeout for tests that expect a timeout. `describe` must still
/// finish within it, and the first launch of a freshly linked binary on
/// macOS can take a few hundred milliseconds.
const TIMEOUT_MS: u64 = 2000;

/// The call waited for the timeout and returned within the 2 s SIGTERM grace
/// period plus 1 s.
fn assert_timed_out_promptly(elapsed: Duration) {
    let timeout = Duration::from_millis(TIMEOUT_MS);
    assert!(
        elapsed >= timeout,
        "returned before the timeout: {elapsed:?}"
    );
    assert!(
        elapsed < timeout + Duration::from_secs(3),
        "took too long: {elapsed:?}"
    );
}

#[cfg(unix)]
fn read_pid(path: &std::path::Path) -> i32 {
    std::fs::read_to_string(path)
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

#[tokio::test]
async fn runs_each_operation_with_state_round_trip() {
    let adapter = ExternalAdapter::start(
        "ext",
        config(&[], json!({"env": {"QRACER_FIXTURE_TAG": "tagged"}})),
    )
    .await
    .unwrap();
    let info = adapter.describe();
    assert_eq!(info.name, "fake-external");
    assert!(info.capabilities.actions.contains_key(&ActionOp::Press));

    let prepared = adapter
        .prepare(PrepareRequest {
            session: session(),
            target: json!("demo"),
        })
        .await
        .unwrap();
    // Only the configured environment reaches the program.
    assert_eq!(prepared.target.identity, "tagged");
    assert_eq!(prepared.state["home_set"], false);
    // An external program cannot have the daemon end processes after a crash.
    assert!(prepared.owned.is_empty(), "{:?}", prepared.owned);

    let snapshot = adapter
        .snapshot(snapshot_request(prepared.state.clone()))
        .await
        .unwrap();
    assert_eq!(snapshot.root.children[0].name.as_deref(), Some("OK"));

    let acted = adapter
        .act(ActRequest {
            session: session(),
            state: prepared.state.clone(),
            generation: 1,
            target: ActTarget::Element { element: 2 },
            op: ActionOp::Press,
            value: None,
            focus_policy: FocusPolicy::Strict,
            to: None,
            scroll: None,
            input: qracer_core::adapter::InputMode::Semantic,
            fallback: true,
            observe_effect: true,
        })
        .await
        .unwrap();
    assert_eq!(acted.state.as_ref().unwrap()["presses"], 1);
    let diagnostics = adapter.take_diagnostics().unwrap();
    assert_eq!(diagnostics["op"], "act");
    assert_eq!(diagnostics["exit_code"], 0);
    assert_eq!(diagnostics["stderr"], "fake-external-adapter: act\n");
    assert!(adapter.take_diagnostics().is_none());

    let stale = adapter
        .act(ActRequest {
            session: session(),
            state: prepared.state.clone(),
            generation: 1,
            target: ActTarget::Element { element: 9 },
            op: ActionOp::Press,
            value: None,
            focus_policy: FocusPolicy::Strict,
            to: None,
            scroll: None,
            input: qracer_core::adapter::InputMode::Semantic,
            fallback: true,
            observe_effect: true,
        })
        .await
        .unwrap_err();
    assert_eq!(stale.code, ErrorCode::StaleRef);

    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("shot.png");
    let shot = adapter
        .screenshot(ShotRequest {
            allow_system_capture: false,
            session: session(),
            state: prepared.state.clone(),
            element: None,
            dest: dest.clone(),
        })
        .await
        .unwrap();
    assert_eq!(shot.path, dest);
    assert!(std::fs::read(&dest).unwrap().starts_with(b"\x89PNG"));

    let cleaned = adapter
        .cleanup(CleanupRequest {
            session: session(),
            state: prepared.state,
        })
        .await
        .unwrap();
    assert_eq!(cleaned.released, vec!["fake external target"]);
}

#[tokio::test]
async fn rejects_other_protocol_version() {
    let error =
        match ExternalAdapter::start("ext", config(&["--mode", "bad-protocol"], json!({}))).await {
            Ok(_) => panic!("protocol 99 must be rejected"),
            Err(error) => error,
        };
    assert_eq!(error.code, ErrorCode::AdapterFailed);
    assert_eq!(error.details["expected"], json!([1, 2]));
    assert_eq!(error.details["actual"], 99);
}

#[cfg(unix)]
#[tokio::test]
async fn timeout_kills_the_process_and_its_grandchild() {
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("grandchild.pid");
    let adapter = ExternalAdapter::start(
        "ext",
        config(
            &[
                "--mode",
                "grandchild",
                "--pid-file",
                pid_file.to_str().unwrap(),
            ],
            json!({"timeout_ms": TIMEOUT_MS}),
        ),
    )
    .await
    .unwrap();
    let started = Instant::now();
    let error = adapter
        .snapshot(snapshot_request(json!({})))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Timeout);
    assert_timed_out_promptly(started.elapsed());
    let grandchild = read_pid(&pid_file);
    assert!(
        wait_gone(grandchild, Duration::from_secs(3)),
        "grandchild {grandchild} survived the timeout"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn leftover_grandchild_is_killed_after_a_normal_exit() {
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("orphan.pid");
    let adapter = ExternalAdapter::start(
        "ext",
        config(
            &["--mode", "orphan", "--pid-file", pid_file.to_str().unwrap()],
            json!({}),
        ),
    )
    .await
    .unwrap();
    adapter.snapshot(snapshot_request(json!({}))).await.unwrap();
    let orphan = read_pid(&pid_file);
    assert!(
        wait_gone(orphan, Duration::from_secs(3)),
        "orphan {orphan} survived the call"
    );
}

#[tokio::test]
async fn hanging_process_times_out() {
    let adapter = ExternalAdapter::start(
        "ext",
        config(&["--mode", "hang"], json!({"timeout_ms": TIMEOUT_MS})),
    )
    .await
    .unwrap();
    let started = Instant::now();
    let error = adapter
        .snapshot(snapshot_request(json!({})))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Timeout);
    assert_timed_out_promptly(started.elapsed());
    assert_eq!(
        error.details["diagnostics"]["stderr"],
        "fake-external-adapter: snapshot\n"
    );
}

#[tokio::test]
async fn stdout_over_the_limit_fails_with_output_limit() {
    let adapter = ExternalAdapter::start(
        "ext",
        config(&["--mode", "flood"], json!({"max_stdout_bytes": 4096})),
    )
    .await
    .unwrap();
    let started = Instant::now();
    let error = adapter
        .snapshot(snapshot_request(json!({})))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::OutputLimit);
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "{:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn stderr_is_truncated_to_its_limit() {
    let adapter = ExternalAdapter::start(
        "ext",
        config(
            &["--mode", "stderr-flood"],
            json!({"max_stderr_bytes": 1000}),
        ),
    )
    .await
    .unwrap();
    adapter.take_diagnostics();
    adapter.snapshot(snapshot_request(json!({}))).await.unwrap();
    let diagnostics = adapter.take_diagnostics().unwrap();
    assert_eq!(diagnostics["stderr"].as_str().unwrap().len(), 1000);
    assert_eq!(diagnostics["stderr_truncated"], true);
}

#[tokio::test]
async fn bad_output_and_adapter_errors_are_reported() {
    let garbage = ExternalAdapter::start("ext", config(&["--mode", "garbage"], json!({})))
        .await
        .unwrap();
    let error = garbage
        .snapshot(snapshot_request(json!({})))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::AdapterFailed);

    let failing = ExternalAdapter::start("ext", config(&["--mode", "fail"], json!({})))
        .await
        .unwrap();
    let error = failing
        .snapshot(snapshot_request(json!({})))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::PermissionDenied);
    assert_eq!(error.details["diagnostics"]["exit_code"], 3);
}

#[tokio::test]
async fn screenshot_written_elsewhere_is_reported_by_path() {
    let dir = tempfile::tempdir().unwrap();
    let elsewhere = dir.path().join("elsewhere.png");
    let adapter = ExternalAdapter::start(
        "ext",
        config(&["--shot-file", elsewhere.to_str().unwrap()], json!({})),
    )
    .await
    .unwrap();
    let shot = adapter
        .screenshot(ShotRequest {
            allow_system_capture: false,
            session: session(),
            state: json!({}),
            element: None,
            dest: dir.path().join("dest.png"),
        })
        .await
        .unwrap();
    assert_eq!(shot.path, elsewhere);
}

#[tokio::test]
async fn a_v2_program_gets_points_and_reports_its_window_while_v1_gets_neither() {
    let v1 = ExternalAdapter::start("ext", config(&[], json!({})))
        .await
        .unwrap();
    assert_eq!(v1.describe().protocol, 1);
    let window = WindowRequest {
        session: session(),
        state: json!({}),
    };
    assert_eq!(v1.window(window.clone()).await.unwrap(), None);

    let v2 = ExternalAdapter::start("ext", config(&["--mode", "v2"], json!({})))
        .await
        .unwrap();
    let info = v2.describe();
    assert_eq!(info.protocol, 2);
    assert!(info.capabilities.actions[&ActionOp::Click].point);
    let frame = v2.window(window).await.unwrap().unwrap();
    assert_eq!(frame.w, 300.0);
    let acted = v2
        .act(ActRequest {
            session: session(),
            state: json!({}),
            generation: 1,
            target: ActTarget::Point {
                point: ShotPointTarget {
                    x: 12.5,
                    y: 7.0,
                    window_id: None,
                    window: Bounds {
                        x: 10.0,
                        y: 20.0,
                        w: 300.0,
                        h: 200.0,
                    },
                },
            },
            op: ActionOp::Click,
            value: None,
            focus_policy: FocusPolicy::Strict,
            to: None,
            scroll: None,
            input: qracer_core::adapter::InputMode::Semantic,
            fallback: true,
            observe_effect: true,
        })
        .await
        .unwrap();
    assert_eq!(acted.detail["point"]["x"], 12.5);
    assert_eq!(acted.detail["point"]["window"]["h"], 200.0);
}
