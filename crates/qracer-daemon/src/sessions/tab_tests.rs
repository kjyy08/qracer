use super::*;
use qracer_core::adapter::{
    ActOutcome, CleanupOutcome, PrepareOutcome, Shot, Snapshot, TabInfo, TabReport, TabRequest,
};
use qracer_core::fake_adapter::{BUTTON_NEW, FakeAdapter};
use qracer_core::protocol::{AdapterSpec, TabParams};

/// A fake with two tabs whose browser process is `pids`, one answer per
/// call (the last one repeats); an empty list means it started none.
struct Tabbed {
    switches: Mutex<Vec<Option<String>>>,
    pids: Mutex<Vec<u32>>,
    /// The selected tab is gone: the web adapter then refuses every call,
    /// the page size read before a point action included.
    closed: std::sync::atomic::AtomicBool,
    actions: std::sync::atomic::AtomicUsize,
}

impl Tabbed {
    fn new(pids: &[u32]) -> Arc<Self> {
        Arc::new(Tabbed {
            switches: Mutex::new(Vec::new()),
            pids: Mutex::new(pids.to_vec()),
            closed: Default::default(),
            actions: Default::default(),
        })
    }
}

#[async_trait::async_trait]
impl Adapter for Tabbed {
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
        self.actions
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        FakeAdapter.act(req).await
    }
    async fn window(&self, req: WindowRequest) -> Result<Option<Bounds>> {
        if self.closed.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(Error::new(ErrorCode::StaleRef, "tab t2 was closed")
                .with_details(json!({"reason": "tab_closed", "tab": "t2"})));
        }
        FakeAdapter.window(req).await
    }
    async fn screenshot(&self, req: ShotRequest) -> Result<Shot> {
        FakeAdapter.screenshot(req).await
    }
    async fn cleanup(&self, req: CleanupRequest) -> Result<CleanupOutcome> {
        FakeAdapter.cleanup(req).await
    }
    async fn tabs(&self, req: TabRequest) -> Result<TabReport> {
        self.switches.lock().unwrap().push(req.switch.clone());
        let tab = |tab: &str, opener: Option<&str>| TabInfo {
            tab: tab.into(),
            url: format!("http://127.0.0.1/{tab}"),
            title: tab.into(),
            opener: opener.map(Into::into),
            closed: false,
        };
        let active = match req.switch.as_deref() {
            None | Some("t1") => "t1",
            Some("t2") => "t2",
            Some(other) => {
                return Err(Error::invalid_args(format!("no tab {other}"))
                    .with_details(json!({"reason": "unknown_tab"})));
            }
        };
        Ok(TabReport {
            tabs: vec![tab("t1", None), tab("t2", Some("t1"))],
            active: active.into(),
            activated: req.focus_policy == FocusPolicy::AllowForeground,
        })
    }
    async fn native_process(&self) -> Result<u32> {
        let next = {
            let mut pids = self.pids.lock().unwrap();
            match pids.len() {
                0 => None,
                1 => Some(pids[0]),
                _ => Some(pids.remove(0)),
            }
        };
        match next {
            Some(pid) => Ok(pid),
            None => FakeAdapter.native_process().await,
        }
    }
}

struct Table {
    temp: tempfile::TempDir,
    table: SessionTable,
}

fn table(adapters: Vec<(&str, Arc<dyn Adapter>)>) -> Table {
    let temp = tempfile::tempdir().unwrap();
    let mut registry = AdapterRegistry::new();
    for (name, adapter) in adapters {
        registry.register_shared(name, adapter);
    }
    let table = SessionTable::new(registry, temp.path().to_path_buf());
    Table { temp, table }
}

fn params(name: &str, kind: &str, target: Value, link: Option<SessionId>) -> PrepareParams {
    PrepareParams {
        checks: None,
        feature_map: None,
        adapter: AdapterSpec {
            name: name.into(),
            kind: kind.into(),
            config: json!({}),
        },
        target,
        feature_id: None,
        scene_id: None,
        evidence_dir: None,
        wait_for_app_ms: None,
        defaults: None,
        link_session: link,
        sandbox: None,
        sandbox_up: None,
    }
}

