//! `qracer map` against the fixtures in tests/fixtures/maps.

use std::path::PathBuf;

use assert_cmd::Command;
use predicates::prelude::*;
use serde_json::Value;

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/maps")
        .join(name)
        .join("qracer")
}

fn qracer() -> Command {
    Command::new(env!("CARGO_BIN_EXE_qracer"))
}

#[test]
fn init_cli_previews_applies_and_preserves_a_user_edit_on_rerun() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("source");
    let root = temp.path().join("external-map");
    std::fs::create_dir(&repo).unwrap();
    std::fs::write(repo.join("page.html"), "<button>Search</button>\n").unwrap();
    let args = [
        "map",
        "init",
        "--json",
        "--root",
        root.to_str().unwrap(),
        "--repo",
        repo.to_str().unwrap(),
        "--surface",
        "web",
        "--feature",
        "search",
        "--source",
        "page.html:1",
        "--role",
        "button",
        "--name",
        "Search",
        "--target",
        "{\"url\":\"http://127.0.0.1:4100\"}",
    ];
    let first = qracer()
        .args(args)
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let first = json_of(&first);
    assert!(!root.exists());
    let id = first["data"]["plan_id"].as_str().unwrap();
    qracer().args(args).args(["--apply", id]).assert().success();
    qracer()
        .args(["map", "validate", "--root"])
        .arg(&root)
        .args(["--repo"])
        .arg(&repo)
        .assert()
        .success();
    let feature = root.join("features/search.md");
    let edited = format!(
        "{}\nManual notes.\n",
        std::fs::read_to_string(&feature).unwrap()
    );
    std::fs::write(&feature, &edited).unwrap();
    let repeated = qracer()
        .args(args)
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    assert_eq!(
        json_of(&repeated)["data"]["changed_files"],
        serde_json::json!([])
    );
    assert_eq!(std::fs::read_to_string(feature).unwrap(), edited);
}

#[cfg(unix)]
#[test]
fn symlink_map_reads_and_initialization_fail_without_touching_either_file() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("map");
    std::fs::create_dir_all(root.join("features")).unwrap();
    std::fs::write(root.join("features/README.md"), "# Map\n").unwrap();
    let outside = temp.path().join("a.md");
    let contents = "+++\nschema_version = 1\nid = 'a'\ntitle = 'A'\nsurfaces = ['web']\n+++\n# A\n";
    std::fs::write(&outside, contents).unwrap();
    std::os::unix::fs::symlink(&outside, root.join("features/a.md")).unwrap();
    let read = qracer()
        .args(["map", "validate", "--json", "--root"])
        .arg(&root)
        .assert()
        .code(2)
        .get_output()
        .stdout
        .clone();
    assert_eq!(
        json_of(&read)["error"]["details"]["errors"][0]["code"],
        "map_read_error"
    );
    assert_eq!(
        json_of(&read)["error"]["details"]["errors"][0]["file"],
        "features/a.md"
    );
    for command in ["list", "show"] {
        let mut cmd = qracer();
        cmd.args(["map", command, "--json", "--root"]).arg(&root);
        if command == "show" {
            cmd.arg("a");
        }
        let output = cmd.assert().code(2).get_output().stdout.clone();
        assert_eq!(json_of(&output)["ok"], false);
        assert_eq!(
            json_of(&output)["error"]["details"]["errors"][0]["file"],
            "features/a.md"
        );
    }
    qracer()
        .args(["map", "init", "--surface", "web", "--root"])
        .arg(&root)
        .arg("--repo")
        .arg(temp.path())
        .assert()
        .code(2);
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), contents);
    assert_eq!(
        std::fs::read_to_string(root.join("features/README.md")).unwrap(),
        "# Map\n"
    );
    assert!(root.join("features/a.md").is_symlink());
    assert!(!root.join("qracer.toml").exists());
    assert!(!temp.path().join(".map.qracer-transaction").exists());
    assert!(!temp.path().join(".map.qracer-lock").exists());
    std::fs::remove_file(root.join("features/a.md")).unwrap();
    std::fs::create_dir(root.join("scenes")).unwrap();
    std::os::unix::fs::symlink(&outside, root.join("scenes/a.toml")).unwrap();
    let output = qracer()
        .args(["map", "list", "--json", "--root"])
        .arg(&root)
        .assert()
        .code(2)
        .get_output()
        .stdout
        .clone();
    assert_eq!(
        json_of(&output)["error"]["details"]["errors"][0]["file"],
        "scenes/a.toml"
    );
}

