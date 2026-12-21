//! Several inputs sent as one action: checked and resolved before anything
//! is sent, delivered without observation in between, compared once after
//! the last one, and reported honestly when they stop part-way.

use super::*;
use qracer_core::batch::{ActBatchOutcome, ActBatchRequest, BatchItem};
use qracer_core::evidence::read_steps;
use qracer_core::fake_adapter::{BUTTON_NEW, FakeAdapter, TEXTBOX_TITLE};
use qracer_core::protocol::{ActBatchParams, ActBatchReply};
use std::sync::atomic::{AtomicUsize, Ordering};

/// Stands for a secret. Synthetic, never a real credential.
const MARK: &str = "SYNTH-BATCH-SECRET-77QX";

/// The fake app, counting how often the core reads its fingerprint and
/// sends it actions; `batch` replaces the table's batch support.
struct Counted {
    fingerprints: AtomicUsize,
    actions: AtomicUsize,
    batches: AtomicUsize,
    batch: Support,
    refusal: Refusal,
    refused: AtomicUsize,
}

/// How `act_batch` refuses before sending anything.
#[derive(Clone, Copy, PartialEq)]
enum Refusal {
    None,
    /// Like a browser that cannot read the modifier of a key entry, for
    /// every batch with one: the message names the part before the first
    /// `+`.
    UnknownModifier,
    /// Like an app that quit before the first entry, the first time only.
    AppExited,
}

impl Counted {
    fn new(batch: Support) -> Arc<Self> {
        Self::refusing(batch, Refusal::None)
    }

    fn refusing(batch: Support, refusal: Refusal) -> Arc<Self> {
        Arc::new(Counted {
            fingerprints: AtomicUsize::new(0),
            actions: AtomicUsize::new(0),
            batches: AtomicUsize::new(0),
            batch,
            refusal,
            refused: AtomicUsize::new(0),
        })
    }
}

fn first_modifier(req: &ActBatchRequest) -> String {
    req.items
        .iter()
        .find_map(|item| match item {
            BatchItem::Act {
                op: ActionOp::Key,
                value: Some(value),
                ..
            } => value.split('+').next().map(str::to_owned),
            _ => None,
        })
        .unwrap_or_default()
}

#[async_trait::async_trait]
impl Adapter for Counted {
    fn describe(&self) -> AdapterInfo {
        let mut info = FakeAdapter.describe();
        info.capabilities.batch = self.batch;
        info
    }
    async fn prepare(&self, req: PrepareRequest) -> Result<qracer_core::adapter::PrepareOutcome> {
        FakeAdapter.prepare(req).await
    }
    async fn snapshot(&self, req: SnapshotRequest) -> Result<qracer_core::adapter::Snapshot> {
        FakeAdapter.snapshot(req).await
    }
    async fn act(&self, req: ActRequest) -> Result<qracer_core::adapter::ActOutcome> {
        self.actions.fetch_add(1, Ordering::SeqCst);
        FakeAdapter.act(req).await
    }
    async fn act_batch(&self, req: ActBatchRequest) -> Result<ActBatchOutcome> {
        self.batches.fetch_add(1, Ordering::SeqCst);
        let modifier = first_modifier(&req);
        if self.refusal == Refusal::UnknownModifier && !modifier.is_empty() {
            return Err(Error::invalid_args(format!(
                "unknown modifier {modifier:?}; use Ctrl, Alt, Shift or Meta"
            ))
            .before_dispatch());
        }
        if self.refusal == Refusal::AppExited && self.refused.fetch_add(1, Ordering::SeqCst) == 0 {
            return Err(Error::new(ErrorCode::StaleRef, "the target app has quit")
                .with_details(json!({"reason": "app_exited"}))
                .before_dispatch());
        }
        FakeAdapter.act_batch(req).await
    }
    async fn screenshot(&self, req: ShotRequest) -> Result<qracer_core::adapter::Shot> {
        FakeAdapter.screenshot(req).await
    }
    async fn cleanup(&self, req: CleanupRequest) -> Result<qracer_core::adapter::CleanupOutcome> {
        FakeAdapter.cleanup(req).await
    }
    async fn window(&self, req: WindowRequest) -> Result<Option<Bounds>> {
        FakeAdapter.window(req).await
    }
    async fn fingerprint(&self, req: FingerprintRequest) -> Result<Option<Value>> {
        self.fingerprints.fetch_add(1, Ordering::SeqCst);
        FakeAdapter.fingerprint(req).await
    }
}

