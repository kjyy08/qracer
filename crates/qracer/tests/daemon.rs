//! End-to-end tests of the CLI ↔ daemon path with the in-process fake adapter.

mod common;

use std::path::{Path, PathBuf};
use std::time::Duration;

use common::{TestHome, assert_manifest_matches, pid_alive, steps, wait_until};
use serde_json::json;

#[cfg(unix)]
#[test]
fn recovery_validates_output_even_when_the_muxer_claims_success() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let program = temp.path().join("ffmpeg");
    std::fs::write(&program, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!(
        "{}:{}",
        temp.path().display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let home = TestHome::new().with_env("PATH", &path);
    let bundle = home.path().join("bundle");
    std::fs::create_dir_all(bundle.join("recordings")).unwrap();
    let source = bundle.join("recordings/review.partial.mp4");
    std::fs::write(&source, b"incomplete source").unwrap();
    std::fs::write(
        bundle.join("recordings/timeline.jsonl"),
        "{\"kind\":\"start\"}\n",
    )
    .unwrap();
    let hash = qracer_core::evidence::manifest::sha256_file(&source).unwrap();
    let out = home.path().join("recover");
    home.fails(
        &[
            "record",
            "recover",
            "--bundle",
            bundle.to_str().unwrap(),
            "--out",
            out.to_str().unwrap(),
        ],
        1,
        "adapter_failed",
    );
    assert!(!out.exists());
    assert_eq!(
        hash,
        qracer_core::evidence::manifest::sha256_file(&source).unwrap()
    );
}

fn ffmpeg(args: &[&str]) {
    let output = std::process::Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-nostdin"])
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "{args:?} {output:?}");
}

fn encode_recording(video: &Path, fps: &str, frames: &str, output_options: &[&str]) {
    let source = format!("testsrc=size=64x64:rate={fps}");
    let mut args = vec![
        "-f",
        "lavfi",
        "-i",
        &source,
        "-frames:v",
        frames,
        "-g",
        fps,
        "-c:v",
        "libx264",
        "-preset",
        "ultrafast",
        "-tune",
        "zerolatency",
        "-pix_fmt",
        "yuv420p",
        "-frag_duration",
        "1000000",
        "-movflags",
        "frag_keyframe+empty_moov+default_base_moof",
    ];
    args.extend(output_options);
    args.push(video.to_str().unwrap());
    ffmpeg(&args);
}

fn assert_recovers(home: &TestHome, name: &str, encode: impl FnOnce(&Path)) {
    let bundle = home.path().join(name);
    std::fs::create_dir_all(bundle.join("recordings")).unwrap();
    encode(&bundle.join("recordings/review.partial.mp4"));
    std::fs::write(
        bundle.join("recordings/timeline.jsonl"),
        "{\"kind\":\"start\"}\n",
    )
    .unwrap();
    let out = home.path().join(format!("recovered-{name}"));
    let data = home.ok(&[
        "record",
        "recover",
        "--bundle",
        bundle.to_str().unwrap(),
        "--out",
        out.to_str().unwrap(),
    ]);
    assert_eq!(
        data["recovery"]["playback_validation"]["first_middle_last_decode"], true,
        "{data:#}"
    );
}

#[test]
fn recovery_accepts_an_interrupted_recording_below_ten_fps() {
    if std::env::var("QRACER_RECORDING_TESTS").as_deref() != Ok("1") {
        eprintln!("SKIPPED low frame rate recovery: set QRACER_RECORDING_TESTS=1");
        return;
    }
    let home = TestHome::new();
    for (fps, frames) in [("3", "7"), ("5", "9"), ("8", "1"), ("10", "15")] {
        assert_recovers(&home, &format!("fps-{fps}"), |video| {
            encode_recording(video, fps, frames, &[])
        });
    }
}

#[test]
fn recovery_accepts_a_last_frame_longer_than_the_average_interval() {
    if std::env::var("QRACER_RECORDING_TESTS").as_deref() != Ok("1") {
        eprintln!("SKIPPED variable interval recovery: set QRACER_RECORDING_TESTS=1");
        return;
    }
    let home = TestHome::new();
    let segments = home.path().join("segments");
    std::fs::create_dir_all(&segments).unwrap();
    let timescale = ["-video_track_timescale", "90000"];
    encode_recording(&segments.join("30.mp4"), "30", "15", &timescale);
    encode_recording(&segments.join("10.mp4"), "10", "1", &timescale);
    let list = segments.join("list.txt");
    std::fs::write(&list, "file 30.mp4\nfile 10.mp4\n").unwrap();
    assert_recovers(&home, "variable", |video| {
        ffmpeg(&[
            "-f",
            "concat",
            "-i",
            list.to_str().unwrap(),
            "-c",
            "copy",
            video.to_str().unwrap(),
        ]);
    });
}

#[test]
fn observation_window_is_explicit_in_json_and_text_cli_results() {
    let home = TestHome::new();
    let session = home.prepare_fake("demo");
    let data = home.ok(&[
        "wait",
        "--session",
        &session,
        "--expect",
        "role=button",
        "--within",
        "1000",
    ]);
    assert_eq!(data["settle"]["limit_scope"], "reobservation_window");
    assert_eq!(data["settle"]["overrun_ms"], 0);
    assert!(data["settle"]["observation_ms"].is_u64());
    let output = home
        .std_command()
        .args([
            "wait",
            "--session",
            &session,
            "--expect",
            "role=button",
            "--within",
            "1000",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(
        text.contains("observation limit: reobservation_window (not a command deadline)"),
        "{text}"
    );
    assert!(text.contains("overrun 0 ms"), "{text}");
    let snapshot = home.ok(&["snapshot", "--session", &session]);
    let element = snapshot["root"]["children"][0]["ref"].as_str().unwrap();
    let effect = home.ok(&[
        "act",
        "--session",
        &session,
        "--ref",
        element,
        "--op",
        "press",
        "--require-effect",
        "--within",
        "1000",
    ]);
    assert_eq!(
        effect["verification"]["settle"]["limit_scope"],
        "reobservation_window"
    );
    assert_eq!(effect["verification"]["effect"], "changed");
    home.ok(&["cleanup", "--session", &session]);
}

#[test]
fn explicit_act_refusals_remain_predispatch_and_do_not_become_response_loss() {
    let home = TestHome::new();
    let session = home.prepare_fake("demo");
    let status = home.ok(&["daemon", "status"]);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let daemon_home = qracer_daemon::Home::new(home.home());
        let mut client = qracer_daemon::Client::connect_existing(&daemon_home, status["version"].as_str().unwrap()).await.unwrap().unwrap();
        for params in [
            json!({"session": "01ARZ3NDEKTSV4RRFFQ69G5FAV", "request_id": "correctable", "op": "press", "ref": "@1:e2"}),
            json!({"session": session, "request_id": "bad id", "op": "press", "ref": "@1:e2"}),
            json!({"session": session, "request_id": "correctable", "op": 42}),
        ] {
            let error = client.call("act", params).await.unwrap_err();
            assert_eq!(error.details["action_dispatched"], false, "{error:?}");
            assert_ne!(error.details["phase"], "request_response_unknown");
            assert_eq!(error.details["retry"], "correct_request_before_dispatch");
        }
    });
    home.ok(&["snapshot", "--session", &session]);
    home.ok(&[
        "act",
        "--session",
        &session,
        "--request-id",
        "correctable",
        "--ref",
        "@1:e2",
        "--op",
        "press",
    ]);
    home.ok(&["cleanup", "--session", &session]);
    let closed = home.fails(
        &[
            "act",
            "--session",
            &session,
            "--request-id",
            "after-cleanup",
            "--ref",
            "@1:e2",
            "--op",
            "press",
        ],
        1,
        "session_not_found",
    );
    assert_eq!(closed["details"]["action_dispatched"], false);
    assert_ne!(closed["details"]["phase"], "request_response_unknown");
}

#[test]
fn prepare_failed_checks_keep_json_session_and_generation_until_cleanup() {
    let home = TestHome::new();
    for checks in [
        vec!["--check-observation", "--check-expect", "name=not-present"],
        vec!["--check-file", "/nonexistent-qracer-synthetic-test-file"],
    ] {
        let mut args = vec!["prepare", "--adapter", "fake", "--target", "demo"];
        args.extend_from_slice(&checks);
        let (code, result) = home.json(&args);
        assert_eq!(code, 1, "{result:#}");
        assert_eq!(result["ok"], true);
        assert_eq!(result["data"]["preflight"]["status"], "failed");
        let session = result["data"]["session"].as_str().unwrap();
        let snapshot = home.ok(&["snapshot", "--session", session]);
        assert_eq!(
            snapshot["generation"],
            if checks.contains(&"--check-observation") {
                2
            } else {
                1
            }
        );
        home.ok(&["cleanup", "--session", session]);
        assert_manifest_matches(&PathBuf::from(
            result["data"]["evidence_dir"].as_str().unwrap(),
        ));
    }
}