#[test]
fn unreadable_utf8_scene_is_attributed_to_the_scene_and_list_fails() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::create_dir(temp.path().join("features")).unwrap();
    std::fs::create_dir(temp.path().join("scenes")).unwrap();
    std::fs::write(temp.path().join("features/README.md"), "# Map\n").unwrap();
    std::fs::write(temp.path().join("scenes/bad.toml"), [0xff, 0xfe]).unwrap();
    let output = qracer()
        .args(["map", "list", "--json", "--root"])
        .arg(temp.path())
        .assert()
        .code(2)
        .get_output()
        .stdout
        .clone();
    let error = json_of(&output);
    assert_eq!(error["ok"], false);
    assert_eq!(
        error["error"]["details"]["errors"][0]["file"],
        "scenes/bad.toml"
    );
    assert_eq!(error["error"]["details"]["errors"][0]["code"], "read_error");
}

fn json_of(output: &[u8]) -> Value {
    serde_json::from_slice(output).expect("stdout is one JSON document")
}

#[test]
fn validate_accepts_valid_map() {
    let output = qracer()
        .args(["map", "validate", "--json", "--root"])
        .arg(fixture("valid"))
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let value = json_of(&output);
    assert_eq!(value["ok"], true);
    assert_eq!(value["data"]["errors"], serde_json::json!([]));
    assert_eq!(value["data"]["warnings"][0]["code"], "missing_section");
}

#[test]
fn validate_reports_errors_with_file_and_line_and_exits_2() {
    let output = qracer()
        .args(["map", "validate", "--json", "--root"])
        .arg(fixture("invalid"))
        .assert()
        .code(2)
        .get_output()
        .stdout
        .clone();
    let value = json_of(&output);
    assert_eq!(value["ok"], false);
    assert_eq!(value["error"]["code"], "map_invalid");
    let errors = value["error"]["details"]["errors"].as_array().unwrap();
    assert_eq!(errors.len(), 7, "{errors:#?}");
    assert!(
        errors
            .iter()
            .any(|e| e["file"] == "features/broken.md" && e["line"] == 6)
    );
}

#[test]
fn validate_text_output_names_file_and_line() {
    qracer()
        .args(["map", "validate", "--root"])
        .arg(fixture("invalid"))
        .assert()
        .code(2)
        .stderr(predicate::str::contains(
            "features/broken.md:6: error[parse_error]",
        ));
}

#[test]
fn list_filters_by_surface() {
    let output = qracer()
        .args(["map", "list", "--json", "--surface", "macos", "--root"])
        .arg(fixture("valid"))
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let features = json_of(&output)["data"]["features"].clone();
    assert_eq!(features.as_array().unwrap().len(), 1);
    assert_eq!(features[0]["id"], "create-note");
    assert_eq!(features[0]["scenes"], 1);
}

#[test]
fn show_prints_feature_with_scene_summary() {
    let output = qracer()
        .args(["map", "show", "create-note", "--json", "--root"])
        .arg(fixture("valid"))
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let data = json_of(&output)["data"].clone();
    assert_eq!(data["title"], "메모 만들기");
    assert!(data["body"].as_str().unwrap().contains("## 함정"));
    assert_eq!(
        data["scenes"][0]["steps"],
        serde_json::json!(["snapshot", "act", "expect"])
    );
}

#[test]
fn show_unknown_feature_is_usage_error() {
    qracer()
        .args(["map", "show", "nope", "--root"])
        .arg(fixture("valid"))
        .assert()
        .code(2)
        .stderr(predicate::str::contains("invalid_args"));
}

#[test]
fn schema1_coverage_cannot_pass_a_positive_threshold() {
    let output = qracer()
        .args(["map", "coverage", "--json", "--min-verified", "1", "--root"])
        .arg(fixture("valid"))
        .assert()
        .code(1)
        .get_output()
        .stdout
        .clone();
    let data = json_of(&output)["data"].clone();
    assert_eq!(data["below_min_verified"], true);
    assert_eq!(data["schema1_features"], 2);
    assert_eq!(data["unverified_scenes"], 2);
    assert_eq!(data["verified_ratio"], Value::Null);
    qracer()
        .args(["map", "coverage", "--min-verified", "0", "--root"])
        .arg(fixture("valid"))
        .assert()
        .success();
    qracer()
        .args(["map", "coverage", "--strict-schema2", "--root"])
        .arg(fixture("valid"))
        .assert()
        .code(1);
}

