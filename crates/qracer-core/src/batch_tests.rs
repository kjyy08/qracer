use super::*;
use crate::adapter::{InputClass, WindowPoint};
use crate::protocol::ErrorCode;
use crate::session::SessionId;

fn parse(actions: Value) -> Vec<BatchAction> {
    serde_json::from_value(actions).unwrap()
}

fn refusal(actions: Value) -> Error {
    validate(&parse(actions)).unwrap_err()
}

#[test]
fn a_batch_of_clicks_waits_and_text_is_accepted() {
    validate(&parse(json!([
        {"op": "click", "ref": "@3:e2"},
        {"op": "wait", "ms": 250},
        {"op": "click", "at": "s2:100,40", "input": "semantic"},
        {"op": "type-text", "ref": "@3:e4", "value": "hello"},
        {"op": "key", "ref": "@3:e4", "value": "enter"},
        {"op": "scroll", "at": "s2:10,10", "scroll": {"delta": {"dx": 0.0, "dy": 240.0}}},
        {"op": "hover", "at": "s2:5,5"},
        {"op": "double-click", "ref": "@3:e2"},
        {"op": "press", "ref": "@3:e2"},
    ])))
    .unwrap();
}

#[test]
fn an_empty_batch_is_refused_before_dispatch() {
    let error = refusal(json!([]));
    assert_eq!(error.code, ErrorCode::InvalidArgs);
    assert_eq!(error.details["reason"], "batch_empty");
    assert_eq!(error.details["action_dispatched"], false);
    assert_eq!(error.details["retry"], "correct_request_before_dispatch");
}

#[test]
fn a_batch_longer_than_the_limit_is_refused() {
    let clicks: Vec<Value> = (0..=MAX_ACTIONS)
        .map(|_| json!({"op": "click", "ref": "@1:e2"}))
        .collect();
    let error = refusal(Value::Array(clicks));
    assert_eq!(error.details["reason"], "batch_too_long");
    assert_eq!(error.details["count"], MAX_ACTIONS + 1);
    assert_eq!(error.details["action_dispatched"], false);
}

#[test]
fn waits_outside_their_range_are_refused_with_their_index() {
    for ms in [MIN_WAIT_MS - 1, MAX_WAIT_MS + 1] {
        let error = refusal(json!([{"op": "click", "ref": "@1:e2"}, {"op": "wait", "ms": ms}]));
        assert_eq!(error.details["reason"], "wait_out_of_range");
        assert_eq!(error.details["index"], 1);
    }
    let error = refusal(json!([{"op": "click", "ref": "@1:e2"}, {"op": "wait"}]));
    assert_eq!(error.details["reason"], "wait_without_ms");
}

#[test]
fn waits_adding_up_past_the_limit_are_refused() {
    let mut actions = vec![json!({"op": "click", "ref": "@1:e2"})];
    for _ in 0..(MAX_TOTAL_WAIT_MS / MAX_WAIT_MS + 1) {
        actions.push(json!({"op": "wait", "ms": MAX_WAIT_MS}));
    }
    let error = refusal(Value::Array(actions));
    assert_eq!(error.details["reason"], "batch_waits_too_long");
}

#[test]
fn a_batch_of_waits_only_sends_nothing_and_is_refused() {
    let error = refusal(json!([{"op": "wait", "ms": 100}]));
    assert_eq!(error.details["reason"], "batch_without_input");
}

