//! `select-text` and `replace-text` through the CLI and the daemon, on the
//! fake adapter's title box.

mod common;

use common::TestHome;
use serde_json::json;

/// Harm if it fails: the CLI edits a guessed place, reports an unread edit as
/// verified, or reports a semantic selection as mouse and keyboard input.
#[test]
fn replace_text_by_context_is_verified_refused_when_ambiguous_and_reported_semantic() {
    let home = TestHome::new();
    let session = home.prepare_fake("demo");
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
    home.ok(&["snapshot", "--session", &session]);
    home.ok(&[
        "act",
        "--session",
        &session,
        "--ref",
        "@2:e4",
        "--op",
        "set-value",
        "--value",
        "값=old; 값=old;",
    ]);
    home.ok(&["snapshot", "--session", &session]);

    let ambiguous = json!({"text": "old", "with": "new"}).to_string();
    let error = home.fails(
        &[
            "act",
            "--session",
            &session,
            "--ref",
            "@3:e4",
            "--op",
            "replace-text",
            "--value",
            &ambiguous,
        ],
        1,
        "adapter_failed",
    );
    assert_eq!(error["details"]["reason"], "ambiguous_match");
    assert_eq!(error["details"]["matches"], 2);
    assert_eq!(error["details"]["action_dispatched"], false);

    let missing_with = json!({"text": "old"}).to_string();
    let error = home.fails(
        &[
            "act",
            "--session",
            &session,
            "--ref",
            "@3:e4",
            "--op",
            "replace-text",
            "--value",
            &missing_with,
        ],
        2,
        "invalid_args",
    );
    assert_eq!(error["details"]["action_dispatched"], false);

    let second = json!({"text": "old", "prefix": "; 값=", "with": "새 값"}).to_string();
    let done = home.ok(&[
        "act",
        "--session",
        &session,
        "--ref",
        "@3:e4",
        "--op",
        "replace-text",
        "--value",
        &second,
        "--input",
        "human",
    ]);
    assert_eq!(done["verification"]["verdict"], "verified");
    assert_eq!(done["input_path"], "semantic");
    assert_eq!(done["fallback_reason"], "selection_by_accessibility");
    assert!(
        done["warnings"]
            .as_array()
            .is_some_and(|w| w.iter().any(|w| w["code"] == "semantic_fallback")),
        "{done:#}"
    );
    let snapshot = home.ok(&["snapshot", "--session", &session]);
    let title = snapshot["root"].to_string();
    assert!(title.contains("값=old; 값=새 값;"), "{title}");

    let refused = home.fails(
        &[
            "act",
            "--session",
            &session,
            "--ref",
            "@4:e4",
            "--op",
            "replace-text",
            "--value",
            &json!({"text": "old", "with": "x"}).to_string(),
            "--input",
            "human",
            "--no-fallback",
        ],
        1,
        "adapter_failed",
    );
    assert_eq!(refused["details"]["reason"], "human_path_unavailable");

    let select = json!({"text": "새 값", "prefix": "값="}).to_string();
    let selected = home.ok(&[
        "act",
        "--session",
        &session,
        "--ref",
        "@4:e4",
        "--op",
        "select-text",
        "--value",
        &select,
    ]);
    assert_eq!(selected["verification"]["verdict"], "verified");
    assert_eq!(selected["input_path"], "semantic");
    home.ok(&["cleanup", "--session", &session]);
}