struct Fixture {
    _temp: tempfile::TempDir,
    table: SessionTable,
    session: SessionId,
    evidence: PathBuf,
}

async fn fixture(adapter: Arc<dyn Adapter>, target: Value) -> Fixture {
    let temp = tempfile::tempdir().unwrap();
    let mut registry = AdapterRegistry::new();
    registry.register_shared("fake", adapter);
    let table = SessionTable::new(registry, temp.path().to_path_buf());
    let params: PrepareParams = serde_json::from_value(json!({
        "adapter": {"name": "fake", "kind": "fake"},
        "target": target,
    }))
    .unwrap();
    let prepared = table.prepare(params).await.unwrap();
    Fixture {
        _temp: temp,
        table,
        session: prepared.session,
        evidence: PathBuf::from(prepared.evidence_dir),
    }
}

impl Fixture {
    async fn snapshot(&self) -> SnapshotReply {
        self.table
            .snapshot(serde_json::from_value(json!({"session": self.session})).unwrap())
            .await
            .unwrap()
    }

    async fn batch(&self, mut params: Value) -> Result<ActBatchReply> {
        params["session"] = json!(self.session);
        let params: ActBatchParams = serde_json::from_value(params).unwrap();
        self.table.act_batch(params).await
    }

    async fn notes(&self) -> usize {
        let reply = self.snapshot().await;
        reply
            .root
            .unwrap()
            .to_string()
            .matches("\"role\":\"listitem\"")
            .count()
    }

    fn steps(&self) -> Vec<StepRecord> {
        read_steps(&self.evidence).unwrap()
    }

    fn bundle_text(&self) -> String {
        let mut text = String::new();
        for entry in std::fs::read_dir(&self.evidence).unwrap() {
            let path = entry.unwrap().path();
            if path.is_file() {
                text.push_str(&String::from_utf8_lossy(&std::fs::read(&path).unwrap()));
            }
        }
        text
    }

    async fn cleanup(&self) {
        self.table
            .cleanup(CleanupParams {
                session: Some(self.session.clone()),
                all: false,
            })
            .await
            .unwrap();
    }
}

fn presses(generation: u64, count: usize, wait_ms: u64) -> Value {
    let mut actions = Vec::new();
    for i in 0..count {
        if i > 0 {
            actions.push(json!({"op": "wait", "ms": wait_ms}));
        }
        actions.push(json!({"op": "press", "ref": format!("@{generation}:e{BUTTON_NEW}")}));
    }
    Value::Array(actions)
}

