//! `qracer` with the Windows adapter. Live tests run only with
//! QRACER_WINDOWS_TESTS=1 from an interactive desktop session and launch
//! their own Win32 fixture program (see tests/support/windows.rs); the
//! repeated-resource measurement also needs QRACER_WINDOWS_SOAK=1. Without
//! them they print a SKIPPED line.

#![cfg(windows)]

mod common;
#[path = "../../../tests/support/windows.rs"]
mod support;

use std::path::PathBuf;
use std::time::{Duration, Instant};

use common::{TestHome, assert_manifest_matches, steps};
use serde_json::Value;

const EXAMPLE: &str = "qracer-windows-fixture-cli";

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

fn find_value(node: &Value, role: &str, name: &str) -> Option<String> {
    if node["role"] == role && node["name"] == name {
        return node["value"].as_str().map(str::to_owned);
    }
    node["children"]
        .as_array()?
        .iter()
        .find_map(|child| find_value(child, role, name))
}

fn must_ref(root: &Value, role: &str, name: &str) -> String {
    find_ref(root, role, name).unwrap_or_else(|| panic!("no {role} {name:?} in {root:#}"))
}

/// A user config with a windows adapter named `win`.
fn home_with_adapter() -> TestHome {
    let home = TestHome::new();
    home.user_config("schema_version = 1\n[adapters.win]\nkind = \"windows\"\n");
    home
}

/// The fixture as a target, closing itself after 5 minutes at the latest.
fn target(exe: &std::path::Path) -> String {
    serde_json::json!({
        "exe": exe.display().to_string(),
        "launch": true,
        "args": ["--exit-after-secs", "300"],
    })
    .to_string()
}

#[test]
fn bad_windows_targets_are_refused_before_anything_starts() {
    // Refused while parsing the target, so this runs without the gate.
    let home = TestHome::new();
    for target in [
        "nonsense",
        "pid=1,launch=true",
        "exe=relative\\thing.exe",
        "exe=C:\\Windows\\notepad.exe,pid=3",
        "window=0xZZ",
    ] {
        let error = home.fails(
            &["prepare", "--adapter", "windows", "--target", target],
            2,
            "invalid_args",
        );
        assert!(error["message"].is_string(), "{target}: {error:#}");
    }
}

