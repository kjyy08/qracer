use super::*;
use qracer_core::adapter::{ActOutcome, CleanupOutcome, PrepareOutcome, Shot, Snapshot};
use qracer_core::fake_adapter::{BUTTON_NEW, FakeAdapter};
use qracer_core::protocol::AdapterSpec;
use std::sync::atomic::{AtomicUsize, Ordering};

struct FailingFingerprint {
    fail_on: usize,
    calls: AtomicUsize,
    actions: Arc<AtomicUsize>,
}
#[async_trait::async_trait]
impl Adapter for FailingFingerprint {
    fn describe(&self) -> AdapterInfo {
        FakeAdapter.describe()
    }
    async fn prepare(&self, req: PrepareRequest) -> Result<PrepareOutcome> {
        FakeAdapter.prepare(req).await
    }
    async fn snapshot(&self, req: SnapshotRequest) -> Result<Snapshot> {
        FakeAdapter.snapshot(req).await
    }
    async fn act(&self, req: ActRequest) -> Result<ActOutcome> {
        self.actions.fetch_add(1, Ordering::SeqCst);
        FakeAdapter.act(req).await
    }
    async fn screenshot(&self, req: ShotRequest) -> Result<Shot> {
        FakeAdapter.screenshot(req).await
    }
    async fn cleanup(&self, req: CleanupRequest) -> Result<CleanupOutcome> {
        FakeAdapter.cleanup(req).await
    }
    async fn fingerprint(&self, req: FingerprintRequest) -> Result<Option<Value>> {
        if self.calls.fetch_add(1, Ordering::SeqCst) + 1 == self.fail_on {
            return Err(Error::adapter_failed("target minimized")
                .with_details(json!({"reason": "window_minimized"})));
        }
        FakeAdapter.fingerprint(req).await
    }
}

