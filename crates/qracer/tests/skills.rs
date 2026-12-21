//! `qracer skills` prints the SKILL.md files of the repository verbatim.

use assert_cmd::Command;
use serde_json::Value;

const SKILL: &str = include_str!("../../../skills/qracer/SKILL.md");

fn qracer() -> Command {
    Command::new(env!("CARGO_BIN_EXE_qracer"))
}

#[test]
fn get_prints_skill_verbatim() {
    let output = qracer().args(["skills", "get", "qracer"]).output().unwrap();
    assert!(output.status.success());
    assert_eq!(String::from_utf8(output.stdout).unwrap(), SKILL);

    let default = qracer().args(["skills", "get"]).output().unwrap();
    assert_eq!(String::from_utf8(default.stdout).unwrap(), SKILL);
}

#[test]
fn get_json_and_list() {
    let output = qracer().args(["--json", "skills", "get"]).output().unwrap();
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["data"]["content"], SKILL);

    let output = qracer()
        .args(["--json", "skills", "list"])
        .output()
        .unwrap();
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["data"]["skills"], serde_json::json!(["qracer"]));
}

#[test]
fn skill_has_agent_skills_front_matter() {
    let mut lines = SKILL.lines();
    assert_eq!(lines.next(), Some("---"));
    assert_eq!(lines.next(), Some("name: qracer"));
    assert!(lines.next().unwrap().starts_with("description: "));
    assert_eq!(lines.next(), Some("---"));
}

#[test]
fn unknown_skill_is_usage_error() {
    qracer().args(["skills", "get", "nope"]).assert().code(2);
}

fn references() -> Vec<(String, String)> {
    let dir =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../skills/qracer/references");
    let mut found: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|e| e == "md"))
        .map(|path| {
            (
                path.file_stem().unwrap().to_string_lossy().into_owned(),
                std::fs::read_to_string(&path).unwrap(),
            )
        })
        .collect();
    found.sort();
    found
}

#[test]
fn every_reference_file_prints_verbatim_and_is_named_in_the_skill() {
    let references = references();
    assert!(!references.is_empty());
    for (name, content) in &references {
        let output = qracer()
            .args(["skills", "get", "qracer", "--reference", name])
            .output()
            .unwrap();
        assert!(output.status.success(), "{name}");
        assert_eq!(&String::from_utf8(output.stdout).unwrap(), content);
        assert!(
            SKILL.contains(&format!("--reference {name}")),
            "SKILL.md does not point to {name}"
        );
    }
}

#[test]
fn get_json_reference_names_the_reference() {
    let output = qracer()
        .args([
            "--json",
            "skills",
            "get",
            "qracer",
            "--reference",
            "recording",
        ])
        .output()
        .unwrap();
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["data"]["name"], "qracer");
    assert_eq!(value["data"]["reference"], "recording");
    let (_, content) = references()
        .into_iter()
        .find(|(name, _)| name == "recording")
        .unwrap();
    assert_eq!(value["data"]["content"], content);
}

#[test]
fn unknown_reference_is_usage_error() {
    qracer()
        .args(["skills", "get", "qracer", "--reference", "nope"])
        .assert()
        .code(2);
}

#[test]
fn the_core_skill_stays_small() {
    assert!(
        SKILL.len() <= 25 * 1024,
        "SKILL.md is {} bytes",
        SKILL.len()
    );
}

#[test]
fn skill_text_names_no_developer_test_gate() {
    let texts = std::iter::once(SKILL.to_owned()).chain(references().into_iter().map(|(_, c)| c));
    for text in texts {
        for word in [
            "QRACER_RECORDING_TESTS",
            "QRACER_BROWSER_TESTS",
            "QRACER_MACOS_TESTS",
        ] {
            assert!(!text.contains(word), "{word}");
        }
    }
}