#[cfg(unix)]
#[test]
fn prepare_unreadable_file_is_unverified_and_keeps_a_cleanup_session() {
    use std::os::unix::fs::PermissionsExt;
    let home = TestHome::new();
    let file = home.path().join("unreadable-synthetic-data");
    std::fs::write(&file, "synthetic data").unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).unwrap();
    let (code, reply) = home.json(&[
        "prepare",
        "--adapter",
        "fake",
        "--target",
        "demo",
        "--check-file",
        file.to_str().unwrap(),
    ]);
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(code, 1, "{reply:#}");
    assert_eq!(reply["ok"], true);
    assert_eq!(reply["data"]["preflight"]["status"], "unverified");
    assert_eq!(reply["data"]["preflight"]["files"][0]["exists"], true);
    assert_eq!(reply["data"]["preflight"]["files"][0]["readable"], false);
    let session = reply["data"]["session"].as_str().unwrap();
    let observed = home.ok(&["snapshot", "--session", session]);
    assert_eq!(observed["generation"], 1);
    home.ok(&["cleanup", "--session", session]);
    assert_manifest_matches(&PathBuf::from(
        reply["data"]["evidence_dir"].as_str().unwrap(),
    ));
}

#[test]
fn prepare_checks_only_explicit_local_resources_and_leaves_business_state_unverified() {
    let home = TestHome::new();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let file = home.path().join("synthetic-data.txt");
    std::fs::write(&file, "synthetic data").unwrap();
    let prepared = home.ok(&[
        "prepare",
        "--adapter",
        "fake",
        "--target",
        "demo",
        "--check-connect",
        &address,
        "--check-file",
        file.to_str().unwrap(),
        "--check-observation",
        "--check-expect",
        "role=button",
        "--check-target",
        "demo",
    ]);
    let preflight = &prepared["preflight"];
    assert_eq!(preflight["status"], "passed");
    assert_eq!(preflight["connections"][0]["basis"], "tcp_connect_only");
    assert_eq!(preflight["files"][0]["readable"], true);
    assert_eq!(preflight["files"][0]["contents"], "unverified");
    assert_eq!(preflight["pixels"]["status"], "unverified");
    assert_eq!(preflight["application_connection"]["status"], "unverified");
    assert_eq!(
        preflight["observation"]["condition_diagnostics"]["candidate_count"],
        1
    );
    let (mut stream, _) = listener.accept().unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(1)))
        .unwrap();
    let mut byte = [0];
    assert_eq!(std::io::Read::read(&mut stream, &mut byte).unwrap(), 0);
    let evidence = PathBuf::from(prepared["evidence_dir"].as_str().unwrap());
    assert_eq!(steps(&evidence)[0]["detail"]["preflight"], *preflight);
    home.ok(&[
        "cleanup",
        "--session",
        prepared["session"].as_str().unwrap(),
    ]);
    assert_manifest_matches(&evidence);

    let (code, failed) = home.json(&[
        "prepare",
        "--adapter",
        "fake",
        "--target",
        "demo",
        "--check-target",
        "another-target",
    ]);
    assert_eq!(code, 1);
    assert_eq!(failed["data"]["preflight"]["target"]["match"], "failed");
    home.ok(&[
        "cleanup",
        "--session",
        failed["data"]["session"].as_str().unwrap(),
    ]);
    home.fails(
        &[
            "prepare",
            "--adapter",
            "fake",
            "--target",
            "demo",
            "--check-connect",
            "192.0.2.1:80",
        ],
        2,
        "invalid_args",
    );
    home.fails(
        &[
            "prepare",
            "--adapter",
            "fake",
            "--target",
            "demo",
            "--check-file",
            "relative.txt",
        ],
        2,
        "invalid_args",
    );
}

#[test]
fn request_id_blocks_duplicate_delivery_and_wait_after_observes_late_effect_only() {
    let home = TestHome::new();
    let prepared = home.ok(&[
        "prepare",
        "--adapter",
        "fake",
        "--target",
        r#"{"send":"delayed","send_delay_ms":500}"#,
    ]);
    let session = prepared["session"].as_str().unwrap();
    home.ok(&["snapshot", "--session", session]);
    let args = [
        "act",
        "--session",
        session,
        "--request-id",
        "one-send",
        "--ref",
        "@1:e61",
        "--op",
        "press",
        "--expect",
        "name=보낸 메시지 1",
        "--within",
        "0",
    ];
    let (code, response) = home.json(&args);
    assert_eq!(code, 1, "{response:#}");
    let act = &response["data"];
    assert_eq!(act["expect"]["met"], false);
    assert_eq!(act["expect"]["diagnostics"]["reason"], "selector_missing");
    assert_eq!(act["detail"]["delivery"]["status"], "adapter_returned");
    assert!(act["detail"]["delivery"]["condition_observed_at"].is_string());
    let duplicate = home.fails(&args, 1, "adapter_failed");
    assert_eq!(duplicate["details"]["reason"], "duplicate_request");
    assert_eq!(duplicate["details"]["retry"], "observe_only");
    let seq = act["seq"].as_u64().unwrap().to_string();
    let late = home.ok(&[
        "wait",
        "--session",
        session,
        "--after",
        &seq,
        "--expect",
        "name=보낸 메시지 1",
        "--within",
        "2000",
    ]);
    assert_eq!(late["met"], true);
    assert_eq!(late["reobservation"]["action_sent"], false);
    home.fails(
        &[
            "wait",
            "--session",
            session,
            "--after",
            &seq,
            "--expect",
            "name=another-condition",
            "--within",
            "0",
        ],
        2,
        "invalid_args",
    );
    home.ok(&["cleanup", "--session", session]);
    let evidence = PathBuf::from(prepared["evidence_dir"].as_str().unwrap());
    let records = steps(&evidence);
    assert_eq!(records.iter().filter(|s| s["op"] == "act").count(), 1);
    let original = records.iter().find(|s| s["op"] == "act").unwrap();
    assert_eq!(original["detail"], act["detail"]);
    assert_eq!(original["verification"]["verdict"], "not_met");
    assert_manifest_matches(&evidence);
}

#[test]
fn a_request_refused_before_dispatch_can_be_corrected_with_the_same_id() {
    let home = TestHome::new();
    let session = home.prepare_fake("demo");
    let args = [
        "act",
        "--session",
        &session,
        "--request-id",
        "before-dispatch",
        "--ref",
        "@1:e2",
        "--op",
        "press",
    ];
    let error = home.fails(&args, 1, "stale_ref");
    assert_eq!(error["details"]["action_dispatched"], false);
    home.ok(&["snapshot", "--session", &session]);
    let done = home.ok(&args);
    assert_eq!(done["detail"]["delivery"]["status"], "adapter_returned");
    let duplicate = home.fails(&args, 1, "adapter_failed");
    assert_eq!(duplicate["details"]["reason"], "duplicate_request");
    home.ok(&["cleanup", "--session", &session]);
}