async fn check_minimized_fingerprint(fail_on: usize) {
    let temp = tempfile::tempdir().unwrap();
    let actions = Arc::new(AtomicUsize::new(0));
    let mut registry = AdapterRegistry::new();
    registry.register_shared(
        "fake",
        Arc::new(FailingFingerprint {
            fail_on,
            calls: AtomicUsize::new(0),
            actions: actions.clone(),
        }),
    );
    let table = SessionTable::new(registry, temp.path().to_owned());
    let prepared = table
        .prepare(PrepareParams {
            checks: None,
            feature_map: None,
            adapter: AdapterSpec {
                name: "fake".into(),
                kind: "fake".into(),
                config: json!({}),
            },
            target: json!("demo"),
            feature_id: None,
            scene_id: None,
            evidence_dir: None,
            wait_for_app_ms: None,
            defaults: None,
            link_session: None,
            sandbox: None,
            sandbox_up: None,
        })
        .await
        .unwrap();
    let session = prepared.session;
    table
        .snapshot(SnapshotParams {
            session: session.clone(),
            max_nodes: None,
            depth: None,
            diff: false,
            scope: None,
            scene: None,
        })
        .await
        .unwrap();
    let error = table
        .act(ActParams {
            element_ref: Some(format!("@1:e{BUTTON_NEW}")),
            ..act_params(session.clone())
        })
        .await
        .unwrap_err();
    assert_eq!(error.details["reason"], "window_minimized");
    assert_eq!(error.details["action_dispatched"], fail_on == 2);
    assert_eq!(
        error.details["phase"],
        if fail_on == 2 {
            "post_action_fingerprint"
        } else {
            "pre_action_fingerprint"
        }
    );
    assert_eq!(actions.load(Ordering::SeqCst), fail_on - 1);
    let recorded =
        std::fs::read_to_string(Path::new(&prepared.evidence_dir).join("steps.jsonl")).unwrap();
    assert!(recorded.contains("window_minimized"));
    assert!(recorded.contains("action_dispatched"));
    table
        .cleanup(CleanupParams {
            session: Some(session),
            all: false,
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn minimized_fingerprint_before_action_prevents_dispatch() {
    check_minimized_fingerprint(1).await;
}

#[tokio::test]
async fn minimized_fingerprint_after_action_reports_prior_dispatch() {
    check_minimized_fingerprint(2).await;
}

struct DeduplicatingAdapter {
    fingerprint_calls: Arc<AtomicUsize>,
    observed_flags: Arc<Mutex<Vec<bool>>>,
}

#[async_trait::async_trait]
impl Adapter for DeduplicatingAdapter {
    fn describe(&self) -> AdapterInfo {
        FakeAdapter.describe()
    }
    async fn prepare(&self, req: PrepareRequest) -> Result<PrepareOutcome> {
        FakeAdapter.prepare(req).await
    }
    async fn snapshot(&self, req: SnapshotRequest) -> Result<Snapshot> {
        FakeAdapter.snapshot(req).await
    }
    async fn act(&self, req: ActRequest) -> Result<ActOutcome> {
        self.observed_flags.lock().unwrap().push(req.observe_effect);
        let mut outcome = FakeAdapter.act(req.clone()).await?;
        if req.observe_effect {
            let mut verification = outcome.verification.unwrap_or_else(Verification::unknown);
            verification.effect = Some(Effect::Changed);
            verification.effect_basis = vec!["fingerprint:window".to_owned()];
            outcome.verification = Some(verification);
            outcome.detail["effect_observation_basis"] = json!("accessibility_window_changed");
            outcome.detail["effect_latency_ms"] = json!(12);
            outcome.detail["window_number"] = json!(7);
        }
        Ok(outcome)
    }
    async fn screenshot(&self, req: ShotRequest) -> Result<Shot> {
        FakeAdapter.screenshot(req).await
    }
    async fn cleanup(&self, req: CleanupRequest) -> Result<CleanupOutcome> {
        FakeAdapter.cleanup(req).await
    }
    async fn fingerprint(&self, _req: FingerprintRequest) -> Result<Option<Value>> {
        self.fingerprint_calls.fetch_add(1, Ordering::SeqCst);
        Ok(Some(json!({
            "window": {"digest": "before", "comparable": true, "window_number": 7}
        })))
    }
}

#[tokio::test]
async fn adapter_reported_effect_skips_post_fingerprint_and_expect_disables_adapter_observe_effect()
{
    let temp = tempfile::tempdir().unwrap();
    let fingerprint_calls = Arc::new(AtomicUsize::new(0));
    let observed_flags = Arc::new(Mutex::new(Vec::new()));
    let mut registry = AdapterRegistry::new();
    registry.register_shared(
        "fake",
        Arc::new(DeduplicatingAdapter {
            fingerprint_calls: fingerprint_calls.clone(),
            observed_flags: observed_flags.clone(),
        }),
    );
    let table = SessionTable::new(registry, temp.path().to_owned());
    let prepared = table
        .prepare(PrepareParams {
            checks: None,
            feature_map: None,
            adapter: AdapterSpec {
                name: "fake".into(),
                kind: "fake".into(),
                config: json!({}),
            },
            target: json!("demo"),
            feature_id: None,
            scene_id: None,
            evidence_dir: None,
            wait_for_app_ms: None,
            defaults: None,
            link_session: None,
            sandbox: None,
            sandbox_up: None,
        })
        .await
        .unwrap();
    let session = prepared.session;
    table
        .snapshot(SnapshotParams {
            session: session.clone(),
            max_nodes: None,
            depth: None,
            diff: false,
            scope: None,
            scene: None,
        })
        .await
        .unwrap();

    // Case 1: without --expect, adapter reports effect=changed -> daemon skips post-action fingerprint!
    let reply = table
        .act(ActParams {
            element_ref: Some(format!("@1:e{BUTTON_NEW}")),
            ..act_params(session.clone())
        })
        .await
        .unwrap();
    assert_eq!(reply.verification["effect"], "changed");
    assert_eq!(
        reply.verification["effect_basis"],
        json!(["fingerprint:window"])
    );
    assert!(
        reply.detail["effect_timing"]["latency_upper_bound_ms"]
            .as_u64()
            .is_some()
    );
    assert_eq!(
        fingerprint_calls.load(Ordering::SeqCst),
        1,
        "only pre-action fingerprint should run when adapter already confirmed window change"
    );

    // Case 2: with --expect, daemon passes observe_effect=false and skips pre/post fingerprint.
    let snap2 = table
        .snapshot(SnapshotParams {
            session: session.clone(),
            max_nodes: None,
            depth: None,
            diff: false,
            scope: None,
            scene: None,
        })
        .await
        .unwrap();
    let before_calls = fingerprint_calls.load(Ordering::SeqCst);
    table
        .act(ActParams {
            element_ref: Some(format!("@{}:e{BUTTON_NEW}", snap2.generation)),
            expect: Some(Expectation::from_pairs(&["role=textbox"]).unwrap()),
            ..act_params(session.clone())
        })
        .await
        .unwrap();
    assert_eq!(fingerprint_calls.load(Ordering::SeqCst), before_calls);
    assert_eq!(*observed_flags.lock().unwrap(), vec![true, false]);

    table
        .cleanup(CleanupParams {
            session: Some(session),
            all: false,
        })
        .await
        .unwrap();
}

struct ControlledEffectAdapter {
    fingerprint_calls: Arc<AtomicUsize>,
    before_fp: Value,
    post_minimized: bool,
    stale: bool,
    effect: Option<Effect>,
    effect_basis: Vec<String>,
    observation_basis: Option<String>,
    detail_window_number: Option<i64>,
}

#[async_trait::async_trait]
impl Adapter for ControlledEffectAdapter {
    fn describe(&self) -> AdapterInfo {
        FakeAdapter.describe()
    }
    async fn prepare(&self, req: PrepareRequest) -> Result<PrepareOutcome> {
        FakeAdapter.prepare(req).await
    }
    async fn snapshot(&self, req: SnapshotRequest) -> Result<Snapshot> {
        FakeAdapter.snapshot(req).await
    }
    async fn act(&self, req: ActRequest) -> Result<ActOutcome> {
        let mut outcome = FakeAdapter.act(req).await?;
        let mut verification = outcome.verification.unwrap_or_else(Verification::unknown);
        verification.effect = self.effect;
        verification.effect_basis = self.effect_basis.clone();
        outcome.verification = Some(verification);
        if self.stale {
            outcome.detail["stale"] = json!(true);
        }
        if let Some(basis) = &self.observation_basis {
            outcome.detail["effect_observation_basis"] = json!(basis);
        }
        if let Some(win) = self.detail_window_number {
            outcome.detail["window_number"] = json!(win);
        }
        Ok(outcome)
    }
    async fn screenshot(&self, req: ShotRequest) -> Result<Shot> {
        FakeAdapter.screenshot(req).await
    }
    async fn cleanup(&self, req: CleanupRequest) -> Result<CleanupOutcome> {
        FakeAdapter.cleanup(req).await
    }
    async fn fingerprint(&self, req: FingerprintRequest) -> Result<Option<Value>> {
        let call = self.fingerprint_calls.fetch_add(1, Ordering::SeqCst) + 1;
        if call == 1 {
            return Ok(Some(self.before_fp.clone()));
        }
        if self.post_minimized {
            return Err(Error::adapter_failed("minimized")
                .with_details(json!({"reason": "window_minimized"})));
        }
        FakeAdapter.fingerprint(req).await
    }
}

#[tokio::test]
async fn adapter_effect_reuse_requires_comparable_same_window_and_concrete_basis() {
    let cases = [
        (
            "valid_same_window_skips_post_fp",
            json!({"window": {"digest": "a", "comparable": true, "window_number": 42}}),
            false,
            false,
            Some(Effect::Changed),
            vec!["fingerprint:window".to_owned()],
            Some("accessibility_window_changed".to_owned()),
            Some(42),
            1usize,
            false,
        ),
        (
            "stale_runs_post_fp",
            json!({"window": {"digest": "a", "comparable": true, "window_number": 42}}),
            false,
            true,
            Some(Effect::Changed),
            vec!["fingerprint:window".to_owned()],
            Some("accessibility_window_changed".to_owned()),
            Some(42),
            2usize,
            false,
        ),
        (
            "empty_basis_runs_post_fp",
            json!({"window": {"digest": "a", "comparable": true, "window_number": 42}}),
            false,
            false,
            Some(Effect::Changed),
            vec![],
            Some("accessibility_window_changed".to_owned()),
            Some(42),
            2usize,
            false,
        ),
        (
            "missing_observation_basis_runs_post_fp",
            json!({"window": {"digest": "a", "comparable": true, "window_number": 42}}),
            false,
            false,
            Some(Effect::Changed),
            vec!["fingerprint:window".to_owned()],
            None,
            Some(42),
            2usize,
            false,
        ),
        (
            "non_comparable_before_runs_post_fp",
            json!({"window": {"comparable": false, "window_number": 42}}),
            false,
            false,
            Some(Effect::Changed),
            vec!["fingerprint:window".to_owned()],
            Some("accessibility_window_changed".to_owned()),
            Some(42),
            2usize,
            false,
        ),
        (
            "different_window_number_runs_post_fp",
            json!({"window": {"digest": "a", "comparable": true, "window_number": 42}}),
            false,
            false,
            Some(Effect::Changed),
            vec!["fingerprint:window".to_owned()],
            Some("accessibility_window_changed".to_owned()),
            Some(99),
            2usize,
            false,
        ),
        (
            "no_change_runs_post_fp",
            json!({"window": {"digest": "a", "comparable": true, "window_number": 42}}),
            false,
            false,
            Some(Effect::NoChange),
            vec!["fingerprint:window".to_owned()],
            Some("accessibility_window_changed".to_owned()),
            Some(42),
            2usize,
            false,
        ),
        (
            "minimized_post_fp_surfaces_when_basis_missing",
            json!({"window": {"digest": "a", "comparable": true, "window_number": 42}}),
            true,
            false,
            Some(Effect::Changed),
            vec![],
            None,
            Some(42),
            2usize,
            true,
        ),
        (
            "null_before_window_runs_post_fp",
            json!({"window": null}),
            false,
            false,
            Some(Effect::Changed),
            vec!["fingerprint:window".to_owned()],
            Some("accessibility_window_changed".to_owned()),
            Some(42),
            2usize,
            false,
        ),
        (
            "missing_before_window_number_runs_post_fp",
            json!({"window": {"digest": "a", "comparable": true}}),
            false,
            false,
            Some(Effect::Changed),
            vec!["fingerprint:window".to_owned()],
            Some("accessibility_window_changed".to_owned()),
            Some(42),
            2usize,
            false,
        ),
        (
            "missing_after_window_number_runs_post_fp",
            json!({"window": {"digest": "a", "comparable": true, "window_number": 42}}),
            false,
            false,
            Some(Effect::Changed),
            vec!["fingerprint:window".to_owned()],
            Some("accessibility_window_changed".to_owned()),
            None,
            2usize,
            false,
        ),
        (
            "missing_both_window_numbers_runs_post_fp",
            json!({"window": {"digest": "a", "comparable": true}}),
            false,
            false,
            Some(Effect::Changed),
            vec!["fingerprint:window".to_owned()],
            Some("accessibility_window_changed".to_owned()),
            None,
            2usize,
            false,
        ),
    ];

    for (
        name,
        before_fp,
        post_minimized,
        stale,
        effect,
        effect_basis,
        observation_basis,
        detail_window_number,
        expected_min_fp_calls,
        expect_minimized_err,
    ) in cases
    {
        let temp = tempfile::tempdir().unwrap();
        let fp_calls = Arc::new(AtomicUsize::new(0));
        let mut reg = AdapterRegistry::new();
        reg.register_shared(
            "fake",
            Arc::new(ControlledEffectAdapter {
                fingerprint_calls: fp_calls.clone(),
                before_fp,
                post_minimized,
                stale,
                effect,
                effect_basis,
                observation_basis,
                detail_window_number,
            }),
        );
        let table = SessionTable::new(reg, temp.path().to_owned());
        let prep = table
            .prepare(PrepareParams {
                checks: None,
                feature_map: None,
                adapter: AdapterSpec {
                    name: "fake".into(),
                    kind: "fake".into(),
                    config: json!({}),
                },
                target: json!("demo"),
                feature_id: None,
                scene_id: None,
                evidence_dir: None,
                wait_for_app_ms: None,
                defaults: None,
                link_session: None,
                sandbox: None,
                sandbox_up: None,
            })
            .await
            .unwrap();
        table
            .snapshot(SnapshotParams {
                session: prep.session.clone(),
                max_nodes: None,
                depth: None,
                diff: false,
                scope: None,
                scene: None,
            })
            .await
            .unwrap();
        let res = table
            .act(ActParams {
                element_ref: Some(format!("@1:e{BUTTON_NEW}")),
                within_ms: Some(20),
                ..act_params(prep.session.clone())
            })
            .await;
        if expect_minimized_err {
            let err = res.unwrap_err();
            assert_eq!(err.details["reason"], "window_minimized", "{name}");
            assert_eq!(err.details["phase"], "post_action_fingerprint", "{name}");
        } else {
            res.unwrap();
        }
        let calls = fp_calls.load(Ordering::SeqCst);
        if expected_min_fp_calls == 1 {
            assert_eq!(calls, 1, "{name}: should skip post-action fingerprint");
        } else {
            assert!(
                calls >= 2,
                "{name}: must NOT skip post-action fingerprint (got {calls} calls)"
            );
        }
    }
}