#[test]
fn entries_missing_what_their_action_needs_are_refused() {
    let cases = [
        (json!({"op": "click"}), "no_target"),
        (
            json!({"op": "click", "ref": "@1:e2", "at": "s1:1,1"}),
            "two_targets",
        ),
        (json!({"op": "type-text", "ref": "@1:e4"}), "value_missing"),
        (
            json!({"op": "key", "at": "s1:1,1", "value": "enter"}),
            "point_target_unsupported",
        ),
        (
            json!({"op": "click", "ref": "@1:e2", "value": "x"}),
            "value_unexpected",
        ),
        (
            json!({"op": "scroll", "at": "s1:1,1"}),
            "scroll_without_amount",
        ),
        (
            json!({"op": "click", "ref": "@1:e2", "scroll": {"pages": 1.0}}),
            "scroll_amount_without_scroll",
        ),
        (
            json!({"op": "wait", "ms": 100, "ref": "@1:e2"}),
            "wait_with_target",
        ),
        (
            json!({"op": "click", "ref": "@1:e2", "ms": 100}),
            "ms_without_wait",
        ),
    ];
    for (entry, reason) in cases {
        let error = refusal(json!([{"op": "press", "ref": "@1:e2"}, entry]));
        assert_eq!(error.details["reason"], reason, "{entry}");
        assert_eq!(error.details["index"], 1, "{entry}");
        assert_eq!(error.details["action_dispatched"], false);
    }
}

#[test]
fn actions_outside_the_batch_set_and_unknown_names_do_not_parse() {
    let error = serde_json::from_value::<BatchAction>(json!({"op": "set-value", "ref": "@1:e4"}))
        .unwrap_err();
    assert!(
        error.to_string().contains("cannot be part of a batch"),
        "{error}"
    );
    let error =
        serde_json::from_value::<BatchAction>(json!({"op": "move", "at": "s1:1,1"})).unwrap_err();
    assert!(error.to_string().contains("hover"), "{error}");
    let error =
        serde_json::from_value::<BatchAction>(json!({"op": "click", "ref": "@1:e2", "text": "x"}))
            .unwrap_err();
    assert!(error.to_string().contains("unknown field"), "{error}");
}

fn context() -> SessionContext {
    SessionContext {
        id: SessionId::parse("S1").unwrap(),
        feature_id: None,
        scene_id: None,
    }
}

fn click(element: u32) -> BatchItem {
    BatchItem::Act {
        target: ActTarget::Element { element },
        op: ActionOp::Click,
        value: None,
        scroll: None,
        input: InputMode::Human,
    }
}

fn request(items: Vec<BatchItem>) -> ActBatchRequest {
    ActBatchRequest {
        session: context(),
        state: json!({"clicks": 0}),
        generation: 3,
        items,
        focus_policy: FocusPolicy::Strict,
        fallback: true,
    }
}

fn counted(req: &ActRequest) -> ActOutcome {
    let clicks = req.state["clicks"].as_u64().unwrap() + 1;
    ActOutcome {
        input_class: InputClass::TargetedInput,
        foreground_switched: false,
        focus_change_observed: Some(false),
        detail: json!({"at": WindowPoint { x: 1.0, y: 2.0 }}),
        state: Some(json!({"clicks": clicks})),
        verification: None,
        input_path: Some(InputMode::Human),
        fallback_reason: None,
    }
}

#[test]
fn a_sequence_threads_state_through_its_actions_and_times_each_entry() {
    let req = request(vec![click(2), BatchItem::Wait { ms: 60 }, click(2)]);
    let mut script = Script::new(|seen, delivery| match delivery {
        Delivery::Act(act) => {
            seen.push(act.state["clicks"].as_u64().unwrap());
            Ok(Some(counted(&act)))
        }
        Delivery::Wait(pause) => {
            std::thread::sleep(pause);
            Ok(None)
        }
    });
    let outcome = block_on(run_sequence(&req, &mut script)).unwrap();
    assert_eq!(script.seen, vec![0, 1]);
    assert_eq!(outcome.state, Some(json!({"clicks": 2})));
    assert_eq!(dispatched_count(&outcome.steps), 2);
    let statuses: Vec<_> = outcome.steps.iter().map(|s| s.status).collect();
    assert_eq!(
        statuses,
        vec![
            StepStatus::Dispatched,
            StepStatus::Waited,
            StepStatus::Dispatched
        ]
    );
    let wait = &outcome.steps[1];
    assert!(wait.ended_ms - wait.started_ms >= 60);
    assert!(outcome.steps[2].started_ms >= wait.ended_ms);
    assert_eq!(outcome.steps[0].input_path, Some(InputMode::Human));
}

