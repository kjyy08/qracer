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

fn reference(name: &str) -> String {
    references()
        .into_iter()
        .find(|(ref_name, _)| ref_name == name)
        .unwrap_or_else(|| panic!("missing reference {name}"))
        .1
}

/// Returns true if any single line or bullet/table row (case-insensitive for
/// prose words when matched via lowercase) contains every required substring.
fn has_line_with(text: &str, tokens: &[&str]) -> bool {
    text.lines().any(|line| {
        let lower = line.to_ascii_lowercase();
        tokens
            .iter()
            .all(|token| lower.contains(&token.to_ascii_lowercase()))
    })
}

/// Returns true if any single Markdown paragraph (`\n\n`-delimited block)
/// contains every required substring.
fn has_paragraph_with(text: &str, tokens: &[&str]) -> bool {
    text.split("\n\n").any(|para| {
        let lower = para.to_ascii_lowercase();
        tokens
            .iter()
            .all(|token| lower.contains(&token.to_ascii_lowercase()))
    })
}

#[test]
fn skill_documents_observation_uncertain_and_guard_observe_only_contracts() {
    for (label, text) in [
        ("SKILL.md", SKILL.to_owned()),
        ("errors.md", reference("errors")),
        ("macos.md", reference("macos")),
        ("act.md", reference("act")),
    ] {
        assert!(
            has_line_with(
                &text,
                &[
                    "observation_uncertain",
                    "observe_only",
                    "unverified",
                    "resend",
                ],
            ),
            "{label} must tie observation_uncertain to observe_only, no resend, and unverified on the same line/entry"
        );
    }

    // Separate the three observation_uncertain reply/evidence paths in errors.md, act.md, and macos.md.
    for (label, text) in [
        ("errors.md", reference("errors")),
        ("macos.md", reference("macos")),
        ("act.md", reference("act")),
    ] {
        assert!(
            has_paragraph_with(
                &text,
                &[
                    "observation_uncertain",
                    "wait",
                    "adapter_failed",
                    "condition_status",
                    "met",
                    "data.expect.error",
                    "--require-effect",
                    "effect",
                ],
            ),
            "{label} must distinguish observation_uncertain across wait, act --expect (data.expect.error), and act --require-effect (internal effect step)"
        );
    }

    for (label, text) in [
        ("SKILL.md", SKILL.to_owned()),
        ("errors.md", reference("errors")),
    ] {
        assert!(
            has_line_with(
                &text,
                &[
                    "focus_disturbed",
                    "window_raised",
                    "pointer_disturbed",
                    "global_input_leaked",
                    "action_dispatched: true",
                    "observe_only",
                    "resend",
                ],
            ),
            "{label} must co-locate all 4 post-action guards with action_dispatched: true, observe_only, and no-resend prohibition"
        );
    }
}

#[test]
fn skill_documents_window_covered_and_expect_contracts() {
    for (label, text) in [
        ("SKILL.md", SKILL.to_owned()),
        ("errors.md", reference("errors")),
        ("act.md", reference("act")),
    ] {
        assert!(
            has_line_with(
                &text,
                &["window_covered", "resume_needs_snapshot", "snapshot"],
            ),
            "{label} must document the window_covered / resume_needs_snapshot loop-break rule on the same line/entry"
        );
    }

    for (label, text) in [("SKILL.md", SKILL.to_owned()), ("act.md", reference("act"))] {
        assert!(
            has_paragraph_with(
                &text,
                &[
                    "set-value",
                    "type-text",
                    "select-text",
                    "replace-text",
                    "value_read_back",
                    "adapter",
                ],
            ),
            "{label} must include select-text and state that value_read_back depends on the adapter/op"
        );
        assert!(
            has_paragraph_with(
                &text,
                &[
                    "--require-effect",
                    "unchanged",
                    "value_read_back",
                    "verified",
                ],
            ),
            "{label} must clarify --require-effect unchanged outcome, skip when already verified via value_read_back, and that effect change alone is never verified"
        );
    }
}

