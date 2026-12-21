//! `qracer profile`: validating project templates, installing them as
//! trusted profiles only with a person's approval, and noticing drift.

mod common;

use std::path::{Path, PathBuf};

use common::TestHome;
use sha2::{Digest, Sha256};

const TEMPLATE: &str = r#"schema_version = 1
description = "synthetic profile"
platforms = ["macos", "windows", "linux"]
adapter = "fake"

[ports]
api = {}

[services.api]
command = ["/bin/sleep", "60"]
env = { PORT = "${ports.api}" }
"#;

fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn workspace(home: &TestHome, text: &str) -> (PathBuf, PathBuf) {
    let workspace = home.path().join("work");
    let dir = workspace.join("qracer/profiles");
    std::fs::create_dir_all(&dir).unwrap();
    let template = dir.join("app.toml");
    std::fs::write(&template, text).unwrap();
    (workspace, template)
}

fn allow_sha256(home: &TestHome) {
    home.user_config("schema_version = 1\n[profile_trust]\nallow_noninteractive_sha256 = true\n");
}

fn s(path: &Path) -> &str {
    path.to_str().unwrap()
}

#[test]
fn validate_checks_a_template_without_running_it() {
    let home = TestHome::new();
    let (_, template) = workspace(&home, TEMPLATE);
    let data = home.ok(&["profile", "validate", s(&template)]);
    assert_eq!(data["name"], "app");
    assert_eq!(data["sha256"], sha256(TEMPLATE.as_bytes()));
    assert_eq!(data["review"]["commands"][0]["command"][0], "/bin/sleep");

    std::fs::write(&template, TEMPLATE.replace("${ports.api}", "${ports.web}")).unwrap();
    let error = home.fails(&["profile", "validate", s(&template)], 2, "invalid_args");
    assert_eq!(error["details"]["reason"], "invalid_profile");
}

/// Harm if it fails: an agent installs a template it cloned without anyone
/// reviewing it, and every later `prepare --profile` runs that code.
#[test]
fn trust_without_a_terminal_needs_the_user_policy_and_the_exact_hash() {
    let home = TestHome::new();
    let (_, template) = workspace(&home, TEMPLATE);
    let hash = sha256(TEMPLATE.as_bytes());

    let error = home.fails(&["profile", "trust", s(&template)], 2, "untrusted_profile");
    assert_eq!(error["details"]["reason"], "noninteractive_trust_disabled");
    let error = home.fails(
        &["profile", "trust", s(&template), "--sha256", &hash],
        2,
        "untrusted_profile",
    );
    assert_eq!(error["details"]["reason"], "noninteractive_trust_disabled");
    assert!(!home.home().join("profiles/app.toml").exists());

    allow_sha256(&home);
    let error = home.fails(&["profile", "trust", s(&template)], 2, "untrusted_profile");
    assert_eq!(error["details"]["reason"], "sha256_required");
    let wrong = sha256(b"something else");
    let error = home.fails(
        &["profile", "trust", s(&template), "--sha256", &wrong],
        2,
        "untrusted_profile",
    );
    assert_eq!(error["details"]["reason"], "sha256_mismatch");

    let data = home.ok(&["profile", "trust", s(&template), "--sha256", &hash]);
    assert_eq!(data["approved"]["approved_via"], "sha256");
    let snapshot = home.home().join("profiles/app.toml");
    assert_eq!(std::fs::read_to_string(&snapshot).unwrap(), TEMPLATE);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&snapshot).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
    let ledger: serde_json::Value =
        serde_json::from_slice(&std::fs::read(home.home().join("trust/profiles.json")).unwrap())
            .unwrap();
    assert_eq!(ledger["profiles"]["app"]["origin_sha256"], hash);
}

/// Harm if it fails: a template edited after approval looks approved, so
/// nobody reviews what changed; or the edit runs instead of the approved copy.
#[test]
fn a_changed_template_is_reported_as_drift_and_the_trusted_copy_stays() {
    let home = TestHome::new();
    let (workspace, template) = workspace(&home, TEMPLATE);
    allow_sha256(&home);
    home.ok(&[
        "profile",
        "trust",
        s(&template),
        "--sha256",
        &sha256(TEMPLATE.as_bytes()),
    ]);
    let listed = home.ok(&["profile", "list", "--workspace", s(&workspace)]);
    assert_eq!(listed["profiles"][0]["trust"]["status"], "current");

    let changed = TEMPLATE.replace("\"60\"", "\"61\"");
    std::fs::write(&template, &changed).unwrap();
    let listed = home.ok(&["profile", "list", "--workspace", s(&workspace)]);
    assert_eq!(listed["profiles"][0]["trust"]["status"], "drifted");
    let shown = home.ok(&["profile", "show", "app", "--workspace", s(&workspace)]);
    assert_eq!(shown["trust"]["status"], "drifted");
    assert_eq!(shown["profile"]["services"]["api"]["command"][1], "60");
    let diff = home.ok(&["profile", "diff", "app", "--workspace", s(&workspace)]);
    assert_eq!(diff["same"], false);
    let lines: Vec<&str> = diff["lines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l.as_str().unwrap())
        .collect();
    assert!(
        lines.contains(&"-command = [\"/bin/sleep\", \"60\"]"),
        "{lines:?}"
    );
    assert!(
        lines.contains(&"+command = [\"/bin/sleep\", \"61\"]"),
        "{lines:?}"
    );

    let elsewhere = home.ok(&["profile", "list", "--workspace", s(home.path())]);
    assert_eq!(elsewhere["profiles"][0]["trust"]["status"], "no_template");
}

#[test]
fn revoke_removes_the_profile_and_its_record() {
    let home = TestHome::new();
    let (_, template) = workspace(&home, TEMPLATE);
    allow_sha256(&home);
    home.ok(&[
        "profile",
        "trust",
        s(&template),
        "--sha256",
        &sha256(TEMPLATE.as_bytes()),
    ]);
    let cache = home.home().join("cache/app/tools");
    std::fs::create_dir_all(&cache).unwrap();
    let data = home.ok(&["profile", "revoke", "app", "--purge-cache"]);
    assert_eq!(data["removed"], true);
    assert_eq!(data["cache_purged"], true);
    assert!(!home.home().join("profiles/app.toml").exists());
    let error = home.fails(&["profile", "show", "app"], 2, "untrusted_profile");
    assert_eq!(error["details"]["reason"], "not_trusted");
    home.fails(&["profile", "revoke", "app"], 2, "untrusted_profile");
}

/// Harm if it fails: a project's qracer.toml defines services and qracer
/// runs them though only $QRACER_HOME may decide what runs.
#[test]
fn a_project_file_that_defines_profiles_or_services_is_refused() {
    let home = TestHome::new();
    let root = home.path().join("project/qracer");
    std::fs::create_dir_all(&root).unwrap();
    for table in [
        "[profiles.app]\nadapter = \"fake\"\n",
        "[services.api]\ncommand = [\"/bin/sleep\", \"1\"]\n",
    ] {
        std::fs::write(
            root.join("qracer.toml"),
            format!("schema_version = 1\n{table}"),
        )
        .unwrap();
        let error = home.fails(
            &["prepare", "--adapter", "fake", "--root", s(&root)],
            2,
            "untrusted_profile",
        );
        assert_eq!(error["details"]["reason"], "project_file");
    }
}