#[test]
fn a_failure_stops_the_rest_and_reports_what_went_out_as_a_partial_action() {
    let req = request(vec![click(2), click(2), click(2), click(2)]);
    let mut script = Script::new(|seen, delivery| {
        seen.push(0);
        match delivery {
            Delivery::Act(act) if seen.len() < 3 => Ok(Some(counted(&act))),
            _ => Err(
                Error::adapter_failed("the person used the app").with_details(json!({
                    "reason": "user_intervention",
                    "action_dispatched": false,
                })),
            ),
        }
    });
    let error = block_on(run_sequence(&req, &mut script)).unwrap_err();
    assert_eq!(script.seen.len(), 3);
    assert_eq!(error.details["reason"], "user_intervention");
    assert_eq!(error.details["action_dispatched"], true);
    assert_eq!(error.details["phase"], "partial_action");
    assert_eq!(error.details["retry"], "observe_only");
    assert_eq!(error.details["dispatched_count"], 2);
    assert_eq!(error.details["failed_index"], 2);
    assert_eq!(error.details["count"], 4);
    assert_eq!(error.details["steps"].as_array().unwrap().len(), 2);
    assert!(error.details["steps"][0].get("detail").is_none());
}

#[test]
fn a_failure_before_any_action_went_out_keeps_the_adapters_verdict() {
    let req = request(vec![click(2), click(2)]);
    let mut script =
        Script::new(|_, _| Err(Error::new(ErrorCode::StaleRef, "gone").before_dispatch()));
    let error = block_on(run_sequence(&req, &mut script)).unwrap_err();
    assert_eq!(error.details["action_dispatched"], false);
    assert_eq!(error.details["dispatched_count"], 0);
    assert_eq!(error.details["failed_index"], 0);
}

#[test]
fn a_first_entry_stopped_after_part_of_its_input_is_a_partial_action() {
    let req = request(vec![click(2), click(2)]);
    let mut script = Script::new(|_, _| {
        Err(
            Error::adapter_failed("the person used the app").with_details(json!({
                "reason": "user_intervention",
                "action_dispatched": true,
            })),
        )
    });
    let error = block_on(run_sequence(&req, &mut script)).unwrap_err();
    assert_eq!(error.details["dispatched_count"], 0);
    assert_eq!(error.details["action_dispatched"], true);
    assert_eq!(error.details["phase"], "partial_action");
    assert_eq!(error.details["retry"], "observe_only");
}

#[test]
fn interrupted_preserves_post_action_guard_phase_for_complete_and_partial_batches() {
    let steps = vec![BatchStep {
        index: 0,
        op: BatchOp::Act(ActionOp::Click),
        status: StepStatus::Dispatched,
        started_ms: 0,
        ended_ms: 5,
        input_class: Some(InputClass::TargetedInput),
        input_path: Some(InputMode::Human),
        fallback_reason: None,
        foreground_switched: false,
        detail: json!({}),
    }];
    let complete = interrupted(
        Error::adapter_failed("window raised").with_details(json!({
            "reason": "window_raised",
            "action_dispatched": true,
            "phase": "post_action_guard",
            "retry": "observe_only",
            "detail": {"guard": {"window_raised": true}},
        })),
        &steps,
        1,
        1,
    );
    assert_eq!(complete.details["phase"], "post_action_guard");
    assert_eq!(complete.details["batch_state"], "complete");
    assert_eq!(complete.details["action_dispatched"], true);
    assert_eq!(complete.details["dispatched_count"], 1);
    assert_eq!(complete.details["count"], 1);
    assert_eq!(complete.details["detail"]["guard"]["window_raised"], true);

    let partial = interrupted(
        Error::adapter_failed("window raised after partial").with_details(json!({
            "reason": "window_raised",
            "action_dispatched": true,
            "phase": "post_action_guard",
            "retry": "observe_only",
            "detail": {"guard": {"window_raised": true}},
        })),
        &steps,
        1,
        2,
    );
    assert_eq!(partial.details["phase"], "post_action_guard");
    assert_eq!(partial.details["batch_state"], "partial");
    assert_eq!(partial.details["dispatched_count"], 1);
    assert_eq!(partial.details["count"], 2);
}