#[tokio::test]
async fn five_presses_in_one_batch_reach_the_target_in_order_and_are_compared_once() {
    let adapter = Counted::new(Support::Supported);
    let fx = fixture(adapter.clone(), json!("demo")).await;
    fx.snapshot().await;
    let reply = fx
        .batch(json!({"request_id": "five", "actions": presses(1, 5, 60)}))
        .await
        .unwrap();
    assert_eq!(reply.count, 9);
    assert_eq!(reply.dispatched_count, 5);
    assert_eq!(reply.steps.len(), 9);
    assert_eq!(reply.steps[0]["status"], "dispatched");
    assert_eq!(reply.steps[1]["status"], "waited");
    let started = |i: usize| reply.steps[i]["started_ms"].as_u64().unwrap();
    for i in [2, 4, 6, 8] {
        assert!(started(i) - started(i - 2) >= 60, "{:?}", reply.steps);
    }
    assert_eq!(reply.verification["effect"], "changed");
    assert_eq!(adapter.batches.load(Ordering::SeqCst), 1);
    assert_eq!(adapter.actions.load(Ordering::SeqCst), 0);
    assert_eq!(
        adapter.fingerprints.load(Ordering::SeqCst),
        2,
        "one reading before the first entry, one after the last"
    );
    assert_eq!(reply.detail["batch"]["dispatched_count"], 5);
    assert_eq!(reply.detail["delivery"]["status"], "adapter_returned");
    let steps = fx.steps();
    let acts: Vec<_> = steps.iter().filter(|s| s.op == "act").collect();
    assert_eq!(acts.len(), 1);
    assert_eq!(acts[0].seq, reply.seq);
    assert_eq!(acts[0].request["actions"].as_array().unwrap().len(), 9);
    assert_eq!(acts[0].detail.as_ref().unwrap()["batch"]["count"], 9);
    assert_eq!(fx.notes().await, 5);
    fx.cleanup().await;
}

#[tokio::test]
async fn the_expectation_is_checked_once_after_the_last_entry() {
    let fx = fixture(Counted::new(Support::Supported), json!("demo")).await;
    fx.snapshot().await;
    let reply = fx
        .batch(json!({
            "actions": presses(1, 3, 50),
            "expect": {"find": {"name": "메모 3"}, "state": "exists"},
        }))
        .await
        .unwrap();
    assert_eq!(reply.verification["verdict"], "verified");
    assert!(reply.expect.as_ref().unwrap().is_met());
    let steps = fx.steps();
    assert_eq!(steps.iter().filter(|s| s.op == "expect").count(), 1);
    fx.cleanup().await;
}

#[tokio::test]
async fn a_stale_ref_refuses_the_whole_batch_before_dispatch_and_frees_its_request_id() {
    let adapter = Counted::new(Support::Supported);
    let fx = fixture(adapter.clone(), json!("demo")).await;
    fx.snapshot().await;
    fx.snapshot().await;
    let error = fx
        .batch(json!({"request_id": "retry-me", "actions": [
            {"op": "press", "ref": format!("@2:e{BUTTON_NEW}")},
            {"op": "press", "ref": format!("@1:e{BUTTON_NEW}")},
        ]}))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::StaleRef);
    assert_eq!(error.details["action_dispatched"], false);
    assert_eq!(error.details["index"], 1);
    assert_eq!(error.details["retry"], "correct_request_before_dispatch");
    assert_eq!(adapter.batches.load(Ordering::SeqCst), 0);
    let reply = fx
        .batch(json!({"request_id": "retry-me", "actions": presses(2, 2, 50)}))
        .await
        .unwrap();
    assert_eq!(reply.dispatched_count, 2);
    fx.cleanup().await;
}

#[tokio::test]
async fn an_entry_needing_the_foreground_refuses_the_whole_batch_before_dispatch() {
    let adapter = Counted::new(Support::Supported);
    let fx = fixture(adapter.clone(), json!("demo")).await;
    fx.snapshot().await;
    let error = fx
        .batch(json!({"actions": [
            {"op": "press", "ref": format!("@1:e{BUTTON_NEW}")},
            {"op": "click", "ref": format!("@1:e{BUTTON_NEW}")},
        ]}))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::FocusRequired);
    assert_eq!(error.details["action_dispatched"], false);
    assert_eq!(error.details["index"], 1);
    assert_eq!(adapter.batches.load(Ordering::SeqCst), 0);
    assert_eq!(fx.notes().await, 0);
    fx.cleanup().await;
}

#[tokio::test]
async fn a_malformed_batch_is_refused_before_dispatch() {
    let fx = fixture(Counted::new(Support::Supported), json!("demo")).await;
    fx.snapshot().await;
    let error = fx.batch(json!({"actions": []})).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidArgs);
    assert_eq!(error.details["reason"], "batch_empty");
    assert_eq!(error.details["action_dispatched"], false);
    fx.cleanup().await;
}

