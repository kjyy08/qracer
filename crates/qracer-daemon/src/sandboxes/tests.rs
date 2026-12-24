use qracer_core::profile::trust::{Approval, TrustEntry, TrustLedger, sha256_hex};

use super::*;
use crate::daemon_env::allowed_names;

const PROFILE: &str = r#"
schema_version = 1
platforms = ["macos", "linux", "windows"]
adapter = "fake"

[vars]
greeting = "hi"

[ports.api]

[caches.tools]
verify_paths = ["bin/tool"]

[caches.tools.prepare]
command = ["/bin/sh", "-c", "/bin/sleep 0.3; mkdir -p \"$0/bin\" && echo tool > \"$0/bin/tool\" && echo run >> \"$1/cache-runs.txt\"", "${cache.staging_dir}", "${workspace}"]

[setup.marker]
command = ["/bin/sh", "-c", "echo set > \"$0\"", "${sandbox.run_dir}/setup.txt"]

[services.db]
command = ["/bin/sh", "-c", "echo $$ > \"$0\"; touch \"$1\"; exec /bin/sleep 60", "${workspace}/db-${sandbox.id}.pid", "${sandbox.run_dir}/db.ready"]
ready = { kind = "file", path = "${sandbox.run_dir}/db.ready", timeout_ms = 5000, interval_ms = 50 }

[services.api]
depends_on = ["db"]
command = ["/bin/sh", "-c", "echo $$ > \"$0\"; exec /bin/sleep 60", "${workspace}/api-${sandbox.id}.pid"]

[app]
target_template = '{"url": "http://127.0.0.1:${ports.api}", "greeting": "${vars.greeting}", "tools": "${caches.tools.dir}"}'
"#;

struct Fixture {
    _temp: tempfile::TempDir,
    home: Home,
    workspace: PathBuf,
    table: SandboxTable,
}

fn fixture(profile: &str) -> Fixture {
    let temp = tempfile::Builder::new().prefix("qs").tempdir().unwrap();
    let home = Home::new(temp.path().join("home"));
    home.ensure_dirs().unwrap();
    home.write_private(&home.profile_path("app"), profile.as_bytes())
        .unwrap();
    let workspace = std::fs::canonicalize(temp.path()).unwrap().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let table = SandboxTable::new(home.clone(), allowed_names(&home))
        .with_owned(Arc::new(OwnedLedger::new(home.owned_path())));
    Fixture {
        _temp: temp,
        home,
        workspace,
        table,
    }
}

fn params(fixture: &Fixture) -> SandboxUpParams {
    SandboxUpParams {
        profile: "app".into(),
        workspace: fixture.workspace.clone(),
        label: None,
        vars: BTreeMap::new(),
        clean_cache: Vec::new(),
        strict_template: false,
        keep_on_failure: false,
        ownership: SandboxOwnership::Explicit,
    }
}

fn alive(pid: u32) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    unsafe { libc::kill(pid as i32, 0) == 0 }
}

