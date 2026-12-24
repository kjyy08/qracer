//! `qracer sandbox` and `qracer profile cache`: sandboxes of trusted
//! profiles run by the daemon, their caches, and what is left after the
//! daemon is killed.
#![cfg(unix)]

mod common;

use std::path::{Path, PathBuf};
use std::time::Duration;

use common::{TestHome, pid_alive, wait_until};
use sha2::{Digest, Sha256};

const TEMPLATE: &str = r#"schema_version = 1
platforms = ["macos", "linux"]
adapter = "fake"

[ports.api]

[caches.tools]
verify_paths = ["bin/tool"]

[caches.tools.prepare]
command = ["/bin/sh", "-c", "mkdir -p \"$0/bin\" && echo tool > \"$0/bin/tool\"", "${cache.staging_dir}"]

[services.db]
command = ["/bin/sh", "-c", "echo $$ > \"$0\"; exec /bin/sleep 60", "${workspace}/db-${sandbox.id}.pid"]

[services.api]
depends_on = ["db"]
command = ["/bin/sh", "-c", "echo $$ > \"$0\"; echo api up; exec /bin/sleep 60", "${workspace}/api-${sandbox.id}.pid"]
"#;

fn s(path: &Path) -> &str {
    path.to_str().unwrap()
}

/// A home with profile `app` trusted from a template in its workspace.
fn trusted(home: &TestHome) -> PathBuf {
    trusted_with(home, TEMPLATE)
}

