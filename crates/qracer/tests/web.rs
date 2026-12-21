//! `qracer` with the web adapter against headless Chrome and local fixture
//! pages. Browser tests run only with QRACER_BROWSER_TESTS=1 (see
//! tests/support/web.rs); otherwise they print a SKIPPED line.

mod common;
#[path = "../../../tests/support/web.rs"]
mod web;

use std::path::PathBuf;
use std::time::Duration;

use common::{TestHome, assert_manifest_matches, steps};
use serde_json::Value;

const CHROME: &str = "qracer-chrome-";

/// Stands for a secret in the recording test. Synthetic, never a real
/// credential.
const MARK: &str = "SYNTH-SECRET-W3B7";

/// Files under `dir` whose bytes contain `needle`.
fn files_containing(dir: &std::path::Path, needle: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
            } else if String::from_utf8_lossy(&std::fs::read(&path).unwrap()).contains(needle) {
                found.push(path);
            }
        }
    }
    found
}

#[test]
fn web_recording_cli_preserves_time_protection_scene_and_export() {
    if !web::enabled("web_recording_cli_preserves_time_protection_scene_and_export") {
        return;
    }
    let _serial = web::SERIAL.blocking_lock();
    let home = TestHome::new();
    let url = web::serve_fixtures();
    let mut measurements = Vec::new();
    for recording in [false, true] {
        let mut args = vec![
            "prepare".to_owned(),
            "--adapter".into(),
            "web".into(),
            "--target".into(),
            url.clone(),
        ];
        args.extend(browser_args());
        let prepared = home.ok(&args.iter().map(String::as_str).collect::<Vec<_>>());
        let s = prepared["session"].as_str().unwrap();
        let evidence = PathBuf::from(prepared["evidence_dir"].as_str().unwrap());
        let seconds = std::env::var("QRACER_RECORDING_DURATION_SECS")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(8)
            .max(8);
        let mut began = std::time::Instant::now();
        if recording {
            home.ok(&[
                "record",
                "start",
                "--session",
                s,
                "--fps",
                "30",
                "--max-seconds",
                &seconds.to_string(),
            ]);
            began = std::time::Instant::now();
            home.fails(&["record", "start", "--session", s], 2, "invalid_args");
        }
        let mut times = Vec::new();
        for n in 1..=12 {
            let snap = home.ok(&["snapshot", "--session", s]);
            let add = must_ref(&snap["root"], "button", "Add item");
            let started = std::time::Instant::now();
            home.ok(&[
                "act",
                "--session",
                s,
                "--ref",
                &add,
                "--op",
                "press",
                "--expect",
                &format!("name=Item {n}"),
            ]);
            times.push(started.elapsed().as_micros() as u64);
        }
        times.sort();
        let mut resources: Vec<Value> = Vec::new();
        #[cfg(unix)]
        resources.push(common::recording_resources(&home));
        let timing = serde_json::json!({"recording":recording, "samples":times, "p95_us":times[11], "resources":resources});
        measurements.push(timing);
        if recording {
            let shot = home.ok(&["shot", "--session", s]);
            assert_eq!(shot["id"], "s1");
            home.ok(&[
                "record",
                "mark",
                "--session",
                s,
                "--kind",
                "sensitive-start",
            ]);
            home.fails(&["shot", "--session", s], 1, "permission_denied");
            // A synthetic secret typed and cleared inside the interval must
            // reach neither the original bundle nor its shared export.
            let snap = home.ok(&["snapshot", "--session", s]);
            let title = must_ref(&snap["root"], "textbox", "Title");
            home.ok(&[
                "act",
                "--session",
                s,
                "--ref",
                &title,
                "--op",
                "set-value",
                "--value",
                MARK,
            ]);
            let snap = home.ok(&["snapshot", "--session", s]);
            let title = must_ref(&snap["root"], "textbox", "Title");
            home.ok(&[
                "act",
                "--session",
                s,
                "--ref",
                &title,
                "--op",
                "set-value",
                "--value",
                "",
            ]);
            std::thread::sleep(Duration::from_millis(250));
            home.ok(&["record", "mark", "--session", s, "--kind", "sensitive-end"]);
            home.ok(&[
                "record",
                "mark",
                "--session",
                s,
                "--label",
                "retry-observation",
            ]);
            let (wait_code, wait_reply) = home.json(&[
                "wait",
                "--session",
                s,
                "--expect",
                "name=missing-target",
                "--within",
                "150",
            ]);
            assert_eq!(wait_code, 1);
            assert_eq!(wait_reply["data"]["met"], false);
            let map = home.path().join("recording-map");
            std::fs::create_dir_all(map.join("features")).unwrap();
            std::fs::create_dir_all(map.join("scenes")).unwrap();
            std::fs::write(map.join("qracer.toml"), "schema_version = 1\n").unwrap();
            std::fs::write(map.join("features/README.md"), "# Recording fixture\n\nPreconditions: the isolated Notes fixture is open.\n\n| id | title |\n|---|---|\n| recording | Recording |\n").unwrap();
            std::fs::write(map.join("features/recording.md"), "+++\nschema_version = 1\nid = \"recording\"\ntitle = \"Recording\"\nsurfaces = [\"web\"]\nscenes = [\"recording.basic\"]\n+++\n\n# Recording\n\n## 하위 기능\n\nCounter recording.\n\n## 진입 경로\n\nOpen the Notes fixture.\n\n## 조작 방법\n\nPress Add item.\n\n## 함정\n\nUse synthetic data only.\n").unwrap();
            std::fs::write(map.join("scenes/recording.basic.toml"), "schema_version = 2\nid = \"recording.basic\"\nfeature = \"recording\"\nadapter = \"web\"\n[[steps]]\nop = \"act\"\nfind = { role = \"button\", name = \"Add item\" }\naction = \"press\"\nexpect = { find = { name = \"Item 13\" }, state = \"exists\" }\n[[steps]]\nop = \"shot\"\n").unwrap();
            home.ok(&[
                "map",
                "--root",
                map.to_str().unwrap(),
                "run",
                "recording.basic",
                "--session",
                s,
            ]);
            let mut phases = Vec::new();
            let mut checkpoint = 0;
            let checkpoints = [(seconds / 2, 14, "middle"), (seconds - 1, 15, "end")];
            while began.elapsed() < Duration::from_secs(seconds) {
                if checkpoint < checkpoints.len()
                    && began.elapsed().as_secs() >= checkpoints[checkpoint].0
                {
                    let (_, count, label) = checkpoints[checkpoint];
                    home.ok(&["record", "mark", "--session", s, "--label", label]);
                    let snap = home.ok(&["snapshot", "--session", s]);
                    let add = must_ref(&snap["root"], "button", "Add item");
                    let result = home.ok(&[
                        "act",
                        "--session",
                        s,
                        "--ref",
                        &add,
                        "--op",
                        "press",
                        "--expect",
                        &format!("name=Item {count}"),
                    ]);
                    let png = home.ok(&["shot", "--session", s]);
                    phases.push(serde_json::json!({"phase":label, "at_ms":began.elapsed().as_millis(), "verification":result["verification"], "png":png["id"]}));
                    checkpoint += 1;
                    continue;
                }
                let next = checkpoints.get(checkpoint).map(|p| p.0).unwrap_or(seconds);
                std::thread::sleep(
                    Duration::from_secs(next)
                        .saturating_sub(began.elapsed())
                        .min(Duration::from_secs(30)),
                );
                #[cfg(unix)]
                resources.push(common::recording_resources(&home));
            }
            let cleaned = home.ok(&["cleanup", "--session", s]);
            let summary = &cleaned["sessions"][0]["recording"];
            common::retain_recording(
                &home,
                &evidence,
                "web",
                &serde_json::json!({"latency":measurements, "summary":summary, "resource_samples":resources, "content_changes":phases}),
            );
            assert_eq!(summary["state"], "complete", "{summary:#}");
            assert!(
                summary["playback_validation"]["first_middle_last_decode"] == true,
                "{summary:#}"
            );
            assert!(
                (summary["duration_ms"].as_u64().unwrap() as i64 - seconds as i64 * 1000).abs()
                    <= 250
            );
            assert_manifest_matches(&evidence);
            let raw = std::fs::read_to_string(evidence.join("recordings/timeline.jsonl")).unwrap();
            assert!(raw.contains("protected"));
            assert!(raw.contains("recording.basic"));
            assert!(raw.contains("wait_begin"));
            assert!(raw.contains("mousePressed"));
            assert!(!raw.contains("missing-target"));
            common::verify_recording_playback(&home, &evidence);
            let shared = home.path().join("playback");
            assert!(shared.join("review.html").is_file());
            assert_eq!(
                files_containing(&evidence, MARK),
                Vec::<PathBuf>::new(),
                "original"
            );
            assert_eq!(
                files_containing(&shared, MARK),
                Vec::<PathBuf>::new(),
                "shared export"
            );
            assert!(
                !files_containing(&shared, "recording.basic").is_empty(),
                "control: the export carries the scene steps the scan reads"
            );
        } else {
            home.ok(&["cleanup", "--session", s]);
        }
    }
}