fn tab(session: &SessionId, switch: Option<&str>) -> TabParams {
    TabParams {
        session: session.clone(),
        switch: switch.map(Into::into),
        allow_foreground: false,
    }
}

fn steps(dir: &str) -> Vec<qracer_core::evidence::StepRecord> {
    qracer_core::evidence::read_steps(Path::new(dir)).unwrap()
}

/// Harm if it fails: after a switch, a ref or screenshot point read in the
/// old tab is applied to the page of the new one.
#[tokio::test]
async fn a_switch_makes_refs_and_screenshot_points_of_the_old_tab_stale() {
    let t = table(vec![("tabbed", Tabbed::new(&[]))]);
    let prepared = t
        .table
        .prepare(params("tabbed", "tabbed", json!("demo"), None))
        .await
        .unwrap();
    let session = prepared.session;
    let snapshot = SnapshotParams {
        session: session.clone(),
        max_nodes: None,
        depth: None,
        diff: false,
        scope: None,
        scene: None,
    };
    t.table.snapshot(snapshot.clone()).await.unwrap();
    t.table
        .shot(ShotParams {
            allow_system_capture: false,
            session: session.clone(),
            element_ref: None,
            scene: None,
        })
        .await
        .unwrap();

    let listed = t.table.tab(tab(&session, None)).await.unwrap();
    assert_eq!(listed.generation, 1, "listing does not move the session");
    assert_eq!(listed.active, "t1");
    assert_eq!(listed.tabs[1].opener.as_deref(), Some("t1"));

    let switched = t.table.tab(tab(&session, Some("t2"))).await.unwrap();
    assert_eq!(switched.active, "t2");
    assert_eq!(switched.generation, 2);
    assert!(!switched.activated, "no --allow-foreground, nothing shown");

    let old_ref = t
        .table
        .act(ActParams {
            element_ref: Some(format!("@1:e{BUTTON_NEW}")),
            ..act_params(session.clone())
        })
        .await
        .unwrap_err();
    assert_eq!(old_ref.code, ErrorCode::StaleRef);
    assert_eq!(old_ref.details["reason"], "tab_switched");
    let old_point = t
        .table
        .act(ActParams {
            at: Some("s1:10,10".parse().unwrap()),
            op: ActionOp::Click,
            allow_foreground: true,
            ..act_params(session.clone())
        })
        .await
        .unwrap_err();
    assert_eq!(old_point.details["reason"], "shot_stale");

    let fresh = t.table.snapshot(snapshot).await.unwrap();
    assert_eq!(fresh.generation, 3);
    let records = steps(&prepared.evidence_dir);
    let recorded: Vec<_> = records.iter().filter(|r| r.op == "tab").collect();
    assert_eq!(recorded.len(), 2);
    assert_eq!(recorded[1].seq, switched.seq);
    assert_eq!(recorded[1].request["switch"], "t2");
    assert_eq!(recorded[1].detail.as_ref().unwrap()["active"], "t2");
    assert_eq!(recorded[1].foreground_switched, Some(false));
}

/// Harm if it fails: a refused switch still discards the agent's refs, or
/// an adapter with one target pretends to have switched.
#[tokio::test]
async fn a_refused_switch_keeps_the_generation_and_single_target_adapters_refuse() {
    let t = table(vec![
        ("tabbed", Tabbed::new(&[])),
        ("fake", Arc::new(FakeAdapter)),
    ]);
    let tabbed = t
        .table
        .prepare(params("tabbed", "tabbed", json!("demo"), None))
        .await
        .unwrap();
    let unknown = t
        .table
        .tab(tab(&tabbed.session, Some("t9")))
        .await
        .unwrap_err();
    assert_eq!(unknown.details["reason"], "unknown_tab");
    let listed = t.table.tab(tab(&tabbed.session, None)).await.unwrap();
    assert_eq!(listed.generation, 0);

    let single = t
        .table
        .prepare(params("fake", "fake", json!("demo"), None))
        .await
        .unwrap();
    let refused = t
        .table
        .tab(tab(&single.session, Some("t2")))
        .await
        .unwrap_err();
    assert_eq!(refused.code, ErrorCode::Unsupported);
    assert_eq!(refused.details["reason"], "tabs_unsupported");
    let records = steps(&single.evidence_dir);
    assert_eq!(records.last().unwrap().op, "tab");
    assert!(records.last().unwrap().result.error.is_some());
}

