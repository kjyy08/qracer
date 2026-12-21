use super::*;
use crate::evidence::{StepResult, TargetRecord};
use crate::protocol::{Error, ErrorCode};
use crate::session::SessionId;
use serde_json::json;

/// Synthetic marker that stands for a secret in these tests. Never a real
/// credential.
const MARK: &str = "SYNTH-BATCH-SECRET-3K9W";

fn batch_step(request: Value) -> StepRecord {
    StepRecord {
        seq: 4,
        ts_start: "t0".into(),
        ts_end: "t1".into(),
        session: SessionId::parse("S1").unwrap(),
        feature_id: None,
        scene_id: None,
        target: TargetRecord::default(),
        op: "act".into(),
        request,
        producer: None,
        generation: Some(2),
        result: StepResult::ok(),
        input_class: None,
        input_path: None,
        fallback_reason: None,
        foreground_switched: None,
        focus_change_observed: None,
        condition: None,
        artifacts: vec![],
        diagnostics: None,
        verification: None,
        shot: None,
        target_profile: None,
        restored: None,
        detail: None,
        privacy: None,
    }
}

fn batch_request() -> Value {
    json!({
        "session": "S1",
        "request_id": "b-1",
        "actions": [
            {"op": "click", "ref": "@2:e4"},
            {"op": "wait", "ms": 200},
            {"op": "type-text", "ref": "@2:e5", "value": MARK, "input": "human"},
            {"op": "click", "at": "s3:10,20"},
            {"op": "key", "ref": "@2:e5", "value": "enter"},
        ],
    })
}

fn batch_detail() -> Value {
    json!({
        "delivery": {"status": "adapter_returned", "dispatch_invoked": true},
        "batch": {
            "count": 5,
            "dispatched_count": 4,
            "steps": [
                {"index": 0, "op": "click", "status": "dispatched", "started_ms": 0,
                 "ended_ms": 40, "input_path": "human", "input_class": "targeted-input",
                 "detail": {"at": {"x": 1, "y": 2}, "pointer_events": [{"x": 3}]}},
                {"index": 2, "op": "type-text", "status": "dispatched", "started_ms": 240,
                 "ended_ms": 400, "input_path": "human", "detail": {"typed": MARK}},
            ],
        },
    })
}

#[test]
fn a_batch_on_a_secret_field_withholds_every_entry_value_and_its_echoes() {
    let mut step = batch_step(batch_request());
    step.detail = Some(batch_detail());
    step.privacy = Some(StepPrivacy::of(Reason::SensitiveTarget));
    sanitize_step(&mut step);
    let text = serde_json::to_string(&step).unwrap();
    assert!(!text.contains(MARK), "{text}");
    assert!(!text.contains("pointer_events"), "{text}");
    let actions = &step.request["actions"];
    assert_eq!(actions[2]["value"], REDACTED);
    assert_eq!(actions[4]["value"], REDACTED);
    assert_eq!(actions[0]["ref"], "@2:e4");
    assert_eq!(actions[2]["op"], "type-text");
    assert_eq!(actions[1]["ms"], 200);
    let batch = &step.detail.as_ref().unwrap()["batch"];
    assert_eq!(batch["dispatched_count"], 4);
    assert_eq!(batch["count"], 5);
    assert_eq!(batch["steps"][1]["started_ms"], 240);
    assert_eq!(batch["steps"][1]["status"], "dispatched");
    assert!(batch["steps"][0].get("detail").is_none());
    let withheld = &step.privacy.as_ref().unwrap().withheld;
    assert!(withheld.contains("request.actions[].value"), "{withheld:?}");

    let again = step.clone();
    sanitize_step(&mut step);
    assert_eq!(step, again, "sanitizing twice changes nothing");
}

#[test]
fn a_protected_batch_keeps_entry_ops_refs_and_waits_only() {
    let mut step = batch_step(batch_request());
    step.detail = Some(batch_detail());
    step.privacy = Some(StepPrivacy::of(Reason::Explicit));
    sanitize_step(&mut step);
    let text = serde_json::to_string(&step).unwrap();
    assert!(!text.contains(MARK), "{text}");
    assert!(!text.contains("s3:10,20"), "{text}");
    assert!(!text.contains("enter"), "{text}");
    assert_eq!(
        step.request["actions"],
        json!([
            {"op": "click", "ref": "@2:e4"},
            {"op": "wait", "ms": 200},
            {"op": "type-text", "ref": "@2:e5", "input": "human"},
            {"op": "click"},
            {"op": "key", "ref": "@2:e5"},
        ])
    );
    assert_eq!(step.request["request_id"], "b-1");
    assert_eq!(
        step.detail.as_ref().unwrap()["batch"]["steps"][0]["ended_ms"],
        40
    );
}

#[test]
fn the_dispatch_record_withholds_batch_values_like_the_step() {
    let early = sanitize_request(&batch_request(), &StepPrivacy::of(Reason::TargetUnverified));
    assert!(!early.to_string().contains(MARK), "{early}");
    assert_eq!(early["actions"][2]["value"], REDACTED);
    let mut step = batch_step(batch_request());
    step.privacy = Some(StepPrivacy::of(Reason::TargetUnverified));
    sanitize_step(&mut step);
    assert_eq!(step.request, early);
}