#[cfg(unix)]
#[test]
fn web_recording_recovers_fragments_after_its_own_daemon_is_killed() {
    if !web::enabled("web_recording_recovers_fragments_after_its_own_daemon_is_killed") {
        return;
    }
    let _serial = web::SERIAL.blocking_lock();
    let home = TestHome::new();
    let url = web::serve_fixtures();
    let mut args = vec![
        "prepare".to_owned(),
        "--adapter".into(),
        "web".into(),
        "--target".into(),
        url,
    ];
    args.extend(browser_args());
    let prepared = home.ok(&args.iter().map(String::as_str).collect::<Vec<_>>());
    let s = prepared["session"].as_str().unwrap();
    let evidence = PathBuf::from(prepared["evidence_dir"].as_str().unwrap());
    home.ok(&["record", "start", "--session", s, "--max-seconds", "20"]);
    std::thread::sleep(Duration::from_millis(2200));
    let daemon = home.ok(&["daemon", "status"])["pid"].as_u64().unwrap() as i32;
    assert_eq!(unsafe { libc::kill(daemon, libc::SIGKILL) }, 0);
    assert!(common::wait_until(Duration::from_secs(5), || {
        !common::pid_alive(daemon as u32)
    }));
    std::thread::sleep(Duration::from_millis(300));
    let original = qracer_core::evidence::manifest::sha256_file(
        &evidence.join("recordings/review.partial.mp4"),
    )
    .unwrap();
    let dest = home.path().join("recovered");
    let result = home.ok(&[
        "record",
        "recover",
        "--bundle",
        evidence.to_str().unwrap(),
        "--out",
        dest.to_str().unwrap(),
    ]);
    assert_eq!(result["state"], "partial");
    assert_eq!(result["verification"], "not_promotable");
    assert_eq!(
        original,
        qracer_core::evidence::manifest::sha256_file(
            &evidence.join("recordings/review.partial.mp4")
        )
        .unwrap()
    );
    if let Some(root) = std::env::var_os("QRACER_RECORDING_REPORT_DIR") {
        let retained = PathBuf::from(root).join(format!("interrupted-{s}"));
        qracer_daemon::private::create_dir_all(&retained).unwrap();
        std::fs::copy(
            evidence.join("recordings/review.partial.mp4"),
            retained.join("original.partial.mp4"),
        )
        .unwrap();
        std::fs::write(
            retained.join("original-hash.json"),
            serde_json::to_vec_pretty(
                &serde_json::json!({"bytes":original.0, "sha256":original.1}),
            )
            .unwrap(),
        )
        .unwrap();
        std::fs::copy(
            dest.join("recovered.partial.mp4"),
            retained.join("recovered.partial.mp4"),
        )
        .unwrap();
        std::fs::copy(
            evidence.join("recordings/timeline.jsonl"),
            retained.join("timeline.jsonl"),
        )
        .unwrap();
        std::fs::write(
            retained.join("recovery.json"),
            serde_json::to_vec_pretty(&result).unwrap(),
        )
        .unwrap();
    }
    home.ok(&["prepare", "--adapter", "web", "--target", "about:blank"]);
    home.ok(&["cleanup", "--all"]);
}

