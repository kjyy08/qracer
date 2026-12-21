//! `qracer` with an external adapter registered in the user config
//! (`$QRACER_HOME/config.toml`), using the fixture executable built as an
//! example, and the refusal of adapter settings anywhere else.

mod common;

use std::path::PathBuf;

use common::{TestHome, assert_manifest_matches, steps};

fn fixture() -> PathBuf {
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_qracer"));
    let path = bin.parent().unwrap().join("examples").join(format!(
        "qracer-fake-external-adapter{}",
        std::env::consts::EXE_SUFFIX
    ));
    assert!(
        path.is_file(),
        "fixture not built at {}; examples are built by a plain `cargo test -p <crate>` or by `cargo build --examples`",
        path.display()
    );
    path
}

fn toml_string(path: &std::path::Path) -> String {
    format!("{:?}", path.display().to_string())
}

#[test]
fn external_adapter_from_user_config_runs_a_session() {
    let home = TestHome::new();
    home.user_config(&format!(
        "schema_version = 1\n\n[adapters.ext]\nkind = \"external\"\nprogram = {}\nargs = []\ntimeout_ms = 5000\n",
        toml_string(&fixture())
    ));
    // The project picks the registered adapter by name only.
    let root = home.path().join("project/qracer");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        root.join("qracer.toml"),
        "schema_version = 1\ndefault_adapter = \"ext\"\n",
    )
    .unwrap();
    let root_arg = root.to_str().unwrap();

    let prepared = home.ok(&["prepare", "--root", root_arg, "--target", "demo"]);
    assert_eq!(prepared["adapter"]["name"], "fake-external");
    let session = prepared["session"].as_str().unwrap().to_owned();
    let s = session.as_str();
    let evidence = PathBuf::from(prepared["evidence_dir"].as_str().unwrap());

    let snap = home.ok(&["snapshot", "--session", s]);
    assert_eq!(snap["root"]["children"][0]["ref"], "@1:e2");
    let acted = home.ok(&[
        "act",
        "--session",
        s,
        "--ref",
        "@1:e2",
        "--op",
        "press",
        "--expect",
        "name=count",
        "--expect",
        "value=1",
    ]);
    assert_eq!(acted["expect"]["met"], true);
    home.fails(
        &["act", "--session", s, "--ref", "@2:e9", "--op", "press"],
        1,
        "stale_ref",
    );
    home.ok(&["shot", "--session", s]);
    let cleaned = home.ok(&["cleanup", "--session", s]);
    assert_eq!(
        cleaned["sessions"][0]["released"][0],
        "fake external target"
    );

    let recorded = steps(&evidence);
    let act = recorded.iter().find(|r| r["op"] == "act").unwrap();
    assert_eq!(act["diagnostics"]["stderr"], "fake-external-adapter: act\n");
    assert_eq!(act["target"]["adapter"], "ext");
    assert_manifest_matches(&evidence);
}

#[test]
fn adapter_timeout_from_user_config_records_the_failure() {
    let home = TestHome::new();
    home.user_config(&format!(
        "schema_version = 1\n[adapters.slow]\nkind = \"external\"\nprogram = {}\nargs = [\"--mode\", \"hang\"]\ntimeout_ms = 2000\n",
        toml_string(&fixture())
    ));
    let prepared = home.ok(&["prepare", "--adapter", "slow"]);
    let session = prepared["session"].as_str().unwrap().to_owned();
    home.fails(&["snapshot", "--session", &session], 1, "timeout");
    let cleaned = home.ok(&["cleanup", "--session", &session]);
    let summary = &cleaned["sessions"][0]["summary"];
    assert_eq!(summary["returned"], "partial");
    assert_eq!(summary["evidence"], "missing");
    assert_eq!(summary["errors"]["timeout"], 1);
}

#[test]
fn relative_program_path_is_rejected() {
    let home = TestHome::new();
    home.user_config(
        "schema_version = 1\n[adapters.rel]\nkind = \"external\"\nprogram = \"bin/adapter\"\n",
    );
    let error = home.fails(&["prepare", "--adapter", "rel"], 2, "invalid_args");
    assert!(error["message"].as_str().unwrap().contains("absolute"));
}