/// Harm if it fails: the native session drives some other process, or the
/// two bundles cannot be matched up afterwards.
#[tokio::test]
async fn a_linked_session_drives_the_browser_process_and_both_bundles_name_each_other() {
    let t = table(vec![
        ("tabbed", Tabbed::new(&[4242])),
        ("fake", Arc::new(FakeAdapter)),
    ]);
    let web = t
        .table
        .prepare(params("tabbed", "tabbed", json!("demo"), None))
        .await
        .unwrap();
    let native = t
        .table
        .prepare(params(
            "fake",
            "fake",
            json!({"window": 1}),
            Some(web.session.clone()),
        ))
        .await
        .unwrap();

    let native_prepare = &steps(&native.evidence_dir)[0];
    assert_eq!(
        native_prepare.request["target"],
        json!({"window": 1, "pid": 4242})
    );
    assert_eq!(
        native_prepare.request["link_session"]["session"],
        json!(web.session)
    );
    assert_eq!(
        native_prepare.request["link_session"]["evidence_dir"],
        json!(web.evidence_dir)
    );

    let link = steps(&web.evidence_dir)
        .into_iter()
        .find(|r| r.op == "link")
        .expect("the linked bundle records the link");
    let detail = link.detail.unwrap();
    assert_eq!(detail["session"], json!(native.session));
    assert_eq!(detail["pid"], 4242);
    assert_eq!(detail["evidence_dir"], json!(native.evidence_dir));
}

/// Harm if it fails: a session is linked to a browser of the user, to a
/// target it names itself, or to a process id that was reused meanwhile.
#[tokio::test]
async fn links_are_refused_before_anything_is_opened_and_a_lost_link_gives_the_session_back() {
    let t = table(vec![
        ("tabbed", Tabbed::new(&[4242, 9999])),
        ("fake", Arc::new(FakeAdapter)),
    ]);
    let single = t
        .table
        .prepare(params("fake", "fake", json!("demo"), None))
        .await
        .unwrap();
    let bundles = || std::fs::read_dir(t.temp.path()).unwrap().count();
    let before = bundles();

    let no_process = t
        .table
        .prepare(params(
            "fake",
            "fake",
            Value::Null,
            Some(single.session.clone()),
        ))
        .await
        .unwrap_err();
    assert_eq!(no_process.details["reason"], "no_owned_native_process");
    let web_kind = t
        .table
        .prepare(params(
            "fake",
            "web",
            Value::Null,
            Some(single.session.clone()),
        ))
        .await
        .unwrap_err();
    assert_eq!(web_kind.details["reason"], "link_needs_native_adapter");
    let own_target = t
        .table
        .prepare(params(
            "fake",
            "fake",
            json!({"pid": 1}),
            Some(single.session.clone()),
        ))
        .await
        .unwrap_err();
    assert_eq!(own_target.details["reason"], "link_target_conflict");
    let missing = t
        .table
        .prepare(params(
            "fake",
            "fake",
            Value::Null,
            Some(SessionId::generate()),
        ))
        .await
        .unwrap_err();
    assert_eq!(missing.code, ErrorCode::SessionNotFound);
    assert_eq!(bundles(), before, "a refused link opens no bundle");

    let web = t
        .table
        .prepare(params("tabbed", "tabbed", json!("demo"), None))
        .await
        .unwrap();
    let open = t.table.len();
    let lost = t
        .table
        .prepare(params(
            "fake",
            "fake",
            Value::Null,
            Some(web.session.clone()),
        ))
        .await
        .unwrap_err();
    assert_eq!(lost.details["reason"], "link_lost");
    assert_eq!(
        t.table.len(),
        open,
        "the half-linked session is not left open"
    );
    let dir = lost.details["evidence_dir"].as_str().unwrap();
    assert_eq!(steps(dir).last().unwrap().op, "cleanup");
    let link = steps(&web.evidence_dir)
        .into_iter()
        .find(|r| r.op == "link")
        .unwrap();
    assert!(link.result.error.is_some());
}