#[test]
fn skill_documents_speed_recovery_shot_and_model_guardrails() {
    for (label, text) in [("SKILL.md", SKILL.to_owned()), ("act.md", reference("act"))] {
        assert!(
            has_line_with(
                &text,
                &[
                    "--diff",
                    "stale_ref",
                    "element_gone",
                    "document_replaced",
                    "partial_action",
                ],
            ),
            "{label} must prohibit --diff recovery after stale_ref, element_gone, document_replaced, and partial_action in one rule"
        );
        assert!(
            has_paragraph_with(
                &text,
                &[
                    "post_action_guard",
                    "failed_index",
                    "partial_action",
                    "snapshot",
                ],
            ),
            "{label} must document post_action_guard priority (preserving failed_index) over partial_action and require confirming state before sending remaining entries"
        );
    }

    assert!(
        has_line_with(
            SKILL,
            &[
                "shot",
                "snapshot",
                "protected_interval",
                "--allow-system-capture"
            ],
        ),
        "SKILL.md must state snapshot vs shot decision rules with protection and OS capture guards"
    );
    assert!(
        has_line_with(SKILL, &["subagent", "2 consecutive"])
            || has_line_with(SKILL, &["fast model", "2 consecutive"]),
        "SKILL.md must include fast-model / subagent guardrails"
    );
}

#[test]
fn evidence_reference_matches_stats_and_timing_contract() {
    let evidence = reference("evidence");
    for token in [
        "steps.jsonl",
        "qracer evidence stats",
        "by_act_op",
        "effective_act_tps",
        "wall_span_tps",
        "unmeasured_steps",
        "parse_error_lines",
        "partially_observed_acts",
        "partial_observation_rate",
        "protect",
        "expect",
        "effect",
        "link",
        "cleanup",
    ] {
        assert!(
            evidence.contains(token),
            "evidence.md missing contract detail: {token}"
        );
    }
    assert!(
        has_paragraph_with(&evidence, &["link_lost", "prepare", "timing_ms"]),
        "evidence.md must document the prepare link_lost error exception where timing_ms may be absent"
    );
    assert!(
        SKILL.contains("qracer evidence stats"),
        "SKILL.md must expose qracer evidence stats"
    );
}

#[test]
fn macos_reference_matches_travel_and_adaptive_focus_settle() {
    let macos = reference("macos");
    assert!(
        !macos.contains("296 ms"),
        "macos.md must not retain outdated 296 ms cursor travel claim"
    );
    for token in [
        "90–280 ms",
        "cursor_travel_ms",
        "0..=1000",
        "mouseMoved",
        "focus_settle_ms",
        "50 ms",
        "75 ms",
        "150 ms",
        "config.toml",
    ] {
        assert!(
            macos.contains(token),
            "macos.md missing updated timing/config detail: {token}"
        );
    }
}

#[test]
fn core_skill_is_compact_and_preserves_eval_and_routing_contracts() {
    assert!(
        SKILL.len() <= 19_000,
        "SKILL.md should stay ~16-18 KB (<= 19000 bytes), got {} bytes",
        SKILL.len()
    );
    assert!(
        SKILL.contains("qracer skills get qracer --reference <name>"),
        "SKILL.md must document embedded reference lookup via CLI"
    );
    for required in [
        "--allow-foreground",
        "@<generation>:e<n>",
        "--json",
        "cleanup",
        "returned",
        "conditions",
        "evidence",
        "not_checked",
        "unsupported",
        "skipped",
        "manifest.json",
        "untrusted_adapter_config",
        "$QRACER_HOME/config.toml",
        "scenes/",
        "qracer map validate",
    ] {
        assert!(
            SKILL.contains(required),
            "SKILL.md lost eval-required rule/token: {required}"
        );
    }

    // Restored safety conditions (audit item 4).
    assert!(
        has_line_with(SKILL, &["qracer profile trust", "human"]),
        "SKILL.md must state that qracer profile trust is approved only by a human"
    );
    assert!(
        has_line_with(SKILL, &["protect end", "left the screen"]),
        "SKILL.md must state that protect end runs only after sensitive content has left the screen"
    );
    assert!(
        has_line_with(SKILL, &["continues after recording stops", "protect end"]),
        "SKILL.md must state that protection continues after recording stops until protect end or cleanup"
    );
    assert!(
        has_line_with(
            SKILL,
            &["macos", "--allow-system-capture", "Screen Recording"],
        ),
        "SKILL.md must state that macOS recording requires --allow-system-capture and Screen Recording permission"
    );

    // Feature map precision (audit item 6).
    assert!(
        has_paragraph_with(
            SKILL,
            &[
                "qracer.toml",
                "schema_version",
                "default_adapter",
                "evidence_dir",
                "[prepare]"
            ],
        ),
        "SKILL.md must accurately describe qracer.toml fields while scoping default_adapter to adapter selection"
    );
    assert!(
        has_paragraph_with(
            SKILL,
            &[
                "map promote",
                "passed",
                "map init",
                "same options",
                "--apply PLAN_ID"
            ],
        ),
        "SKILL.md must state that map promote promotes only passed steps and map init/update require the same options plus --apply PLAN_ID"
    );
}
