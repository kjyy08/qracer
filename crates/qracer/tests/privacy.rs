//! `qracer protect` and secret fields through the CLI ↔ daemon path with the
//! in-process fake adapter. Inputs are synthetic markers; every file of the
//! bundle is checked, next to the same input in an ordinary field.

mod common;

use std::path::{Path, PathBuf};

use common::{TestHome, assert_manifest_matches};

/// Stands for a secret. Synthetic, never a real credential.
const MARK: &str = "SYNTH-SECRET-C2LV";

fn files_containing(dir: &Path, needle: &str) -> Vec<PathBuf> {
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

/// Opens a note in the fake app and sets its title box to `MARK`; returns
/// the evidence directory after cleanup.
fn type_title(home: &TestHome, target: &str) -> PathBuf {
    let prepared = home.ok(&["prepare", "--adapter", "fake", "--target", target]);
    let session = prepared["session"].as_str().unwrap().to_owned();
    let dir = PathBuf::from(prepared["evidence_dir"].as_str().unwrap());
    home.ok(&["snapshot", "--session", &session]);
    home.ok(&[
        "act",
        "--session",
        &session,
        "--ref",
        "@1:e2",
        "--op",
        "press",
    ]);
    let snap = home.ok(&["snapshot", "--session", &session]);
    let title = format!("@{}:e4", snap["generation"]);
    let typed = home.ok(&[
        "act",
        "--session",
        &session,
        "--ref",
        &title,
        "--op",
        "set-value",
        "--value",
        MARK,
    ]);
    assert_eq!(typed["verification"]["verdict"], "verified");
    let shown = home.ok(&["snapshot", "--session", &session]);
    let reply = serde_json::to_string(&shown).unwrap() + &serde_json::to_string(&typed).unwrap();
    home.ok(&["cleanup", "--session", &session]);
    assert_manifest_matches(&dir);
    if target.contains("secure_title") {
        assert!(!reply.contains(MARK), "replies repeat the secret: {reply}");
    } else {
        assert!(reply.contains(MARK), "control: an ordinary value is shown");
    }
    dir
}

#[test]
fn a_secret_field_keeps_its_value_out_of_the_bundle_and_an_ordinary_one_does_not() {
    let home = TestHome::new();
    let ordinary = type_title(&home, "demo");
    assert!(!files_containing(&ordinary, MARK).is_empty());
    let secret = type_title(&home, r#"{"app": "demo", "secure_title": true}"#);
    assert_eq!(files_containing(&secret, MARK), Vec::<PathBuf>::new());
}

#[test]
fn protect_refuses_png_until_it_ends_and_withholds_snapshot_text() {
    let home = TestHome::new();
    let session = home.prepare_fake("demo");
    home.ok(&["snapshot", "--session", &session]);
    home.ok(&["shot", "--session", &session]);

    let started = home.ok(&[
        "protect",
        "start",
        "--session",
        &session,
        "--label",
        "login",
    ]);
    assert_eq!(started["state"], "protected");
    assert_eq!(started["reasons"], serde_json::json!(["explicit"]));
    let refused = home.fails(&["shot", "--session", &session], 1, "permission_denied");
    assert_eq!(refused["details"]["reason"], "protected_interval");
    let during = home.ok(&["snapshot", "--session", &session]);
    let status = home.ok(&["protect", "status", "--session", &session]);
    assert_eq!(status["state"], "protected");
    home.fails(
        &[
            "protect",
            "start",
            "--session",
            &session,
            "--label",
            "not an id",
        ],
        2,
        "invalid_args",
    );

    let ended = home.ok(&["protect", "end", "--session", &session]);
    assert_eq!(ended["state"], "unprotected");
    home.ok(&["shot", "--session", &session]);
    let cleaned = home.ok(&["cleanup", "--session", &session]);
    let dir = PathBuf::from(cleaned["sessions"][0]["evidence_dir"].as_str().unwrap());
    assert_manifest_matches(&dir);

    let stored = std::fs::read_to_string(during["artifacts"][0].as_str().unwrap()).unwrap();
    assert!(!stored.contains("Fake Notes"), "{stored}");
    assert!(stored.contains("text_withheld"));
    let shots: Vec<_> = std::fs::read_dir(dir.join("shots"))
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().is_some_and(|x| x == "png"))
        .collect();
    assert_eq!(shots.len(), 2, "one PNG before and one after the interval");
}