/// Harm if it fails: `BatchStep::facts` either drops safe `window_order_samples`
/// from batch errors or leaks sensitive fields like `value_after` / `events`.
#[test]
fn batch_step_facts_preserves_window_order_samples_without_leaking_sensitive_detail() {
    let click_step = BatchStep {
        index: 0,
        op: BatchOp::Act(ActionOp::Click),
        status: StepStatus::Dispatched,
        started_ms: 0,
        ended_ms: 5,
        input_class: Some(InputClass::TargetedInput),
        input_path: Some(InputMode::Human),
        fallback_reason: None,
        foreground_switched: false,
        detail: json!({"at": {"x": 10, "y": 20}}),
    };
    assert!(click_step.facts().get("detail").is_none());

    let secret = "BATCH-FACTS-SECRET-42";
    let typed_step = BatchStep {
        index: 1,
        op: BatchOp::Act(ActionOp::TypeText),
        status: StepStatus::Dispatched,
        started_ms: 5,
        ended_ms: 50,
        input_class: Some(InputClass::TargetedInput),
        input_path: Some(InputMode::Human),
        fallback_reason: None,
        foreground_switched: false,
        detail: json!({
            "value_after": secret,
            "events": [{"type": "keyDown", "key_code": 0}],
            "window_order_samples": [
                {
                    "stage": "after_key",
                    "index": 0,
                    "t_ms": 12,
                    "window_raised": true,
                    "overtaken_frontmost_windows": [300],
                    "raised_target_windows": [1001],
                    "typed_char": secret,
                }
            ],
        }),
    };
    let facts = typed_step.facts();
    let text = facts.to_string();
    assert!(!text.contains(secret), "{text}");
    assert!(!text.contains("value_after"), "{text}");
    assert!(!text.contains("keyDown"), "{text}");
    assert_eq!(
        facts["detail"]["window_order_samples"],
        json!([
            {
                "stage": "after_key",
                "index": 0,
                "t_ms": 12,
                "window_raised": true,
                "overtaken_frontmost_windows": [300],
                "raised_target_windows": [1001],
            }
        ])
    );
}

type Step = fn(&mut Vec<u64>, Delivery) -> Result<Option<ActOutcome>>;

struct Script {
    seen: Vec<u64>,
    step: Step,
}

impl Script {
    fn new(step: Step) -> Self {
        Script {
            seen: Vec::new(),
            step,
        }
    }
}

#[async_trait::async_trait]
impl Deliver for Script {
    async fn deliver(&mut self, delivery: Delivery) -> Result<Option<ActOutcome>> {
        (self.step)(&mut self.seen, delivery)
    }
}

fn block_on<F: std::future::Future>(future: F) -> F::Output {
    use std::task::{Context, Poll, Waker};
    let mut future = std::pin::pin!(future);
    let mut cx = Context::from_waker(Waker::noop());
    loop {
        if let Poll::Ready(output) = future.as_mut().poll(&mut cx) {
            return output;
        }
    }
}

fn decoded(actions: Value) -> Result<crate::protocol::ActBatchParams> {
    crate::protocol::ActBatchParams::decode(json!({"session": "S1", "actions": actions}))
}