/// A command that arrives while the daemon drains for shutdown starts a new
/// daemon once the old one has released its lock.
#[cfg(unix)]
#[test]
fn command_during_daemon_shutdown_starts_a_new_daemon() {
    use common::{pid_alive, wait_until};
    use std::time::Duration;

    let home = TestHome::new();
    home.user_config(&format!(
        "schema_version = 1\n[adapters.slow]\nkind = \"external\"\nprogram = {}\nargs = [\"--mode\", \"hang\"]\ntimeout_ms = 3000\n",
        toml_string(&fixture())
    ));
    let prepared = home.ok(&["prepare", "--adapter", "slow", "--target", "demo"]);
    let session = prepared["session"].as_str().unwrap().to_owned();
    let old = home.daemon_pid().unwrap();

    // An in-flight request (the adapter hangs until its 3 s timeout) keeps
    // the old daemon draining after `daemon stop`.
    let mut snapshot = home.std_command();
    snapshot.args(["--json", "snapshot", "--session", &session]);
    let snapshot = std::thread::spawn(move || snapshot.output().unwrap());
    std::thread::sleep(Duration::from_millis(500));
    let mut stop = home.std_command();
    stop.args(["--json", "daemon", "stop"]);
    let stop = std::thread::spawn(move || stop.output().unwrap());

    // Wait until the old daemon refuses connections but still holds its lock.
    let socket = home.home().join("run/qracer.sock");
    assert!(
        wait_until(Duration::from_secs(5), || {
            std::os::unix::net::UnixStream::connect(&socket).is_err()
        }),
        "the old daemon kept accepting"
    );
    assert!(pid_alive(old), "the old daemon should still be draining");

    let session2 = home.prepare_fake("demo");
    let new = home.daemon_pid().unwrap();
    assert_ne!(new, old);
    assert!(!pid_alive(old));
    assert_eq!(
        home.ok(&["daemon", "status"])["sessions"][0]["session"],
        session2.as_str()
    );

    let snapshot = snapshot.join().unwrap();
    assert_eq!(
        snapshot.status.code(),
        Some(1),
        "the hung snapshot times out"
    );
    assert!(stop.join().unwrap().status.success());
}

#[test]
fn refs_of_a_failed_snapshot_are_stale() {
    let home = TestHome::new();
    home.user_config(&format!(
        "schema_version = 1\n[adapters.failing]\nkind = \"external\"\nprogram = {}\nargs = [\"--mode\", \"fail\"]\n",
        toml_string(&fixture())
    ));
    let prepared = home.ok(&["prepare", "--adapter", "failing", "--target", "demo"]);
    let session = prepared["session"].as_str().unwrap().to_owned();
    let s = session.as_str();

    home.fails(&["snapshot", "--session", s], 1, "permission_denied");
    // Generation 1 was never observed: its refs must not reach the adapter.
    let error = home.fails(
        &["act", "--session", s, "--ref", "@1:e2", "--op", "press"],
        1,
        "stale_ref",
    );
    assert_eq!(error["details"]["snapshot_failed"], true, "{error:#}");
    home.fails(&["shot", "--session", s, "--ref", "@1:e2"], 1, "stale_ref");

    let cleaned = home.ok(&["cleanup", "--session", s]);
    let evidence = PathBuf::from(cleaned["sessions"][0]["evidence_dir"].as_str().unwrap());
    let codes: Vec<String> = steps(&evidence)
        .iter()
        .map(|step| {
            format!(
                "{}:{}",
                step["op"].as_str().unwrap(),
                step["result"]["error"]["code"].as_str().unwrap_or("ok")
            )
        })
        .collect();
    assert_eq!(
        codes,
        [
            "prepare:ok",
            "snapshot:permission_denied",
            "act:stale_ref",
            "shot:stale_ref",
            "cleanup:ok"
        ]
    );
}

