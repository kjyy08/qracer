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