#[tokio::test]
async fn the_same_request_id_never_sends_a_batch_twice() {
    let adapter = Counted::new(Support::Supported);
    let fx = fixture(adapter.clone(), json!("demo")).await;
    fx.snapshot().await;
    let first = fx
        .batch(json!({"request_id": "once", "actions": presses(1, 2, 50)}))
        .await
        .unwrap();
    let error = fx
        .batch(json!({"request_id": "once", "actions": presses(1, 2, 50)}))
        .await
        .unwrap_err();
    assert_eq!(error.details["reason"], "duplicate_request");
    assert_eq!(error.details["previous_seq"], first.seq);
    assert_eq!(error.details["retry"], "observe_only");
    assert_eq!(adapter.batches.load(Ordering::SeqCst), 1);
    assert_eq!(fx.notes().await, 2);
    fx.cleanup().await;
}

#[tokio::test]
async fn a_person_stopping_the_batch_is_reported_as_a_partial_action() {
    let adapter = Counted::new(Support::Supported);
    let fx = fixture(adapter.clone(), json!({"batch_stop_at": 2})).await;
    fx.snapshot().await;
    let error = fx
        .batch(json!({"request_id": "stopped", "actions": [
            {"op": "press", "ref": format!("@1:e{BUTTON_NEW}")},
            {"op": "press", "ref": format!("@1:e{BUTTON_NEW}")},
            {"op": "press", "ref": format!("@1:e{BUTTON_NEW}")},
            {"op": "press", "ref": format!("@1:e{BUTTON_NEW}")},
        ]}))
        .await
        .unwrap_err();
    assert_eq!(error.details["reason"], "user_intervention");
    assert_eq!(error.details["action_dispatched"], true);
    assert_eq!(error.details["phase"], "partial_action");
    assert_eq!(error.details["retry"], "observe_only");
    assert_eq!(error.details["dispatched_count"], 2);
    assert_eq!(error.details["failed_index"], 2);
    assert_eq!(error.details["steps"].as_array().unwrap().len(), 2);
    let recorded = fx.steps();
    let act = recorded.iter().find(|s| s.op == "act").unwrap();
    let stored = act.result.error.as_ref().unwrap();
    assert_eq!(stored.details["dispatched_count"], 2);
    assert_eq!(stored.details["action_dispatched"], true);
    let again = fx
        .batch(json!({"request_id": "stopped", "actions": presses(2, 1, 50)}))
        .await
        .unwrap_err();
    assert_eq!(again.details["reason"], "duplicate_request");
    assert_eq!(adapter.batches.load(Ordering::SeqCst), 1);
    fx.cleanup().await;
}

#[tokio::test]
async fn an_adapter_without_batches_refuses_before_anything_is_sent() {
    let adapter = Counted::new(Support::Unsupported);
    let fx = fixture(adapter.clone(), json!("demo")).await;
    fx.snapshot().await;
    let error = fx
        .batch(json!({"actions": presses(1, 2, 50)}))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Unsupported);
    assert_eq!(error.details["reason"], "batch_unsupported");
    assert_eq!(error.details["action_dispatched"], false);
    assert_eq!(adapter.batches.load(Ordering::SeqCst), 0);
    assert_eq!(adapter.fingerprints.load(Ordering::SeqCst), 0);
    fx.cleanup().await;
}