fn pid_in(path: &Path) -> u32 {
    std::fs::read_to_string(path)
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

fn sandbox_entries(home: &Home) -> Vec<crate::owned::Entry> {
    crate::owned::read(&home.owned_path())
        .unwrap()
        .into_iter()
        .filter(|e| e.sandbox.is_some())
        .collect()
}

/// Harm if it fails: two QA runs started together share a port, a
/// directory or a half-written cache and break each other.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_sandboxes_started_together_get_their_own_ports_and_directories() {
    let f = fixture(PROFILE);
    let (a, b) = tokio::join!(f.table.up(params(&f)), f.table.up(params(&f)));
    let (a, b) = (a.unwrap(), b.unwrap());
    assert_ne!(a.id, b.id);
    assert_ne!(a.ports["api"], b.ports["api"]);
    assert_ne!(a.run_dir, b.run_dir);
    let mut statuses = vec![a.caches[0].status.clone(), b.caches[0].status.clone()];
    statuses.sort();
    assert_eq!(statuses, ["hit", "prepared"]);
    assert_eq!(
        std::fs::read_to_string(f.workspace.join("cache-runs.txt")).unwrap(),
        "run\n"
    );
    for summary in [&a, &b] {
        assert_eq!(summary.state, SandboxState::Ready);
        assert_eq!(
            std::fs::read_to_string(summary.run_dir.join("setup.txt")).unwrap(),
            "set\n"
        );
        let tools = summary.run_dir.join("caches/tools");
        assert_eq!(
            std::fs::read_to_string(tools.join("bin/tool")).unwrap(),
            "tool\n"
        );
        assert_eq!(
            summary.target["url"],
            format!("http://127.0.0.1:{}", summary.ports["api"])
        );
        assert_eq!(summary.target["tools"], tools.display().to_string());
        assert_eq!(
            summary
                .services
                .iter()
                .map(|s| s.id.as_str())
                .collect::<Vec<_>>(),
            ["db", "api"]
        );
    }
    assert_eq!(f.table.len(), 2);
    assert_eq!(
        sandbox_entries(&f.home).len(),
        6,
        "a directory and two services each"
    );

    let pids: Vec<u32> = [&a, &b]
        .iter()
        .flat_map(|s| ["db", "api"].map(|n| pid_in(&f.workspace.join(format!("{n}-{}.pid", s.id)))))
        .collect();
    assert!(pids.iter().all(|pid| alive(*pid)));
    let down = f.table.down_all().await;
    assert_eq!(down.len(), 2);
    for entry in &down {
        assert_eq!(
            entry.stopped,
            ["service:api", "service:db"],
            "reverse start order"
        );
        assert!(entry.problems.is_empty(), "{:?}", entry.problems);
    }
    assert!(pids.iter().all(|pid| !alive(*pid)));
    assert!(!a.run_dir.exists() && !b.run_dir.exists());
    assert!(sandbox_entries(&f.home).is_empty());
    assert_eq!(f.table.len(), 0);
}

/// Harm if it fails: a service that dies on start leaves the services
/// before it running and the sandbox directory behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_service_that_fails_rolls_back_what_started_before_it() {
    let broken = PROFILE.replace(
        "command = [\"/bin/sh\", \"-c\", \"echo $$ > \\\"$0\\\"; exec /bin/sleep 60\", \"${workspace}/api-${sandbox.id}.pid\"]",
        "command = [\"/bin/sh\", \"-c\", \"echo api is broken >&2; exit 3\"]",
    );
    assert_ne!(broken, PROFILE);
    let f = fixture(&broken);
    let error = f.table.up(params(&f)).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::SandboxFailed);
    assert_eq!(error.details["reason"], "exited_early");
    assert_eq!(error.details["step"], "service:api");
    assert!(
        error.details["log_tail"]
            .as_str()
            .unwrap()
            .contains("api is broken"),
        "{}",
        error.details
    );
    assert_eq!(
        error.details["rolled_back"],
        json!(["service:api", "service:db"])
    );
    let id = error.details["sandbox"].as_str().unwrap();
    assert!(!alive(pid_in(&f.workspace.join(format!("db-{id}.pid")))));
    assert!(!f.home.sandboxes_dir().join(id).exists());
    assert!(sandbox_entries(&f.home).is_empty());
    assert_eq!(f.table.len(), 0);

    let mut keep = params(&f);
    keep.keep_on_failure = true;
    let error = f.table.up(keep).await.unwrap_err();
    let kept = PathBuf::from(error.details["kept"].as_str().unwrap());
    assert!(kept.join("logs/service-api.log").is_file());
}

/// Harm if it fails: services of a daemon that was killed keep running and
/// holding ports until someone finds them by hand.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_killed_daemon_leaves_its_sandboxes_to_the_next_one() {
    let f = fixture(PROFILE);
    let summary = f.table.up(params(&f)).await.unwrap();
    let pids = ["db", "api"].map(|n| pid_in(&f.workspace.join(format!("{n}-{}.pid", summary.id))));
    assert!(pids.iter().all(|pid| alive(*pid)));
    // The daemon dies without tearing anything down; what it started is
    // reaped by someone else (launchd or init in real life).
    std::mem::forget(f.table);
    let reaper = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(8);
        let mut left: Vec<u32> = pids.to_vec();
        while !left.is_empty() && Instant::now() < deadline {
            left.retain(|pid| {
                let mut status = 0;
                // SAFETY: waitpid on a child of this process, without blocking.
                unsafe { libc::waitpid(*pid as i32, &mut status, libc::WNOHANG) == 0 }
            });
            std::thread::sleep(Duration::from_millis(20));
        }
    });
    let recovered = crate::owned::recover(
        &f.home.owned_path(),
        &f.home.sandboxes_dir(),
        &crate::registry::AdapterRegistry::new(),
    )
    .await;
    assert!(!recovered.is_empty());
    let deadline = Instant::now() + Duration::from_secs(5);
    while pids.iter().any(|pid| alive(*pid)) && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(pids.iter().all(|pid| !alive(*pid)), "{recovered:?}");
    reaper.join().unwrap();
    assert!(!summary.run_dir.exists(), "{recovered:?}");
    assert!(crate::owned::read(&f.home.owned_path()).unwrap().is_empty());
}