/// `--browser-path <QRACER_TEST_BROWSER>` when that is set.
fn browser_args() -> Vec<String> {
    web::browser_override()
        .map(|path| vec!["--browser-path".to_owned(), path.display().to_string()])
        .unwrap_or_default()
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

/// `--user-data-dir` of the running qracer Chrome, from its command line.
fn running_profile() -> PathBuf {
    let found = web::processes_matching(CHROME);
    let arg = found
        .split_whitespace()
        .find_map(|word| word.strip_prefix("--user-data-dir="))
        .unwrap_or_else(|| panic!("no qracer Chrome running: {found:?}"));
    PathBuf::from(arg)
}

#[test]
fn web_session_from_the_cli_records_console_and_cleans_up() {
    if !web::enabled("web_session_from_the_cli_records_console_and_cleans_up") {
        return;
    }
    let _serial = web::SERIAL.blocking_lock();
    let base = web::serve_fixtures();
    let home = TestHome::new();
    // A web adapter registered in the user config under its own name.
    let browser = web::browser_override()
        .map(|p| format!("browser_path = {:?}\n", p.display().to_string()))
        .unwrap_or_default();
    home.user_config(&format!(
        "schema_version = 1\n[adapters.site]\nkind = \"web\"\ntimeout_ms = 15000\n{browser}"
    ));

    let prepared = home.ok(&["prepare", "--adapter", "site", "--target", &base]);
    assert_eq!(prepared["adapter"]["name"], "site");
    assert_eq!(prepared["target"]["identity"], base.as_str());
    let session = prepared["session"].as_str().unwrap().to_owned();
    let s = session.as_str();
    let evidence = PathBuf::from(prepared["evidence_dir"].as_str().unwrap());
    let caps = &prepared["adapter"]["capabilities"]["actions"];
    assert_eq!(caps["press"]["input_class"], "semantic");
    assert_eq!(caps["click"]["input_class"], "targeted-input");
    let profile = running_profile();
    assert!(profile.is_dir());

    let snap = home.ok(&["snapshot", "--session", s]);
    let add = must_ref(&snap["root"], "button", "Add item");
    let acted = home.ok(&[
        "act",
        "--session",
        s,
        "--ref",
        &add,
        "--op",
        "press",
        "--expect",
        "name=Item 1",
    ]);
    assert_eq!(acted["input_class"], "semantic");
    assert_eq!(acted["expect"]["met"], true, "{acted:#}");

    // The press re-observed: the old ref is stale now.
    home.fails(
        &["act", "--session", s, "--ref", &add, "--op", "press"],
        1,
        "stale_ref",
    );
    let snap = home.ok(&["snapshot", "--session", s]);
    let title = must_ref(&snap["root"], "textbox", "Title");
    let typed = home.ok(&[
        "act",
        "--session",
        s,
        "--ref",
        &title,
        "--op",
        "set-value",
        "--value",
        "hello",
        "--expect",
        "role=textbox",
        "--expect",
        "value=hello",
    ]);
    assert_eq!(typed["expect"]["met"], true, "{typed:#}");

    let out = home.path().join("page.png");
    let shot = home.ok(&["shot", "--session", s, "--out", out.to_str().unwrap()]);
    assert!(shot["bytes"].as_u64().unwrap() > 100, "{shot:#}");
    assert!(std::fs::read(&out).unwrap().starts_with(b"\x89PNG"));

    let cleaned = home.ok(&["cleanup", "--session", s]);
    let released = cleaned["sessions"][0]["released"].to_string();
    assert!(released.contains("browser process group"), "{released}");
    assert!(
        released.contains(&profile.display().to_string()),
        "{released}"
    );
    assert!(
        !profile.exists(),
        "profile {} left behind",
        profile.display()
    );
    let left = web::wait_no_processes(CHROME, Duration::from_secs(5));
    assert!(left.is_empty(), "Chrome left after cleanup: {left}");

    let recorded = steps(&evidence);
    let console_of = |op: &str| -> String {
        recorded
            .iter()
            .filter(|r| r["op"] == op)
            .map(|r| r["diagnostics"]["console"].to_string())
            .collect()
    };
    assert!(
        console_of("prepare").contains("fixture loaded"),
        "{recorded:#?}"
    );
    assert!(console_of("act").contains("added item 1"), "{recorded:#?}");
    let act = recorded.iter().find(|r| r["op"] == "act").unwrap();
    assert_eq!(act["target"]["adapter"], "site");
    assert_eq!(act["input_class"], "semantic");
    assert_manifest_matches(&evidence);
}

#[test]
fn daemon_stop_ends_the_browser_of_an_open_web_session() {
    if !web::enabled("daemon_stop_ends_the_browser_of_an_open_web_session") {
        return;
    }
    let _serial = web::SERIAL.blocking_lock();
    let base = web::serve_fixtures();
    let home = TestHome::new();
    let mut args = vec!["prepare", "--adapter", "web", "--target", &base];
    let browser = browser_args();
    args.extend(browser.iter().map(String::as_str));
    home.ok(&args);
    let profile = running_profile();

    let stopped = home.ok(&["daemon", "stop"]);
    assert_eq!(stopped["stopped"], true, "{stopped:#}");
    let left = web::wait_no_processes(CHROME, Duration::from_secs(10));
    assert!(left.is_empty(), "Chrome left after daemon stop: {left}");
    assert!(
        !profile.exists(),
        "profile {} left behind",
        profile.display()
    );
}

#[test]
fn web_options_are_refused_for_other_adapters() {
    // Refused before any browser starts, so this runs without the gate.
    let home = TestHome::new();
    for flag in [
        vec!["--headful"],
        vec!["--browser-path", "/bin/sh"],
        vec!["--connect", "http://127.0.0.1:9"],
    ] {
        let mut args = vec!["prepare", "--adapter", "fake"];
        args.extend(flag.iter().copied());
        let error = home.fails(&args, 2, "invalid_args");
        assert!(
            error["message"]
                .as_str()
                .unwrap()
                .contains("web adapter only"),
            "{flag:?}: {error:#}"
        );
    }
    home.cmd()
        .args([
            "prepare",
            "--adapter",
            "web",
            "--connect",
            "http://127.0.0.1:9",
            "--headful",
        ])
        .assert()
        .code(2);
}

#[test]
fn headful_is_refused_for_a_web_adapter_that_connects() {
    // Refused before anything connects, so this runs without the gate.
    let home = TestHome::new();
    home.user_config(
        "schema_version = 1\n[adapters.remote]\nkind = \"web\"\nmode = \"connect\"\ncdp_url = \"http://127.0.0.1:9\"\n",
    );
    let error = home.fails(
        &[
            "prepare",
            "--adapter",
            "remote",
            "--target",
            "about:blank",
            "--headful",
        ],
        2,
        "invalid_args",
    );
    let message = error["message"].as_str().unwrap();
    assert!(message.contains("--headful"), "{error:#}");
    assert!(message.contains("connect"), "{error:#}");
    // --browser-path turns the same adapter into a launching one, so
    // --headful is accepted with it (checked without starting a browser:
    // the path does not exist).
    let error = home.fails(
        &[
            "prepare",
            "--adapter",
            "remote",
            "--target",
            "about:blank",
            "--headful",
            "--browser-path",
            "/nonexistent/chrome",
        ],
        1,
        "adapter_failed",
    );
    assert!(
        !error["message"].as_str().unwrap().contains("--headful"),
        "{error:#}"
    );
}

#[cfg(unix)]
#[test]
fn the_next_daemon_ends_the_browser_of_a_killed_daemon() {
    if !web::enabled("the_next_daemon_ends_the_browser_of_a_killed_daemon") {
        return;
    }
    let _serial = web::SERIAL.blocking_lock();
    let base = web::serve_fixtures();
    let home = TestHome::new();
    let mut args = vec!["prepare", "--adapter", "web", "--target", &base];
    let browser = browser_args();
    args.extend(browser.iter().map(String::as_str));
    let prepared = home.ok(&args);
    let session = prepared["session"].as_str().unwrap().to_owned();
    let profile = running_profile();
    let owned = home.owned_entries();
    assert_eq!(owned.len(), 1, "{owned:?}");
    assert_eq!(owned[0]["kind"], "web");
    assert_eq!(owned[0]["group"], true);
    assert_eq!(owned[0]["temp_dirs"][0], profile.display().to_string());

    home.kill_daemon();
    assert!(
        !web::processes_matching(CHROME).is_empty(),
        "Chrome must outlive a killed daemon"
    );

    // A fake session starts the next daemon without a browser.
    let next = home.ok(&["prepare", "--adapter", "fake", "--target", "demo"]);
    let left = web::wait_no_processes(CHROME, Duration::from_secs(10));
    assert!(left.is_empty(), "Chrome left after recovery: {left}");
    assert!(!profile.exists(), "profile {} left", profile.display());
    let status = home.ok(&["daemon", "status"]);
    let recovered = &status["recovered"][0];
    assert_eq!(recovered["session"], session.as_str(), "{status:#}");
    assert!(
        recovered["outcome"] == "ended" || recovered["outcome"] == "killed",
        "{status:#}"
    );
    assert_eq!(recovered["temp_dirs"][0]["status"], "removed", "{status:#}");
    assert!(home.owned_entries().is_empty());
    home.ok(&["cleanup", "--session", next["session"].as_str().unwrap()]);
}

#[test]
fn web_screenshot_points_reach_the_tab_and_go_stale_after_a_scroll() {
    if !web::enabled("web_screenshot_points_reach_the_tab_and_go_stale_after_a_scroll") {
        return;
    }
    let _serial = web::SERIAL.blocking_lock();
    let base = web::serve_fixtures();
    let home = TestHome::new();
    let target = format!("{base}pad.html");
    let mut args = vec!["prepare", "--adapter", "web", "--target", &target];
    let browser = browser_args();
    args.extend(browser.iter().map(String::as_str));
    let prepared = home.ok(&args);
    let session = prepared["session"].as_str().unwrap().to_owned();
    let s = session.as_str();
    let caps = &prepared["adapter"]["capabilities"]["actions"];
    assert_eq!(caps["click"]["point"], true, "{caps:#}");
    assert_eq!(caps["hover"]["needs_foreground"], false, "{caps:#}");

    let out = home.path().join("pad.png");
    let shot = home.ok(&["shot", "--session", s, "--out", out.to_str().unwrap()]);
    assert_eq!(shot["scale"], 1.0, "{shot:#}");
    assert_eq!(shot["window"]["x"], 0.0, "{shot:#}");
    let id = shot["id"].as_str().unwrap().to_owned();
    let at = format!("{id}:170,80");
    let clicked = home.ok(&[
        "act",
        "--session",
        s,
        "--at",
        &at,
        "--op",
        "click",
        "--expect",
        "name=Pad: click 1",
        "--within",
        "3000",
    ]);
    assert_eq!(clicked["input_class"], "targeted-input", "{clicked:#}");
    assert_eq!(clicked["foreground_switched"], false, "{clicked:#}");
    assert_eq!(clicked["expect"]["met"], true, "{clicked:#}");
    assert_eq!(clicked["detail"]["at"]["x"], 170.0, "{clicked:#}");

    let snap = home.ok(&["snapshot", "--session", s]);
    let far = must_ref(&snap["root"], "button", "Far");
    home.ok(&[
        "act",
        "--session",
        s,
        "--ref",
        &far,
        "--op",
        "scroll-into-view",
    ]);
    let stale = home.fails(
        &["act", "--session", s, "--at", &at, "--op", "click"],
        1,
        "stale_ref",
    );
    assert_eq!(stale["details"]["reason"], "window_moved", "{stale:#}");
    home.ok(&["cleanup", "--session", s]);
    let left = web::wait_no_processes(CHROME, Duration::from_secs(5));
    assert!(left.is_empty(), "Chrome left after cleanup: {left}");
}