#[tokio::test]
async fn text_typed_into_a_secret_field_in_a_batch_stays_out_of_the_evidence() {
    let fx = fixture(
        Counted::new(Support::Supported),
        json!({"secure_title": true}),
    )
    .await;
    fx.snapshot().await;
    fx.batch(json!({"actions": presses(1, 1, 50)}))
        .await
        .unwrap();
    fx.snapshot().await;
    let reply = fx
        .batch(json!({"actions": [
            {"op": "press", "ref": format!("@2:e{BUTTON_NEW}")},
            {"op": "type-text", "ref": format!("@2:e{TEXTBOX_TITLE}"), "value": MARK},
        ]}))
        .await
        .unwrap();
    assert!(!serde_json::to_string(&reply).unwrap().contains(MARK));
    assert_eq!(reply.dispatched_count, 2);
    let text = fx.bundle_text();
    assert!(!text.contains(MARK), "{text}");
    let act = fx.steps().into_iter().rfind(|s| s.op == "act").unwrap();
    assert_eq!(
        act.request["actions"][1]["value"],
        qracer_core::privacy::REDACTED
    );
    assert!(
        act.privacy
            .as_ref()
            .unwrap()
            .reasons
            .contains(&qracer_core::privacy::Reason::SensitiveTarget)
    );
    fx.cleanup().await;
}

#[tokio::test]
async fn a_batch_during_protection_keeps_only_its_shape() {
    let fx = fixture(Counted::new(Support::Supported), json!("demo")).await;
    fx.snapshot().await;
    fx.batch(json!({"actions": presses(1, 1, 50)}))
        .await
        .unwrap();
    fx.snapshot().await;
    fx.table
        .protect(serde_json::from_value(json!({"session": fx.session, "action": "start"})).unwrap())
        .await
        .unwrap();
    fx.batch(json!({"actions": [
        {"op": "press", "ref": format!("@2:e{BUTTON_NEW}")},
        {"op": "wait", "ms": 50},
        {"op": "type-text", "ref": format!("@2:e{TEXTBOX_TITLE}"), "value": MARK},
    ]}))
    .await
    .unwrap();
    let text = fx.bundle_text();
    assert!(!text.contains(MARK), "{text}");
    let act = fx.steps().into_iter().rfind(|s| s.op == "act").unwrap();
    assert_eq!(
        act.request["actions"],
        json!([
            {"op": "press", "ref": format!("@2:e{BUTTON_NEW}")},
            {"op": "wait", "ms": 50},
            {"op": "type-text", "ref": format!("@2:e{TEXTBOX_TITLE}")},
        ])
    );
    assert_eq!(act.detail.as_ref().unwrap()["batch"]["dispatched_count"], 2);
    fx.cleanup().await;
}

/// Harm if it fails: an entry whose element is not in the snapshot is found
/// only when its turn comes, after the entries before it were sent.
#[tokio::test]
async fn a_ref_missing_from_the_snapshot_refuses_the_whole_batch_before_dispatch() {
    let adapter = Counted::new(Support::Supported);
    let fx = fixture(adapter.clone(), json!("demo")).await;
    fx.snapshot().await;
    let error = fx
        .batch(json!({"request_id": "missing", "actions": [
            {"op": "press", "ref": format!("@1:e{BUTTON_NEW}")},
            {"op": "press", "ref": "@1:e999999"},
        ]}))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::StaleRef, "{error:?}");
    assert_eq!(error.details["reason"], "element_not_in_snapshot");
    assert_eq!(error.details["action_dispatched"], false);
    assert_eq!(error.details["index"], 1);
    assert_eq!(adapter.batches.load(Ordering::SeqCst), 0);
    assert_eq!(adapter.fingerprints.load(Ordering::SeqCst), 0);
    assert_eq!(fx.notes().await, 0);
    let reply = fx
        .batch(json!({"request_id": "missing", "actions": presses(2, 1, 50)}))
        .await
        .unwrap();
    assert_eq!(reply.dispatched_count, 1);
    fx.cleanup().await;
}