/// Harm if it fails: a project template changed after review runs
/// silently, or strict mode does not stop it.
#[tokio::test]
async fn a_drifted_template_warns_or_stops_in_strict_mode() {
    let f = fixture(
        "schema_version = 1\nplatforms = [\"macos\", \"linux\", \"windows\"]\nadapter = \"fake\"\n",
    );
    let template = template_path(&f.workspace, "app");
    std::fs::create_dir_all(template.parent().unwrap()).unwrap();
    std::fs::write(&template, "changed").unwrap();
    let mut ledger = TrustLedger::new();
    ledger.profiles.insert(
        "app".into(),
        TrustEntry {
            origin_path: template.clone(),
            origin_sha256: sha256_hex(b"approved"),
            snapshot_sha256: sha256_hex(b"approved"),
            approved_at: now(),
            approved_via: Approval::Interactive,
        },
    );
    f.home
        .write_private(&f.home.trust_path(), ledger.to_json().as_bytes())
        .unwrap();
    let summary = f.table.up(params(&f)).await.unwrap();
    assert_eq!(
        summary.warnings[0].code,
        WarningCode::ProfileTemplateDrifted
    );
    let mut strict = params(&f);
    strict.strict_template = true;
    let error = f.table.up(strict).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::ProfileTemplateDrifted);
    f.table.down_all().await;
}

/// Harm if it fails: `--var` adds names the person never reviewed, or a
/// value breaks out of its JSON string in the target.
#[tokio::test]
async fn vars_are_limited_to_declared_names_and_stay_inside_json_strings() {
    let f = fixture(PROFILE);
    let mut unknown = params(&f);
    unknown.vars.insert("other".into(), "x".into());
    let error = f.table.up(unknown).await.unwrap_err();
    assert_eq!(error.details["reason"], "undeclared_var");

    let mut quoted = params(&f);
    quoted
        .vars
        .insert("greeting".into(), "a\", \"pid\": \"1".into());
    let summary = f.table.up(quoted).await.unwrap();
    assert_eq!(summary.target["greeting"], "a\", \"pid\": \"1");
    assert!(summary.target.get("pid").is_none());
    f.table.down_all().await;
}

#[tokio::test]
async fn unknown_sandboxes_and_logs() {
    let f = fixture(PROFILE);
    let id = SandboxId::generate();
    assert_eq!(
        f.table.status(&id).await.unwrap_err().code,
        ErrorCode::SandboxNotFound
    );
    let summary = f.table.up(params(&f)).await.unwrap();
    let logs = f
        .table
        .logs(SandboxLogsParams {
            sandbox: summary.id.clone(),
            service: Some("db".into()),
            tail: None,
        })
        .await
        .unwrap();
    assert_eq!(logs.logs.len(), 1);
    assert_eq!(logs.logs[0].name, "service-db");
    let down = f
        .table
        .down(SandboxDownParams {
            sandbox: Some(summary.id.clone()),
            all: false,
            keep_logs: true,
        })
        .await
        .unwrap();
    let kept = down.sandboxes[0].kept.clone().unwrap();
    assert!(kept.join("logs").is_dir() && !kept.join("home").exists());
    let listed = f.table.list(SandboxListParams { all: true }).await.unwrap();
    assert!(listed.sandboxes.is_empty());
    assert_eq!(listed.kept[0].id, summary.id.to_string());
    let error = f.table.status(&summary.id).await.unwrap_err();
    assert_eq!(error.details["kept"], json!(kept));
}