#[test]
fn fake_session_records_every_step_in_a_verifiable_bundle() {
    let home = TestHome::new();
    let prepared = home.ok(&[
        "prepare",
        "--adapter",
        "fake",
        "--target",
        "demo",
        "--feature",
        "create-note",
    ]);
    let session = prepared["session"].as_str().unwrap().to_owned();
    let s = session.as_str();
    assert_eq!(prepared["target"]["identity"], "demo");
    assert_eq!(
        prepared["adapter"]["capabilities"]["actions"]["key"]["input_class"],
        "global-input"
    );
    let evidence = PathBuf::from(prepared["evidence_dir"].as_str().unwrap());
    assert_eq!(evidence, home.path().join("evidence").join(s));
    let first = &steps(&evidence)[0];
    let version = home.std_command().arg("--version").output().unwrap();
    let version = String::from_utf8(version.stdout).unwrap();
    assert_eq!(
        first["producer"]["version"],
        version.trim().strip_prefix("qracer ").unwrap()
    );
    assert!(first["request"].get("qracer").is_none());
    assert!(first["request"].get("feature_map").is_none());

    // A ref before any snapshot is stale.
    home.fails(
        &["act", "--session", s, "--ref", "@1:e2", "--op", "press"],
        1,
        "stale_ref",
    );

    let snap = home.ok(&["snapshot", "--session", s]);
    assert_eq!(snap["generation"], 1);
    assert_eq!(snap["root"]["children"][0]["ref"], "@1:e2");
    assert_eq!(snap["root"]["children"][0]["name"], "새 메모");

    // The short form is a usage error and never reaches the daemon.
    home.fails(
        &["act", "--session", s, "--ref", "@e2", "--op", "press"],
        2,
        "invalid_args",
    );

    let acted = home.ok(&[
        "act",
        "--session",
        s,
        "--ref",
        "@1:e2",
        "--op",
        "press",
        "--expect",
        "role=textbox",
        "--expect",
        "name=제목",
    ]);
    assert_eq!(acted["input_class"], "semantic");
    assert_eq!(acted["foreground_switched"], false);
    assert_eq!(acted["expect"]["met"], true);
    assert_eq!(acted["expect"]["matched"], json!(["@2:e4"]));
    assert_eq!(acted["generation"], 2);

    // The expect step started generation 2, so generation-1 refs are stale now.
    let stale = home.fails(
        &["act", "--session", s, "--ref", "@1:e2", "--op", "press"],
        1,
        "stale_ref",
    );
    assert_eq!(stale["details"]["current_generation"], 2);

    assert_eq!(home.ok(&["snapshot", "--session", s])["generation"], 3);
    // Right generation, but the adapter reports the element as gone.
    home.fails(
        &["act", "--session", s, "--ref", "@3:e99", "--op", "press"],
        1,
        "stale_ref",
    );
    // Global input is refused under the strict default policy.
    home.fails(
        &[
            "act",
            "--session",
            s,
            "--ref",
            "@3:e4",
            "--op",
            "key",
            "--value",
            "Enter",
        ],
        1,
        "focus_required",
    );
    let typed = home.ok(&[
        "act",
        "--session",
        s,
        "--ref",
        "@3:e4",
        "--op",
        "set-value",
        "--value",
        "장보기",
    ]);
    assert_eq!(typed["input_class"], "semantic");
    home.fails(
        &[
            "act",
            "--session",
            s,
            "--ref",
            "@3:e2",
            "--op",
            "select",
            "--value",
            "x",
        ],
        1,
        "permission_denied",
    );
    home.fails(
        &["act", "--session", s, "--ref", "@3:e2", "--op", "toggle"],
        1,
        "unsupported",
    );

    let copy = home.path().join("copy.png");
    let shot = home.ok(&["shot", "--session", s, "--out", copy.to_str().unwrap()]);
    let shot_path = PathBuf::from(shot["path"].as_str().unwrap());
    assert_eq!(shot_path, evidence.join("shots/0001.png"));
    assert_eq!(
        std::fs::read(&copy).unwrap(),
        std::fs::read(&shot_path).unwrap()
    );
    assert!(std::fs::read(&copy).unwrap().starts_with(b"\x89PNG"));

    let cleaned = home.ok(&["cleanup", "--session", s]);
    let result = &cleaned["sessions"][0];
    assert_eq!(result["already_closed"], false);
    let summary = &result["summary"];
    assert_eq!(summary["returned"], "partial");
    assert_eq!(summary["conditions"], "met");
    assert_eq!(summary["evidence"], "complete");
    assert_eq!(
        summary["counts"],
        json!({
            "steps": 14, "returned": 8, "unsupported": 2, "skipped": 1, "failed": 3,
            "conditions_met": 1, "conditions_unmet": 0, "artifacts": 5
        })
    );
    assert_eq!(
        summary["errors"],
        json!({"stale_ref": 3, "unsupported": 1, "permission_denied": 1, "focus_required": 1})
    );

    // Cleanup is idempotent.
    let again = home.ok(&["cleanup", "--session", s]);
    assert_eq!(again["sessions"][0]["already_closed"], true);
    home.fails(&["snapshot", "--session", s], 1, "session_not_found");

    let recorded = steps(&evidence);
    let ops: Vec<&str> = recorded.iter().map(|r| r["op"].as_str().unwrap()).collect();
    assert_eq!(
        ops,
        vec![
            "prepare", "act", "snapshot", "act", "expect", "act", "snapshot", "act", "act", "act",
            "act", "act", "shot", "cleanup"
        ]
    );
    let seqs: Vec<u64> = recorded
        .iter()
        .map(|r| r["seq"].as_u64().unwrap())
        .collect();
    assert_eq!(seqs, (1..=14).collect::<Vec<_>>());
    assert!(
        recorded
            .iter()
            .all(|r| r["session"] == s && r["feature_id"] == "create-note")
    );
    assert_eq!(recorded[0]["target"]["identity"], "demo");
    assert_eq!(recorded[3]["input_class"], "semantic");
    assert_eq!(recorded[3]["foreground_switched"], false);
    assert_eq!(recorded[4]["condition"]["met"], true);
    assert_eq!(recorded[4]["artifacts"], json!(["snapshots/0002.json"]));
    assert_eq!(recorded[8]["result"]["error"]["code"], "focus_required");
    assert_eq!(
        recorded[12]["artifacts"],
        json!(["shots/0001.png", "shots/0001.json"])
    );
    assert_eq!(recorded[12]["shot"]["id"], "s1");

    let stored: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evidence.join("snapshots/0001.json")).unwrap())
            .unwrap();
    assert_eq!(stored["generation"], 1);
    assert_eq!(stored["root"]["children"][0]["ref"], "@1:e2");

    assert_manifest_matches(&evidence);
}

#[test]
fn daemon_starts_on_demand_and_exits_when_idle() {
    let home = TestHome::with_idle(1);
    let status = home.ok(&["daemon", "status"]);
    assert_eq!(status["running"], false, "status must not start the daemon");
    assert!(home.daemon_pid().is_none());

    let session = home.prepare_fake("demo");
    let status = home.ok(&["daemon", "status"]);
    assert_eq!(status["running"], true);
    assert_eq!(status["protocol"], 2);
    assert_eq!(status["sessions"][0]["session"], session.as_str());
    let pid = status["pid"].as_u64().unwrap() as u32;
    assert_eq!(home.daemon_pid(), Some(pid));

    // An open session keeps the daemon alive past the idle timeout.
    std::thread::sleep(Duration::from_millis(2500));
    assert!(pid_alive(pid));
    assert_eq!(home.ok(&["daemon", "status"])["pid"], pid);

    home.ok(&["cleanup", "--session", &session]);
    assert!(
        wait_until(Duration::from_secs(15), || !pid_alive(pid)),
        "daemon {pid} did not exit after becoming idle"
    );
    assert_eq!(home.ok(&["daemon", "status"])["running"], false);
    let socket = home.path().join("run/qracer.sock");
    assert!(!socket.exists(), "socket {} left behind", socket.display());
}

#[test]
fn relative_qracer_home_is_resolved_against_the_working_directory() {
    // A trailing separator must not change the socket or hash either.
    let home = TestHome::relative("state/");
    let prepared = home.ok(&["prepare", "--adapter", "fake", "--target", "demo"]);
    let session = prepared["session"].as_str().unwrap().to_owned();
    let evidence = PathBuf::from(prepared["evidence_dir"].as_str().unwrap());
    assert!(evidence.is_absolute(), "{}", evidence.display());
    let state = home.home().canonicalize().unwrap();
    assert_eq!(
        evidence.canonicalize().unwrap(),
        state.join("evidence").join(&session)
    );
    // The daemon serves from the resolved home: its socket (Unix) or, with
    // a named pipe instead of a socket file, its lock (Windows) is there.
    #[cfg(unix)]
    assert!(home.home().join("run/qracer.sock").exists());
    #[cfg(windows)]
    assert!(home.home().join("run").join("daemon.lock").exists());
    assert!(
        !home.home().join("state").exists(),
        "the daemon resolved the relative home a second time"
    );

    let shot = home.ok(&["shot", "--session", &session]);
    assert!(PathBuf::from(shot["path"].as_str().unwrap()).is_absolute());
    let pid = home.daemon_pid().expect("daemon lock in the resolved home");
    assert_eq!(home.ok(&["daemon", "status"])["pid"], pid);
    home.ok(&["cleanup", "--session", &session]);
    assert_eq!(home.ok(&["daemon", "stop"])["stopped"], true);
    assert!(wait_until(Duration::from_secs(5), || !pid_alive(pid)));
}