#[test]
fn windows_session_from_the_cli_acts_captures_and_closes_its_program() {
    if !support::enabled("windows_session_from_the_cli_acts_captures_and_closes_its_program") {
        return;
    }
    let _serial = support::SERIAL.blocking_lock();
    let exe = support::fixture_exe(EXAMPLE);
    let _guard = support::KillFixtureOnDrop(exe.clone());
    let front = support::foreground_pid();
    let home = home_with_adapter();

    let prepared = home.ok(&["prepare", "--adapter", "win", "--target", &target(&exe)]);
    assert_eq!(prepared["adapter"]["name"], "win");
    assert_eq!(prepared["target"]["identity"], format!("{EXAMPLE}.exe"));
    let caps = &prepared["adapter"]["capabilities"]["actions"];
    assert_eq!(caps["press"]["input_class"], "semantic");
    assert_eq!(caps["press"]["needs_foreground"], false);
    assert_eq!(caps["focus"]["needs_foreground"], true);
    assert_eq!(caps["raise"]["needs_foreground"], true);
    assert_eq!(caps["type-text"]["input_class"], "targeted-input");
    assert_eq!(caps["click"]["input_class"], "global-input");
    assert_eq!(caps["click"]["needs_foreground"], true);
    assert_eq!(caps["confirm"]["support"], "unsupported");
    let session = prepared["session"].as_str().unwrap().to_owned();
    let s = session.as_str();
    let evidence = PathBuf::from(prepared["evidence_dir"].as_str().unwrap());
    let pids = support::fixture_pids(&exe);
    assert_eq!(pids.len(), 1, "{pids:?}");
    // Checked after every step, so a failure names the step and both
    // processes (the program and the daemon never take the foreground).
    support::assert_foreground(front, "after prepare");

    let snap = home.ok(&["snapshot", "--session", s]);
    support::assert_foreground(front, "after the snapshot");
    let add = must_ref(&snap["root"], "button", "Add item");
    // press on a classic Win32 button activates its window: the adapter
    // refuses it under the strict policy before anything is sent.
    let refused = home.fails(
        &["act", "--session", s, "--ref", &add, "--op", "press"],
        1,
        "focus_required",
    );
    assert_eq!(
        refused["details"]["reason"], "activates_window",
        "{refused:#}"
    );
    assert_eq!(refused["details"]["class_name"], "Button", "{refused:#}");
    support::assert_foreground(front, "after the refused press");
    let title = must_ref(&snap["root"], "textbox", "Title");
    let acted = home.ok(&[
        "act",
        "--session",
        s,
        "--ref",
        &title,
        "--op",
        "set-value",
        "--value",
        "hello",
    ]);
    assert_eq!(acted["input_class"], "semantic", "{acted:#}");
    assert_eq!(acted["foreground_switched"], false, "{acted:#}");
    support::assert_foreground(front, "after set-value");
    // Global input needs --allow-foreground; the core refuses first.
    home.fails(
        &["act", "--session", s, "--ref", &add, "--op", "click"],
        1,
        "focus_required",
    );
    support::assert_foreground(front, "after the refused click");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let snap = home.ok(&["snapshot", "--session", s]);
        if find_value(&snap["root"], "textbox", "Title").as_deref() == Some("hello") {
            // The refused press did nothing.
            must_ref(&snap["root"], "text", "Items: 0");
            // Nodes carry the UIA identifiers.
            assert!(
                snap["root"].to_string().contains("\"control_type\""),
                "{snap:#}"
            );
            break;
        }
        assert!(
            Instant::now() < deadline,
            "set-value never showed: {snap:#}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }

    let out = home.path().join("window.png");
    let shot = home.ok(&["shot", "--session", s, "--out", out.to_str().unwrap()]);
    assert!(shot["bytes"].as_u64().unwrap() > 100, "{shot:#}");
    assert!(std::fs::read(&out).unwrap().starts_with(b"\x89PNG"));
    support::assert_foreground(front, "after the shot");

    let cleaned = home.ok(&["cleanup", "--session", s]);
    let released = cleaned["sessions"][0]["released"].to_string();
    assert!(released.contains("launched by qracer"), "{released}");
    let left = support::wait_no_fixture(&exe, Duration::from_secs(5));
    assert!(left.is_empty(), "fixture left after cleanup: {left:?}");

    let recorded = steps(&evidence);
    let act = recorded
        .iter()
        .find(|r| r["op"] == "act" && r["request"]["op"] == "set-value")
        .unwrap();
    assert_eq!(act["target"]["adapter"], "win");
    assert_eq!(act["input_class"], "semantic");
    let shot = recorded.iter().find(|r| r["op"] == "shot").unwrap();
    let notes = shot["diagnostics"]["notes"].to_string();
    assert!(
        notes.contains("print_window") || notes.contains("screen_crop"),
        "{shot:#}"
    );
    assert_manifest_matches(&evidence);
    support::assert_foreground(front, "by the end of the test");
}

#[test]
fn daemon_stop_closes_the_program_of_an_open_windows_session() {
    if !support::enabled("daemon_stop_closes_the_program_of_an_open_windows_session") {
        return;
    }
    let _serial = support::SERIAL.blocking_lock();
    let exe = support::fixture_exe(EXAMPLE);
    let _guard = support::KillFixtureOnDrop(exe.clone());
    let home = home_with_adapter();
    home.ok(&["prepare", "--adapter", "win", "--target", &target(&exe)]);
    assert_eq!(support::fixture_pids(&exe).len(), 1);
    let stopped = home.ok(&["daemon", "stop"]);
    assert_eq!(stopped["stopped"], true, "{stopped:#}");
    let left = support::wait_no_fixture(&exe, Duration::from_secs(10));
    assert!(left.is_empty(), "fixture left after daemon stop: {left:?}");
}

#[test]
fn the_next_daemon_ends_the_program_of_a_killed_daemon() {
    if !support::enabled("the_next_daemon_ends_the_program_of_a_killed_daemon") {
        return;
    }
    let _serial = support::SERIAL.blocking_lock();
    let exe = support::fixture_exe(EXAMPLE);
    let _guard = support::KillFixtureOnDrop(exe.clone());
    let front = support::foreground_pid();
    let home = home_with_adapter();
    let prepared = home.ok(&["prepare", "--adapter", "win", "--target", &target(&exe)]);
    let session = prepared["session"].as_str().unwrap().to_owned();
    let pids = support::fixture_pids(&exe);
    assert_eq!(pids.len(), 1, "{pids:?}");
    let owned = home.owned_entries();
    assert_eq!(owned.len(), 1, "{owned:?}");
    assert_eq!(owned[0]["kind"], "windows");
    assert_eq!(owned[0]["pid"], pids[0]);
    assert_eq!(owned[0]["group"], false);

    home.kill_daemon();
    assert_eq!(
        support::fixture_pids(&exe),
        pids,
        "the program must outlive a killed daemon"
    );

    // A fake session starts the next daemon without touching any program.
    let next = home.ok(&["prepare", "--adapter", "fake", "--target", "demo"]);
    let left = support::wait_no_fixture(&exe, Duration::from_secs(5));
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
    support::assert_foreground(front, "by the end of the test");
}

/// Snapshots and screenshots many times on one resident daemon and prints
/// its handles, GDI and USER objects, working set and threads over time.
/// Observations only: nothing here decides whether anything leaks.
#[test]
fn repeated_snapshots_and_shots_resource_observation() {
    let name = "repeated_snapshots_and_shots_resource_observation";
    if !support::enabled(name) || !support::soak_enabled(name) {
        return;
    }
    let rounds: usize = std::env::var("QRACER_WINDOWS_SOAK_ROUNDS")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(200);
    let _serial = support::SERIAL.blocking_lock();
    let exe = support::fixture_exe(EXAMPLE);
    let _guard = support::KillFixtureOnDrop(exe.clone());
    let front = support::foreground_pid();
    let home = home_with_adapter();
    let prepared = home.ok(&["prepare", "--adapter", "win", "--target", &target(&exe)]);
    let session = prepared["session"].as_str().unwrap().to_owned();
    let daemon = home.daemon_pid().expect("daemon pid");
    let shots = home.path().join("shots");
    std::fs::create_dir_all(&shots).unwrap();
    let started = Instant::now();
    let mut rows = Vec::new();
    let sample = |round: usize, rows: &mut Vec<String>| {
        let r = support::resources(daemon).expect("daemon resources");
        rows.push(format!(
            "| {round} | {:.0} | {} | {} | {} | {} | {} |",
            started.elapsed().as_secs_f64(),
            r.handles,
            r.gdi,
            r.user,
            r.rss_kib,
            r.threads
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
    eprintln!("SOAK | round | seconds | handles | GDI | USER | working set KiB | threads |");
    eprintln!("SOAK |---|---|---|---|---|---|---|");
    for row in &rows {
        eprintln!("SOAK {row}");
    }
    assert!(support::wait_no_fixture(&exe, Duration::from_secs(5)).is_empty());
    support::assert_foreground(front, "by the end of the test");
}