fn trusted_with(home: &TestHome, template_text: &str) -> PathBuf {
    let workspace = home.path().join("work");
    let dir = workspace.join("qracer/profiles");
    std::fs::create_dir_all(&dir).unwrap();
    let template = dir.join("app.toml");
    std::fs::write(&template, template_text).unwrap();
    home.user_config("schema_version = 1\n[profile_trust]\nallow_noninteractive_sha256 = true\n");
    let hash: String = Sha256::digest(template_text.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    home.ok(&["profile", "trust", s(&template), "--sha256", &hash]);
    workspace
}

fn pids(workspace: &Path, id: &str) -> Vec<u32> {
    ["db", "api"]
        .iter()
        .map(|name| {
            std::fs::read_to_string(workspace.join(format!("{name}-{id}.pid")))
                .unwrap()
                .trim()
                .parse()
                .unwrap()
        })
        .collect()
}

#[test]
fn a_sandbox_runs_from_up_to_down() {
    let home = TestHome::new();
    let workspace = trusted(&home);
    let up = home.ok(&[
        "sandbox",
        "up",
        "app",
        "--workspace",
        s(&workspace),
        "--label",
        "first",
    ]);
    let id = up["id"].as_str().unwrap().to_owned();
    assert_eq!(up["state"], "ready");
    assert_eq!(up["label"], "first");
    assert_eq!(up["caches"][0]["status"], "prepared");
    let run_dir = PathBuf::from(up["run_dir"].as_str().unwrap());
    assert!(run_dir.starts_with(home.home().join("sandboxes")));
    let processes = pids(&workspace, &id);
    assert!(processes.iter().all(|pid| pid_alive(*pid)));

    let list = home.ok(&["sandbox", "list"]);
    assert_eq!(list["sandboxes"][0]["id"], id.as_str());
    let status = home.ok(&["sandbox", "status", &id]);
    assert_eq!(status["services"][1]["id"], "api");
    let logs = home.ok(&["sandbox", "logs", &id, "--service", "api"]);
    assert_eq!(logs["logs"][0]["text"], "api up");
    let daemon = home.ok(&["daemon", "status"]);
    assert_eq!(daemon["sandboxes"][0]["id"], id.as_str());

    let down = home.ok(&["sandbox", "down", &id]);
    assert_eq!(
        down["sandboxes"][0]["stopped"],
        serde_json::json!(["service:api", "service:db"])
    );
    assert!(processes.iter().all(|pid| !pid_alive(*pid)));
    assert!(!run_dir.exists());
    assert!(home.owned_entries().is_empty());
    let error = home.fails(&["sandbox", "status", &id], 1, "sandbox_not_found");
    assert_eq!(error["details"]["sandbox"], id.as_str());
}

/// Harm if it fails: two agents that start sandboxes at the same moment
/// get the same port or directory and corrupt each other's run.
#[test]
fn sandboxes_started_at_once_do_not_conflict() {
    let home = TestHome::new();
    let workspace = trusted(&home);
    home.ok(&["sandbox", "list"]);
    let ups: Vec<_> = (0..2)
        .map(|_| {
            let mut command = home.std_command();
            command.args([
                "--json",
                "sandbox",
                "up",
                "app",
                "--workspace",
                s(&workspace),
            ]);
            std::thread::spawn(move || command.output().unwrap())
        })
        .collect();
    let replies: Vec<serde_json::Value> = ups
        .into_iter()
        .map(|t| {
            let output = t.join().unwrap();
            serde_json::from_slice(&output.stdout).unwrap_or_else(|_| panic!("{output:?}"))
        })
        .collect();
    for reply in &replies {
        assert_eq!(reply["ok"], true, "{reply}");
    }
    let (a, b) = (&replies[0]["data"], &replies[1]["data"]);
    assert_ne!(a["ports"]["api"], b["ports"]["api"]);
    assert_ne!(a["run_dir"], b["run_dir"]);
    let mut statuses = [
        a["caches"][0]["status"].clone(),
        b["caches"][0]["status"].clone(),
    ];
    statuses.sort_by_key(|s| s.to_string());
    assert_eq!(
        statuses,
        [serde_json::json!("hit"), serde_json::json!("prepared")]
    );
    let down = home.ok(&["sandbox", "down", "--all"]);
    assert_eq!(down["sandboxes"].as_array().unwrap().len(), 2);
}

/// Harm if it fails: after the daemon is killed its services keep running
/// and holding ports, and the sandbox directory stays forever.
#[test]
fn the_next_daemon_ends_what_a_killed_one_left() {
    let home = TestHome::new();
    let workspace = trusted(&home);
    let up = home.ok(&["sandbox", "up", "app", "--workspace", s(&workspace)]);
    let id = up["id"].as_str().unwrap().to_owned();
    let run_dir = PathBuf::from(up["run_dir"].as_str().unwrap());
    let processes = pids(&workspace, &id);
    assert_eq!(
        home.owned_entries().len(),
        3,
        "the directory and two services"
    );
    home.kill_daemon();
    assert!(processes.iter().all(|pid| pid_alive(*pid)));

    // Any command starts a new daemon, which first ends what was recorded.
    let list = home.ok(&["sandbox", "list"]);
    assert!(list["sandboxes"].as_array().unwrap().is_empty());
    let status = home.ok(&["daemon", "status"]);
    let recovered = status["recovered"].as_array().unwrap();
    assert_eq!(recovered.len(), 3, "{status}");
    assert!(
        wait_until(Duration::from_secs(10), || processes
            .iter()
            .all(|pid| !pid_alive(*pid))),
        "{status}"
    );
    assert!(!run_dir.exists(), "{status}");
    assert!(home.owned_entries().is_empty());
}

#[test]
fn caches_can_be_warmed_inspected_and_pruned() {
    let home = TestHome::new();
    let workspace = trusted(&home);
    let status = home.ok(&[
        "profile",
        "cache",
        "status",
        "app",
        "--workspace",
        s(&workspace),
    ]);
    assert_eq!(status["profiles"][0]["caches"][0]["ready"], false);
    let warm = home.ok(&[
        "profile",
        "cache",
        "warm",
        "app",
        "--workspace",
        s(&workspace),
    ]);
    assert_eq!(warm["caches"][0]["status"], "prepared");
    let fingerprint = warm["caches"][0]["fingerprint"]
        .as_str()
        .unwrap()
        .to_owned();
    let status = home.ok(&[
        "profile",
        "cache",
        "status",
        "app",
        "--workspace",
        s(&workspace),
    ]);
    assert_eq!(status["profiles"][0]["caches"][0]["ready"], true);

    let up = home.ok(&["sandbox", "up", "app", "--workspace", s(&workspace)]);
    assert_eq!(up["caches"][0]["status"], "hit");
    assert_eq!(up["caches"][0]["fingerprint"], fingerprint.as_str());
    let id = up["id"].as_str().unwrap().to_owned();
    home.ok(&["sandbox", "down", &id, "--keep-logs"]);
    let list = home.ok(&["sandbox", "list", "--all"]);
    assert_eq!(list["kept"][0]["id"], id.as_str());
    let pruned = home.ok(&["sandbox", "prune", "--older-than", "0"]);
    assert_eq!(pruned["removed"].as_array().unwrap().len(), 1);

    let prune = home.ok(&[
        "profile",
        "cache",
        "prune",
        "--keep",
        "0",
        "--workspace",
        s(&workspace),
    ]);
    assert!(
        prune["removed"].as_array().unwrap().is_empty(),
        "the current entry stays"
    );
}

fn prepare_record(prepared: &serde_json::Value) -> serde_json::Value {
    let steps = Path::new(prepared["evidence_dir"].as_str().unwrap()).join("steps.jsonl");
    let text = std::fs::read_to_string(steps).unwrap();
    let record: serde_json::Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
    assert_eq!(record["op"], "prepare");
    record
}

/// A profile whose app is the fake adapter's "demo" target, with preflight
/// checks of a setup file and of an HTTP status the test serves.
fn session_template() -> String {
    format!(
        "{TEMPLATE}\n[vars]\nstatus_port = \"1\"\n\n[setup.marker]\ncommand = [\"/usr/bin/touch\", \"${{sandbox.run_dir}}/setup.txt\"]\n\n[app]\ntarget_template = '\"demo\"'\n\n[preflight]\nfiles = [\"${{sandbox.run_dir}}/setup.txt\"]\nhttp = [{{ url = \"http://127.0.0.1:${{vars.status_port}}/health\", expect_status = [200] }}]\n"
    )
}

/// Answers every HTTP request with 200 until the test ends.
fn serve_status() -> u16 {
    serve_status_after(Duration::ZERO)
}

/// Answers every HTTP request with 200 after `delay`, one at a time.
fn serve_status_after(delay: Duration) -> u16 {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut buffer = [0u8; 1024];
            let _ = stream.read(&mut buffer);
            std::thread::sleep(delay);
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        }
    });
    port
}