/// Harm if it fails: an action a batch cannot hold is refused with a parse
/// message only, so the agent cannot tell which entry or why.
#[test]
fn an_entry_a_batch_cannot_hold_is_refused_with_its_reason_and_index() {
    let error = decoded(json!([
        {"op": "click", "ref": "@1:e2"},
        {"op": "set-value", "ref": "@1:e4", "value": "x"},
    ]))
    .unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidArgs);
    assert_eq!(error.details["reason"], "batch_op_unsupported");
    assert_eq!(error.details["op"], "set-value");
    assert_eq!(error.details["index"], 1);
    assert_eq!(error.details["action_dispatched"], false);
    assert_eq!(error.details["retry"], "correct_request_before_dispatch");

    let unknown = decoded(json!([{"op": "move", "at": "s1:1,1"}])).unwrap_err();
    assert_eq!(unknown.details["reason"], "batch_op_unknown");
    assert_eq!(unknown.details["index"], 0);
    assert!(unknown.message.contains("hover"), "{}", unknown.message);

    let malformed = decoded(json!([
        {"op": "click", "ref": "@1:e2"},
        {"op": "wait", "ms": "SYNTH-NOT-A-NUMBER"},
    ]))
    .unwrap_err();
    assert_eq!(malformed.details["reason"], "entry_malformed");
    assert_eq!(malformed.details["index"], 1);
    assert_eq!(malformed.details["action_dispatched"], false);
    assert!(
        !malformed.message.contains("SYNTH-NOT-A-NUMBER"),
        "{}",
        malformed.message
    );

    let params = decoded(json!([{"op": "click", "ref": "@1:e2"}])).unwrap();
    assert_eq!(params.actions.len(), 1);
}

/// Harm if it fails: an op the agent typed, which may hold a secret (also
/// behind an escaped quote), is repeated in the refusal of its entry.
#[test]
fn a_refused_op_or_entry_repeats_none_of_its_text() {
    for op in [
        "SYNTH-OP-SECRET",
        "move\"SYNTH-OP-SECRET",
        "\\\"SYNTH-OP-SECRET",
    ] {
        let error = decoded(json!([{"op": op, "ref": "@1:e2"}])).unwrap_err();
        assert_eq!(error.details["reason"], "batch_op_unknown");
        assert_eq!(error.details["index"], 0);
        let shown = format!("{} {}", error.message, error.details);
        assert!(!shown.contains("SYNTH-OP-SECRET"), "{shown}");
    }
    let malformed = decoded(json!([
        {"op": "click", "ref": "@1:e2"},
        {"op": "wait", "ms": "a\"SYNTH-MS-SECRET"},
    ]))
    .unwrap_err();
    assert_eq!(malformed.details["reason"], "entry_malformed");
    assert!(
        !malformed.message.contains("SYNTH-MS-SECRET"),
        "{}",
        malformed.message
    );
    let top = crate::protocol::ActBatchParams::decode(json!({
        "session": "S1",
        "request_id": 7,
        "input": "a\"SYNTH-TOP-SECRET",
        "actions": [{"op": "click", "ref": "@1:e2"}],
    }))
    .unwrap_err();
    assert!(!top.message.contains("SYNTH-TOP-SECRET"), "{}", top.message);
}

/// Harm if it fails: a batch entry refused for `at` explains less than the
/// same action sent alone, so the caller cannot correct the batch.
#[test]
fn point_refusals_in_a_batch_carry_the_same_guidance_as_single_actions() {
    let error = refusal(json!([{"op": "type-text", "at": "s1:1,1", "value": "x"}]));
    assert_eq!(error.code, ErrorCode::InvalidArgs);
    assert_eq!(error.details["reason"], "point_target_unsupported");
    assert_eq!(error.details["index"], 0);
    let capability = crate::adapter::ActionCapability {
        support: crate::adapter::Support::Supported,
        input_class: InputClass::TargetedInput,
        needs_foreground: false,
        point: true,
        human: None,
    };
    let single = crate::adapter::check_point(&capability, crate::adapter::ActionOp::TypeText, 2)
        .unwrap_err();
    assert!(single.details["point_ops"].is_array(), "{single:?}");
    assert_eq!(error.details["point_ops"], single.details["point_ops"]);
    assert_eq!(error.details["hint"], single.details["hint"]);
}
