//! Schema 2 maps: `qracer map coverage`, `map run` against the fake adapter,
//! `map promote`, and the `prepare` defaults of a project file.

mod common;

use std::path::{Path, PathBuf};

use common::TestHome;
use serde_json::{Value, json};

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), &target).unwrap();
        }
    }
}

/// A copy of tests/fixtures/maps/v2/qracer inside the test's directory.
fn v2_map(home: &TestHome) -> PathBuf {
    let from =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/maps/v2/qracer");
    let to = home.path().join("proj/qracer");
    copy_dir(&from, &to);
    to
}

fn edit(path: &Path, from: &str, to: &str) {
    let text = std::fs::read_to_string(path).unwrap();
    assert!(text.contains(from), "{from:?} not in {}", path.display());
    std::fs::write(path, text.replacen(from, to, 1)).unwrap();
}

fn steps_of(evidence: &str) -> Vec<Value> {
    std::fs::read_to_string(Path::new(evidence).join("steps.jsonl"))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

struct Session {
    id: String,
    evidence: String,
}

fn prepare(home: &TestHome, target: Value) -> Session {
    let data = home.ok(&[
        "prepare",
        "--adapter",
        "fake",
        "--target",
        &target.to_string(),
    ]);
    Session {
        id: data["session"].as_str().unwrap().to_owned(),
        evidence: data["evidence_dir"].as_str().unwrap().to_owned(),
    }
}

fn run(home: &TestHome, root: &Path, scene: &str, session: &str, extra: &[&str]) -> (i32, Value) {
    let root = root.to_str().unwrap();
    let mut args = vec!["map", "run", scene, "--session", session, "--root", root];
    args.extend_from_slice(extra);
    home.json(&args)
}

#[test]
fn invalidated_source_cannot_be_reverified_with_old_evidence() {
    let home = TestHome::new();
    let root = v2_map(&home);
    let root_s = root.to_str().unwrap();
    let repo = home.path().join("source");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{:?}", output.stderr);
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    git(&["init", "-q"]);
    std::fs::write(repo.join("src/fake_adapter.rs"), "old source\n").unwrap();
    git(&["add", "."]);
    git(&[
        "-c",
        "user.name=Map Test",
        "-c",
        "user.email=map@example.invalid",
        "commit",
        "-m",
        "first",
    ]);
    let base = git(&["rev-parse", "HEAD"]);
    edit(
        &root.join("features/notes.md"),
        "crates/qracer-core/src/fake_adapter.rs:180",
        "src/fake_adapter.rs:1",
    );
    let session = prepare(&home, json!({"app": "notes-app"}));
    let (code, data) = run(&home, &root, "notes.create", &session.id, &[]);
    assert_eq!(code, 0, "{data:#}");
    home.ok(&["cleanup", "--session", &session.id]);
    home.ok(&[
        "map",
        "promote",
        "notes.create",
        "--root",
        root_s,
        "--from-evidence",
        &session.id,
        "--write",
    ]);
    std::fs::write(repo.join("src/fake_adapter.rs"), "new source\n").unwrap();
    git(&["add", "."]);
    git(&[
        "-c",
        "user.name=Map Test",
        "-c",
        "user.email=map@example.invalid",
        "commit",
        "-m",
        "change source",
    ]);
    let head = git(&["rev-parse", "HEAD"]);
    let repository = format!("fake-notes={}", repo.display());
    let range = format!("{base}..{head}");
    let preview = home.ok(&[
        "map",
        "update",
        "--root",
        root_s,
        "--repo",
        &repository,
        "--git-diff",
        &range,
        "--select",
        "notes",
    ]);
    home.ok(&[
        "map",
        "update",
        "--root",
        root_s,
        "--repo",
        &repository,
        "--git-diff",
        &range,
        "--select",
        "notes",
        "--apply",
        preview["plan_id"].as_str().unwrap(),
    ]);
    let (code, result) = home.json(&[
        "map",
        "promote",
        "notes.create",
        "--root",
        root_s,
        "--from-evidence",
        &session.id,
        "--write",
    ]);
    assert_eq!(code, 1, "{result:#}");
    assert_eq!(result["data"]["reason"], "scene_changed");
    assert_eq!(result["data"]["written"], false);
    let fresh = prepare(&home, json!({"app": "notes-app"}));
    let (code, data) = run(&home, &root, "notes.create", &fresh.id, &[]);
    assert_eq!(code, 0, "{data:#}");
    home.ok(&["cleanup", "--session", &fresh.id]);
    let promoted = home.ok(&[
        "map",
        "promote",
        "notes.create",
        "--root",
        root_s,
        "--from-evidence",
        &fresh.id,
        "--write",
    ]);
    assert_eq!(promoted["passed"], true);
}

#[test]
fn environment_promotion_keeps_common_verification_and_other_environments_untouched() {
    let home = TestHome::new();
    let root = v2_map(&home);
    let root_s = root.to_str().unwrap();
    let mut state = qracer_core::map::maintenance::State::default();
    for name in ["qa-a", "qa-b"] {
        state.environments.insert(
            name.into(),
            qracer_core::map::maintenance::Environment {
                target: toml::from_str("app = 'notes-app'").unwrap(),
                results: Default::default(),
            },
        );
    }
    std::fs::write(
        root.join("qracer.toml"),
        qracer_core::map::maintenance::state_text("schema_version = 1\n", &state).unwrap(),
    )
    .unwrap();
    let feature = std::fs::read_to_string(root.join("features/notes.md")).unwrap();
    let scene = std::fs::read_to_string(root.join("scenes/notes.create.toml")).unwrap();
    let session = prepare(&home, json!({"app": "notes-app"}));
    let wrong = prepare(&home, json!({"app": "another-app"}));
    let (code, data) = run(
        &home,
        &root,
        "notes.create",
        &wrong.id,
        &["--environment", "qa-a"],
    );
    assert_eq!(code, 2, "{data:#}");
    assert_eq!(data["error"]["details"]["reason"], "identity_mismatch");
    assert_eq!(steps_of(&wrong.evidence).len(), 1);
    home.ok(&["cleanup", "--session", &wrong.id]);
    let (code, data) = run(
        &home,
        &root,
        "notes.create",
        &session.id,
        &["--environment", "qa-a"],
    );
    assert_eq!(code, 0, "{data:#}");
    home.ok(&["cleanup", "--session", &session.id]);
    let (code, result) = home.json(&[
        "map",
        "promote",
        "notes.create",
        "--environment",
        "qa-b",
        "--root",
        root_s,
        "--from-evidence",
        &session.id,
        "--write",
    ]);
    assert_eq!(code, 1, "{result:#}");
    assert_eq!(result["data"]["reason"], "scene_changed");
    let result = home.ok(&[
        "map",
        "promote",
        "notes.create",
        "--environment",
        "qa-a",
        "--root",
        root_s,
        "--from-evidence",
        &session.id,
        "--write",
    ]);
    assert_eq!(result["passed"], true);
    assert_eq!(
        std::fs::read_to_string(root.join("features/notes.md")).unwrap(),
        feature
    );
    assert_eq!(
        std::fs::read_to_string(root.join("scenes/notes.create.toml")).unwrap(),
        scene
    );
    let a = home.ok(&["map", "coverage", "--environment", "qa-a", "--root", root_s]);
    let b = home.ok(&["map", "coverage", "--environment", "qa-b", "--root", root_s]);
    assert!(
        a["scenes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["id"] == "notes.create" && s["status"] == "verified")
    );
    assert!(
        b["scenes"]
            .as_array()
            .unwrap()
            .iter()
            .all(|s| s["status"] != "verified")
    );
}

#[test]
fn v2_map_validates_and_coverage_counts_statuses() {
    let home = TestHome::new();
    let root = v2_map(&home);
    let root_s = root.to_str().unwrap();
    let report = home.ok(&["map", "validate", "--root", root_s]);
    assert_eq!(report["errors"], json!([]), "{report:#}");
    let coverage = home.ok(&["map", "coverage", "--root", root_s]);
    assert_eq!(coverage["elements"], json!({"code-backed": 5}));
    assert_eq!(coverage["features"], json!({"code-backed": 1}));
    assert_eq!(coverage["scenes"], json!({"code-backed": 1, "unknown": 2}));
    assert_eq!(coverage["verified_elements_percent"], 0.0);
    let (code, below) = home.json(&["map", "coverage", "--root", root_s, "--min-verified", "50"]);
    assert_eq!(code, 1);
    assert_eq!(below["data"]["below_min_verified"], true);
    home.ok(&["map", "coverage", "--root", root_s, "--min-verified", "0"]);
    let other = home.ok(&["map", "coverage", "--root", root_s, "--surface", "macos"]);
    assert_eq!(
        other["totals"],
        json!({"features": 0, "elements": 0, "scenes": 0})
    );
    home.fails(
        &["map", "coverage", "--root", root_s, "--min-verified", "101"],
        2,
        "invalid_args",
    );
}

#[test]
fn v2_errors_are_reported_with_codes() {
    let home = TestHome::new();
    let root = v2_map(&home);
    let feature = root.join("features/notes.md");
    edit(
        &feature,
        "within = \"notes.compose\"\nstatus = \"code-backed\"\n\n[[elements]]\nid = \"notes.quick-send\"",
        "within = \"notes.compose\"\nstatus = \"verified\"\n\n[[elements]]\nid = \"notes.quick-send\"",
    );
    edit(
        &feature,
        "id = \"notes.compose\"\nfind = { role = \"group\", name = \"작성\" }",
        "id = \"notes.compose\"\nfind = { role = \"group\", name = \"작성\" }\nwithin = \"notes.send\"",
    );
    edit(
        &feature,
        "entry = [\"notes.new\"]",
        "entry = [\"notes.gone\"]",
    );
    edit(
        &root.join("scenes/notes.create.toml"),
        "element = \"notes.new\"",
        "element = \"notes.new\"\nfind = { name = \"새 메모\" }",
    );
    edit(
        &root.join("scenes/notes.click.toml"),
        "element = \"notes.new\"",
        "element = \"notes.missing\"",
    );
    let error = home.fails(
        &["map", "validate", "--root", root.to_str().unwrap()],
        2,
        "map_invalid",
    );
    let codes: Vec<&str> = error["details"]["errors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["code"].as_str().unwrap())
        .collect();
    for code in [
        "unbacked_verified",
        "element_cycle",
        "unknown_element",
        "invalid_find",
    ] {
        assert!(codes.contains(&code), "{code} missing from {codes:?}");
    }
    assert_eq!(
        codes.iter().filter(|c| **c == "unknown_element").count(),
        2,
        "{codes:?}"
    );
}

#[test]
fn a_scene_marked_for_the_foreground_is_refused_before_any_call() {
    let home = TestHome::new();
    let root = v2_map(&home);
    let session = prepare(&home, json!({"app": "notes-app"}));
    let (code, refused) = run(&home, &root, "notes.click", &session.id, &[]);
    assert_eq!(code, 1, "{refused:#}");
    assert_eq!(refused["error"]["code"], "focus_required");
    assert_eq!(
        refused["error"]["details"]["reason"],
        "scene_requires_foreground"
    );
    assert_eq!(refused["error"]["details"]["steps"], json!([1]));
    let ops: Vec<Value> = steps_of(&session.evidence)
        .iter()
        .map(|s| s["op"].clone())
        .collect();
    assert_eq!(
        ops,
        vec![json!("prepare")],
        "no adapter call after the refusal"
    );

    let (code, data) = run(
        &home,
        &root,
        "notes.click",
        &session.id,
        &["--allow-foreground"],
    );
    assert_eq!(code, 0, "{data:#}");
    assert_eq!(data["data"]["steps"][0]["foreground_switched"], true);
}

#[test]
fn a_dry_run_stops_after_the_first_act_and_cannot_be_promoted() {
    let home = TestHome::new();
    let root = v2_map(&home);
    let session = prepare(&home, json!({"app": "notes-app"}));
    let data = home.ok(&[
        "map",
        "run",
        "notes.create",
        "--session",
        &session.id,
        "--root",
        root.to_str().unwrap(),
        "--dry-run",
    ]);
    let results: Vec<&str> = data["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["result"].as_str().unwrap())
        .collect();
    assert_eq!(results, ["observed", "resolved", "not_reached"]);
    assert_eq!(data["promotable"], false);
    let records = steps_of(&session.evidence);
    let ops: Vec<&str> = records.iter().map(|s| s["op"].as_str().unwrap()).collect();
    assert_eq!(ops, ["prepare", "snapshot"], "a dry run sends one snapshot");
    assert_eq!(records[1]["request"]["scene"]["dry_run"], true);
    home.ok(&["cleanup", "--session", &session.id]);
    let refused = home.fails(
        &[
            "map",
            "promote",
            "notes.create",
            "--root",
            root.to_str().unwrap(),
            "--from-evidence",
            &session.evidence,
        ],
        2,
        "invalid_args",
    );
    assert_eq!(refused["details"]["reason"], "dry_run_only");
}

fn send_scene(
    home: &TestHome,
    root: &Path,
    target: Value,
    extra: &[&str],
) -> (i32, Value, Session) {
    let session = prepare(home, target);
    let (code, data) = run(home, root, "notes.send", &session.id, extra);
    (code, data, session)
}

#[test]
fn a_fallback_is_sent_once_when_nothing_changed() {
    let home = TestHome::new();
    let root = v2_map(&home);
    edit(
        &root.join("scenes/notes.send.toml"),
        "settle_ms = 800",
        "settle_ms = 800\nidempotent = true",
    );
    let (code, data, session) = send_scene(
        &home,
        &root,
        json!({"app": "notes-app", "send": "broken"}),
        &[],
    );
    assert_eq!(code, 0, "{data:#}");
    let step = &data["data"]["steps"][0];
    assert_eq!(step["result"], "passed");
    assert_eq!(step["verification"]["effect"], "no_change");
    assert_eq!(step["fallback"]["sent"], true);
    assert_eq!(data["data"]["warnings"][0]["code"], "requires_unchecked");
    let records = steps_of(&session.evidence);
    let acts: Vec<&Value> = records.iter().filter(|r| r["op"] == "act").collect();
    assert_eq!(acts.len(), 2, "the action and one fallback");
    assert_eq!(acts[1]["request"]["scene"]["fallback_of"], acts[0]["seq"]);
    assert_eq!(acts[1]["request"]["scene"]["step"], 1);
}

#[test]
fn a_late_effect_is_found_by_the_recheck_and_no_fallback_is_sent() {
    let home = TestHome::new();
    let root = v2_map(&home);
    let (code, data, session) = send_scene(
        &home,
        &root,
        json!({"app": "notes-app", "send": "delayed", "send_delay_ms": 300}),
        &[],
    );
    assert_eq!(code, 0, "{data:#}");
    let step = &data["data"]["steps"][0];
    assert_eq!(step["fallback"]["sent"], false);
    assert_eq!(step["fallback"]["reason"], "late_effect");
    let acts = steps_of(&session.evidence)
        .into_iter()
        .filter(|r| r["op"] == "act")
        .count();
    assert_eq!(acts, 1);
}

#[test]
fn an_unmet_condition_without_a_fallback_is_reobserved_without_repeating_the_action() {
    let home = TestHome::new();
    let root = v2_map(&home);
    edit(
        &root.join("scenes/notes.send.toml"),
        "fallback = { element = \"notes.quick-send\", action = \"press\" }",
        "",
    );
    let (code, data, session) = send_scene(
        &home,
        &root,
        json!({"app": "notes-app", "send": "delayed", "send_delay_ms": 300}),
        &[],
    );
    assert_eq!(code, 0, "{data:#}");
    let step = &data["data"]["steps"][0];
    assert_eq!(step["reobservation"]["action_sent"], false);
    assert_eq!(step["target_unique"], true);
    let records = steps_of(&session.evidence);
    assert_eq!(records.iter().filter(|r| r["op"] == "act").count(), 1);
    let action = records.iter().find(|r| r["op"] == "act").unwrap();
    assert_eq!(action["verification"]["verdict"], "not_met");
    let observed = records.iter().find(|r| r["op"] == "wait").unwrap();
    assert_eq!(observed["request"]["after"], action["seq"]);
    home.ok(&["cleanup", "--session", &session.id]);
    let (code, plan) = promote(&home, &root, "notes.send", &session.id, false);
    assert_eq!(code, 0, "{plan:#}");
    assert_eq!(plan["data"]["passed"], true);
}

#[test]
fn a_changed_screen_or_an_ambiguous_target_sends_no_fallback() {
    let home = TestHome::new();
    let root = v2_map(&home);
    edit(
        &root.join("scenes/notes.send.toml"),
        "settle_ms = 800",
        "settle_ms = 800\nidempotent = true",
    );
    let (code, data, changed) = send_scene(
        &home,
        &root,
        json!({"app": "notes-app", "send": "changed"}),
        &[],
    );
    assert_eq!(code, 1, "{data:#}");
    let step = &data["data"]["steps"][0];
    assert_eq!(step["verification"]["effect"], "changed");
    assert_eq!(step["fallback"]["reason"], "effect_not_no_change");
    assert_eq!(data["data"]["steps"][1]["result"], "not_run");
    home.ok(&["cleanup", "--session", &changed.id]);
    let (code, plan) = home.json(&[
        "map",
        "promote",
        "notes.send",
        "--root",
        root.to_str().unwrap(),
        "--from-evidence",
        &changed.id,
    ]);
    assert_eq!(code, 1, "{plan:#}");
    assert_eq!(plan["data"]["passed"], false);
    assert_eq!(
        plan["data"]["edits"],
        json!([]),
        "a failed step promotes nothing"
    );

    let (code, data, _) = send_scene(&home, &root, json!({"app": "notes-app"}), &[]);
    assert_eq!(code, 1, "{data:#}");
    assert_eq!(data["data"]["steps"][0]["reason"], "target_missing");

    edit(
        &root.join("scenes/notes.send.toml"),
        "fallback = { element = \"notes.quick-send\", action = \"press\" }",
        "fallback = { find = { role = \"button\", name = \"보내기\" }, action = \"press\" }",
    );
    let (code, data, session) = send_scene(
        &home,
        &root,
        json!({"app": "notes-app", "send": "broken"}),
        &[],
    );
    assert_eq!(code, 1, "{data:#}");
    let step = &data["data"]["steps"][0];
    assert_eq!(step["reason"], "fallback_unresolved");
    assert_eq!(step["fallback"]["reason"], "target_ambiguous");
    let acts = steps_of(&session.evidence)
        .into_iter()
        .filter(|r| r["op"] == "act")
        .count();
    assert_eq!(acts, 1);
}

#[test]
fn unsafe_or_unspecified_repetition_never_sends_a_fallback_even_when_allowed() {
    for declaration in ["", "\nidempotent = false"] {
        let home = TestHome::new();
        let root = v2_map(&home);
        edit(
            &root.join("scenes/notes.send.toml"),
            "settle_ms = 800",
            &format!("settle_ms = 100{declaration}"),
        );
        for options in [&[][..], &["--allow-fallback"][..]] {
            let (code, data, session) = send_scene(
                &home,
                &root,
                json!({"app": "notes-app", "send": "broken"}),
                options,
            );
            assert_eq!(code, 1, "{data:#}");
            assert_eq!(data["data"]["steps"][0]["reason"], "fallback_repeat_unsafe");
            assert_eq!(
                steps_of(&session.evidence)
                    .iter()
                    .filter(|r| r["op"] == "act")
                    .count(),
                1
            );
        }
    }
}

#[test]
fn a_passed_run_is_promoted_only_with_write_and_only_from_intact_evidence() {
    let home = TestHome::new();
    let root = v2_map(&home);
    let root_s = root.to_str().unwrap().to_owned();
    let session = prepare(&home, json!({"app": "notes-app"}));
    let (code, data) = run(&home, &root, "notes.create", &session.id, &[]);
    assert_eq!(code, 0, "{data:#}");
    assert_eq!(data["data"]["promotable"], true);
    home.ok(&["cleanup", "--session", &session.id]);

    let feature = root.join("features/notes.md");
    let before = std::fs::read_to_string(&feature).unwrap();
    let plan = home.ok(&[
        "map",
        "promote",
        "notes.create",
        "--root",
        &root_s,
        "--from-evidence",
        &session.id,
    ]);
    assert_eq!(plan["passed"], true, "{plan:#}");
    assert_eq!(plan["written"], false);
    let verified: Vec<&str> = plan["elements"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["result"] == "verified")
        .map(|e| e["id"].as_str().unwrap())
        .collect();
    assert_eq!(verified, ["notes.new", "notes.title"], "{plan:#}");
    assert!(
        plan["edits"][0]["diff"]
            .as_str()
            .unwrap()
            .contains("+status = \"verified\"")
    );
    assert_eq!(
        std::fs::read_to_string(&feature).unwrap(),
        before,
        "no --write, no change"
    );

    let written = home.ok(&[
        "map",
        "promote",
        "notes.create",
        "--root",
        &root_s,
        "--from-evidence",
        &session.id,
        "--write",
    ]);
    assert_eq!(written["written"], true);
    home.ok(&["map", "validate", "--root", &root_s]);
    let coverage = home.ok(&["map", "coverage", "--root", &root_s]);
    assert_eq!(
        coverage["elements"],
        json!({"code-backed": 3, "verified": 2})
    );
    assert_eq!(coverage["scenes"]["verified"], 1);
    let scene = std::fs::read_to_string(root.join("scenes/notes.create.toml")).unwrap();
    assert!(
        scene.contains(&format!("last_run = {{ session = \"{}\"", session.id)),
        "{scene}"
    );

    edit(
        &root.join("scenes/notes.create.toml"),
        "app = \"notes-app\"",
        "app = \"other-app\"",
    );
    let refused = home.fails(
        &[
            "map",
            "promote",
            "notes.create",
            "--root",
            &root_s,
            "--from-evidence",
            &session.id,
        ],
        2,
        "invalid_args",
    );
    assert_eq!(refused["details"]["reason"], "identity_mismatch");
    edit(
        &root.join("scenes/notes.create.toml"),
        "app = \"other-app\"",
        "app = \"notes-app\"",
    );

    let steps = Path::new(&session.evidence).join("steps.jsonl");
    let text = std::fs::read_to_string(&steps).unwrap();
    std::fs::write(&steps, text.replace("\"met\":true", "\"met\":false")).unwrap();
    let refused = home.fails(
        &[
            "map",
            "promote",
            "notes.create",
            "--root",
            &root_s,
            "--from-evidence",
            &session.id,
        ],
        2,
        "invalid_args",
    );
    assert_eq!(refused["details"]["reason"], "evidence_changed");
}

#[test]
fn a_v1_scene_is_not_promoted() {
    let home = TestHome::new();
    let root = v2_map(&home);
    let scene = root.join("scenes/notes.click.toml");
    edit(&scene, "schema_version = 2", "schema_version = 1");
    edit(
        &scene,
        "element = \"notes.new\"",
        "find = { role = \"button\", name = \"새 메모\" }",
    );
    edit(&scene, "allow_foreground = true\n", "");
    edit(&scene, "action = \"click\"", "action = \"press\"");
    let session = prepare(&home, json!({"app": "notes-app"}));
    let (code, data) = run(&home, &root, "notes.click", &session.id, &[]);
    assert_eq!(code, 0, "a v1 scene runs: {data:#}");
    home.ok(&["cleanup", "--session", &session.id]);
    let refused = home.fails(
        &[
            "map",
            "promote",
            "notes.click",
            "--root",
            root.to_str().unwrap(),
            "--from-evidence",
            &session.id,
        ],
        2,
        "invalid_args",
    );
    assert_eq!(refused["details"]["reason"], "needs_schema_2");
}

#[test]
fn prepare_warns_about_ids_missing_from_the_named_map() {
    let home = TestHome::new();
    let root = v2_map(&home);
    let root_s = root.to_str().unwrap();
    let data = home.ok(&[
        "prepare",
        "--root",
        root_s,
        "--feature",
        "nope",
        "--scene",
        "notes.nope",
        "--target",
        "notes-app",
    ]);
    let codes: Vec<&str> = data["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w["code"].as_str().unwrap())
        .collect();
    assert_eq!(codes, ["unknown_feature", "unknown_scene"]);
    let known = home.ok(&[
        "prepare",
        "--root",
        root_s,
        "--feature",
        "notes",
        "--scene",
        "notes.send",
        "--target",
        "notes-app",
    ]);
    assert!(known.get("warnings").is_none(), "{known:#}");
}

fn prepare_in(home: &TestHome, root: &Path, extra: &[&str]) -> (i32, Value) {
    let mut args = vec![
        "prepare",
        "--root",
        root.to_str().unwrap(),
        "--target",
        "notes-app",
    ];
    args.extend_from_slice(extra);
    home.json(&args)
}

#[test]
fn project_prepare_applies_only_what_the_user_allows() {
    let home = TestHome::new();
    let root = v2_map(&home);
    std::fs::write(
        root.join("qracer.toml"),
        "schema_version = 1\ndefault_adapter = \"fake\"\n[prepare]\nwait_for_app = 1\n",
    )
    .unwrap();
    let (code, data) = prepare_in(&home, &root, &[]);
    assert_eq!(code, 0, "{data:#}");
    let warnings = data["data"]["warnings"].as_array().unwrap();
    assert_eq!(warnings.len(), 1, "{warnings:#?}");
    assert!(
        warnings
            .iter()
            .all(|w| w["code"] == "project_prepare_ignored" && w["reason"] == "not_allowed")
    );
    assert_eq!(data["data"]["prepare_defaults"], json!({}));

    home.user_config("schema_version = 1\n[project_prepare]\nallow = [\"wait_for_app\"]\n");
    let (code, data) = prepare_in(&home, &root, &[]);
    assert_eq!(code, 0, "{data:#}");
    let defaults = &data["data"]["prepare_defaults"];
    assert_eq!(
        defaults["wait_for_app"],
        json!({"value": 1.0, "source": "project"})
    );
    assert!(data["data"].get("warnings").is_none());
    let evidence = data["data"]["evidence_dir"].as_str().unwrap();
    let records = steps_of(evidence);
    assert_eq!(records[0]["request"]["defaults"], *defaults);
    assert_eq!(records[0]["request"]["wait_for_app"]["limit_ms"], 1000);

    let (_, cli) = prepare_in(&home, &root, &["--wait-for-app", "0"]);
    assert_eq!(
        cli["data"]["prepare_defaults"]["wait_for_app"]["source"],
        "cli"
    );
    let (_, skipped) = prepare_in(&home, &root, &["--no-project-prepare"]);
    assert_eq!(skipped["data"]["prepare_defaults"], json!({}));
    assert!(skipped["data"].get("warnings").is_none());
}

#[test]
fn project_prepare_values_and_keys_are_bounded() {
    let home = TestHome::new();
    let root = v2_map(&home);
    home.user_config("schema_version = 1\n[project_prepare]\nallow = [\"wait_for_app\"]\n");
    for bad in [
        "[prepare]\nwait_for_app = 121\n",
        "[prepare]\nwait_for_app = 1.5\n",
        "[prepare]\nwake = \"activate\"\n",
        "[prepare]\nadapter = \"web\"\n",
        "[prepare]\n[prepare.adapters.x]\nkind = \"external\"\n",
    ] {
        std::fs::write(
            root.join("qracer.toml"),
            format!("schema_version = 1\ndefault_adapter = \"fake\"\n{bad}"),
        )
        .unwrap();
        let (code, data) = prepare_in(&home, &root, &[]);
        assert_eq!(code, 2, "{bad}: {data:#}");
        assert_eq!(data["error"]["code"], "invalid_args", "{bad}");
    }
    std::fs::write(
        root.join("qracer.toml"),
        "schema_version = 1\ndefault_adapter = \"fake\"\n[prepare]\nwait_for_app = 120\n",
    )
    .unwrap();
    home.ok(&["map", "validate", "--root", root.to_str().unwrap()]);
    home.user_config(
        "schema_version = 1\n[project_prepare]\nallow = [\"wait_for_app\"]\nmax_wait_for_app = 5\n",
    );
    let (code, data) = prepare_in(&home, &root, &[]);
    assert_eq!(code, 0, "{data:#}");
    assert_eq!(data["data"]["warnings"][0]["reason"], "over_user_limit");
    home.user_config("schema_version = 1\n[project_prepare]\nallow = [\"adapters\"]\n");
    let (code, data) = prepare_in(&home, &root, &[]);
    assert_eq!(code, 2, "{data:#}");
}

fn promote(home: &TestHome, root: &Path, scene: &str, session: &str, write: bool) -> (i32, Value) {
    let root = root.to_str().unwrap();
    let mut args = vec![
        "map",
        "promote",
        scene,
        "--root",
        root,
        "--from-evidence",
        session,
    ];
    if write {
        args.push("--write");
    }
    home.json(&args)
}

fn act_seqs(evidence: &str) -> Vec<Value> {
    steps_of(evidence)
        .into_iter()
        .filter(|r| r["op"] == "act")
        .map(|r| r["seq"].clone())
        .collect()
}

#[test]
fn promote_decides_a_late_effect_and_a_fallback_as_map_run_did() {
    let home = TestHome::new();
    let root = v2_map(&home);
    edit(
        &root.join("scenes/notes.send.toml"),
        "settle_ms = 800",
        "settle_ms = 800\nidempotent = true",
    );
    let (code, data, late) = send_scene(
        &home,
        &root,
        json!({"app": "notes-app", "send": "delayed", "send_delay_ms": 300}),
        &[],
    );
    assert_eq!(code, 0, "{data:#}");
    assert_eq!(
        data["data"]["steps"][0]["fallback"]["reason"],
        "late_effect"
    );
    home.ok(&["cleanup", "--session", &late.id]);

    let (code, plan) = promote(&home, &root, "notes.send", &late.id, false);
    assert_eq!(code, 0, "{plan:#}");
    assert_eq!(plan["data"]["passed"], true);
    assert_eq!(plan["data"]["steps"][0]["result"], "passed");
    assert_eq!(plan["data"]["written"], false);

    let (code, data, rescued) = send_scene(
        &home,
        &root,
        json!({"app": "notes-app", "send": "broken"}),
        &[],
    );
    assert_eq!(code, 0, "{data:#}");
    assert_eq!(data["data"]["steps"][0]["fallback"]["sent"], true);
    home.ok(&["cleanup", "--session", &rescued.id]);
    let (code, plan) = promote(&home, &root, "notes.send", &rescued.id, false);
    assert_eq!(code, 0, "{plan:#}");
    let verified: Vec<&str> = plan["data"]["elements"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["result"] == "verified")
        .map(|e| e["id"].as_str().unwrap())
        .collect();
    assert!(verified.contains(&"notes.quick-send"), "{plan:#}");

    let (code, written) = promote(&home, &root, "notes.send", &late.id, true);
    assert_eq!(code, 0, "{written:#}");
    assert_eq!(written["data"]["written"], true);
    home.ok(&["map", "validate", "--root", root.to_str().unwrap()]);
    let scene = std::fs::read_to_string(root.join("scenes/notes.send.toml")).unwrap();
    assert!(scene.contains("status = \"verified\""), "{scene}");

    let (code, data, failed) = send_scene(
        &home,
        &root,
        json!({"app": "notes-app", "send": "changed"}),
        &[],
    );
    assert_eq!(code, 1, "{data:#}");
    home.ok(&["cleanup", "--session", &failed.id]);
    let (code, plan) = promote(&home, &root, "notes.send", &failed.id, true);
    assert_eq!(code, 1, "{plan:#}");
    assert_eq!(plan["data"]["steps"][0]["result"], "failed");
    assert_eq!(plan["data"]["written"], false);
}

#[test]
fn an_act_without_effect_fails_alike_in_map_run_and_promote() {
    let home = TestHome::new();
    let root = v2_map(&home);
    edit(
        &root.join("scenes/notes.send.toml"),
        "expect = { find = { role = \"text\", name = \"보낸 메시지 1\" }, within_ms = 100 }\nsettle_ms = 800\nfallback = { element = \"notes.quick-send\", action = \"press\" }\n",
        "",
    );
    let (code, data, session) = send_scene(
        &home,
        &root,
        json!({"app": "notes-app", "send": "broken"}),
        &[],
    );
    assert_eq!(code, 1, "{data:#}");
    let step = &data["data"]["steps"][0];
    assert_eq!(step["verification"]["effect"], "no_change", "{data:#}");
    assert_eq!(step["result"], "failed");
    assert_eq!(step["reason"], "no_effect");
    assert_eq!(data["data"]["promotable"], false);
    assert!(
        data["data"]["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .all(|w| w["code"] != "judge_disagreement")
    );
    home.ok(&["cleanup", "--session", &session.id]);
    let (code, plan) = promote(&home, &root, "notes.send", &session.id, false);
    assert_eq!(code, 1, "{plan:#}");
    assert_eq!(plan["data"]["steps"][0]["result"], "failed");
    assert_eq!(plan["data"]["steps"][0]["reason"], "no_effect");
}

#[test]
fn promote_refuses_evidence_of_another_scene_definition() {
    let home = TestHome::new();
    let root = v2_map(&home);
    let session = prepare(&home, json!({"app": "notes-app"}));
    let (code, data) = run(&home, &root, "notes.create", &session.id, &[]);
    assert_eq!(code, 0, "{data:#}");
    let marks: Vec<Value> = steps_of(&session.evidence)
        .into_iter()
        .filter(|r| r["request"]["scene"].is_object())
        .map(|r| r["request"]["scene"].clone())
        .collect();
    assert!(
        marks
            .iter()
            .all(|m| m["run"] == marks[0]["run"] && m["steps"] == 3)
    );
    assert!(
        marks
            .iter()
            .all(|m| m["def"].as_str().is_some_and(|d| d.len() == 64))
    );
    home.ok(&["cleanup", "--session", &session.id]);
    let (code, plan) = promote(&home, &root, "notes.create", &session.id, false);
    assert_eq!(code, 0, "{plan:#}");

    let scene = root.join("scenes/notes.create.toml");
    let feature = root.join("features/notes.md");
    let changes: [(&Path, &str, &str, &[u32]); 5] = [
        (&scene, "name = \"메모 1\"", "name = \"999999\"", &[3]),
        (&scene, "action = \"press\"", "action = \"click\"", &[2]),
        (
            &scene,
            "element = \"notes.new\"",
            "element = \"notes.title\"",
            &[2],
        ),
        (
            &feature,
            "find = { role = \"textbox\", name = \"제목\" }",
            "find = { role = \"textbox\", name = \"제목 없음\" }",
            &[2],
        ),
        (
            &scene,
            "[[steps]]\nop = \"expect\"",
            "[[steps]]\nop = \"snapshot\"\n\n[[steps]]\nop = \"expect\"",
            &[1, 2, 3, 4],
        ),
    ];
    for (file, from, to, steps) in changes {
        edit(file, from, to);
        let (code, plan) = promote(&home, &root, "notes.create", &session.id, true);
        assert_eq!(code, 1, "{to}: {plan:#}");
        let plan = &plan["data"];
        assert_eq!(plan["passed"], false);
        assert_eq!(plan["reason"], "scene_changed", "{to}");
        assert_eq!(plan["edits"], json!([]));
        assert_eq!(plan["written"], false);
        let changed: Vec<u64> = plan["steps"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|s| s["result"] == "scene_changed")
            .map(|s| s["step"].as_u64().unwrap())
            .collect();
        assert_eq!(
            changed,
            steps.iter().map(|&s| u64::from(s)).collect::<Vec<_>>(),
            "{to}"
        );
        edit(file, to, from);
    }
    let text = std::fs::read_to_string(&scene).unwrap();
    let removed = text
        .rsplit_once("[[steps]]")
        .unwrap()
        .0
        .trim_end()
        .to_owned()
        + "\n";
    std::fs::write(&scene, &removed).unwrap();
    let (code, plan) = promote(&home, &root, "notes.create", &session.id, false);
    assert_eq!(code, 1, "{plan:#}");
    assert_eq!(plan["data"]["reason"], "scene_changed");
    std::fs::write(&scene, &text).unwrap();
    let (code, plan) = promote(&home, &root, "notes.create", &session.id, false);
    assert_eq!(code, 0, "{plan:#}");
    assert!(plan["data"].get("reason").is_none());
}

#[test]
fn promote_reads_only_the_last_run_of_a_session() {
    let home = TestHome::new();
    let root = v2_map(&home);
    edit(
        &root.join("features/notes.md"),
        "scenes = [\"notes.create\", \"notes.send\", \"notes.click\"]",
        "scenes = [\"notes.create\", \"notes.send\", \"notes.click\", \"notes.once\"]",
    );
    std::fs::write(
        root.join("scenes/notes.once.toml"),
        "schema_version = 2\nid = \"notes.once\"\nfeature = \"notes\"\nadapter = \"fake\"\ntarget = { app = \"notes-app\" }\n\n[[steps]]\nop = \"act\"\nelement = \"notes.new\"\naction = \"press\"\nexpect = { find = { role = \"listitem\", name_contains = \"메모\" }, count = 1, within_ms = 300 }\n",
    )
    .unwrap();
    home.ok(&["map", "validate", "--root", root.to_str().unwrap()]);

    let session = prepare(&home, json!({"app": "notes-app"}));
    let (code, data) = run(&home, &root, "notes.once", &session.id, &[]);
    assert_eq!(code, 0, "{data:#}");
    let (code, data) = run(&home, &root, "notes.once", &session.id, &[]);
    assert_eq!(code, 1, "{data:#}");
    let seqs = act_seqs(&session.evidence);
    home.ok(&["cleanup", "--session", &session.id]);
    let (code, plan) = promote(&home, &root, "notes.once", &session.id, false);
    assert_eq!(code, 1, "{plan:#}");
    assert_eq!(plan["data"]["steps"][0]["result"], "failed");
    assert_eq!(plan["data"]["steps"][0]["seq"], seqs[1]);

    edit(
        &root.join("scenes/notes.send.toml"),
        "settle_ms = 800",
        "settle_ms = 300\nidempotent = false",
    );
    let target = json!({"app": "notes-app", "send": "broken"});
    let session = prepare(&home, target);
    let (code, data) = run(&home, &root, "notes.send", &session.id, &[]);
    assert_eq!(code, 1, "{data:#}");
    edit(
        &root.join("scenes/notes.send.toml"),
        "idempotent = false",
        "idempotent = true",
    );
    let (code, data) = run(
        &home,
        &root,
        "notes.send",
        &session.id,
        &["--allow-fallback"],
    );
    assert_eq!(code, 0, "{data:#}");
    let seqs = act_seqs(&session.evidence);
    assert_eq!(seqs.len(), 3, "one act, then an act and its fallback");
    home.ok(&["cleanup", "--session", &session.id]);
    let (code, plan) = promote(&home, &root, "notes.send", &session.id, false);
    assert_eq!(code, 0, "{plan:#}");
    assert_eq!(plan["data"]["passed"], true);
    assert_eq!(plan["data"]["steps"][0]["seq"], seqs[1]);
    let runs: std::collections::BTreeSet<String> = steps_of(&session.evidence)
        .iter()
        .filter_map(|r| r["request"]["scene"]["run"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(runs.len(), 2);
    assert_eq!(plan["data"]["run"], json!(runs.iter().max().unwrap()));
}

fn act_step(data: &Value) -> Value {
    data["data"]["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|step| step["op"] == "act")
        .cloned()
        .unwrap()
}

#[test]
fn a_scene_chooses_its_input_and_promote_records_it() {
    let home = TestHome::new();
    let root = v2_map(&home);
    let root_s = root.to_str().unwrap();
    let scene = root.join("scenes/notes.create.toml");
    edit(
        &scene,
        "status = \"code-backed\"\n",
        "status = \"code-backed\"\ninput = \"human\"\n",
    );
    edit(
        &scene,
        "action = \"press\"\n",
        "action = \"press\"\ninput = \"semantic\"\n",
    );
    home.ok(&["map", "validate", "--root", root_s]);
    let session = prepare(&home, json!({"app": "notes-app"}));
    let (code, data) = run(&home, &root, "notes.create", &session.id, &[]);
    assert_eq!(code, 0, "{data:#}");
    assert_eq!(act_step(&data)["input_path"], "semantic", "{data:#}");
    home.ok(&["cleanup", "--session", &session.id]);

    edit(
        &scene,
        "action = \"press\"\ninput = \"semantic\"\n",
        "action = \"press\"\n",
    );
    let session = prepare(&home, json!({"app": "notes-app"}));
    let (code, data) = run(&home, &root, "notes.create", &session.id, &[]);
    assert_eq!(code, 0, "{data:#}");
    assert_eq!(act_step(&data)["input_path"], "human", "{data:#}");
    home.ok(&["cleanup", "--session", &session.id]);
    let (code, plan) = promote(&home, &root, "notes.create", &session.id, true);
    assert_eq!(code, 0, "{plan:#}");
    let text = std::fs::read_to_string(&scene).unwrap();
    assert!(text.contains("input = \"human\" }"), "{text}");
    let coverage = home.ok(&["map", "coverage", "--root", root_s]);
    assert_eq!(coverage["scene_inputs"], json!({"human": 1}));
    assert_eq!(coverage["human_input_ratio"], 1.0);
}