/// A project file that registers an adapter is refused before anything runs,
/// by `prepare` (with or without --adapter) and by `map validate`.
#[test]
fn project_file_registering_an_adapter_is_refused() {
    let home = TestHome::new();
    let marker = home.path().join("ran");
    let root = home.path().join("project/qracer");
    std::fs::create_dir_all(root.join("features")).unwrap();
    std::fs::write(root.join("features/README.md"), "# map\n").unwrap();
    std::fs::write(
        root.join("qracer.toml"),
        format!(
            "schema_version = 1\ndefault_adapter = \"ext\"\n\n[adapters.ext]\nkind = \"external\"\nprogram = \"/bin/sh\"\nargs = [\"-c\", {}]\n",
            toml_string(&std::path::PathBuf::from(format!("touch '{}'", marker.display())))
        ),
    )
    .unwrap();
    let root_arg = root.to_str().unwrap();

    let error = home.fails(
        &["prepare", "--root", root_arg, "--target", "demo"],
        2,
        "untrusted_adapter_config",
    );
    let message = error["message"].as_str().unwrap();
    assert!(message.contains("$QRACER_HOME/config.toml"), "{message}");
    assert_eq!(error["details"]["reason"], "project_file");
    home.fails(
        &["prepare", "--root", root_arg, "--adapter", "fake"],
        2,
        "untrusted_adapter_config",
    );
    assert!(!marker.exists(), "the project's program must never run");

    let (code, value) = home.json(&["map", "validate", "--root", root_arg]);
    assert_eq!(code, 2, "{value:#}");
    let errors = value["error"]["details"]["errors"].as_array().unwrap();
    assert!(
        errors
            .iter()
            .any(|e| e["code"] == "untrusted_adapter_config"
                && e["file"] == "qracer.toml"
                && e["line"] == 4),
        "{errors:#?}"
    );
}

/// The user config is read only when it and QRACER_HOME are private to the user.
#[cfg(unix)]
#[test]
fn user_config_writable_by_others_is_refused() {
    use std::os::unix::fs::PermissionsExt;
    let home = TestHome::new();
    let path = home.user_config(&format!(
        "schema_version = 1\n[adapters.ext]\nkind = \"external\"\nprogram = {}\n",
        toml_string(&fixture())
    ));
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o666)).unwrap();
    let error = home.fails(
        &["prepare", "--adapter", "ext"],
        2,
        "untrusted_adapter_config",
    );
    assert_eq!(error["details"]["reason"], "writable_by_others");
    // Built-in adapters are refused too: the file could shadow their names.
    home.fails(
        &["prepare", "--adapter", "fake"],
        2,
        "untrusted_adapter_config",
    );

    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let session = home.ok(&["prepare", "--adapter", "ext", "--target", "demo"]);
    let id = session["session"].as_str().unwrap();
    home.ok(&["cleanup", "--session", id]);
}

#[test]
fn unregistered_adapter_name_is_an_error() {
    let home = TestHome::new();
    home.user_config(&format!(
        "schema_version = 1\n[adapters.ext]\nkind = \"external\"\nprogram = {}\n",
        toml_string(&fixture())
    ));
    let error = home.fails(&["prepare", "--adapter", "nope"], 2, "invalid_args");
    let message = error["message"].as_str().unwrap();
    assert!(message.contains("[adapters.nope]"), "{message}");
    assert!(message.contains("config.toml"), "{message}");
    assert_eq!(error["details"]["reason"], "unknown_adapter");
    assert_eq!(error["details"]["registered"], serde_json::json!(["ext"]));

    // default_adapter naming an unregistered adapter fails the same way.
    let root = home.path().join("p/qracer");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        root.join("qracer.toml"),
        "schema_version = 1\ndefault_adapter = \"missing\"\n",
    )
    .unwrap();
    let error = home.fails(
        &["prepare", "--root", root.to_str().unwrap()],
        2,
        "invalid_args",
    );
    assert_eq!(error["details"]["reason"], "unknown_adapter");

    // The old --adapter-config flag is gone.
    home.cmd()
        .args(["prepare", "--adapter", "ext", "--adapter-config", "x.toml"])
        .assert()
        .code(2);
}
