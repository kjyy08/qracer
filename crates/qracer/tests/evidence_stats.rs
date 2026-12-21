use assert_cmd::Command;
use serde_json::{Value, json};

fn write_bundle(root: &std::path::Path, id: &str, lines: &[Value], summary: Option<Value>) {
    let dir = root.join(id);
    std::fs::create_dir_all(&dir).unwrap();
    let content = lines
        .iter()
        .map(|v| serde_json::to_string(v).unwrap())
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(dir.join("steps.jsonl"), format!("{content}\n")).unwrap();
    if let Some(summary) = summary {
        std::fs::write(
            dir.join("summary.json"),
            serde_json::to_string_pretty(&summary).unwrap(),
        )
        .unwrap();
    }
}

#[test]
fn evidence_stats_aggregates_latency_verdicts_safety_and_consistency() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();

    let s1_steps = vec![
        json!({
            "seq": 1,
            "ts_start": "2026-12-21T10:00:00.000Z",
            "ts_end": "2026-12-21T10:00:00.120Z",
            "session": "01JSTATS000000000000000001",
            "target": {"adapter": "macos", "identity": "com.example.App"},
            "op": "snapshot",
            "request": {},
            "result": {"returned": true},
            "detail": {"timing_ms": {"total": 120, "adapter": 115}}
        }),
        json!({
            "seq": 2,
            "ts_start": "2026-12-21T10:00:00.200Z",
            "ts_end": "2026-12-21T10:00:00.400Z",
            "session": "01JSTATS000000000000000001",
            "target": {"adapter": "macos", "identity": "com.example.App"},
            "op": "act",
            "request": {"op": "press"},
            "result": {"returned": true},
            "verification": {"verdict": "verified", "effect": "changed"},
            "detail": {
                "timing_ms": {"total": 200, "adapter": 180},
                "guard": {
                    "window_raised": false,
                    "global_input_events": 0,
                    "pointer_moved_px": 0.0
                }
            }
        }),
        json!({
            "seq": 3,
            "ts_start": "2026-12-21T10:00:00.500Z",
            "ts_end": "2026-12-21T10:00:00.900Z",
            "session": "01JSTATS000000000000000001",
            "target": {"adapter": "macos", "identity": "com.example.App"},
            "op": "act",
            "request": {"op": "set-value"},
            "result": {
                "returned": false,
                "error": {
                    "code": "adapter_failed",
                    "message": "window raised",
                    "details": {
                        "reason": "window_raised",
                        "action_dispatched": true,
                        "guard": {"window_raised": true}
                    }
                }
            },
            "detail": {"timing_ms": {"total": 400, "adapter": 380}}
        }),
        json!({
            "seq": 4,
            "ts_start": "2026-12-21T10:00:01.000Z",
            "ts_end": "2026-12-21T10:00:01.500Z",
            "session": "01JSTATS000000000000000001",
            "target": {"adapter": "macos", "identity": "com.example.App"},
            "op": "expect",
            "request": {},
            "result": {
                "returned": false,
                "error": {
                    "code": "adapter_failed",
                    "message": "condition observation is uncertain",
                    "details": {"reason": "observation_uncertain"}
                }
            },
            "detail": {"timing_ms": {"total": 500}}
        }),
        json!({
            "seq": 5,
            "ts_start": "2026-12-21T10:00:01.600Z",
            "ts_end": "2026-12-21T10:00:01.700Z",
            "session": "01JSTATS000000000000000001",
            "target": {"adapter": "macos", "identity": "com.example.App"},
            "op": "shot",
            "request": {},
            "result": {"returned": true},
            "shot": {
                "id": "s1",
                "width": 100,
                "height": 100,
                "capture": {
                    "source": "operating_system",
                    "coordinate_space": "window",
                    "system_recording_indicator": true
                }
            },
            "detail": {"timing_ms": {"total": 100}}
        }),
    ];

    let s2_steps = vec![json!({
        "seq": 1,
        "ts_start": "2026-12-21T10:01:00.000Z",
        "ts_end": "2026-12-21T10:01:00.050Z",
        "session": "01JSTATS000000000000000002",
        "target": {"adapter": "web", "identity": "http://127.0.0.1:4100"},
        "op": "act",
        "request": {"op": "click"},
        "result": {"returned": true},
        "verification": {"verdict": "unknown", "effect": "no_change"}
    })];

    write_bundle(root, "01JSTATS000000000000000001", &s1_steps, None);
    write_bundle(root, "01JSTATS000000000000000002", &s2_steps, None);

    let output = Command::cargo_bin("qracer")
        .unwrap()
        .args(["evidence", "stats", root.to_str().unwrap(), "--json"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let envelope: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(envelope["ok"], true, "{envelope:#}");
    let data = &envelope["data"];
    assert_eq!(data["bundles"], 2);
    assert_eq!(data["steps_total"], 6);
    assert_eq!(data["by_surface"]["macos"]["count"], 5);
    assert_eq!(data["by_surface"]["web"]["count"], 1);
    assert_eq!(data["by_surface"]["web"]["p50_ms"], 50);
    assert_eq!(data["by_op"]["act"]["count"], 3);
    assert_eq!(data["by_op"]["act"]["p50_ms"], 200);
    assert_eq!(data["by_act_op"]["press"]["count"], 1);
    assert_eq!(data["verdict_distribution"]["verified"], 1);
    assert_eq!(data["verdict_distribution"]["unknown"], 1);
    assert_eq!(data["effect_distribution"]["changed"], 1);
    assert_eq!(data["effect_distribution"]["no_change"], 1);
    assert_eq!(data["observation_uncertain"]["count"], 1);
    assert_eq!(data["observation_uncertain"]["total_condition_checks"], 1);
    assert_eq!(data["safety"]["window_raised"], 1);
    assert_eq!(data["safety"]["guard_checked_acts"], 2);
    assert_eq!(data["safety"]["system_capture_indicator_count"], 1);
    assert!(data["tps"]["effective_act_tps"].as_f64().unwrap() > 0.0);
}