#[test]
fn affected_schema1_reports_unmapped_and_skipped() {
    let output = qracer()
        .args([
            "map",
            "affected",
            "--path",
            "src/file.rs",
            "--fail-on-unmapped",
            "--json",
            "--root",
        ])
        .arg(fixture("valid"))
        .assert()
        .code(1)
        .get_output()
        .stdout
        .clone();
    let data = json_of(&output)["data"].clone();
    assert_eq!(data["unmapped_paths"], serde_json::json!(["src/file.rs"]));
    assert_eq!(
        data["schema1_features_skipped"],
        serde_json::json!(["create-note", "search"])
    );
}

#[test]
fn repository_validation_is_opt_in_and_checks_drift() {
    let repo = tempfile::tempdir().unwrap();
    let output = qracer()
        .args(["map", "validate", "--json", "--root"])
        .arg(fixture("v2"))
        .arg("--repo")
        .arg(repo.path())
        .assert()
        .code(1)
        .get_output()
        .stdout
        .clone();
    let value = json_of(&output);
    assert!(
        value["error"]["details"]["errors"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["code"] == "missing_source_path")
    );
    qracer()
        .args(["map", "validate", "--root"])
        .arg(fixture("v2"))
        .assert()
        .success();
}

fn synthetic_map(root: &std::path::Path, version: u32, extra: &str) {
    std::fs::create_dir_all(root.join("features")).unwrap();
    std::fs::create_dir_all(root.join("scenes")).unwrap();
    std::fs::write(root.join("features/README.md"), "# Features\n").unwrap();
    std::fs::write(root.join("features/sample.md"), format!(
        "+++\nschema_version = {version}\nid = \"sample\"\ntitle = \"Sample\"\nsurfaces = [\"web\"]\nscenes = [\"sample.basic\"]\n{extra}\n+++\n# Sample\n"
    )).unwrap();
    std::fs::write(root.join("scenes/sample.basic.toml"), format!(
        "schema_version = {version}\nid = \"sample.basic\"\nfeature = \"sample\"\nadapter = \"web\"\n[[steps]]\nop = \"snapshot\"\n"
    )).unwrap();
}