/// Harm if it fails: a session's sandbox outlives its cleanup, leaving
/// services running and ports held after every QA run.
#[test]
fn prepare_with_a_profile_owns_a_sandbox_until_cleanup() {
    let home = TestHome::new();
    let workspace = trusted_with(&home, &session_template());
    let port = serve_status().to_string();
    let var = format!("status_port={port}");
    let data = home.ok(&[
        "prepare",
        "--profile",
        "app",
        "--workspace",
        s(&workspace),
        "--var",
        &var,
    ]);
    let session = data["session"].as_str().unwrap().to_owned();
    assert_eq!(data["adapter"]["name"], "fake");
    assert_eq!(data["sandbox"]["ownership"], "session");
    assert_eq!(data["sandbox"]["sessions"][0], session.as_str());
    assert_eq!(
        data["preflight"]["status"], "passed",
        "{}",
        data["preflight"]
    );
    assert_eq!(data["preflight"]["http"][0]["http_status"], 200);
    assert_eq!(data["preflight"]["files"][0]["status"], "passed");
    let id = data["sandbox"]["id"].as_str().unwrap().to_owned();
    assert_eq!(
        prepare_record(&data)["request"]["sandbox"],
        serde_json::json!({"id": id, "profile": "app", "ownership": "session"})
    );
    let run_dir = PathBuf::from(data["sandbox"]["run_dir"].as_str().unwrap());
    let processes = pids(&workspace, &id);
    assert!(processes.iter().all(|pid| pid_alive(*pid)));
    let error = home.fails(&["prepare", "--sandbox", &id], 2, "invalid_args");
    assert_eq!(error["details"]["reason"], "sandbox_owned_by_session");

    let cleanup = home.ok(&["cleanup", "--session", &session]);
    assert_eq!(
        cleanup["sessions"][0]["sandbox"]["stopped"],
        serde_json::json!(["service:api", "service:db"])
    );
    assert!(
        processes.iter().all(|pid| !pid_alive(*pid)),
        "no orphan service"
    );
    assert!(!run_dir.exists());
    assert!(home.owned_entries().is_empty());
    assert!(
        home.ok(&["sandbox", "list"])["sandboxes"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

/// Harm if it fails: closing one session stops a sandbox other runs share,
/// or a session opens with the wrong adapter for the sandbox.
#[test]
fn prepare_on_a_shared_sandbox_leaves_it_running() {
    let home = TestHome::new();
    let workspace = trusted_with(&home, &session_template());
    let port = serve_status().to_string();
    let var = format!("status_port={port}");
    let up = home.ok(&[
        "sandbox",
        "up",
        "app",
        "--workspace",
        s(&workspace),
        "--var",
        &var,
    ]);
    let id = up["id"].as_str().unwrap().to_owned();
    let data = home.ok(&["prepare", "--sandbox", &id]);
    let session = data["session"].as_str().unwrap().to_owned();
    assert_eq!(data["sandbox"]["ownership"], "explicit");
    assert_eq!(
        prepare_record(&data)["request"]["sandbox"],
        serde_json::json!({"id": id, "profile": "app", "ownership": "explicit"})
    );
    assert_eq!(
        data["preflight"]["status"], "passed",
        "{}",
        data["preflight"]
    );
    let cleanup = home.ok(&["cleanup", "--session", &session]);
    assert!(cleanup["sessions"][0]["sandbox"].is_null());
    let status = home.ok(&["sandbox", "status", &id]);
    assert_eq!(status["state"], "ready");
    assert!(status["sessions"].as_array().unwrap().is_empty());

    let error = home.fails(
        &["prepare", "--sandbox", &id, "--adapter", "web"],
        2,
        "invalid_args",
    );
    assert_eq!(error["details"]["reason"], "adapter_mismatch");
    home.ok(&["sandbox", "down", &id]);
}

/// Harm if it fails: a prepare that cannot open its session leaves the
/// sandbox it started running with nobody to stop it.
#[test]
fn a_failed_profile_prepare_leaves_nothing_running() {
    let home = TestHome::new();
    let workspace = trusted_with(&home, &session_template());
    let error = home.fails(
        &[
            "prepare",
            "--profile",
            "app",
            "--workspace",
            s(&workspace),
            "--adapter",
            "web",
        ],
        2,
        "invalid_args",
    );
    assert_eq!(error["details"]["reason"], "adapter_mismatch");
    let id = error["details"]["sandbox"].as_str().unwrap().to_owned();
    assert_eq!(
        error["details"]["sandbox_down"]["stopped"],
        serde_json::json!(["service:api", "service:db"])
    );
    assert!(pids(&workspace, &id).iter().all(|pid| !pid_alive(*pid)));

    let broken = session_template().replace(
        "echo api up; exec /bin/sleep 60",
        "echo api is broken; exit 4",
    );
    let workspace = trusted_with(&home, &broken);
    let error = home.fails(
        &["prepare", "--profile", "app", "--workspace", s(&workspace)],
        1,
        "sandbox_failed",
    );
    assert_eq!(error["details"]["step"], "service:api");
    let status = home.ok(&["daemon", "status"]);
    assert!(
        status["sessions"].as_array().is_none_or(Vec::is_empty),
        "{status}"
    );
    assert!(
        status["sandboxes"].as_array().is_none_or(Vec::is_empty),
        "{status}"
    );
    assert!(home.owned_entries().is_empty());
}

/// Harm if it fails: a project's default_profile is ignored (its sandbox
/// never starts) or overrides an adapter asked for by name.
#[test]
fn default_profile_starts_a_sandbox_unless_an_adapter_is_named() {
    let home = TestHome::new();
    let workspace = trusted_with(&home, &session_template());
    let root = workspace.join("qracer");
    std::fs::write(
        root.join("qracer.toml"),
        "schema_version = 1\ndefault_profile = \"app\"\ndefault_adapter = \"fake\"\n",
    )
    .unwrap();
    let port = serve_status().to_string();
    let var = format!("status_port={port}");
    let data = home.ok(&[
        "prepare",
        "--root",
        s(&root),
        "--workspace",
        s(&workspace),
        "--var",
        &var,
    ]);
    assert_eq!(data["sandbox"]["profile"], "app");
    home.ok(&["cleanup", "--session", data["session"].as_str().unwrap()]);

    let plain = home.ok(&[
        "prepare",
        "--root",
        s(&root),
        "--adapter",
        "fake",
        "--target",
        "demo",
    ]);
    assert!(plain["sandbox"].is_null());
    home.ok(&["cleanup", "--session", plain["session"].as_str().unwrap()]);
    let error = home.fails(
        &[
            "prepare",
            "--root",
            s(&root),
            "--adapter",
            "fake",
            "--target",
            "demo",
            "--var",
            &var,
        ],
        2,
        "invalid_args",
    );
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains("need --profile")
    );
    assert!(
        home.ok(&["sandbox", "list"])["sandboxes"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

/// Harm if it fails: a shared sandbox expires while prepare checks it, and
/// the new session points at services that are gone.
#[test]
fn a_shared_sandbox_does_not_expire_while_a_session_is_prepared_on_it() {
    let home = TestHome::new();
    let port = serve_status_after(Duration::from_millis(1250));
    let workspace = trusted_with(
        &home,
        &format!(
            "schema_version = 1\nplatforms = [\"macos\", \"linux\"]\nadapter = \"fake\"\n\n[app]\ntarget_template = '\"demo\"'\n\n[teardown]\nttl_secs = 1\n\n[preflight]\nhttp = [{{ url = \"http://127.0.0.1:{port}/a\" }}, {{ url = \"http://127.0.0.1:{port}/b\" }}]\n"
        ),
    );
    let up = home.ok(&["sandbox", "up", "app", "--workspace", s(&workspace)]);
    let id = up["id"].as_str().unwrap().to_owned();
    let data = home.ok(&["prepare", "--sandbox", &id]);
    assert_eq!(
        data["preflight"]["status"], "passed",
        "{}",
        data["preflight"]
    );
    let session = data["session"].as_str().unwrap().to_owned();
    let status = home.ok(&["sandbox", "status", &id]);
    assert_eq!(status["sessions"][0], session.as_str());
    home.ok(&["cleanup", "--session", &session]);
    assert!(wait_until(Duration::from_secs(5), || {
        home.ok(&["sandbox", "list"])["sandboxes"]
            .as_array()
            .unwrap()
            .is_empty()
    }));
}

/// Harm if it fails: a `warm --clean` that waited for a running sandbox
/// stores what the changed inputs build under the old fingerprint, and a
/// later sandbox of the old inputs runs the new tools.
#[test]
fn a_clean_warm_that_waited_stores_its_result_under_the_current_inputs() {
    let home = TestHome::new();
    let workspace = trusted_with(
        &home,
        "schema_version = 1\nplatforms = [\"macos\", \"linux\"]\nadapter = \"fake\"\n\n[caches.tools]\nverify_paths = [\"bin/tool\"]\nmount_mode = \"symlink-ro\"\n\n[caches.tools.prepare]\ncommand = [\"/bin/sh\", \"${workspace}/install.sh\", \"${cache.staging_dir}\"]\n",
    );
    let script = workspace.join("install.sh");
    let install = |word: &str| {
        std::fs::write(
            &script,
            format!(
                "mkdir -p \"$1/bin\" && echo {word} > \"$1/bin/tool\" && echo {word} >> \"$(dirname \"$0\")/runs.txt\"\n"
            ),
        )
        .unwrap()
    };
    let tool = |up: &serde_json::Value| {
        let run_dir = PathBuf::from(up["run_dir"].as_str().unwrap());
        std::fs::read_to_string(run_dir.join("caches/tools/bin/tool")).unwrap()
    };
    install("first");
    let up = home.ok(&["sandbox", "up", "app", "--workspace", s(&workspace)]);
    assert_eq!(tool(&up), "first\n");
    let first = up["caches"][0]["fingerprint"].as_str().unwrap().to_owned();

    let output = tempfile::NamedTempFile::new().unwrap();
    let mut warm = home
        .std_command()
        .args([
            "--json",
            "profile",
            "cache",
            "warm",
            "app",
            "--clean",
            "--workspace",
            s(&workspace),
        ])
        .stdin(std::process::Stdio::null())
        .stdout(output.reopen().unwrap())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(1500));
    install("second");
    home.ok(&["sandbox", "down", up["id"].as_str().unwrap()]);
    assert!(wait_until(Duration::from_secs(30), || matches!(
        warm.try_wait(),
        Ok(Some(_))
    )));
    let warmed: serde_json::Value =
        serde_json::from_slice(&std::fs::read(output.path()).unwrap()).unwrap();
    assert_eq!(warmed["ok"], true, "{warmed}");
    assert_ne!(
        warmed["data"]["caches"][0]["fingerprint"],
        first.as_str(),
        "{warmed}"
    );

    install("first");
    let again = home.ok(&["sandbox", "up", "app", "--workspace", s(&workspace)]);
    assert_eq!(again["caches"][0]["fingerprint"], first.as_str());
    assert_eq!(
        tool(&again),
        "first\n",
        "the entry of the first script keeps its result"
    );
    assert_eq!(
        std::fs::read_to_string(workspace.join("runs.txt")).unwrap(),
        "first\nsecond\n",
        "the waiting warm prepared the changed inputs once, and nothing else ran"
    );
    home.ok(&["sandbox", "down", again["id"].as_str().unwrap()]);
}

const INHERITING: &str = r#"schema_version = 1
platforms = ["macos", "linux"]
adapter = "fake"

[isolation]
inherit_env = ["PATH", "LC_ALL", "PROFILE_DECLARED_VAR"]

[services.api]
command = ["/bin/sh", "-c", "echo \"got=$PROFILE_DECLARED_VAR\"; exec /bin/sleep 60"]
"#;

/// Harm if it fails: a trusted profile names a variable its services need
/// in `[isolation] inherit_env`, and the daemon that starts them no longer
/// has it, so the service runs without it.
#[test]
fn a_trusted_profile_inherit_env_reaches_its_programs() {
    let home = TestHome::new().with_env("PROFILE_DECLARED_VAR", "yes");
    let workspace = trusted_with(&home, INHERITING);
    let up = home.ok(&["sandbox", "up", "app", "--workspace", s(&workspace)]);
    let id = up["id"].as_str().unwrap().to_owned();
    let logs = home.ok(&["sandbox", "logs", &id, "--service", "api"]);
    assert_eq!(logs["logs"][0]["text"], "got=yes");
    assert!(
        up["warnings"].as_array().is_none_or(Vec::is_empty),
        "{up:#}"
    );
    home.ok(&["sandbox", "down", &id]);
}

const LATE: &str = r#"schema_version = 1
platforms = ["macos", "linux"]
adapter = "fake"

[isolation]
inherit_env = ["PATH", "LC_ALL", "LATE_VAR"]

[services.api]
command = ["/bin/sh", "-c", "echo \"got=$LATE_VAR\"; exec /bin/sleep 60"]
"#;

/// Harm if it fails: a profile trusted while the daemon runs names a
/// variable the daemon did not get at start, and its service silently runs
/// without it.
#[test]
fn a_profile_trusted_after_the_daemon_started_warns_about_inherit_env() {
    let home = TestHome::new().with_env("LATE_VAR", "yes");
    home.prepare_fake("demo");
    assert!(home.daemon_pid().is_some());
    let workspace = trusted_with(&home, LATE);
    let up = home.ok(&["sandbox", "up", "app", "--workspace", s(&workspace)]);
    let warnings = up["warnings"].as_array().cloned().unwrap_or_default();
    assert_eq!(warnings.len(), 1, "{up:#}");
    assert_eq!(warnings[0]["code"], "inherit_env_unavailable");
    assert_eq!(
        warnings[0]["details"]["names"],
        serde_json::json!(["LATE_VAR"])
    );
    assert!(
        warnings[0]["hint"]
            .as_str()
            .unwrap()
            .contains("daemon stop")
    );
    let id = up["id"].as_str().unwrap().to_owned();
    home.ok(&["sandbox", "down", &id]);
}