/// Harm if it fails: a sandbox program that swaps a directory in its run
/// folder for a link makes the daemon write an env file anywhere the user can.
#[cfg(unix)]
#[test]
fn env_files_are_not_written_through_links() {
    let temp = tempfile::tempdir().unwrap();
    let layout = SandboxLayout::at(temp.path().join("run"));
    layout.create().unwrap();
    let outside = temp.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, layout.run_dir.join("config/linked")).unwrap();
    assert!(
        layout
            .write_inside(&layout.run_dir.join("config/linked/api.env"), "A=1\n")
            .is_err()
    );
    std::os::unix::fs::symlink(
        outside.join("target"),
        layout.run_dir.join("config/api.env"),
    )
    .unwrap();
    assert!(
        layout
            .write_inside(&layout.run_dir.join("config/api.env"), "A=1\n")
            .is_err()
    );
    assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
    let file = layout.run_dir.join("config/new/api.env");
    layout.write_inside(&file, "A=1\n").unwrap();
    layout.write_inside(&file, "A=2\n").unwrap();
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "A=2\n");
}

/// Harm if it fails: a setup step that was running when the daemon was
/// killed keeps running after the next daemon removed its sandbox folder.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_killed_daemon_leaves_its_running_setup_step_to_the_next_one() {
    let f = fixture(
        r#"
schema_version = 1
platforms = ["macos", "linux", "windows"]
adapter = "fake"

[setup.slow]
command = ["/bin/sh", "-c", "echo $$ > \"$0\"; exec /bin/sleep 60", "${workspace}/setup.pid"]
"#,
    );
    let pid_file = f.workspace.join("setup.pid");
    let mut up = Box::pin(f.table.up(params(&f)));
    let deadline = Instant::now() + Duration::from_secs(5);
    while std::fs::read_to_string(&pid_file).map_or(true, |text| !text.ends_with('\n')) {
        assert!(Instant::now() < deadline, "the setup step never started");
        tokio::select! {
            _ = &mut up => panic!("the setup step ended early"),
            _ = tokio::time::sleep(Duration::from_millis(20)) => {}
        }
    }
    let pid = pid_in(&pid_file);
    let run_dir = std::fs::read_dir(f.home.sandboxes_dir())
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    std::mem::forget(up);
    std::mem::forget(f.table);
    let reaper = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(8);
        let mut status = 0;
        // SAFETY: waitpid on a child of this process, without blocking.
        while unsafe { libc::waitpid(pid as i32, &mut status, libc::WNOHANG) } == 0
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(20));
        }
    });
    let recovered = crate::owned::recover(
        &f.home.owned_path(),
        &f.home.sandboxes_dir(),
        &crate::registry::AdapterRegistry::new(),
    )
    .await;
    let deadline = Instant::now() + Duration::from_secs(5);
    while alive(pid) && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!alive(pid), "{recovered:?}");
    reaper.join().unwrap();
    assert!(!run_dir.exists(), "{recovered:?}");
    assert!(
        recovered.iter().any(|r| r["role"] == "setup:slow"),
        "{recovered:?}"
    );
}

/// Harm if it fails: a sandbox expires while a prepare is still checking
/// it, and the new session points at services that are gone.
#[tokio::test]
async fn a_sandbox_being_prepared_does_not_expire() {
    let f = fixture(
        "schema_version = 1\nplatforms = [\"macos\", \"linux\", \"windows\"]\nadapter = \"fake\"\n\n[teardown]\nttl_secs = 1\n",
    );
    let summary = f.table.up(params(&f)).await.unwrap();
    f.table
        .prepare_view(&summary.id, "fake", false)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert!(f.table.expire().await.is_empty());
    let session = qracer_core::session::SessionId::generate();
    let bound = f.table.bind(&summary.id, &session).await.unwrap();
    assert_eq!(bound.sessions, std::slice::from_ref(&session));
    f.table.release_session(&session).await;
    assert_eq!(f.table.expire().await.len(), 1);
    assert!(f.table.is_empty());
}