#[test]
fn daemon_stop_cleans_up_open_sessions_and_finalizes_bundles() {
    let home = TestHome::new();
    let session = home.prepare_fake("demo");
    home.ok(&["snapshot", "--session", &session]);
    let pid = home.daemon_pid().unwrap();

    let stopped = home.ok(&["daemon", "stop"]);
    assert_eq!(stopped, json!({"stopped": true, "pid": pid}));
    assert!(!pid_alive(pid));

    let evidence = home.path().join("evidence").join(&session);
    let summary: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evidence.join("summary.json")).unwrap()).unwrap();
    assert_eq!(summary["returned"], "all");
    assert_eq!(summary["counts"]["steps"], 3);
    let ops: Vec<String> = steps(&evidence)
        .iter()
        .map(|s| s["op"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(ops, vec!["prepare", "snapshot", "cleanup"]);
    assert_manifest_matches(&evidence);

    assert_eq!(
        home.ok(&["daemon", "stop"]),
        json!({"stopped": false, "pid": null})
    );
}

#[test]
fn concurrent_commands_share_one_daemon() {
    let home = TestHome::new();
    let children: Vec<_> = (0..4)
        .map(|_| {
            home.std_command()
                .args(["--json", "prepare", "--adapter", "fake", "--target", "demo"])
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    for child in children {
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
    }
    let status = home.ok(&["daemon", "status"]);
    assert_eq!(status["sessions"].as_array().unwrap().len(), 4);
    assert_eq!(
        Some(status["pid"].as_u64().unwrap() as u32),
        home.daemon_pid()
    );
    let cleaned = home.ok(&["cleanup", "--all"]);
    assert_eq!(cleaned["sessions"].as_array().unwrap().len(), 4);
}

#[test]
fn failed_prepare_finalizes_its_evidence() {
    let home = TestHome::new();
    let error = home.fails(
        &[
            "prepare",
            "--adapter",
            "fake",
            "--target",
            r#"{"fail_prepare": true}"#,
        ],
        1,
        "adapter_failed",
    );
    let evidence = PathBuf::from(error["details"]["evidence_dir"].as_str().unwrap());
    assert_eq!(error["details"]["summary"]["returned"], "none");
    // The adapter's own details stay at the top, next to the evidence.
    assert_eq!(error["details"]["reason"], "fake_refused", "{error:#}");
    assert!(error["details"]["session"].is_string(), "{error:#}");
    assert_eq!(steps(&evidence)[0]["result"]["returned"], false);
    assert_manifest_matches(&evidence);
    assert!(
        home.ok(&["daemon", "status"])["sessions"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn adapter_that_escalates_input_class_is_rejected() {
    let home = TestHome::new();
    let session = home.prepare_fake(r#"{"escalate": true}"#);
    home.ok(&["snapshot", "--session", &session]);
    let error = home.fails(
        &[
            "act",
            "--session",
            &session,
            "--ref",
            "@1:e2",
            "--op",
            "press",
        ],
        1,
        "adapter_failed",
    );
    assert_eq!(error["details"]["reported"], "global-input");
    home.ok(&["cleanup", "--session", &session]);
}

#[test]
fn foreground_actions_need_allow_foreground() {
    let home = TestHome::new();
    let session = home.prepare_fake("demo");
    home.ok(&["snapshot", "--session", &session]);
    home.fails(
        &[
            "act",
            "--session",
            &session,
            "--ref",
            "@1:e2",
            "--op",
            "click",
        ],
        1,
        "focus_required",
    );
    let clicked = home.ok(&[
        "act",
        "--session",
        &session,
        "--ref",
        "@1:e2",
        "--op",
        "click",
        "--allow-foreground",
    ]);
    assert_eq!(clicked["foreground_switched"], true);
    assert_eq!(clicked["input_class"], "targeted-input");
    home.ok(&["cleanup", "--session", &session]);
}

#[test]
fn unknown_adapter_and_session_are_reported() {
    let home = TestHome::new();
    home.fails(&["prepare", "--adapter", "nope"], 2, "invalid_args");
    home.fails(&["snapshot", "--session", "01ABC"], 1, "session_not_found");
    home.fails(&["snapshot", "--session", "../etc"], 2, "invalid_args");
}

/// A `sleep` in its own process group standing in for a launched target,
/// reaped by a thread once it exits.
#[cfg(unix)]
fn stand_in_target() -> u32 {
    use std::os::unix::process::CommandExt;
    let mut child = std::process::Command::new("sleep")
        .arg("120")
        .process_group(0)
        .spawn()
        .unwrap();
    let pid = child.id();
    std::thread::spawn(move || child.wait());
    pid
}

/// Ends a stand-in target a test left running.
#[cfg(unix)]
struct KillOnDrop(u32);

#[cfg(unix)]
impl Drop for KillOnDrop {
    fn drop(&mut self) {
        // SAFETY: plain kill(2) of this test's own child.
        unsafe {
            libc::kill(self.0 as libc::pid_t, libc::SIGKILL);
        }
    }
}

#[cfg(unix)]
#[test]
fn the_next_daemon_ends_what_a_killed_daemon_launched() {
    let home = TestHome::new();
    let pid = stand_in_target();
    let _guard = KillOnDrop(pid);
    let profile = tempfile::Builder::new()
        .prefix("qracer-test-profile-")
        .tempdir()
        .unwrap()
        .keep();
    let target = json!({
        "app": "demo",
        "owned_pid": pid,
        "owned_group": true,
        "owned_dir": profile,
    })
    .to_string();
    let session = home.prepare_fake(&target);
    let owned = home.owned_entries();
    assert_eq!(owned.len(), 1, "{owned:?}");
    assert_eq!(owned[0]["pid"], pid);
    assert_eq!(owned[0]["session"], session.as_str());
    assert_eq!(owned[0]["kind"], "fake");
    assert!(owned[0]["started"].is_u64(), "{owned:?}");

    home.kill_daemon();
    assert!(pid_alive(pid), "the target must outlive a killed daemon");
    assert!(profile.exists());

    // Any command starts a new daemon, which first ends the recorded group.
    let next = home.prepare_fake("demo");
    assert!(
        wait_until(Duration::from_secs(5), || !pid_alive(pid)),
        "the new daemon left {pid} running"
    );
    assert!(!profile.exists(), "{}", profile.display());
    let status = home.ok(&["daemon", "status"]);
    let recovered = status["recovered"].as_array().unwrap();
    assert_eq!(recovered.len(), 1, "{status:#}");
    assert_eq!(recovered[0]["session"], session.as_str());
    assert_eq!(recovered[0]["pid"], pid);
    assert_eq!(recovered[0]["outcome"], "ended");
    assert_eq!(recovered[0]["temp_dirs"][0]["status"], "removed");
    assert!(home.owned_entries().is_empty());
    home.ok(&["cleanup", "--session", &next]);
}

#[cfg(unix)]
#[test]
fn the_next_daemon_leaves_a_reused_pid_alone() {
    let home = TestHome::new();
    let pid = stand_in_target();
    let _guard = KillOnDrop(pid);
    home.prepare_fake(&json!({"app": "demo", "owned_pid": pid}).to_string());
    home.kill_daemon();
    // Pretend the recorded process exited and its pid went to another one.
    let path = home.home().join("run/owned.json");
    let mut ledger: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let started = ledger["entries"][0]["started"].as_u64().unwrap();
    ledger["entries"][0]["started"] = json!(started + 1);
    std::fs::write(&path, serde_json::to_vec(&ledger).unwrap()).unwrap();

    let status = {
        home.prepare_fake("demo");
        home.ok(&["daemon", "status"])
    };
    assert_eq!(status["recovered"][0]["outcome"], "pid_reused_left_alone");
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        pid_alive(pid),
        "a process that is not the recorded one was ended"
    );
    assert!(home.owned_entries().is_empty());
}

#[cfg(unix)]
#[test]
fn cleanup_forgets_the_processes_a_session_launched() {
    let home = TestHome::new();
    let pid = stand_in_target();
    let _guard = KillOnDrop(pid);
    let session = home.prepare_fake(&json!({"app": "demo", "owned_pid": pid}).to_string());
    let other = home.prepare_fake("demo");
    assert_eq!(home.owned_entries().len(), 1);
    home.ok(&["cleanup", "--session", &session]);
    assert!(home.owned_entries().is_empty());
    // A normal stop leaves nothing for the next daemon to end.
    home.ok(&["cleanup", "--session", &other]);
    home.ok(&["daemon", "stop"]);
    home.prepare_fake("demo");
    let status = home.ok(&["daemon", "status"]);
    assert_eq!(status["recovered"], json!([]), "{status:#}");
    assert!(pid_alive(pid));
}

/// The daemon a command starts must not keep that command's stdout and
/// stderr open: a caller reading them through pipes (a test harness, a
/// shell pipeline) gets end-of-file when the command exits, although the
/// daemon keeps running with the open session. On Windows the daemon used
/// to inherit every inheritable handle of the CLI, these pipes among them.
#[test]
fn a_started_daemon_leaves_the_output_pipes_of_its_command_alone() {
    use std::io::Read;
    use std::process::Stdio;
    use std::sync::mpsc;

    let home = TestHome::new();
    let mut child = home
        .std_command()
        .args(["--json", "prepare", "--adapter", "fake", "--target", "demo"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let (sender, received) = mpsc::channel();
    for mut pipe in [
        Box::new(child.stdout.take().unwrap()) as Box<dyn Read + Send>,
        Box::new(child.stderr.take().unwrap()),
    ] {
        let sender = sender.clone();
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = pipe.read_to_end(&mut bytes);
            let _ = sender.send(bytes);
        });
    }
    let outputs: Vec<Vec<u8>> = (0..2)
        .map(|_| {
            received
                .recv_timeout(Duration::from_secs(30))
                .expect("an output pipe stayed open after the command: the daemon holds it")
        })
        .collect();
    assert!(child.wait().unwrap().success());
    // One of the pipes (stdout) carried the JSON reply.
    assert!(
        outputs.iter().any(|bytes| {
            serde_json::from_slice::<serde_json::Value>(bytes).is_ok_and(|v| v["ok"] == true)
        }),
        "{:?}",
        outputs
            .iter()
            .map(|b| String::from_utf8_lossy(b))
            .collect::<Vec<_>>()
    );
    let pid = home.daemon_pid().expect("a running daemon");
    assert!(
        pid_alive(pid),
        "the daemon must keep running with the session"
    );
    let status = home.ok(&["daemon", "status"]);
    assert_eq!(
        status["sessions"].as_array().unwrap().len(),
        1,
        "{status:#}"
    );
    home.ok(&["cleanup", "--all"]);
}

#[test]
fn a_shot_identical_to_the_previous_one_says_so() {
    let home = TestHome::new();
    let session = home.prepare_fake("demo");
    let first = home.ok(&["shot", "--session", &session]);
    assert!(first.get("unchanged_since").is_none(), "{first:#}");
    let second = home.ok(&["shot", "--session", &session]);
    assert_eq!(second["sha256"], first["sha256"]);
    assert_eq!(second["unchanged_since"], "s1");
    let evidence = home.path().join("evidence").join(&session);
    let meta: serde_json::Value =
        serde_json::from_slice(&std::fs::read(evidence.join("shots/0002.json")).unwrap()).unwrap();
    assert_eq!(meta["unchanged_since"], "s1");
    home.ok(&["cleanup", "--session", &session]);
}

#[test]
fn version_names_the_commit_and_its_date() {
    let home = TestHome::new();
    let output = home.cmd().arg("--version").output().unwrap();
    let text = String::from_utf8(output.stdout).unwrap();
    let inner = text
        .trim()
        .strip_prefix(&format!("qracer {} (", env!("CARGO_PKG_VERSION")))
        .and_then(|rest| rest.strip_suffix(')'))
        .unwrap_or_else(|| panic!("unexpected --version output {text:?}"));
    let (sha, date) = inner.split_once(' ').unwrap();
    assert!(
        sha == "unknown" || (sha.len() >= 7 && sha.bytes().all(|b| b.is_ascii_hexdigit())),
        "{text:?}"
    );
    assert!(date == "unknown" || date.len() == 10, "{text:?}");
}

#[test]
fn press_without_expect_reports_its_effect() {
    let home = TestHome::new();
    let prepared = home.ok(&[
        "prepare",
        "--adapter",
        "fake",
        "--target",
        r#"{"app":"demo"}"#,
        "--wait-for-app",
        "1",
    ]);
    assert_eq!(prepared["wait_for_app"]["attempts"], 1);
    let session = prepared["session"].as_str().unwrap().to_owned();
    let s = session.as_str();
    home.ok(&["snapshot", "--session", s]);
    let pressed = home.ok(&["act", "--session", s, "--ref", "@1:e2", "--op", "press"]);
    assert_eq!(pressed["verification"]["verdict"], "unknown");
    assert_eq!(pressed["verification"]["effect"], "changed");
    let focused = home.ok(&["act", "--session", s, "--ref", "@1:e1", "--op", "focus"]);
    assert_eq!(focused["verification"]["effect"], "no_change");

    let (code, unmet) = home.json(&[
        "act",
        "--session",
        s,
        "--ref",
        "@1:e2",
        "--op",
        "press",
        "--expect",
        "name=없음",
        "--within",
        "200",
    ]);
    assert_eq!(code, 1);
    assert_eq!(unmet["data"]["verification"]["verdict"], "not_met");

    let snap = home.ok(&["snapshot", "--session", s]);
    let generation = snap["generation"].as_u64().unwrap();
    let (code, changed) = home.json(&[
        "act",
        "--session",
        s,
        "--ref",
        &format!("@{generation}:e2"),
        "--op",
        "press",
        "--require-effect",
        "--within",
        "200",
    ]);
    assert_eq!(code, 0, "{changed:#}");
    assert_eq!(changed["data"]["verification"]["verdict"], "unknown");
    assert_eq!(changed["data"]["verification"]["effect"], "changed");
    assert_eq!(
        changed["data"]["verification"]["effect_basis"],
        json!(["tree"])
    );
    let generation = changed["data"]["generation"].as_u64().unwrap();
    let (code, unchanged) = home.json(&[
        "act",
        "--session",
        s,
        "--ref",
        &format!("@{generation}:e1"),
        "--op",
        "focus",
        "--require-effect",
        "--within",
        "200",
    ]);
    assert_eq!(code, 1, "{unchanged:#}");
    assert_eq!(unchanged["data"]["verification"]["verdict"], "unchanged");
    assert_eq!(unchanged["data"]["verification"]["effect"], "no_change");

    let cleaned = home.ok(&["cleanup", "--session", s]);
    let evidence = PathBuf::from(cleaned["sessions"][0]["evidence_dir"].as_str().unwrap());
    let ops: Vec<String> = steps(&evidence)
        .iter()
        .map(|s| s["op"].as_str().unwrap().to_owned())
        .collect();
    assert!(ops.contains(&"act".to_owned()), "{ops:?}");
    assert_manifest_matches(&evidence);
}

#[test]
fn human_input_reports_the_path_it_took() {
    let home = TestHome::new();
    let session = home.prepare_fake("demo");
    let s = session.as_str();
    home.ok(&["snapshot", "--session", s]);
    let pressed = home.ok(&[
        "act",
        "--session",
        s,
        "--ref",
        "@1:e2",
        "--op",
        "press",
        "--input",
        "human",
    ]);
    assert_eq!(pressed["input_path"], "human");
    assert_eq!(pressed["input_class"], "targeted-input");
    assert!(pressed.get("fallback_reason").is_none());
    assert!(
        pressed
            .get("warnings")
            .is_none_or(|w| w.as_array().unwrap().is_empty())
    );
    let semantic = home.ok(&["act", "--session", s, "--ref", "@1:e2", "--op", "press"]);
    assert_eq!(semantic["input_path"], "semantic");
    assert_eq!(semantic["input_class"], "semantic");
    home.ok(&["cleanup", "--session", s]);
}

#[test]
fn human_input_falls_back_only_with_a_warning_and_never_under_no_fallback() {
    let home = TestHome::new();
    let prepared = home.ok(&[
        "prepare",
        "--adapter",
        "fake",
        "--target",
        r#"{"app":"demo","human_unavailable":true}"#,
    ]);
    let session = prepared["session"].as_str().unwrap().to_owned();
    let evidence = PathBuf::from(prepared["evidence_dir"].as_str().unwrap());
    let s = session.as_str();
    home.ok(&["snapshot", "--session", s]);
    let press = [
        "act",
        "--session",
        s,
        "--ref",
        "@1:e2",
        "--op",
        "press",
        "--input",
        "human",
    ];
    let pressed = home.ok(&press);
    assert_eq!(pressed["input_path"], "semantic");
    assert_eq!(pressed["fallback_reason"], "no_frame");
    assert_eq!(pressed["warnings"][0]["code"], "semantic_fallback");
    assert_eq!(pressed["warnings"][0]["reason"], "no_frame");
    let strict: Vec<&str> = press.iter().copied().chain(["--no-fallback"]).collect();
    let refused = home.fails(&strict, 1, "adapter_failed");
    assert_eq!(refused["details"]["reason"], "human_path_unavailable");
    let focus = [
        "act",
        "--session",
        s,
        "--ref",
        "@1:e1",
        "--op",
        "focus",
        "--input",
        "human",
    ];
    let focused = home.ok(&focus);
    assert_eq!(focused["input_path"], "semantic");
    assert_eq!(focused["fallback_reason"], "no_human_path");
    assert_eq!(focused["warnings"][0]["code"], "semantic_fallback");
    let strict: Vec<&str> = focus.iter().copied().chain(["--no-fallback"]).collect();
    let refused = home.fails(&strict, 1, "unsupported");
    assert_eq!(refused["details"]["reason"], "no_human_path");
    home.ok(&["cleanup", "--session", s]);
    let acts: Vec<_> = steps(&evidence)
        .into_iter()
        .filter(|step| step["op"] == "act")
        .collect();
    assert_eq!(acts.len(), 4);
    assert_eq!(acts[0]["input_path"], "semantic");
    assert_eq!(acts[0]["fallback_reason"], "no_frame");
    assert_eq!(acts[2]["fallback_reason"], "no_human_path");
}

#[test]
fn recording_refuses_unsupported_adapters_and_invalid_limits_without_artifacts() {
    let home = TestHome::new();
    let prepared = home.ok(&[
        "prepare",
        "--adapter",
        "fake",
        "--target",
        "recording-fixture",
    ]);
    let s = prepared["session"].as_str().unwrap();
    for (flag, value) in [
        ("--fps", "0"),
        ("--fps", "31"),
        ("--max-seconds", "0"),
        ("--max-mb", "513"),
    ] {
        home.fails(
            &["record", "start", "--session", s, flag, value],
            2,
            "invalid_args",
        );
    }
    home.fails(&["record", "start", "--session", s], 1, "unsupported");
    let evidence = PathBuf::from(prepared["evidence_dir"].as_str().unwrap());
    assert!(!evidence.join("recordings").exists());
    assert_eq!(
        home.ok(&["record", "stop", "--session", s])["state"],
        "not_started"
    );
    home.ok(&["cleanup", "--session", s]);
    assert_manifest_matches(&evidence);
}

#[test]
fn act_with_actions_sends_a_batch_once_and_reports_each_entry() {
    let home = TestHome::new();
    let session = home.prepare_fake("demo");
    home.ok(&["snapshot", "--session", &session]);
    let actions = r#"[
        {"op": "press", "ref": "@1:e2"},
        {"op": "wait", "ms": 80},
        {"op": "press", "ref": "@1:e2"},
        {"op": "wait", "ms": 80},
        {"op": "press", "ref": "@1:e2"}
    ]"#;
    let args = [
        "act",
        "--session",
        &session,
        "--request-id",
        "three-presses",
        "--actions",
        actions,
        "--expect",
        "name=메모 3",
    ];
    let done = home.ok(&args);
    assert_eq!(done["count"], 5);
    assert_eq!(done["dispatched_count"], 3);
    assert_eq!(done["verification"]["verdict"], "verified");
    let entries = done["steps"].as_array().unwrap();
    assert_eq!(entries.len(), 5);
    assert!(
        entries[2]["started_ms"].as_u64().unwrap()
            >= entries[0]["started_ms"].as_u64().unwrap() + 80
    );
    let duplicate = home.fails(&args, 1, "adapter_failed");
    assert_eq!(duplicate["details"]["reason"], "duplicate_request");
    assert_eq!(duplicate["details"]["previous_seq"], done["seq"]);

    let file = home.path().join("actions.json");
    std::fs::write(
        &file,
        r#"[{"op": "press", "ref": "@2:e2"}, {"op": "wait", "ms": 50}]"#,
    )
    .unwrap();
    let from_file = home.ok(&[
        "act",
        "--session",
        &session,
        "--actions-file",
        file.to_str().unwrap(),
    ]);
    assert_eq!(from_file["dispatched_count"], 1);

    let empty = home.fails(
        &["act", "--session", &session, "--actions", "[]"],
        2,
        "invalid_args",
    );
    assert_eq!(empty["details"]["reason"], "batch_empty");
    assert_eq!(empty["details"]["action_dispatched"], false);
    let combined = home
        .cmd()
        .args([
            "act",
            "--session",
            &session,
            "--actions",
            "[]",
            "--op",
            "press",
        ])
        .output()
        .unwrap();
    assert_eq!(
        combined.status.code(),
        Some(2),
        "--actions and --op cannot be combined"
    );
    let text = String::from_utf8(
        home.cmd()
            .args([
                "act",
                "--session",
                &session,
                "--actions",
                r#"[{"op":"press","ref":"@2:e2"}]"#,
            ])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    assert!(text.contains("batch: 1 of 1 entries dispatched"), "{text}");
    home.ok(&["cleanup", "--session", &session]);
    let evidence = home.home().join("evidence").join(&session);
    let records = steps(&evidence);
    let batches: Vec<_> = records
        .iter()
        .filter(|s| s["op"] == "act" && s["request"]["actions"].is_array())
        .collect();
    let sent = batches
        .iter()
        .filter(|s| s["result"]["returned"] == true)
        .count();
    assert_eq!(
        (batches.len(), sent),
        (4, 3),
        "the refused batch is recorded too"
    );
    assert_manifest_matches(&evidence);
}

/// Harm if it fails: a batch refused by the CLI itself (an entry a batch
/// cannot hold, flags that cannot go with --actions, an unreadable file)
/// gives no reason, no index or no `action_dispatched: false`, so the agent
/// cannot tell that nothing was sent.
#[test]
fn act_with_actions_refused_before_sending_says_nothing_was_sent() {
    let home = TestHome::new();
    let session = home.prepare_fake("demo");
    home.ok(&["snapshot", "--session", &session]);
    let set_value = home.fails(
        &[
            "act",
            "--session",
            &session,
            "--actions",
            r#"[{"op":"press","ref":"@1:e2"},{"op":"set-value","ref":"@1:e4","value":"x"}]"#,
        ],
        2,
        "invalid_args",
    );
    assert_eq!(set_value["details"]["reason"], "batch_op_unsupported");
    assert_eq!(set_value["details"]["index"], 1);
    assert_eq!(set_value["details"]["action_dispatched"], false);

    let missing = home.path().join("no-such-actions.json");
    let cases: [(&[&str], &str); 5] = [
        (
            &["--actions", "[]", "--op", "press"],
            "actions_with_single_action_flags",
        ),
        (
            &["--actions", "[]", "--delta", "0,1", "--pages", "1"],
            "actions_with_single_action_flags",
        ),
        (
            &[
                "--actions",
                r#"[{"op":"press","ref":"@1:e2"}]"#,
                "--ref",
                "@1:e2",
            ],
            "actions_with_single_action_flags",
        ),
        (
            &["--actions", "[]", "--actions-file", "x.json"],
            "two_action_lists",
        ),
        (
            &["--actions-file", missing.to_str().unwrap()],
            "actions_file_unreadable",
        ),
    ];
    for (flags, reason) in cases {
        let mut args = vec!["act", "--session", &session];
        args.extend_from_slice(flags);
        let error = home.fails(&args, 2, "invalid_args");
        assert_eq!(error["details"]["reason"], reason, "{flags:?}");
        assert_eq!(error["details"]["action_dispatched"], false, "{flags:?}");
        assert_eq!(error["details"]["retry"], "correct_request_before_dispatch");
    }
    home.ok(&["cleanup", "--session", &session]);
}

fn lifecycle_state(home: &TestHome) -> serde_json::Value {
    serde_json::from_slice(&std::fs::read(home.home().join("run/daemon-state.json")).unwrap())
        .unwrap()
}

#[test]
fn lifecycle_rpc_stop_records_open_sessions_and_private_state() {
    let home = TestHome::new();
    home.prepare_fake("demo");
    let running = lifecycle_state(&home);
    assert_eq!(running["state"], "running");
    assert_eq!(running["pid"], home.daemon_pid().unwrap());
    assert!(running["version"].as_str().unwrap().contains('('));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(home.home().join("run/daemon-state.json"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    home.ok(&["daemon", "stop"]);
    let stopped = lifecycle_state(&home);
    assert_eq!(stopped["state"], "stopped");
    assert_eq!(stopped["exit_reason"], "rpc_stop");
    assert_eq!(stopped["open_sessions_at_exit"], 1);
    assert!(stopped["ended_at"].is_string());
    assert_eq!(running["started_at"], stopped["started_at"]);
    assert!(home.daemon_log().contains("exit_reason=\"rpc_stop\""));
    home.prepare_fake("demo");
    home.ok(&["daemon", "stop"]);
    assert!(!home.daemon_log().contains("previous_daemon_unclean_exit"));
}

#[cfg(unix)]
#[test]
fn lifecycle_signals_record_the_received_signal() {
    for (signal, reason) in [
        (libc::SIGTERM, "signal_sigterm"),
        (libc::SIGINT, "signal_sigint"),
        (libc::SIGHUP, "signal_sighup"),
    ] {
        let home = TestHome::new();
        home.prepare_fake("demo");
        let pid = home.daemon_pid().unwrap();
        assert_eq!(unsafe { libc::kill(pid as i32, signal) }, 0);
        assert!(wait_until(Duration::from_secs(10), || !pid_alive(pid)));
        let stopped = lifecycle_state(&home);
        assert_eq!(stopped["state"], "stopped");
        assert_eq!(stopped["exit_reason"], reason);
        assert_eq!(stopped["open_sessions_at_exit"], 1);
        assert!(home.daemon_log().contains("daemon_signal_received"));
        assert!(home.daemon_log().contains(reason));
    }
}

#[test]
fn lifecycle_idle_timeout_is_a_recorded_normal_exit() {
    let home = TestHome::with_idle(1);
    let session = home.prepare_fake("demo");
    let pid = home.daemon_pid().unwrap();
    home.ok(&["cleanup", "--session", &session]);
    assert!(wait_until(Duration::from_secs(10), || !pid_alive(pid)));
    let stopped = lifecycle_state(&home);
    assert_eq!(stopped["state"], "stopped");
    assert_eq!(stopped["exit_reason"], "idle_timeout");
    assert_eq!(stopped["open_sessions_at_exit"], 0);
}

#[test]
fn lifecycle_killed_daemon_is_reported_on_restart() {
    let home = TestHome::new();
    home.prepare_fake("demo");
    let previous = lifecycle_state(&home);
    let pid = home.kill_daemon();
    assert_eq!(lifecycle_state(&home)["state"], "running");
    home.prepare_fake("demo");
    let log = home.daemon_log();
    let lines: Vec<_> = log
        .lines()
        .filter(|line| line.contains("event=\"previous_daemon_unclean_exit\""))
        .collect();
    assert_eq!(lines.len(), 1);
    let line = lines[0];
    assert!(line.contains(&format!("previous_pid={pid}")));
    assert!(line.contains(previous["started_at"].as_str().unwrap()));
    assert!(line.contains(previous["version"].as_str().unwrap()));
    assert!(line.contains("previous_parent_pid="));
    home.ok(&["daemon", "stop"]);
    home.prepare_fake("demo");
    home.ok(&["daemon", "stop"]);
    assert_eq!(
        home.daemon_log()
            .lines()
            .filter(|line| line.contains("event=\"previous_daemon_unclean_exit\""))
            .count(),
        1
    );
}

/// Harm if it fails: after a killed daemon, a caller whose session vanished
/// cannot tell it from a mistyped id and keeps retrying the dead session.
#[test]
fn session_not_found_names_the_previous_daemon_only_after_an_unclean_exit() {
    let fresh = TestHome::new();
    let error = fresh.fails(&["snapshot", "--session", "01ABC"], 1, "session_not_found");
    assert!(
        error["details"].get("previous_daemon").is_none(),
        "{error:#}"
    );

    let home = TestHome::new();
    let lost = home.prepare_fake("demo");
    let previous = lifecycle_state(&home);
    let pid = home.kill_daemon();
    let error = home.fails(&["snapshot", "--session", &lost], 1, "session_not_found");
    let detail = &error["details"]["previous_daemon"];
    assert_eq!(detail["exit"], "unclean", "{error:#}");
    assert_eq!(detail["pid"], pid);
    assert_eq!(detail["started_at"], previous["started_at"]);
    assert_eq!(detail["version"], previous["version"]);

    let kept = home.prepare_fake("demo");
    home.ok(&["daemon", "stop"]);
    let error = home.fails(&["snapshot", "--session", &kept], 1, "session_not_found");
    assert!(
        error["details"].get("previous_daemon").is_none(),
        "{error:#}"
    );
}

/// Harm if it fails: a `--at` refusal sent with a value, or inside a
/// protected interval, reaches the caller and the evidence without the list
/// of point actions and the hint, so the caller retries the refused request.
#[test]
fn point_target_guidance_survives_value_and_protection_privacy() {
    let home = TestHome::new();
    let prepared = home.ok(&["prepare", "--adapter", "fake", "--target", "demo"]);
    let session = prepared["session"].as_str().unwrap().to_owned();
    let evidence = PathBuf::from(prepared["evidence_dir"].as_str().unwrap());
    home.ok(&["snapshot", "--session", &session]);
    home.ok(&["shot", "--session", &session]);
    let point_ops = json!([
        "click",
        "hover",
        "double-click",
        "right-click",
        "drag",
        "scroll"
    ]);
    let guided = |details: &serde_json::Value, op: Option<&str>| {
        assert_eq!(details["reason"], "point_target_unsupported", "{details:#}");
        assert_eq!(details["point_ops"], point_ops, "{details:#}");
        assert!(
            details["hint"]
                .as_str()
                .is_some_and(|hint| hint.contains("--ref")),
            "{details:#}"
        );
        if let Some(op) = op {
            assert_eq!(details["op"], op, "{details:#}");
        }
        assert!(!details.to_string().contains("qa-check"), "{details:#}");
    };
    let act = |id: &str, extra: &[&str], exit: i32, code: &str| {
        let mut args = vec!["act", "--session", &session, "--request-id", id];
        args.extend_from_slice(extra);
        home.fails(&args, exit, code)
    };
    let batch = r#"[{"op": "type-text", "at": "s1:1,1", "value": "qa-check"}]"#;
    let single = act(
        "single-value",
        &["--op", "type-text", "--at", "s1:1,1", "--value", "qa-check"],
        1,
        "unsupported",
    );
    guided(&single["details"], Some("type-text"));
    let batched = act("batch-value", &["--actions", batch], 2, "invalid_args");
    guided(&batched["details"], None);

    home.ok(&["protect", "start", "--session", &session]);
    let single = act(
        "single-protected",
        &["--op", "press", "--at", "s1:1,1"],
        1,
        "unsupported",
    );
    guided(&single["details"], Some("press"));
    let batched = act(
        "batch-protected",
        &["--actions", r#"[{"op": "press", "at": "s1:1,1"}]"#],
        2,
        "invalid_args",
    );
    guided(&batched["details"], None);
    home.ok(&["protect", "end", "--session", &session]);
    home.ok(&["cleanup", "--session", &session]);

    let refusals: Vec<_> = steps(&evidence)
        .into_iter()
        .filter(|row| row["result"]["error"]["details"]["reason"] == "point_target_unsupported")
        .collect();
    assert_eq!(refusals.len(), 4, "{refusals:#?}");
    for row in &refusals {
        let single = row["request"].get("actions").is_none();
        let op = single.then(|| row["request"]["op"].as_str().unwrap());
        guided(&row["result"]["error"]["details"], op);
    }
}

#[test]
fn lifecycle_missing_corrupt_and_older_state_do_not_block_startup() {
    let legacy = serde_json::to_vec(&json!({
        "pid": std::process::id(), "version": "legacy", "started_at": "2026-12-17T00:00:00Z", "state": "running"
    })).unwrap();
    let mut unsupported: serde_json::Value = serde_json::from_slice(&legacy).unwrap();
    unsupported["schema_version"] = json!(999);
    let unsupported = serde_json::to_vec(&unsupported).unwrap();
    let mut unknown: serde_json::Value = serde_json::from_slice(&legacy).unwrap();
    unknown["state"] = json!("unknown");
    let unknown = serde_json::to_vec(&unknown).unwrap();
    for (bytes, warns) in [
        (Some(legacy.as_slice()), false),
        (None, false),
        (Some(b"{broken".as_slice()), true),
        (Some(b"{\"state\":\"running\"}".as_slice()), true),
        (Some(unsupported.as_slice()), true),
        (Some(unknown.as_slice()), true),
    ] {
        let home = TestHome::new();
        if let Some(bytes) = bytes {
            let daemon_home = qracer_daemon::Home::new(home.home());
            daemon_home.ensure_dirs().unwrap();
            std::fs::write(daemon_home.daemon_state_path(), bytes).unwrap();
        }
        home.prepare_fake("demo");
        assert_eq!(lifecycle_state(&home)["state"], "running");
        home.ok(&["daemon", "stop"]);
        assert_eq!(lifecycle_state(&home)["exit_reason"], "rpc_stop");
        assert_eq!(home.daemon_log().contains("daemon_state_unreadable"), warns);
        assert!(!home.daemon_log().contains("previous_daemon_unclean_exit"));
    }
}

#[cfg(unix)]
#[test]
fn lifecycle_listener_failure_records_error_without_changing_exit_code() {
    let home = TestHome::new();
    let daemon_home = qracer_daemon::Home::new(home.home());
    daemon_home.ensure_dirs().unwrap();
    std::fs::create_dir(daemon_home.socket_path()).unwrap();
    home.cmd().args(["daemon", "serve"]).assert().code(3);
    let stopped = lifecycle_state(&home);
    assert_eq!(stopped["state"], "stopped");
    assert_eq!(stopped["exit_reason"], "error");
    assert_eq!(stopped["open_sessions_at_exit"], 0);
    std::fs::remove_dir(daemon_home.socket_path()).unwrap();
}

#[cfg(unix)]
#[test]
fn lifecycle_fifo_does_not_block_startup() {
    use std::os::unix::ffi::OsStrExt;
    let home = TestHome::new();
    let daemon_home = qracer_daemon::Home::new(home.home());
    daemon_home.ensure_dirs().unwrap();
    let path =
        std::ffi::CString::new(daemon_home.daemon_state_path().as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
    home.cmd()
        .timeout(Duration::from_secs(10))
        .args(["prepare", "--adapter", "fake", "--target", "demo"])
        .assert()
        .success();
    assert_eq!(lifecycle_state(&home)["state"], "running");
    home.ok(&["daemon", "stop"]);
    assert_eq!(lifecycle_state(&home)["exit_reason"], "rpc_stop");
    assert!(home.daemon_log().contains("daemon_state_unreadable"));
}

#[test]
fn lifecycle_directory_write_failures_leave_no_temporary_files() {
    let home = TestHome::new();
    let daemon_home = qracer_daemon::Home::new(home.home());
    daemon_home.ensure_dirs().unwrap();
    std::fs::create_dir(daemon_home.daemon_state_path()).unwrap();
    for _ in 0..2 {
        home.prepare_fake("demo");
        home.ok(&["daemon", "stop"]);
        let leftovers: Vec<_> = std::fs::read_dir(daemon_home.run_dir())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name.to_string_lossy().starts_with("daemon-state.tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }
    assert!(home.daemon_log().contains("daemon_state_unreadable"));
    assert!(home.daemon_log().contains("daemon_state_write_failed"));
}

#[test]
fn lifecycle_oversized_state_is_rejected_without_blocking_service() {
    let home = TestHome::new();
    let daemon_home = qracer_daemon::Home::new(home.home());
    daemon_home.ensure_dirs().unwrap();
    let bytes = serde_json::to_vec(&json!({
        "schema_version": 1, "pid": std::process::id(), "version": "x".repeat(64 * 1024), "started_at": "2026-12-17T00:00:00Z", "state": "stopped"
    })).unwrap();
    std::fs::write(daemon_home.daemon_state_path(), bytes).unwrap();
    home.prepare_fake("demo");
    home.ok(&["daemon", "stop"]);
    assert_eq!(lifecycle_state(&home)["exit_reason"], "rpc_stop");
    assert!(home.daemon_log().contains("daemon_state_unreadable"));
}

#[cfg(unix)]
#[test]
fn lifecycle_symlink_is_rejected_without_reading_or_changing_its_target() {
    let home = TestHome::new();
    let daemon_home = qracer_daemon::Home::new(home.home());
    daemon_home.ensure_dirs().unwrap();
    let target = home.path().join("original-state.json");
    let bytes = serde_json::to_vec(&json!({
        "schema_version": 1, "pid": std::process::id(), "version": "legacy", "started_at": "2026-12-17T00:00:00Z", "state": "stopped"
    })).unwrap();
    std::fs::write(&target, &bytes).unwrap();
    std::os::unix::fs::symlink(&target, daemon_home.daemon_state_path()).unwrap();
    home.prepare_fake("demo");
    home.ok(&["daemon", "stop"]);
    assert!(home.daemon_log().contains("daemon_state_unreadable"));
    assert_eq!(std::fs::read(&target).unwrap(), bytes);
    assert!(
        !std::fs::symlink_metadata(daemon_home.daemon_state_path())
            .unwrap()
            .file_type()
            .is_symlink()
    );
}

#[test]
fn cli_json_and_steps_jsonl_match_across_normal_error_tab_batch_and_protected() {
    let home = TestHome::new();
    let prep = home.ok(&["prepare", "--adapter", "fake", "--target", "demo"]);
    let session = prep["session"].as_str().unwrap().to_owned();
    let evidence_dir = PathBuf::from(prep["evidence_dir"].as_str().unwrap());

    // Normal snapshot, tab error (fake adapter has no tabs), act, batch, shot, resume
    let snap = home.ok(&["snapshot", "--session", &session]);
    let tab_err = home.fails(&["tab", "--session", &session], 1, "unsupported");
    let button_ref = snap["root"]["children"][0]["ref"]
        .as_str()
        .unwrap()
        .to_owned();
    let act_ok = home.ok(&[
        "act",
        "--session",
        &session,
        "--ref",
        &button_ref,
        "--op",
        "press",
    ]);
    let snap2 = home.ok(&["snapshot", "--session", &session]);
    let textbox_ref = snap2["root"]["children"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["role"] == "textbox")
        .unwrap()["ref"]
        .as_str()
        .unwrap()
        .to_owned();
    let batch_json = json!([
        {"op": "type-text", "ref": textbox_ref, "value": "hello-batch"},
        {"op": "wait", "ms": 50}
    ])
    .to_string();
    let batch_ok = home.ok(&["act", "--session", &session, "--actions", &batch_json]);
    let act_err = home.fails(
        &[
            "act",
            "--session",
            &session,
            "--ref",
            &button_ref,
            "--op",
            "press",
        ],
        1,
        "stale_ref",
    );
    let shot_ok = home.ok(&["shot", "--session", &session]);
    let resume_ok = home.ok(&["resume", "--session", &session]);

    // Protected interval: normal act + error act
    home.ok(&["protect", "start", "--session", &session]);
    let prot_snap = home.ok(&["snapshot", "--session", &session]);
    let prot_textbox_ref = prot_snap["root"]["children"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["role"] == "textbox")
        .unwrap()["ref"]
        .as_str()
        .unwrap()
        .to_owned();
    let prot_ok = home.ok(&[
        "act",
        "--session",
        &session,
        "--ref",
        &prot_textbox_ref,
        "--op",
        "set-value",
        "--value",
        "TOP-SECRET-CLI-PARITY",
    ]);
    let prot_err = home.fails(
        &[
            "act",
            "--session",
            &session,
            "--ref",
            &button_ref,
            "--op",
            "set-value",
            "--value",
            "TOP-SECRET-CLI-PARITY-ERR",
        ],
        1,
        "stale_ref",
    );
    home.ok(&["protect", "end", "--session", &session]);
    let clean = home.ok(&["cleanup", "--session", &session]);

    let recorded = steps(&evidence_dir);
    let raw_steps = std::fs::read_to_string(evidence_dir.join("steps.jsonl")).unwrap();
    assert!(!raw_steps.contains("TOP-SECRET-CLI-PARITY"));
    assert!(!raw_steps.contains("TOP-SECRET-CLI-PARITY-ERR"));

    // Compare CLI JSON replies directly with steps.jsonl entries:
    let by_op = |op: &str, nth: usize| {
        recorded
            .iter()
            .filter(|s| s["op"] == op)
            .nth(nth)
            .unwrap()
            .clone()
    };

    assert_eq!(
        prep["timing_ms"],
        by_op("prepare", 0)["detail"]["timing_ms"]
    );
    assert_eq!(
        snap["timing_ms"],
        by_op("snapshot", 0)["detail"]["timing_ms"]
    );

    // Tab error parity (Blocker #1)
    let tab_err_step = by_op("tab", 0);
    assert!(tab_err["details"]["timing_ms"]["total"].is_u64());
    assert_eq!(
        tab_err["details"]["timing_ms"],
        tab_err_step["detail"]["timing_ms"]
    );
    assert_eq!(
        tab_err["details"]["timing_ms"],
        tab_err_step["result"]["error"]["details"]["timing_ms"]
    );

    // Normal act + batch + error act parity
    let act_ok_step = by_op("act", 0);
    assert_eq!(
        act_ok["detail"]["timing_ms"],
        act_ok_step["detail"]["timing_ms"]
    );
    assert_eq!(
        act_ok["detail"]["delivery"],
        act_ok_step["detail"]["delivery"]
    );
    assert_eq!(act_ok["verification"], act_ok_step["verification"]);

    let batch_step = by_op("act", 1);
    assert_eq!(
        batch_ok["detail"]["timing_ms"],
        batch_step["detail"]["timing_ms"]
    );
    assert_eq!(
        batch_ok["detail"]["delivery"],
        batch_step["detail"]["delivery"]
    );
    assert_eq!(batch_ok["verification"], batch_step["verification"]);

    let act_err_step = by_op("act", 2);
    assert_eq!(
        act_err["details"]["timing_ms"],
        act_err_step["detail"]["timing_ms"]
    );
    assert_eq!(
        act_err["details"]["delivery"],
        act_err_step["detail"]["delivery"]
    );
    assert_eq!(
        act_err["details"],
        act_err_step["result"]["error"]["details"]
    );

    assert_eq!(
        shot_ok["timing_ms"],
        by_op("shot", 0)["detail"]["timing_ms"]
    );
    assert_eq!(
        resume_ok["timing_ms"],
        by_op("resume", 0)["detail"]["timing_ms"]
    );

    // Protected interval act & error parity (Important #5 + Blocker #1)
    let prot_ok_step = by_op("act", 3);
    assert_eq!(
        prot_ok["detail"]["timing_ms"],
        prot_ok_step["detail"]["timing_ms"]
    );
    assert_eq!(
        prot_ok["detail"]["delivery"],
        prot_ok_step["detail"]["delivery"]
    );
    let prot_err_step = by_op("act", 4);
    assert_eq!(
        prot_err["details"]["timing_ms"],
        prot_err_step["detail"]["timing_ms"]
    );
    assert_eq!(
        prot_err["details"]["delivery"],
        prot_err_step["detail"]["delivery"]
    );
    assert_eq!(
        prot_err["details"],
        prot_err_step["result"]["error"]["details"]
    );

    assert_eq!(
        clean["sessions"][0]["timing_ms"],
        by_op("cleanup", 0)["detail"]["timing_ms"]
    );
}

/// The environment of process `pid` as `NAME=value` text: `/proc` on
/// Linux, `ps -E` (arguments, then the environment) on macOS.
#[cfg(unix)]
fn process_environment(pid: u32) -> String {
    if cfg!(target_os = "linux") {
        let raw = std::fs::read(format!("/proc/{pid}/environ")).unwrap();
        return String::from_utf8_lossy(&raw).replace('\0', "\n");
    }
    let output = std::process::Command::new("ps")
        .args(["-E", "-ww", "-o", "command=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// Starts the daemon with `daemon serve --detach` and returns its pid.
#[cfg(unix)]
fn start_detached(home: &TestHome) -> u32 {
    let output = home
        .std_command()
        .args(["daemon", "serve", "--detach"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let pid = home.daemon_pid();
    assert!(
        wait_until(
            Duration::from_secs(10),
            || home.ok(&["daemon", "status"])["running"] == true
        ),
        "the daemon did not start:\n{}",
        home.daemon_log()
    );
    pid.or_else(|| home.daemon_pid()).expect("daemon pid")
}

/// Harm if it fails: the daemon carries a variable of whoever started it
/// (a host's process-tree marker, a token), so a tool that ends every
/// process holding that marker ends the shared daemon and its sessions.
#[cfg(unix)]
#[test]
fn the_daemon_does_not_inherit_unlisted_caller_variables() {
    let home = TestHome::new()
        .with_env("UNLISTED_CALLER_MARKER", "1515")
        .with_env("LC_CTYPE", "C");
    let pid = start_detached(&home);
    let environment = process_environment(pid);
    assert!(
        !environment.contains("UNLISTED_CALLER_MARKER="),
        "{environment}"
    );
    for kept in [
        "QRACER_HOME=",
        "QRACER_DAEMON_IDLE_SECS=",
        "PATH=",
        "LC_CTYPE=C",
    ] {
        assert!(environment.contains(kept), "{kept} missing: {environment}");
    }
    assert_eq!(home.ok(&["daemon", "stop"])["stopped"], true);
}

/// Harm if it fails: a user who needs a variable in the daemon (an agent
/// socket, a proxy) has no way to pass it on.
#[cfg(unix)]
#[test]
fn daemon_inherit_env_in_the_user_config_reaches_the_daemon() {
    let home = TestHome::new()
        .with_env("UNLISTED_CALLER_MARKER", "1515")
        .with_env("MY_TOOL_SOCKET", "/tmp/tool.sock")
        .with_env("OTHER_UNLISTED_VAR", "x");
    home.user_config(
        "schema_version = 1\n[daemon]\ninherit_env = [\"UNLISTED_CALLER_MARKER\", \"MY_TOOL_*\"]\n",
    );
    let pid = start_detached(&home);
    let environment = process_environment(pid);
    assert!(
        environment.contains("UNLISTED_CALLER_MARKER=1515"),
        "{environment}"
    );
    assert!(
        environment.contains("MY_TOOL_SOCKET=/tmp/tool.sock"),
        "{environment}"
    );
    assert!(
        !environment.contains("OTHER_UNLISTED_VAR="),
        "{environment}"
    );
    assert_eq!(home.ok(&["daemon", "stop"])["stopped"], true);
}

/// Harm if it fails: a broken user config keeps the daemon from starting,
/// so even `daemon status` and `daemon stop` stop working.
#[cfg(unix)]
#[test]
fn a_broken_user_config_still_starts_the_daemon_with_the_built_in_list() {
    let home = TestHome::new().with_env("UNLISTED_CALLER_MARKER", "1515");
    home.user_config("schema_version = 1\n[daemon]\ninherit_env = [\"*\"]\n");
    let pid = start_detached(&home);
    let environment = process_environment(pid);
    assert!(environment.contains("PATH="), "{environment}");
    assert!(
        !environment.contains("UNLISTED_CALLER_MARKER="),
        "{environment}"
    );
    assert_eq!(home.ok(&["daemon", "stop"])["stopped"], true);
    assert!(wait_until(Duration::from_secs(5), || !pid_alive(pid)));
}

/// Harm if it fails: with a home whose socket path is too long, the client
/// and the daemon compute the socket from different temp directories and
/// the client never reaches the daemon it started.
#[cfg(unix)]
#[test]
fn a_long_home_reaches_its_daemon_with_a_custom_tmpdir() {
    let relative = format!("state-{}", "x".repeat(110));
    let home = TestHome::relative(&relative);
    let tmp = home.path().join("t");
    qracer_daemon::private::create_dir_all(&tmp).unwrap();
    let home = home.with_env("TMPDIR", tmp.to_str().unwrap());
    let session = home.prepare_fake("demo");
    let sockets: Vec<PathBuf> = std::fs::read_dir(&tmp)
        .unwrap()
        .flatten()
        .filter(|dir| dir.file_name().to_string_lossy().starts_with("qracer-"))
        .flat_map(|dir| std::fs::read_dir(dir.path()).unwrap().flatten())
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "sock"))
        .collect();
    assert_eq!(
        sockets.len(),
        1,
        "the daemon's socket is not under {}",
        tmp.display()
    );
    assert_eq!(home.ok(&["daemon", "status"])["running"], true);
    home.ok(&["cleanup", "--session", &session]);
    assert_eq!(home.ok(&["daemon", "stop"])["stopped"], true);
}