/// Harm if it fails: an app that quit before the first entry leaves the
/// batch "maybe sent" and its request id taken, so the agent can neither
/// retry nor tell that nothing happened.
#[tokio::test]
async fn an_app_gone_before_the_first_entry_frees_the_request_id() {
    let adapter = Counted::refusing(Support::Supported, Refusal::AppExited);
    let fx = fixture(adapter.clone(), json!("demo")).await;
    fx.snapshot().await;
    let error = fx
        .batch(json!({"request_id": "gone", "actions": presses(1, 2, 50)}))
        .await
        .unwrap_err();
    assert_eq!(error.details["reason"], "app_exited");
    assert_eq!(error.details["action_dispatched"], false);
    assert_eq!(error.details["dispatched_count"], 0);
    assert_eq!(error.details["retry"], "correct_request_before_dispatch");
    let reply = fx
        .batch(json!({"request_id": "gone", "actions": presses(1, 1, 50)}))
        .await
        .unwrap();
    assert_eq!(reply.dispatched_count, 1);
    fx.cleanup().await;
}

/// Synthetic key text standing for a secret. Never a real credential.
const KEY_MARK: &str = "SYNTHKEY4Q";
/// Synthetic address put where a ref belongs. Never a real site.
const URL_MARK: &str = "SYNTHURL9Z";

/// Harm if it fails: while protected, or on a secret field, a refused batch
/// repeats the key a person typed (whole or its modifier part) or an
/// address given as a ref in the reply, the evidence or the recording.
#[tokio::test]
async fn a_refused_batch_repeats_no_key_or_address_while_protected_or_on_a_secret_field() {
    let temp = tempfile::tempdir().unwrap();
    let fx = fixture(
        Counted::refusing(Support::Supported, Refusal::UnknownModifier),
        json!("demo"),
    )
    .await;
    let timeline = temp.path().join("timeline.jsonl");
    fx.table.get(&fx.session).unwrap().lock().await.recording =
        Some(recording::Recording::for_test(&timeline));
    fx.snapshot().await;
    fx.table
        .protect(serde_json::from_value(json!({"session": fx.session, "action": "start"})).unwrap())
        .await
        .unwrap();
    let key = fx
        .batch(json!({"allow_foreground": true, "actions": [
            {"op": "press", "ref": format!("@1:e{BUTTON_NEW}")},
            {"op": "key", "ref": format!("@1:e{BUTTON_NEW}"), "value": format!("{KEY_MARK}+A")},
        ]}))
        .await
        .unwrap_err();
    assert_eq!(key.code, ErrorCode::InvalidArgs, "{key:?}");
    assert_eq!(key.details["action_dispatched"], false);
    let address = fx
        .batch(json!({"actions": [
            {"op": "press", "ref": format!("https://bank.example/{URL_MARK}")},
        ]}))
        .await
        .unwrap_err();
    assert_eq!(address.details["action_dispatched"], false);
    assert_eq!(address.details["index"], 0);
    for (name, error) in [("key", &key), ("address", &address)] {
        let shown = format!("{} {}", error.message, error.details);
        assert!(
            !shown.contains(KEY_MARK) && !shown.contains(URL_MARK),
            "{name}: {shown}"
        );
    }
    let stored = fx.bundle_text();
    assert!(
        !stored.contains(KEY_MARK) && !stored.contains(URL_MARK),
        "{stored}"
    );
    let recorded = std::fs::read_to_string(&timeline).unwrap();
    assert!(
        !recorded.contains(KEY_MARK) && !recorded.contains(URL_MARK),
        "{recorded}"
    );
    fx.cleanup().await;

    let secret = fixture(
        Counted::refusing(Support::Supported, Refusal::UnknownModifier),
        json!({"secure_title": true}),
    )
    .await;
    secret.snapshot().await;
    secret
        .batch(json!({"actions": presses(1, 1, 50)}))
        .await
        .unwrap();
    secret.snapshot().await;
    let error = secret
        .batch(json!({"allow_foreground": true, "actions": [
            {"op": "key", "ref": format!("@2:e{TEXTBOX_TITLE}"), "value": format!("{KEY_MARK}+A")},
        ]}))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidArgs, "{error:?}");
    let shown = format!("{} {}", error.message, error.details);
    assert!(!shown.contains(KEY_MARK), "{shown}");
    let stored = secret.bundle_text();
    assert!(!stored.contains(KEY_MARK), "{stored}");
    secret.cleanup().await;
}