/// Harm if it fails: a failed prepare keeps its lease and the sandbox never
/// expires, or a session is bound to a sandbox stopped meanwhile.
#[tokio::test]
async fn a_lease_ends_with_its_prepare() {
    let f = fixture(
        "schema_version = 1\nplatforms = [\"macos\", \"linux\", \"windows\"]\nadapter = \"fake\"\n\n[teardown]\nttl_secs = 1\n",
    );
    let summary = f.table.up(params(&f)).await.unwrap();
    f.table
        .prepare_view(&summary.id, "fake", false)
        .await
        .unwrap();
    f.table.release_lease(&summary.id).await;
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert_eq!(f.table.expire().await.len(), 1);

    let summary = f.table.up(params(&f)).await.unwrap();
    f.table
        .prepare_view(&summary.id, "fake", false)
        .await
        .unwrap();
    f.table.down_one(&summary.id, false).await.unwrap();
    let session = qracer_core::session::SessionId::generate();
    assert!(f.table.bind(&summary.id, &session).await.is_none());
}

/// Harm if it fails: `profile cache prune` deletes the entry a running
/// sandbox reaches through its `symlink-ro` mount, and its tools vanish.
#[tokio::test]
async fn prune_leaves_an_entry_a_running_sandbox_links_to() {
    let f = fixture(
        r#"
schema_version = 1
platforms = ["macos", "linux", "windows"]
adapter = "fake"

[caches.tools]
verify_paths = ["bin/tool"]
mount_mode = "symlink-ro"

[caches.tools.prepare]
command = ["/bin/sh", "-c", "mkdir -p \"$0/bin\" && echo tool > \"$0/bin/tool\"", "${cache.staging_dir}"]
"#,
    );
    let summary = f.table.up(params(&f)).await.unwrap();
    let tool = summary.run_dir.join("caches/tools/bin/tool");
    assert_eq!(std::fs::read_to_string(&tool).unwrap(), "tool\n");
    assert!(f.table.store.prune("app", "tools", None, 0).is_empty());
    assert_eq!(std::fs::read_to_string(&tool).unwrap(), "tool\n");
    f.table.down_all().await;
    assert_eq!(f.table.store.prune("app", "tools", None, 0).len(), 1);
}

/// Harm if it fails: `[app].ready` is ignored so `sandbox up` returns before a
/// managed app signals readiness, hangs past timeout without rollback, or breaks
/// legacy profiles without `ready`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn managed_app_waits_for_ready_probe_and_times_out_or_keeps_settle_default() {
    let with_probe = r#"
schema_version = 1
platforms = ["macos", "linux", "windows"]
adapter = "fake"

[app]
launch_mode = "managed"
command = ["/bin/sh", "-c", "/bin/sleep 0.5; echo ready > \"$0\"; exec /bin/sleep 60", "${sandbox.run_dir}/app.ready"]
ready = { kind = "file", path = "${sandbox.run_dir}/app.ready", timeout_ms = 5000, interval_ms = 50 }
target_template = '{"pid": ${app.pid}}'
"#;
    let f = fixture(with_probe);
    let summary = f.table.up(params(&f)).await.unwrap();
    assert!(
        summary.run_dir.join("app.ready").is_file(),
        "sandbox up returned before app.ready existed"
    );
    assert_eq!(summary.app.as_ref().unwrap().status, "ready");
    f.table.down_all().await;

    let timed_out = r#"
schema_version = 1
platforms = ["macos", "linux", "windows"]
adapter = "fake"

[app]
launch_mode = "managed"
command = ["/bin/sh", "-c", "echo $$ > \"$0\"; exec /bin/sleep 60", "${workspace}/slow-app.pid"]
ready = { kind = "file", path = "${sandbox.run_dir}/never.ready", timeout_ms = 400, interval_ms = 50 }
target_template = '{"pid": ${app.pid}}'
"#;
    let f = fixture(timed_out);
    let error = f.table.up(params(&f)).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::SandboxFailed);
    assert_eq!(error.details["reason"], "ready_timeout");
    assert_eq!(error.details["step"], "app");
    assert!(!alive(pid_in(&f.workspace.join("slow-app.pid"))));
    assert_eq!(f.table.len(), 0);

    let without_probe = r#"
schema_version = 1
platforms = ["macos", "linux", "windows"]
adapter = "fake"

[app]
launch_mode = "managed"
command = ["/bin/sh", "-c", "exec /bin/sleep 60"]
target_template = '{"pid": ${app.pid}}'
"#;
    let f = fixture(without_probe);
    let summary = f.table.up(params(&f)).await.unwrap();
    assert_eq!(summary.app.as_ref().unwrap().status, "running");
    f.table.down_all().await;
}