#[test]
fn affected_matches_prefix_and_element_sources_and_sorts_unique_results() {
    let root = tempfile::tempdir().unwrap();
    synthetic_map(
        root.path(),
        2,
        "source = { repo = \"client\", paths = [\"src/\"] }\n[[elements]]\nid = \"sample.button\"\nfind = { name = \"Button\" }\nsource = \"widgets/button.rs:3\"",
    );
    let output = qracer()
        .args(["map", "affected", "--json", "--root"])
        .arg(root.path())
        .args([
            "--path",
            "src/file.rs",
            "--paths",
            "./widgets/button.rs",
            "--path",
            "src/file.rs",
            "--path",
            "src-other/file.rs",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let data = json_of(&output)["data"].clone();
    assert_eq!(data["affected_features"], serde_json::json!(["sample"]));
    assert_eq!(data["affected_scenes"], serde_json::json!(["sample.basic"]));
    assert_eq!(
        data["unmapped_paths"],
        serde_json::json!(["src-other/file.rs"])
    );
    qracer()
        .args(["map", "affected", "--root"])
        .arg(root.path())
        .args(["--path", "widgets/button.rs", "--fail-on-unmapped"])
        .assert()
        .success();
    let output = qracer()
        .args(["map", "affected", "--json", "--root"])
        .arg(root.path())
        .args([
            "--path",
            "src/file.rs",
            "--repo",
            "server=.",
            "--fail-on-unmapped",
        ])
        .assert()
        .code(1)
        .get_output()
        .stdout
        .clone();
    assert_eq!(
        json_of(&output)["data"]["affected_features"],
        serde_json::json!([])
    );
}

#[test]
fn empty_schema2_coverage_is_explicitly_unverified() {
    let root = tempfile::tempdir().unwrap();
    synthetic_map(root.path(), 2, "");
    let output = qracer()
        .args(["map", "coverage", "--json", "--root"])
        .arg(root.path())
        .args(["--min-verified", "100"])
        .assert()
        .code(1)
        .get_output()
        .stdout
        .clone();
    let data = json_of(&output)["data"].clone();
    assert_eq!(data["schema1_features"], 0);
    assert_eq!(data["verified_ratio"], Value::Null);
    assert_eq!(data["unverified_reason"], "no_elements");
    assert_eq!(data["below_min_verified"], true);
}

#[test]
fn repository_sources_check_named_repos_drift_and_line_numbers() {
    let root = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    synthetic_map(
        root.path(),
        2,
        "source = { repo = \"client\", paths = [\"src\"] }\n[[elements]]\nid = \"sample.button\"\nfind = { name = \"Button\" }\nsource = \"src/button.rs:2\"",
    );
    std::fs::create_dir(repo.path().join("src")).unwrap();
    std::fs::write(repo.path().join("src/button.rs"), "first\nsecond\n").unwrap();
    let named = format!("client={}", repo.path().display());
    qracer()
        .args(["map", "validate", "--root"])
        .arg(root.path())
        .arg("--repo")
        .arg(&named)
        .assert()
        .success();
    std::fs::write(repo.path().join("src/button.rs"), "first\n").unwrap();
    let output = qracer()
        .args(["map", "validate", "--json", "--root"])
        .arg(root.path())
        .arg("--repo")
        .arg(&named)
        .assert()
        .code(1)
        .get_output()
        .stdout
        .clone();
    let errors = json_of(&output)["error"]["details"]["errors"].clone();
    assert_eq!(errors[0]["code"], "missing_source_line");
    assert!(errors[0]["line"].as_u64().unwrap() > 1);
    std::fs::remove_file(repo.path().join("src/button.rs")).unwrap();
    let output = qracer()
        .args(["map", "validate", "--json", "--root"])
        .arg(root.path())
        .arg("--repo")
        .arg(&named)
        .assert()
        .code(1)
        .get_output()
        .stdout
        .clone();
    assert_eq!(
        json_of(&output)["error"]["details"]["errors"][0]["code"],
        "missing_source_path"
    );
}

fn git(repo: &std::path::Path, args: &[&str]) {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn git_diff_includes_renamed_deleted_and_unusual_paths() {
    let root = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    synthetic_map(
        root.path(),
        2,
        "source = { paths = [\"old name.rs\", \"deleted.rs\"] }",
    );
    git(repo.path(), &["init", "-q"]);
    std::fs::write(repo.path().join("old name.rs"), "code\n").unwrap();
    std::fs::write(repo.path().join("deleted.rs"), "delete\n").unwrap();
    git(repo.path(), &["add", "."]);
    git(
        repo.path(),
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-qm",
            "base",
        ],
    );
    std::fs::rename(
        repo.path().join("old name.rs"),
        repo.path().join("new\nname.rs"),
    )
    .unwrap();
    std::fs::remove_file(repo.path().join("deleted.rs")).unwrap();
    git(repo.path(), &["add", "-A"]);
    git(
        repo.path(),
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-qm",
            "head",
        ],
    );
    let output = qracer()
        .args(["map", "affected", "--json", "--root"])
        .arg(root.path())
        .args(["--git-diff", "HEAD~1..HEAD", "--repo"])
        .arg(repo.path())
        .arg("--fail-on-unmapped")
        .assert()
        .code(1)
        .get_output()
        .stdout
        .clone();
    let data = json_of(&output)["data"].clone();
    assert_eq!(data["affected_features"], serde_json::json!(["sample"]));
    assert_eq!(data["unmapped_paths"], serde_json::json!(["new\nname.rs"]));
    qracer()
        .args(["map", "affected", "--root"])
        .arg(root.path())
        .args(["--git-diff", "missing..HEAD", "--repo"])
        .arg(repo.path())
        .assert()
        .code(2);
}

#[test]
fn mixed_schema_map_fails_even_with_all_declared_elements_verified() {
    let root = tempfile::tempdir().unwrap();
    synthetic_map(
        root.path(),
        2,
        "[[elements]]\nid = \"sample.button\"\nfind = { name = \"Button\" }\nstatus = \"verified\"\nobserved = { session = \"test\", generation = 1, identity = \"test\" }",
    );
    std::fs::write(root.path().join("features/legacy.md"), "+++\nschema_version = 1\nid = \"legacy\"\ntitle = \"Legacy\"\nsurfaces = [\"web\"]\n+++\n# Legacy\n").unwrap();
    let output = qracer()
        .args(["map", "coverage", "--json", "--root"])
        .arg(root.path())
        .args(["--min-verified", "100"])
        .assert()
        .code(1)
        .get_output()
        .stdout
        .clone();
    let data = json_of(&output)["data"].clone();
    assert_eq!(data["verified_ratio"], 1.0);
    assert_eq!(data["schema1_features"], 1);
    assert_eq!(data["below_min_verified"], true);
}