/// Harm if it fails: a point of a screenshot of a tab that has since closed
/// is turned into input before anyone notices the tab is gone.
#[tokio::test]
async fn a_point_action_on_a_closed_tab_is_refused_before_any_input() {
    let tabbed = Tabbed::new(&[]);
    let t = table(vec![("tabbed", tabbed.clone())]);
    let prepared = t
        .table
        .prepare(params("tabbed", "tabbed", json!("demo"), None))
        .await
        .unwrap();
    let session = prepared.session;
    t.table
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
    t.table
        .shot(ShotParams {
            allow_system_capture: false,
            session: session.clone(),
            element_ref: None,
            scene: None,
        })
        .await
        .unwrap();
    tabbed
        .closed
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let refused = t
        .table
        .act(ActParams {
            at: Some("s1:10,10".parse().unwrap()),
            op: ActionOp::Click,
            allow_foreground: true,
            ..act_params(session.clone())
        })
        .await
        .unwrap_err();
    assert_eq!(refused.code, ErrorCode::StaleRef);
    assert_eq!(refused.details["reason"], "tab_closed");
    assert_eq!(
        tabbed.actions.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "nothing reached the adapter's act"
    );
}

/// Harm if it fails: while a recording captures the tab it started on, a
/// switch moves the actions to another tab and the video shows the old
/// page under them.
#[tokio::test]
async fn a_switch_is_refused_before_the_adapter_while_the_session_records() {
    let tabbed = Tabbed::new(&[]);
    let t = table(vec![("tabbed", tabbed.clone())]);
    let prepared = t
        .table
        .prepare(params("tabbed", "tabbed", json!("demo"), None))
        .await
        .unwrap();
    let session = prepared.session;
    {
        let handle = t.table.get(&session).unwrap();
        handle.lock().await.recording = Some(recording::Recording::for_test(
            &t.temp.path().join("timeline-under-test.jsonl"),
        ));
    }

    let listed = t.table.tab(tab(&session, None)).await.unwrap();
    assert_eq!(listed.active, "t1", "listing stays allowed");
    let refused = t.table.tab(tab(&session, Some("t2"))).await.unwrap_err();
    assert_eq!(refused.code, ErrorCode::InvalidArgs);
    assert_eq!(refused.details["reason"], "tab_switch_while_recording");
    assert_eq!(refused.details["action_dispatched"], false);
    assert_eq!(
        *tabbed.switches.lock().unwrap(),
        vec![None],
        "the adapter was not asked to switch"
    );
    let still = t.table.tab(tab(&session, None)).await.unwrap();
    assert_eq!((still.active.as_str(), still.generation), ("t1", 0));
    let records = steps(&prepared.evidence_dir);
    let refused_step = records
        .iter()
        .rfind(|r| r.op == "tab" && r.result.error.is_some());
    assert_eq!(
        refused_step.unwrap().result.error.as_ref().unwrap().details["reason"],
        "tab_switch_while_recording"
    );

    t.table
        .record(serde_json::from_value(json!({"session": session, "action": "stop"})).unwrap())
        .await
        .unwrap();
    let switched = t.table.tab(tab(&session, Some("t2"))).await.unwrap();
    assert_eq!(
        switched.active, "t2",
        "a stopped recording allows the switch"
    );
}
