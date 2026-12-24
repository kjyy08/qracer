//! `qracer` with the macOS adapter. Live tests run only with
//! QRACER_MACOS_TESTS=1 and launch their own AppKit fixture app (see
//! tests/support/macos.rs); the repeated-resource measurement also needs
//! QRACER_MACOS_SOAK=1. Without them they print a SKIPPED line.

#![cfg(target_os = "macos")]

mod common;
#[path = "../../../tests/support/macos.rs"]
mod support;

use std::path::PathBuf;
use std::time::{Duration, Instant};

use common::{TestHome, assert_manifest_matches, steps};
use serde_json::Value;

const EXAMPLE: &str = "qracer-macos-fixture-cli";

#[test]
fn macos_recording_cli_captures_only_its_fixture_and_finalizes_on_cleanup() {
    if !support::enabled("macos_recording_cli_captures_only_its_fixture_and_finalizes_on_cleanup") {
        return;
    }
    if std::env::var("QRACER_RECORDING_FOREGROUND").as_deref() != Ok("1") {
        eprintln!(
            "SKIPPED macOS recording: needs QRACER_RECORDING_FOREGROUND=1 and a foreground reservation"
        );
        return;
    }
    let _serial = support::SERIAL.blocking_lock();
    let app = support::fixture_app(EXAMPLE);
    let _guard = support::KillFixtureOnDrop(app.clone());
    let mut fixture = std::process::Command::new(app.join("Contents/MacOS/QracerFixture"))
        .env("QRACER_MACOS_FIXTURE_VISIBLE", "1")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let home = TestHome::new();
    home.user_config("schema_version = 1\n[adapters.recording]\nkind = \"macos\"\nhidden = false\ncursor_overlay = false\ntimeout_ms = 10000\n");
    let prepared = home.ok(&[
        "prepare",
        "--adapter",
        "recording",
        "--target",
        &format!("pid={}", fixture.id()),
        "--wait-for-app",
        "5",
    ]);
    let s = prepared["session"].as_str().unwrap();
    let evidence = PathBuf::from(prepared["evidence_dir"].as_str().unwrap());
    std::thread::sleep(Duration::from_millis(400));
    home.fails(&["record", "start", "--session", s], 1, "unsupported");
    home.ok(&[
        "record",
        "start",
        "--session",
        s,
        "--allow-system-capture",
        "--fps",
        "30",
        "--max-seconds",
        "15",
    ]);
    let mut resources = vec![common::recording_resources(&home)];
    let snap = home.ok(&["snapshot", "--session", s]);
    let add = must_ref(&snap["root"], "button", "Add item");
    home.ok(&[
        "act",
        "--session",
        s,
        "--ref",
        &add,
        "--op",
        "press",
        "--expect",
        "value=Items: 1",
        "--within",
        "3000",
    ]);
    let shot = home.ok(&["shot", "--session", s, "--allow-system-capture"]);
    assert_eq!(shot["id"], "s1");
    let scale = shot["scale"].as_f64().unwrap();
    let at = format!("s1:{},{}", (70.0 * scale).round(), (105.0 * scale).round());
    let to = format!("s1:{},{}", (230.0 * scale).round(), (125.0 * scale).round());
    home.ok(&[
        "act",
        "--session",
        s,
        "--at",
        &at,
        "--to",
        &to,
        "--op",
        "drag",
        "--expect",
        "value=Pad: drag 9",
        "--within",
        "3000",
    ]);
    let x = shot["window"]["x"].as_f64().unwrap() as i32;
    let y = shot["window"]["y"].as_f64().unwrap() as i32;
    home.user_config(&format!("schema_version = 1\n[adapters.recording]\nkind = \"macos\"\nhidden = false\ncursor_overlay = false\ntimeout_ms = 10000\n[adapters.cover]\nkind = \"web\"\nheadless = false\nwindow_width = 640\nwindow_height = 480\nargs = [\"--window-position={x},{y}\"]\n"));
    let proof = std::env::var_os("QRACER_RECORDING_REPORT_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.path().to_path_buf())
        .join(format!("pattern-{s}"));
    qracer_daemon::private::create_dir_all(&proof).unwrap();
    let html = "<title>Cover pattern</title><style>body{margin:0;height:100vh;background:repeating-conic-gradient(#00ff00 0 25%,#ff00ff 0 50%) 0 0/48px 48px}</style>";
    let target = format!(
        "data:text/html,{}",
        html.bytes()
            .map(|byte| format!("%{byte:02X}"))
            .collect::<String>()
    );
    home.ok(&["record", "mark", "--session", s, "--label", "cover-start"]);
    let cover = home.ok(&["prepare", "--adapter", "cover", "--target", &target]);
    home.ok(&[
        "shot",
        "--session",
        cover["session"].as_str().unwrap(),
        "--out",
        proof.join("cover.png").to_str().unwrap(),
    ]);
    let ledger: Value =
        serde_json::from_slice(&std::fs::read(home.home().join("run/owned.json")).unwrap())
            .unwrap();
    let cover_pid = ledger["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["session"] == cover["session"])
        .unwrap()["pid"]
        .as_u64()
        .unwrap() as u32;
    let during_window = support::owned_window_overlap(fixture.id(), cover_pid);
    std::fs::write(
        proof.join("during-window.json"),
        serde_json::to_vec_pretty(&during_window).unwrap(),
    )
    .unwrap();
    std::thread::sleep(Duration::from_millis(700));
    home.ok(&["cleanup", "--session", cover["session"].as_str().unwrap()]);
    assert!(
        common::wait_until(Duration::from_secs(2), || !common::pid_alive(cover_pid)),
        "owned cover process survived cleanup"
    );
    std::thread::sleep(Duration::from_millis(100));
    let after_window = support::owned_window_overlap(fixture.id(), cover_pid);
    std::fs::write(
        proof.join("after-window.json"),
        serde_json::to_vec_pretty(&after_window).unwrap(),
    )
    .unwrap();
    home.ok(&["record", "mark", "--session", s, "--label", "cover-end"]);
    resources.push(common::recording_resources(&home));
    let snap = home.ok(&["snapshot", "--session", s]);
    let add = must_ref(&snap["root"], "button", "Add item");
    home.ok(&[
        "act",
        "--session",
        s,
        "--ref",
        &add,
        "--op",
        "press",
        "--expect",
        "value=Items: 2",
        "--within",
        "3000",
    ]);
    home.ok(&["shot", "--session", s, "--allow-system-capture"]);
    home.ok(&[
        "record",
        "mark",
        "--session",
        s,
        "--kind",
        "sensitive-start",
    ]);
    home.fails(
        &["shot", "--session", s, "--allow-system-capture"],
        1,
        "permission_denied",
    );
    std::thread::sleep(Duration::from_millis(250));
    home.ok(&["record", "mark", "--session", s, "--kind", "sensitive-end"]);
    std::thread::sleep(Duration::from_millis(400));
    let cleaned = home.ok(&["cleanup", "--session", s]);
    let summary = &cleaned["sessions"][0]["recording"];
    unsafe {
        libc::kill(fixture.id() as i32, libc::SIGTERM);
    }
    if !common::wait_until(Duration::from_secs(2), || {
        fixture.try_wait().unwrap().is_some()
    }) {
        let _ = fixture.kill();
    }
    let _ = fixture.wait();
    common::retain_recording(
        &home,
        &evidence,
        "macos",
        &serde_json::json!({"summary":summary, "foreground_requested":true, "cursor_overlay":false, "resources":resources}),
    );
    assert_eq!(summary["state"], "complete", "{summary:#}");
    assert!(summary["playback_validation"]["first_middle_last_decode"] == true);
    assert!(
        summary["duration_ms"]
            .as_u64()
            .unwrap()
            .abs_diff(summary["elapsed_ms"].as_u64().unwrap())
            < 250
    );
    assert_manifest_matches(&evidence);
    let raw = std::fs::read_to_string(evidence.join("recordings/timeline.jsonl")).unwrap();
    let events: Vec<Value> = raw
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let pointers: Vec<_> = events
        .iter()
        .flat_map(|event| event["pointer_events"].as_array().into_iter().flatten())
        .collect();
    assert!(!pointers.is_empty(), "no transmitted pointer evidence");
    assert!(
        pointers.iter().all(|point| point["x"]
            .as_f64()
            .is_some_and(|x| (0.0..=1.0).contains(&x))
            && point["y"]
                .as_f64()
                .is_some_and(|y| (0.0..=1.0).contains(&y))),
        "window-local pointer left the captured canvas"
    );
    let before = events
        .iter()
        .position(|e| e["label"] == "cover-start")
        .unwrap();
    let after = events
        .iter()
        .rposition(|e| e["label"] == "cover-end")
        .unwrap();
    assert!(
        events[..before].iter().any(|e| e["synthetic_gap"] == false),
        "no valid frame before occlusion"
    );
    assert!(
        events[before..after]
            .iter()
            .any(|e| e["synthetic_gap"] == false
                && e["occlusion"]["covering_windows"]
                    .as_u64()
                    .is_some_and(|count| count > 0)),
        "no valid target frame while a covering candidate was present"
    );
    assert!(
        events[after + 1..]
            .iter()
            .any(|e| e["synthetic_gap"] == false),
        "no valid frame after occlusion recovery"
    );
    let candidates = |events: &[Value]| {
        events
            .iter()
            .filter_map(|e| e["occlusion"]["covering_windows"].as_u64())
            .max()
            .unwrap_or(0)
    };
    let (prior, during, recovered) = (
        candidates(&events[..before]),
        candidates(&events[before..after]),
        candidates(&events[after + 1..]),
    );
    assert!(
        during > prior,
        "cover candidates before/during/after = {prior}/{during}/{recovered}"
    );
    assert_eq!(during_window["cover_above_source"], true);
    assert!(
        during_window["overlap_ratio"].as_f64().unwrap() >= 0.8,
        "{during_window:#}"
    );
    assert!(
        after_window["cover"].is_null(),
        "owned cover window survived cleanup"
    );
    assert_eq!(during_window["source"]["id"], after_window["source"]["id"]);
    let during_seq = events[before..after]
        .iter()
        .filter_map(|e| e["sequence"].as_u64())
        .max()
        .unwrap();
    assert!(
        events[after + 1..]
            .iter()
            .any(|e| e["synthetic_gap"] == false
                && e["sequence"].as_u64().is_some_and(|seq| seq > during_seq)),
        "no new bound-window buffer after cover cleanup"
    );
    let positive = common::cover_pattern_counts(&proof.join("cover.png"));
    let negative = common::cover_pattern_counts(&evidence.join("recordings/review.mp4"));
    std::fs::write(proof.join("pattern-proof.json"), serde_json::to_vec_pretty(&serde_json::json!({"positive":positive, "native":negative, "before":prior, "during":during, "recovered":recovered})).unwrap()).unwrap();
    assert!(
        positive["pattern_frames"].as_u64().unwrap() > 0,
        "cover pattern was not identifiable"
    );
    assert_eq!(
        negative["pattern_frames"], 0,
        "cover pattern leaked into native capture"
    );
    common::verify_recording_playback(&home, &evidence);
}

/// The ref of the first node with `role` and `name`.
fn find_ref(node: &Value, role: &str, name: &str) -> Option<String> {
    if node["role"] == role && node["name"] == name {
        return node["ref"].as_str().map(str::to_owned);
    }
    node["children"]
        .as_array()?
        .iter()
        .find_map(|child| find_ref(child, role, name))
}

fn must_ref(root: &Value, role: &str, name: &str) -> String {
    find_ref(root, role, name).unwrap_or_else(|| panic!("no {role} {name:?} in {root:#}"))
}

fn find_bounds(node: &Value, role: &str, name: &str) -> Option<Value> {
    if node["role"] == role && node["name"] == name {
        return Some(node["bounds"].clone()).filter(|b| !b.is_null());
    }
    node["children"]
        .as_array()?
        .iter()
        .find_map(|child| find_bounds(child, role, name))
}

fn has_value(node: &Value, role: &str, value: &str) -> bool {
    (node["role"] == role && node["value"] == value)
        || node["children"]
            .as_array()
            .is_some_and(|c| c.iter().any(|child| has_value(child, role, value)))
}

/// A user config with a macos adapter that shows the fixture's window. The
/// daemon runs with OBJC_DEBUG_MISSING_POOLS, passed on by `[daemon]
/// inherit_env`, so every object autoreleased without a pool is reported in
/// its log (see [`assert_no_missing_pools`]).
fn home_with_adapter() -> TestHome {
    let home = TestHome::new().with_env("OBJC_DEBUG_MISSING_POOLS", "YES");
    home.user_config(
        "schema_version = 1\n[daemon]\ninherit_env = [\"OBJC_DEBUG_MISSING_POOLS\"]\n[adapters.mac]\nkind = \"macos\"\nhidden = false\ntimeout_ms = 15000\n",
    );
    home
}

/// Objective-C calls on the daemon's threads drain their autorelease pools.
fn assert_no_missing_pools(home: &TestHome) {
    let log = home.daemon_log();
    assert!(!log.is_empty(), "no daemon log");
    assert!(
        !log.contains("MISSING POOLS"),
        "objects were autoreleased with no pool in place:\n{log}"
    );
}

#[test]
fn bad_macos_targets_are_refused_before_anything_starts() {
    // Refused while parsing the target, so this runs without the gate.
    let home = TestHome::new();
    for target in [
        "nonsense",
        "pid=1,launch=true",
        "app=relative/Thing.app",
        "bundle_id=a.b,pid=3",
    ] {
        let error = home.fails(
            &["prepare", "--adapter", "macos", "--target", target],
            2,
            "invalid_args",
        );
        assert!(error["message"].is_string(), "{target}: {error:#}");
    }
}

#[test]
fn macos_session_from_the_cli_acts_captures_and_quits_its_app() {
    if !support::enabled("macos_session_from_the_cli_acts_captures_and_quits_its_app") {
        return;
    }
    let _serial = support::SERIAL.blocking_lock();
    let app = support::fixture_app(EXAMPLE);
    let _guard = support::KillFixtureOnDrop(app.clone());
    let front = support::frontmost_pid();
    assert!(front.is_some(), "cannot read the frontmost app");
    let home = home_with_adapter();
    let target = format!("app={}", app.display());

    let prepared = home.ok(&["prepare", "--adapter", "mac", "--target", &target]);
    assert_eq!(prepared["adapter"]["name"], "mac");
    assert_eq!(prepared["target"]["identity"], support::BUNDLE_ID);
    let caps = &prepared["adapter"]["capabilities"]["actions"];
    assert_eq!(caps["press"]["input_class"], "semantic");
    assert_eq!(caps["raise"]["support"], "unsupported");
    assert_eq!(caps["type-text"]["input_class"], "targeted-input");
    for op in ["click", "double-click", "right-click", "drag", "scroll"] {
        assert_eq!(caps[op]["input_class"], "targeted-input", "{op}");
        assert_eq!(caps[op]["needs_foreground"], false, "{op}");
        assert_eq!(caps[op]["point"], true, "{op}");
    }
    assert_eq!(caps["hover"]["support"], "partial");
    assert_eq!(caps["press"]["human"], "targeted-input");
    assert_eq!(
        prepared["target_profile"]["toolkit"], "appkit",
        "{prepared:#}"
    );
    let session = prepared["session"].as_str().unwrap().to_owned();
    let s = session.as_str();
    let evidence = PathBuf::from(prepared["evidence_dir"].as_str().unwrap());
    let pids = support::fixture_pids(&app);
    assert_eq!(pids.len(), 1, "{pids:?}");

    let snap = home.ok(&["snapshot", "--session", s]);
    let add = must_ref(&snap["root"], "button", "Add item");
    let acted = home.ok(&["act", "--session", s, "--ref", &add, "--op", "press"]);
    assert_eq!(acted["input_class"], "targeted-input", "{acted:#}");
    assert_eq!(acted["input_path"], "human", "{acted:#}");
    let snap = home.ok(&["snapshot", "--session", s]);
    assert!(has_value(&snap["root"], "text", "Items: 1"), "{snap:#}");

    let out = home.path().join("window.png");
    let shot = home.ok(&["shot", "--session", s, "--out", out.to_str().unwrap()]);
    assert!(shot["bytes"].as_u64().unwrap() > 100, "{shot:#}");
    assert!(std::fs::read(&out).unwrap().starts_with(b"\x89PNG"));
    let id = shot["id"].as_str().unwrap().to_owned();
    let scale = shot["scale"].as_f64().unwrap();
    assert!(shot["window"]["w"].as_f64().unwrap() >= 340.0, "{shot:#}");

    let bounds = find_bounds(&snap["root"], "button", "Add item").expect("the button has bounds");
    let at = format!(
        "{id}:{},{}",
        ((bounds["x"].as_f64().unwrap() + bounds["w"].as_f64().unwrap() / 2.0) * scale).round(),
        ((bounds["y"].as_f64().unwrap() + bounds["h"].as_f64().unwrap() / 2.0) * scale).round()
    );
    let clicked = home.ok(&[
        "act",
        "--session",
        s,
        "--at",
        &at,
        "--op",
        "click",
        "--expect",
        "value=Items: 2",
        "--within",
        "3000",
    ]);
    assert_eq!(clicked["input_class"], "targeted-input", "{clicked:#}");
    assert_eq!(
        clicked["verification"]["verdict"], "verified",
        "{clicked:#}"
    );
    assert_eq!(
        clicked["verification"]["global_input_events"], 0,
        "{clicked:#}"
    );
    assert_eq!(clicked["foreground_switched"], false, "{clicked:#}");
    assert_eq!(
        support::frontmost_pid(),
        front,
        "the session changed the frontmost app"
    );

    let cleaned = home.ok(&["cleanup", "--session", s]);
    let released = cleaned["sessions"][0]["released"].to_string();
    assert!(released.contains("launched by qracer"), "{released}");
    let left = support::wait_no_fixture(&app, Duration::from_secs(5));
    assert!(left.is_empty(), "fixture left after cleanup: {left:?}");

    let recorded = steps(&evidence);
    let act = recorded.iter().find(|r| r["op"] == "act").unwrap();
    assert_eq!(act["target"]["adapter"], "mac");
    assert_eq!(act["input_class"], "targeted-input");
    assert_eq!(act["input_path"], "human");
    let shot = recorded.iter().find(|r| r["op"] == "shot").unwrap();
    assert!(
        shot["diagnostics"]["notes"].to_string().contains("width"),
        "{shot:#}"
    );
    assert_manifest_matches(&evidence);
    assert_eq!(support::frontmost_pid(), front);
    assert_no_missing_pools(&home);
}

#[test]
fn daemon_stop_quits_the_app_of_an_open_macos_session() {
    if !support::enabled("daemon_stop_quits_the_app_of_an_open_macos_session") {
        return;
    }
    let _serial = support::SERIAL.blocking_lock();
    let app = support::fixture_app(EXAMPLE);
    let _guard = support::KillFixtureOnDrop(app.clone());
    let home = home_with_adapter();
    home.ok(&[
        "prepare",
        "--adapter",
        "mac",
        "--target",
        &format!("app={}", app.display()),
    ]);
    assert_eq!(support::fixture_pids(&app).len(), 1);
    let stopped = home.ok(&["daemon", "stop"]);
    assert_eq!(stopped["stopped"], true, "{stopped:#}");
    let left = support::wait_no_fixture(&app, Duration::from_secs(10));
    assert!(left.is_empty(), "fixture left after daemon stop: {left:?}");
    assert_no_missing_pools(&home);
}

#[test]
fn the_next_daemon_quits_the_app_of_a_killed_daemon() {
    if !support::enabled("the_next_daemon_quits_the_app_of_a_killed_daemon") {
        return;
    }
    let _serial = support::SERIAL.blocking_lock();
    let app = support::fixture_app(EXAMPLE);
    let _guard = support::KillFixtureOnDrop(app.clone());
    let front = support::frontmost_pid();
    let home = home_with_adapter();
    let prepared = home.ok(&[
        "prepare",
        "--adapter",
        "mac",
        "--target",
        &format!("app={}", app.display()),
    ]);
    let session = prepared["session"].as_str().unwrap().to_owned();
    let pids = support::fixture_pids(&app);
    assert_eq!(pids.len(), 1, "{pids:?}");
    let owned = home.owned_entries();
    assert_eq!(owned.len(), 1, "{owned:?}");
    assert_eq!(owned[0]["kind"], "macos");
    assert_eq!(owned[0]["pid"], pids[0]);
    assert_eq!(owned[0]["group"], false);

    home.kill_daemon();
    assert_eq!(
        support::fixture_pids(&app),
        pids,
        "the app must outlive a killed daemon"
    );

    // A fake session starts the next daemon without touching any app.
    let next = home.ok(&["prepare", "--adapter", "fake", "--target", "demo"]);
    let left = support::wait_no_fixture(&app, Duration::from_secs(5));
    assert!(left.is_empty(), "fixture left after recovery: {left:?}");
    let status = home.ok(&["daemon", "status"]);
    let recovered = &status["recovered"][0];
    assert_eq!(recovered["session"], session.as_str(), "{status:#}");
    assert_eq!(recovered["pid"], pids[0], "{status:#}");
    assert!(
        recovered["outcome"] == "ended" || recovered["outcome"] == "killed",
        "{status:#}"
    );
    assert!(home.owned_entries().is_empty());
    home.ok(&["cleanup", "--session", next["session"].as_str().unwrap()]);
    assert_eq!(support::frontmost_pid(), front);
}

/// Snapshots and screenshots many times on one resident daemon and prints
/// its resident memory, Mach ports and threads over time. Observations
/// only: nothing here decides whether anything leaks.
#[test]
fn repeated_snapshots_and_shots_resource_observation() {
    if !support::enabled("repeated_snapshots_and_shots_resource_observation") {
        return;
    }
    if std::env::var("QRACER_MACOS_SOAK").as_deref() != Ok("1") {
        eprintln!(
            "SKIPPED repeated_snapshots_and_shots_resource_observation: set QRACER_MACOS_SOAK=1 \
             as well (a heavy run of a few minutes)"
        );
        return;
    }
    let rounds: usize = std::env::var("QRACER_MACOS_SOAK_ROUNDS")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(200);
    let _serial = support::SERIAL.blocking_lock();
    let app = support::fixture_app(EXAMPLE);
    let _guard = support::KillFixtureOnDrop(app.clone());
    let front = support::frontmost_pid();
    let home = home_with_adapter();
    let prepared = home.ok(&[
        "prepare",
        "--adapter",
        "mac",
        "--target",
        &format!("app={}", app.display()),
    ]);
    let session = prepared["session"].as_str().unwrap().to_owned();
    let daemon = home.daemon_pid().expect("daemon pid") as i32;
    let shots = home.path().join("shots");
    std::fs::create_dir_all(&shots).unwrap();
    let started = Instant::now();
    let mut rows = Vec::new();
    let sample = |round: usize, rows: &mut Vec<String>| {
        let (rss, ports, threads) = support::resources(daemon).expect("daemon resources");
        rows.push(format!(
            "| {round} | {:.0} | {rss} | {ports} | {threads} |",
            started.elapsed().as_secs_f64()
        ));
    };
    sample(0, &mut rows);
    for round in 1..=rounds {
        home.ok(&["snapshot", "--session", &session]);
        let out = shots.join(format!("{round}.png"));
        home.ok(&[
            "shot",
            "--session",
            &session,
            "--out",
            out.to_str().unwrap(),
        ]);
        std::fs::remove_file(&out).unwrap();
        if round % (rounds / 10).max(1) == 0 {
            sample(round, &mut rows);
        }
    }
    home.ok(&["cleanup", "--session", &session]);
    sample(rounds, &mut rows);
    eprintln!("SOAK daemon pid {daemon}, {rounds} rounds of snapshot + shot");
    eprintln!("SOAK | round | seconds | rss KiB | Mach ports | threads |");
    eprintln!("SOAK |---|---|---|---|---|");
    for row in &rows {
        eprintln!("SOAK {row}");
    }
    assert!(support::wait_no_fixture(&app, Duration::from_secs(5)).is_empty());
    assert_eq!(support::frontmost_pid(), front);
}
