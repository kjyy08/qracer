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

#[test]
fn skill_documents_observation_uncertain_and_guard_observe_only_contracts() {
    for (label, text) in [
        ("SKILL.md", SKILL.to_owned()),
        ("errors.md", reference("errors")),
        ("macos.md", reference("macos")),
        ("act.md", reference("act")),
    ] {
        assert!(
            text.contains("observation_uncertain"),
            "{label} must cover observation_uncertain"
        );
        assert!(
            text.contains("observe_only"),
            "{label} must tie observation_uncertain to observe_only"
        );
        assert!(
            text.contains("unverified"),
            "{label} must state honest unverified reporting for observation_uncertain"
        );
    }

    for (label, text) in [
        ("SKILL.md", SKILL.to_owned()),
        ("errors.md", reference("errors")),
    ] {
        for guard in [
            "focus_disturbed",
            "window_raised",
            "pointer_disturbed",
            "global_input_leaked",
        ] {
            assert!(
                text.contains(guard),
                "{label} missing post-action guard {guard}"
            );
        }
        assert!(
            text.contains("action_dispatched") && text.contains("observe_only"),
            "{label} must link post-action guards to action_dispatched: true and observe_only"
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
            text.contains("window_covered") && text.contains("resume_needs_snapshot"),
            "{label} must document the window_covered / resume_needs_snapshot loop-break rule"
        );
    }

    for (label, text) in [("SKILL.md", SKILL.to_owned()), ("act.md", reference("act"))] {
        assert!(
            text.contains("--require-effect")
                && text.contains("replace-text")
                && text.contains("set-value"),
            "{label} must clarify --expect vs read-back ops and --require-effect"
        );
    }
}

#[test]
fn skill_documents_speed_recovery_shot_and_model_guardrails() {
    for (label, text) in [("SKILL.md", SKILL.to_owned()), ("act.md", reference("act"))] {
        assert!(
            text.contains("--actions") && text.contains("--diff"),
            "{label} must cover --actions batching boundaries and --diff restrictions"
        );
        for reason in [
            "stale_ref",
            "element_gone",
            "document_replaced",
            "partial_action",
        ] {
            assert!(
                text.contains(reason),
                "{label} must prohibit --diff recovery after {reason}"
            );
        }
    }

    assert!(
        SKILL.contains("protected_interval") && SKILL.contains("--allow-system-capture"),
        "SKILL.md must state snapshot vs shot decision rules with protection and OS capture guards"
    );
    assert!(
        SKILL.contains("subagent") || SKILL.contains("fast model") || SKILL.contains("Fast model"),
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
        "SKILL.md should be trimmed to ~16-18 KB (<= 19000 bytes), got {} bytes",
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
}