#[test]
fn a_stopped_batch_keeps_its_counts_and_step_times_but_no_text() {
    let mut error = Error::new(
        ErrorCode::AdapterFailed,
        format!("stopped while typing {MARK}"),
    )
    .with_details(json!({
        "reason": "user_intervention",
        "action_dispatched": true,
        "phase": "partial_action",
        "retry": "observe_only",
        "count": 5,
        "dispatched_count": 2,
        "failed_index": 2,
        "steps": [
            {"index": 0, "op": "click", "status": "dispatched", "started_ms": 0, "ended_ms": 40,
             "input_path": "human"},
            {"index": 1, "op": "wait", "status": "waited", "started_ms": 40, "ended_ms": 240},
        ],
        "failure": {"message": MARK},
    }));
    withhold_from_error(&batch_request(), &mut error);
    let text = format!("{error:?}");
    assert!(!text.contains(MARK), "{text}");
    assert_eq!(error.details["dispatched_count"], 2);
    assert_eq!(error.details["failed_index"], 2);
    assert_eq!(error.details["count"], 5);
    assert_eq!(error.details["phase"], "partial_action");
    assert_eq!(error.details["steps"][1]["ended_ms"], 240);
    assert_eq!(error.details["steps"][0]["input_path"], "human");
    assert!(error.details.get("failure").is_none());

    let mut detail = batch_detail();
    let mut verification = json!({"verdict": "unknown", "effect": "changed"});
    withhold_from_reply(&batch_request(), &mut detail, &mut verification);
    assert!(!detail.to_string().contains(MARK), "{detail}");
    assert_eq!(detail["batch"]["dispatched_count"], 4);
}

/// Synthetic key text standing for a secret. Never a real credential.
const KEY_PART: &str = "SYNTHKEYPART8";
/// Synthetic address given where a ref belongs. Never a real site.
const ADDRESS: &str = "https://bank.example/SYNTHADDR5";

fn key_request() -> Value {
    json!({
        "session": "S1",
        "actions": [
            {"op": "click", "ref": "@2:e4"},
            {"op": "key", "ref": "@2:e5", "value": format!("{KEY_PART}+A")},
        ],
    })
}

/// Harm if it fails: a key such as `SECRET+A` sent to a secret field comes
/// back in an error that names only its modifier part (`"SECRET"`).
#[test]
fn an_error_naming_part_of_a_key_is_withheld_in_the_reply_and_the_record() {
    let refused = || {
        Error::invalid_args(format!("unknown modifier {KEY_PART:?}; use Ctrl"))
            .with_details(json!({"reason": "bad_key", "index": 1}))
    };
    let mut error = refused();
    withhold_from_error(&key_request(), &mut error);
    assert!(!format!("{error:?}").contains(KEY_PART), "{error:?}");
    assert_eq!(error.details["index"], 1);

    let mut step = batch_step(key_request());
    step.result = StepResult::failed(refused());
    step.privacy = Some(StepPrivacy::of(Reason::SensitiveTarget));
    sanitize_step(&mut step);
    let stored = serde_json::to_string(&step).unwrap();
    assert!(!stored.contains(KEY_PART), "{stored}");
    assert_eq!(step.result.error.as_ref().unwrap().details["index"], 1);
}

/// Harm if it fails: while the session is protected the reply to a refused
/// action shows the text it was given (a key, an address given as a ref)
/// in its message, though the record withholds it.
#[test]
fn a_refusal_while_protected_shows_no_message_text() {
    let request = json!({"session": "S1", "actions": [{"op": "press", "ref": ADDRESS}]});
    let mut error = Error::invalid_args(format!("invalid element ref {ADDRESS:?}"))
        .with_details(json!({"reason": "bad_ref", "index": 0}))
        .before_dispatch();
    withhold_from_action_error(&request, &StepPrivacy::of(Reason::Explicit), &mut error);
    assert!(!format!("{error:?}").contains("SYNTHADDR5"), "{error:?}");
    assert_eq!(error.details["index"], 0);
    assert_eq!(error.details["action_dispatched"], false);

    let mut open = Error::invalid_args("actions[0]: no target").with_details(json!({"index": 0}));
    withhold_from_action_error(&request, &StepPrivacy::default(), &mut open);
    assert_eq!(open.message, "actions[0]: no target");
}

/// Harm if it fails: an address or other text given where a ref belongs
/// passes as a code and is stored while protected or on a secret field.
#[test]
fn only_element_refs_are_kept_in_ref_fields() {
    let request = json!({
        "session": "S1",
        "ref": ADDRESS,
        "op": "press",
        "actions": [
            {"op": "press", "ref": ADDRESS},
            {"op": "press", "ref": "@2:e4"},
            {"op": "type-text", "ref": "@2:e5", "value": MARK},
        ],
    });
    for reason in [Reason::Explicit, Reason::SensitiveTarget] {
        let mut step = batch_step(request.clone());
        step.privacy = Some(StepPrivacy::of(reason));
        sanitize_step(&mut step);
        assert_eq!(step.request["ref"], REDACTED, "{reason:?}");
        assert_eq!(step.request["actions"][0]["ref"], REDACTED, "{reason:?}");
        assert_eq!(step.request["actions"][1]["ref"], "@2:e4", "{reason:?}");
        let stored = serde_json::to_string(&step).unwrap();
        assert!(!stored.contains("SYNTHADDR5"), "{stored}");
        let early = sanitize_request(&request, &StepPrivacy::of(reason));
        assert!(!early.to_string().contains("SYNTHADDR5"), "{early}");
    }
}
