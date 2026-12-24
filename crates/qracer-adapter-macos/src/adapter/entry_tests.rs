use super::*;
use qracer_core::adapter::{FingerprintRequest, SessionContext, SnapshotRequest};

static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub(super) struct Harness {
    pub(super) adapter: MacosAdapter,
    pub(super) context: SessionContext,
    _serial: tokio::sync::MutexGuard<'static, ()>,
}
impl Harness {
    pub(super) async fn new(window: Option<u32>, focus: Option<usize>, shell: bool) -> Self {
        let serial = SERIAL.lock().await;
        let adapter = MacosAdapter::new("fake-ax", json!({"cursor_overlay": false})).unwrap();
        let key = adapter.key;
        ax::run(
            Duration::from_secs(2),
            "install fake transport",
            move |world| {
                ax::fake::install(world, key, [false, true], focus, shell);
            },
        )
        .await
        .unwrap();
        let pid = std::process::id() as i32;
        *adapter.live.lock().await = Some(Live {
            app: App {
                stamp: identity::stamp(pid).unwrap(),
                bundle_id: None,
                name: None,
                version: None,
                launched: false,
            },
            target: Target {
                capture_endpoint: None,
                capture_endpoint_file: None,
                capture_target: None,
                app: crate::config::AppSelector::Pid(pid),
                launch: false,
                window: window.map(WindowSelector::Index),
            },
            bound_window_id: None,
            toolkit: Toolkit::AppKit,
            laddered: false,
            ladder_opened: false,
            occlusion_checked: true,
            cursor_positioned: false,
            recovery_tried: false,
            healthy_nodes: Default::default(),
            attributes: vec![],
            activation: crate::activation::ActivationTracker::new_fake(),
            cursor: None,
            last_pointer: None,
            capture: Default::default(),
            frames: Default::default(),
            changes: ax::watch::ChangeFeed::new(key),
        });
        Self {
            adapter,
            context: SessionContext {
                id: qracer_core::session::SessionId::parse("S1").unwrap(),
                feature_id: None,
                scene_id: None,
            },
            _serial: serial,
        }
    }
    pub(super) async fn stats(&self) -> (Vec<String>, Vec<usize>) {
        ax::run(Duration::from_secs(2), "fake trace", |_| {
            ax::fake::with(|s| (s.writes.clone(), s.reads.clone())).unwrap()
        })
        .await
        .unwrap()
    }
    async fn fingerprint(&self, element: Option<u32>) -> Result<Option<Value>> {
        self.adapter
            .fingerprint(FingerprintRequest {
                session: self.context.clone(),
                state: Value::Null,
                generation: 1,
                element,
            })
            .await
    }
    pub(super) async fn snapshot(&self) -> Result<Snapshot> {
        self.adapter
            .snapshot(SnapshotRequest {
                session: self.context.clone(),
                state: Value::Null,
                generation: 2,
                max_nodes: None,
                depth: None,
                scope: None,
            })
            .await
    }
}
impl Drop for Harness {
    fn drop(&mut self) {
        let key = self.adapter.key;
        ax::watch::forget_feed(key);
        ax::post(move |world| {
            ax::fake::clear(world, key);
        });
    }
}
fn minimized<T: std::fmt::Debug>(result: Result<T>) {
    let error = result.expect_err("the real entry point must refuse a minimized target");
    assert_eq!(error.details["reason"], "window_minimized", "{error:?}");
}

#[tokio::test]
async fn covered_hit_test_refuses_before_any_input_and_marks_no_dispatch() {
    let f = Harness::new(Some(1), None, false).await;
    let key = f.adapter.key;
    ax::run(
        Duration::from_secs(2),
        "covered synthetic guard",
        move |world| {
            ax::fake::with(|state| state.hit = Some(4)).unwrap();
            let target = world.element(key, 1, 4).unwrap();
            let failure = pointer_delivery::hit_test(
                std::process::id() as i32,
                Some(&target),
                WindowPoint { x: 200.0, y: 200.0 },
                "press",
                Toolkit::AppKit,
            )
            .unwrap_err();
            match failure {
                Failure::Other(error) => {
                    assert_eq!(error.details["reason"], "covered");
                    assert_eq!(error.details["action_dispatched"], false);
                }
                other => panic!("unexpected guard result: {other:?}"),
            }
        },
    )
    .await
    .unwrap();
    assert!(f.stats().await.0.is_empty());
}

#[tokio::test]
async fn flutter_full_view_exception_rejects_text_modals_and_stale_targets() {
    let f = Harness::new(Some(1), None, false).await;
    ax::run(
        Duration::from_secs(3),
        "Flutter covered-point safety",
        |_| {
            let nodes = ax::fake::with(|state| {
                state.hit = Some(4);
                state.nodes.clone()
            })
            .unwrap();
            let target = &nodes[3];
            let hit = &nodes[4];
            for (name, value) in [
                ("AXRole", "AXStaticText"),
                ("AXTitle", ""),
                ("AXDescription", ""),
                ("AXValue", ""),
            ] {
                ax::set_attribute(hit, name, &CFString::from_str(value)).unwrap();
            }
            ax::set_attribute(hit, "AXWindow", &nodes[1]).unwrap();
            ax::set_attribute(hit, "AXParent", &nodes[1]).unwrap();
            let call = || {
                pointer_delivery::hit_test(
                    std::process::id() as i32,
                    Some(target),
                    WindowPoint { x: 200.0, y: 200.0 },
                    "click",
                    Toolkit::Flutter,
                )
            };
            assert_eq!(call().unwrap()["reason"], "flutter_full_view_hit");
            ax::set_attribute(hit, "AXValue", &CFString::from_str("Blocking text cover")).unwrap();
            let refused = |result: Step<Value>| match result {
                Err(Failure::Other(error)) => {
                    assert_eq!(error.details["reason"], "covered");
                    assert_eq!(error.details["action_dispatched"], false);
                }
                other => panic!("unexpected guard result: {other:?}"),
            };
            refused(call());
            ax::set_attribute(hit, "AXValue", &CFString::from_str("")).unwrap();
            ax::set_attribute(hit, "AXModal", CFBoolean::new(true)).unwrap();
            refused(call());
            ax::set_attribute(hit, "AXModal", CFBoolean::new(false)).unwrap();
            let children =
                objc2_core_foundation::CFArray::from_retained_objects(&[nodes[5].clone()]);
            ax::set_attribute(&nodes[1], "AXChildren", &children).unwrap();
            refused(call());
            ax::set_attribute(hit, "AXRole", &CFString::from_str("AXMenuBar")).unwrap();
            refused(call());
            ax::fake::with(|state| state.writes.clear());
        },
    )
    .await
    .unwrap();
    assert!(f.stats().await.0.is_empty());
}

#[tokio::test]
async fn invalid_pointer_options_and_key_chords_refuse_before_input() {
    let f = Harness::new(Some(1), None, false).await;
    for (op, value) in [
        (ActionOp::Click, r#"{"duration_ms":0}"#),
        (ActionOp::Key, "Hyper+a"),
    ] {
        let error = f
            .adapter
            .act(qracer_core::adapter::ActRequest {
                session: f.context.clone(),
                state: Value::Null,
                generation: 1,
                target: ActTarget::Element { element: 4 },
                op,
                value: Some(value.into()),
                focus_policy: qracer_core::adapter::FocusPolicy::Strict,
                to: None,
                scroll: None,
                input: qracer_core::adapter::InputMode::Human,
                fallback: false,
                observe_effect: true,
            })
            .await
            .unwrap_err();
        assert_eq!(error.details["action_dispatched"], false);
        assert_eq!(error.details["phase"], "pre_action_validation");
    }
    assert!(f.stats().await.0.is_empty());
}

#[tokio::test]
async fn modified_hover_emits_one_move_while_held_and_restores_after_release_failure() {
    let f = Harness::new(Some(1), None, false).await;
    let key = f.adapter.key;
    ax::run(
        Duration::from_secs(3),
        "modified hover ordering",
        move |world| {
            let call = |world: &mut World| {
                pointer_sync(
                    world,
                    PointerJob {
                        key,
                        generation: 1,
                        pid: std::process::id() as i32,
                        selector: Some(WindowSelector::Index(1)),
                        bound_window_id: None,
                        target: ActTarget::Point {
                            point: qracer_core::adapter::ShotPointTarget {
                                x: 20.0,
                                y: 30.0,
                                window: Bounds {
                                    x: 100.0,
                                    y: 100.0,
                                    w: 800.0,
                                    h: 632.0,
                                },
                                window_id: Some(1001),
                            },
                        },
                        op: ActionOp::Hover,
                        to: None,
                        scroll: None,
                        options: crate::pointer_plan::PointerOptions {
                            flags: keys::flag::SHIFT | 4,
                            ..Default::default()
                        },
                        toolkit: Toolkit::Flutter,
                        covered_flutter: false,
                        synthetic_active: None,
                        tracker: None,
                        approach: Some(Approach {
                            from: Some((20.0, 30.0)),
                            started: Instant::now(),
                            duration: Duration::ZERO,
                            pressed: None,
                        }),
                        observe_effect: true,
                    },
                )
            };
            {
                let probe = input::tests::TestTransport::new(&[]);
                let (detail, _) = call(world).unwrap();
                let events = detail["events"].as_array().unwrap();
                assert_eq!(
                    events.iter().filter(|e| e["type"] == "mouseMoved").count(),
                    1
                );
                assert_eq!(events[0]["type"], "flagsChanged");
                assert_eq!(events[1]["type"], "mouseMoved");
                assert_eq!(events[1]["flags"], keys::flag::SHIFT | 4);
                assert_eq!(events[2]["flags"], 0);
                assert_eq!(detail["moves"], 1);
                assert_eq!(probe.modifier_state(), 0);
            }
            {
                let probe = input::tests::TestTransport::new(&[2]);
                match call(world) {
                    Err(Failure::Other(error)) => {
                        assert_eq!(error.details["phase"], "partial_action");
                        assert_eq!(error.details["retry"], "observe_only");
                    }
                    other => panic!("unexpected hover release result: {other:?}"),
                }
                assert_eq!(probe.modifier_state(), 0);
            }
        },
    )
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn abandoned_ax_job_finishes_bounded_modifier_cleanup() {
    let _f = Harness::new(Some(1), None, false).await;
    let (started, ready) = tokio::sync::oneshot::channel();
    let (finished, received) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        let _ = ax::run(
            Duration::from_secs(2),
            "cancelled owner cleanup",
            move |_| {
                let probe = input::tests::TestTransport::new(&[]);
                let _encoding = input::ModifierEncodingGuard::new(Toolkit::Flutter);
                let guard = input::ModifierGuard::new(
                    1234,
                    keys::flag::CONTROL | keys::flag::CONTROL_RIGHT_DEVICE,
                )
                .unwrap();
                let _ = started.send(());
                std::thread::sleep(Duration::from_millis(80));
                drop(guard);
                let _ = finished.send((probe.posted(), probe.modifier_state()));
            },
        )
        .await;
    });
    ready.await.unwrap();
    task.abort();
    let (posted, state) = tokio::time::timeout(Duration::from_secs(2), received)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(state, 0);
    assert_eq!(posted.len(), 2);
    assert_eq!(posted.last().unwrap()["flags"], 0);
    assert!(task.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn entry_observation_without_any_pixel_capability_does_not_capture() {
    let f = Harness::new(None, None, false).await;
    assert!(
        ax::fake::active(),
        "capture workers must see the fake-transport safety fence across threads"
    );
    ax::run(Duration::from_secs(1), "no AX windows", |_| {
        ax::fake::with(|s| s.windows.clear());
    })
    .await
    .unwrap();
    let temp = tempfile::tempdir().unwrap();
    let dest = temp.path().join("none.png");
    let error = f
        .adapter
        .screenshot(qracer_core::adapter::ShotRequest {
            session: f.context.clone(),
            state: Value::Null,
            element: None,
            dest: dest.clone(),
            allow_system_capture: false,
        })
        .await
        .unwrap_err();
    assert_eq!(error.details["reason"], "pixels_unavailable");
    assert_eq!(error.details["system_capture_attempted"], false);
    assert!(!dest.exists());
}

#[tokio::test]
async fn entry_failed_internal_capture_is_not_replaced_by_system_pixels() {
    let f = Harness::new(Some(1), None, false).await;
    ax::run(Duration::from_secs(1), "one AX window", |_| {
        ax::fake::with(|s| s.windows = vec![1]);
    })
    .await
    .unwrap();
    let (url, task) = crate::observation::tests::vm_failure(std::process::id() as i32).await;
    f.adapter
        .live
        .lock()
        .await
        .as_mut()
        .unwrap()
        .target
        .capture_endpoint = Some(url);
    let temp = tempfile::tempdir().unwrap();
    let error = f
        .adapter
        .screenshot(qracer_core::adapter::ShotRequest {
            session: f.context.clone(),
            state: Value::Null,
            element: None,
            dest: temp.path().join("failed.png"),
            allow_system_capture: true,
        })
        .await
        .unwrap_err();
    assert_eq!(error.details["reason"], "internal_capture_failed");
    assert_eq!(error.details["system_capture_attempted"], false);
    task.await.unwrap();
}

/// Harm if it fails: a caller whose `shot --ref` is refused on an app-internal
/// capture gets no way forward and repeats the refused request.
#[tokio::test]
async fn entry_internal_capture_crop_refusal_points_to_a_full_shot() {
    let f = Harness::new(Some(1), None, false).await;
    f.adapter
        .live
        .lock()
        .await
        .as_mut()
        .unwrap()
        .target
        .capture_endpoint = Some("http://127.0.0.1:9/qracer-test/".into());
    let temp = tempfile::tempdir().unwrap();
    let dest = temp.path().join("crop.png");
    let error = f
        .adapter
        .screenshot(qracer_core::adapter::ShotRequest {
            session: f.context.clone(),
            state: Value::Null,
            element: Some(4),
            dest: dest.clone(),
            allow_system_capture: false,
        })
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Unsupported);
    assert_eq!(error.details["reason"], "internal_crop_unavailable");
    assert_eq!(error.details["system_capture_attempted"], false);
    assert!(
        error.details["hint"]
            .as_str()
            .is_some_and(|hint| hint.contains("without --ref")),
        "{error:?}"
    );
    assert!(!dest.exists());
}

#[tokio::test]
async fn entry_act_sync_uses_actual_window_before_dispatch() {
    let f = Harness::new(Some(1), None, false).await;
    let key = f.adapter.key;
    ax::run(
        Duration::from_secs(2),
        "real action dispatcher",
        move |world| {
            let chord = keys::parse("a").unwrap();
            for op in [
                ActionOp::Press,
                ActionOp::Confirm,
                ActionOp::Cancel,
                ActionOp::ShowMenu,
                ActionOp::Increment,
                ActionOp::Decrement,
                ActionOp::ScrollIntoView,
                ActionOp::Focus,
                ActionOp::SetValue,
                ActionOp::Toggle,
                ActionOp::Select,
                ActionOp::TypeText,
                ActionOp::Key,
            ] {
                let result = act_sync(
                    world,
                    key,
                    1,
                    5,
                    op,
                    Some("pick"),
                    Some(&chord),
                    std::process::id() as i32,
                    Toolkit::AppKit,
                    InputMode::Semantic,
                    None,
                    None,
                );
                match result {
                    Err(Failure::Other(error)) => {
                        assert_eq!(error.details["reason"], "window_minimized")
                    }
                    other => panic!("unguarded {op:?}: {other:?}"),
                }
            }
        },
    )
    .await
    .unwrap();
    assert!(f.stats().await.0.is_empty());
    ax::run(
        Duration::from_secs(2),
        "normal action positive control",
        move |world| {
            for op in [
                ActionOp::Press,
                ActionOp::SetValue,
                ActionOp::Focus,
                ActionOp::TypeText,
                ActionOp::Key,
            ] {
                let chord = keys::parse("a").unwrap();
                let result = act_sync(
                    world,
                    key,
                    1,
                    4,
                    op,
                    Some("pick"),
                    (op == ActionOp::Key).then_some(&chord),
                    std::process::id() as i32,
                    Toolkit::AppKit,
                    InputMode::Semantic,
                    None,
                    None,
                );
                if op == ActionOp::TypeText {
                    match result {
                        Err(Failure::Other(error)) => {
                            assert_eq!(error.details["reason"], "text_not_verified");
                            assert_eq!(error.details["action_dispatched"], true);
                        }
                        other => panic!("unverified input was accepted: {other:?}"),
                    }
                } else {
                    result.unwrap();
                }
            }
        },
    )
    .await
    .unwrap();
    assert!(!f.stats().await.0.is_empty());
}

#[tokio::test]
async fn entry_fingerprint_window_refuses_before_content_read() {
    let f = Harness::new(Some(2), None, false).await;
    minimized(f.fingerprint(None).await);
    assert!(f.stats().await.1.is_empty());
}
#[tokio::test]
async fn entry_fingerprint_element_and_focus_refuse_before_content_read() {
    {
        let f = Harness::new(Some(1), None, false).await;
        minimized(f.fingerprint(Some(5)).await);
        assert!(!f.stats().await.1.contains(&4));
    }
    let f = Harness::new(None, Some(4), false).await;
    minimized(f.fingerprint(None).await);
    assert!(!f.stats().await.1.contains(&4));
}
#[tokio::test]
async fn entry_window_refuses_before_geometry_read() {
    let f = Harness::new(Some(2), None, false).await;
    minimized(
        f.adapter
            .window(WindowRequest {
                session: f.context.clone(),
                state: Value::Null,
            })
            .await,
    );
    assert!(f.stats().await.1.is_empty());
}
#[tokio::test]
async fn entry_snapshot_checks_every_window_before_walk() {
    let f = Harness::new(None, None, false).await;
    minimized(f.snapshot().await);
    assert!(f.stats().await.1.is_empty());
}
#[tokio::test]
async fn entry_selected_window_ignores_minimized_sibling_for_observation_and_ladder() {
    let f = Harness::new(Some(1), Some(4), false).await;
    assert!(f.snapshot().await.is_ok());
    assert!(f.fingerprint(None).await.is_ok());
    let frame = f
        .adapter
        .window(WindowRequest {
            session: f.context.clone(),
            state: Value::Null,
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(frame.w, 800.0);
    {
        let mut slot = f.adapter.live.lock().await;
        let live = slot.as_mut().unwrap();
        live.toolkit = Toolkit::Chromium;
        f.adapter
            .ladder(live, GENERIC_LADDER, true, Duration::from_secs(1))
            .await
            .unwrap();
        let restored = f.adapter.restore(live).await;
        assert!(!restored.is_empty());
        assert!(restored.iter().all(|entry| entry["ok"] == true));
    }
    let (writes, reads) = f.stats().await;
    assert!(writes.iter().any(|s| s.starts_with("set:0:")));
    assert!(!reads.contains(&2) && !reads.contains(&4));
    ax::run(
        Duration::from_secs(2),
        "check minimized sibling unchanged",
        |_| {
            let app = ax::application(std::process::id() as i32);
            let windows = ax::elements_attribute(&app, "AXWindows").unwrap();
            assert_eq!(
                ax::bool_attribute(&windows[1], "AXMinimized").unwrap(),
                Some(true)
            );
        },
    )
    .await
    .unwrap();
}
#[tokio::test]
async fn entry_selected_snapshot_recovery_uses_selected_scope() {
    let f = Harness::new(Some(1), None, true).await;
    f.adapter.live.lock().await.as_mut().unwrap().toolkit = Toolkit::Chromium;
    assert!(f.snapshot().await.is_ok());
    assert!(f.stats().await.0.iter().any(|s| s.starts_with("set:0:")));
}

#[tokio::test]
async fn entry_ladder_rejects_its_own_minimized_scope_before_app_writes() {
    for window in [None, Some(2)] {
        let f = Harness::new(window, None, false).await;
        {
            let mut slot = f.adapter.live.lock().await;
            minimized(
                f.adapter
                    .ladder(
                        slot.as_mut().unwrap(),
                        GENERIC_LADDER,
                        true,
                        Duration::from_secs(1),
                    )
                    .await,
            );
        }
        assert!(f.stats().await.0.is_empty());
    }
}

#[tokio::test]
async fn entry_restore_refuses_its_minimized_scope_before_app_writes() {
    for window in [None, Some(2)] {
        let f = Harness::new(window, None, false).await;
        {
            let mut slot = f.adapter.live.lock().await;
            let live = slot.as_mut().unwrap();
            live.attributes = vec![("AXManualAccessibility".into(), Some(false))];
            let results = f.adapter.restore(live).await;
            assert_eq!(results[0]["error"]["details"]["reason"], "window_minimized");
        }
        assert!(f.stats().await.0.is_empty());
    }
}

/// Harm if it fails: re-setting a text field to its current value fails after a 1s timeout with
/// text_not_verified, or ordinary type-text stops catching silently dropped keystrokes.
#[tokio::test]
async fn human_set_value_accepts_same_value_while_type_text_still_requires_change() {
    let f = Harness::new(Some(1), Some(3), false).await;
    let key = f.adapter.key;
    ax::run(
        Duration::from_secs(5),
        "human set-value same value regression",
        move |world| {
            let el = world.element(key, 1, 4).unwrap();
            ax::set_attribute(&el, "AXRole", &CFString::from_str("AXTextField")).unwrap();
            ax::set_attribute(&el, "AXValue", &CFString::from_str("테스트123")).unwrap();
            ax::set_attribute(&el, "AXFocused", CFBoolean::new(true)).unwrap();

            let same = human_sync(
                world,
                HumanJob {
                    key,
                    generation: 1,
                    pid: std::process::id() as i32,
                    element: 4,
                    op: ActionOp::SetValue,
                    value: Some("테스트123".into()),
                    selector: None,
                    toolkit: Toolkit::AppKit,
                    covered_flutter: false,
                    synthetic_active: None,
                    tracker: None,
                    approach: None,
                    fallback: true,
                    observe_effect: true,
                    window_order_baseline: None,
                },
            );
            let same = match same {
                Ok(done) => done,
                Err(error) => {
                    panic!(
                        "setting the same value must verify against the final field text: {error:?}"
                    )
                }
            };
            assert_eq!(same.path, InputMode::Human);
            assert_eq!(same.detail["verified"], true);
            assert_eq!(same.detail["value_after"], "테스트123");

            let rejected = human_sync(
                world,
                HumanJob {
                    key,
                    generation: 1,
                    pid: std::process::id() as i32,
                    element: 4,
                    op: ActionOp::SetValue,
                    value: Some("다른값".into()),
                    selector: None,
                    toolkit: Toolkit::AppKit,
                    covered_flutter: false,
                    synthetic_active: None,
                    tracker: None,
                    approach: None,
                    fallback: true,
                    observe_effect: true,
                    window_order_baseline: None,
                },
            );
            match rejected {
                Err(Failure::Other(error)) => {
                    assert_eq!(error.details["reason"], "value_rejected");
                }
                Ok(done) => panic!("unmatched set-value was accepted: {:?}", done.detail),
                Err(other) => panic!("unexpected failure for unmatched set-value: {other:?}"),
            }

            let unchanged_type = human_sync(
                world,
                HumanJob {
                    key,
                    generation: 1,
                    pid: std::process::id() as i32,
                    element: 4,
                    op: ActionOp::TypeText,
                    value: Some("테스트123".into()),
                    selector: None,
                    toolkit: Toolkit::AppKit,
                    covered_flutter: false,
                    synthetic_active: None,
                    tracker: None,
                    approach: None,
                    fallback: true,
                    observe_effect: true,
                    window_order_baseline: None,
                },
            );
            match unchanged_type {
                Err(Failure::Other(error)) => {
                    assert_eq!(error.details["reason"], "text_not_verified");
                }
                Ok(done) => panic!("unchanged type-text was accepted: {:?}", done.detail),
                Err(other) => panic!("unexpected failure for unchanged type-text: {other:?}"),
            }
        },
    )
    .await
    .unwrap();
}

/// Harm if it fails: a set-value whose keys already reached the app reports
/// `action_dispatched: null`, so a caller cannot tell the input was sent and
/// may type the value a second time.
#[tokio::test]
async fn human_set_value_rejected_after_typing_reports_the_keys_as_dispatched() {
    let f = Harness::new(Some(1), Some(3), false).await;
    let key = f.adapter.key;
    ax::run(
        Duration::from_secs(5),
        "human set-value rejected after typing",
        move |world| {
            for toolkit in [Toolkit::AppKit, Toolkit::Flutter] {
                let el = world.element(key, 1, 4).unwrap();
                ax::set_attribute(&el, "AXRole", &CFString::from_str("AXTextField")).unwrap();
                ax::set_attribute(&el, "AXValue", &CFString::from_str("그대로")).unwrap();
                ax::set_attribute(&el, "AXFocused", CFBoolean::new(true)).unwrap();
                let rejected = human_sync(
                    world,
                    HumanJob {
                        key,
                        generation: 1,
                        pid: std::process::id() as i32,
                        element: 4,
                        op: ActionOp::SetValue,
                        value: Some("다른값".into()),
                        selector: None,
                        toolkit,
                        covered_flutter: false,
                        synthetic_active: None,
                        tracker: None,
                        approach: None,
                        fallback: true,
                        observe_effect: true,
                        window_order_baseline: None,
                    },
                );
                match rejected {
                    Err(Failure::Other(error)) => {
                        assert_eq!(error.code, ErrorCode::AdapterFailed, "{toolkit:?}");
                        assert_eq!(error.details["reason"], "value_rejected", "{toolkit:?}");
                        assert_eq!(
                            error.details["action_dispatched"], true,
                            "{toolkit:?}: {error:?}"
                        );
                    }
                    Ok(done) => panic!(
                        "{toolkit:?}: unmatched set-value was accepted: {:?}",
                        done.detail
                    ),
                    Err(other) => panic!("{toolkit:?}: unexpected failure: {other:?}"),
                }
            }
        },
    )
    .await
    .unwrap();
}

impl Harness {
    async fn cache(&self, rechecks: u32) {
        let key = self.adapter.key;
        ax::run(Duration::from_secs(2), "install a cache", move |world| {
            world.caches.insert(key, ax::Cache::for_test(rechecks));
            ax::watch::start_feed(key);
        })
        .await
        .unwrap();
    }

    /// The `ax_reads` note of the latest snapshot.
    fn reads(&self) -> Value {
        let notes = self.adapter.take_diagnostics().unwrap_or_default();
        notes["notes"]
            .as_array()
            .into_iter()
            .flatten()
            .find_map(|note| note.get("ax_reads").cloned())
            .unwrap_or(Value::Null)
    }

    async fn hash_of(&self, node: usize) -> u64 {
        ax::run(Duration::from_secs(2), "hash a fake node", move |_| {
            ax::fake::with(|s| ax::watch::hash_of(&s.nodes[node])).unwrap()
        })
        .await
        .unwrap()
    }

    fn titles(snapshot: &Snapshot) -> Vec<String> {
        let mut titles = Vec::new();
        snapshot
            .root
            .walk(&mut |node| titles.extend(node.name.clone()));
        titles
    }
}

#[tokio::test]
async fn a_quiet_app_is_walked_again_from_cached_reads_with_working_refs() {
    let f = Harness::new(Some(1), None, false).await;
    f.cache(0).await;
    let first = f.snapshot().await.unwrap();
    let reads = f.reads();
    assert_eq!(
        (reads["read"].as_u64(), reads["reused"].as_u64()),
        (Some(3), Some(0))
    );
    let second = f.snapshot().await.unwrap();
    let reads = f.reads();
    assert_eq!(reads["mode"], "reuse");
    assert_eq!(
        (reads["read"].as_u64(), reads["reused"].as_u64()),
        (Some(1), Some(2)),
        "only the window itself is read again"
    );
    assert_eq!(first.root, second.root);
    let key = f.adapter.key;
    ax::run(
        Duration::from_secs(2),
        "resolve a reused ref",
        move |world| {
            let leaf = world.element(key, 2, 3).unwrap();
            ax::fake::with(|s| assert!(std::ptr::eq(&*leaf, &*s.nodes[5]))).unwrap();
        },
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn a_notification_rereads_only_its_element_and_an_invalidation_rereads_everything() {
    let f = Harness::new(Some(1), None, false).await;
    f.cache(0).await;
    f.snapshot().await.unwrap();
    assert_eq!(f.reads()["mode"], "reuse");
    let key = f.adapter.key;
    ax::watch::record(key, Some(f.hash_of(5).await));
    f.snapshot().await.unwrap();
    assert_eq!(
        f.reads()["mode"],
        "fill",
        "changes still arriving: nothing is reused"
    );
    tokio::time::sleep(ax::QUIET).await;
    ax::watch::record(key, Some(f.hash_of(5).await));
    tokio::time::sleep(ax::QUIET).await;
    f.snapshot().await.unwrap();
    let reads = f.reads();
    assert_eq!(
        (reads["read"].as_u64(), reads["reused"].as_u64()),
        (Some(2), Some(1)),
        "the window and the changed leaf are read, its parent is reused"
    );
    f.adapter
        .live
        .lock()
        .await
        .as_ref()
        .unwrap()
        .changes
        .invalidate();
    tokio::time::sleep(ax::QUIET).await;
    f.snapshot().await.unwrap();
    let reads = f.reads();
    assert_eq!(
        (reads["read"].as_u64(), reads["reused"].as_u64()),
        (Some(3), Some(0))
    );
}

#[tokio::test]
async fn changes_without_their_notification_drop_the_cache_and_the_third_turns_reuse_off() {
    let f = Harness::new(Some(1), None, false).await;
    f.cache(8).await;
    f.snapshot().await.unwrap();
    assert_eq!(f.reads()["mismatched"], 0);
    for strike in 1..=ax::STRIKES {
        let title = format!("changed {strike}");
        let silent = title.clone();
        ax::run(
            Duration::from_secs(2),
            "change a title silently",
            move |_| {
                ax::fake::with(|s| s.retitled.insert(5, silent)).unwrap();
            },
        )
        .await
        .unwrap();
        let caught = f.snapshot().await.unwrap();
        let reads = f.reads();
        assert_eq!(reads["mismatched"], 1, "strike {strike}: {reads}");
        assert_eq!(
            reads["read"], 4,
            "strike {strike}: the window, then the whole walk again from the app: {reads}"
        );
        assert!(Harness::titles(&caught).contains(&title), "strike {strike}");
        if strike < ax::STRIKES {
            assert_eq!(reads["off"], Value::Null, "strike {strike}: {reads}");
            f.snapshot().await.unwrap();
            let again = f.reads();
            assert_eq!(
                (
                    again["mode"].as_str(),
                    again["read"].as_u64(),
                    again["mismatched"].as_u64()
                ),
                (Some("reuse"), Some(1), Some(0)),
                "strike {strike}: reuse goes on, only the window is read: {again}"
            );
        } else {
            assert_eq!(reads["off"], "change_without_notification");
        }
    }
    f.snapshot().await.unwrap();
    let reads = f.reads();
    assert_eq!(reads["mode"], "off");
    assert_eq!(
        (reads["read"].as_u64(), reads["reused"].as_u64()),
        (Some(3), Some(0))
    );
}

#[tokio::test]
async fn a_window_control_and_what_is_under_it_are_always_read_from_the_app() {
    let f = Harness::new(Some(1), None, false).await;
    ax::run(Duration::from_secs(2), "make node 3 a zoom button", |_| {
        ax::fake::with(|s| s.subroles.insert(3, "AXZoomButton".into())).unwrap();
    })
    .await
    .unwrap();
    f.cache(8).await;
    f.snapshot().await.unwrap();
    assert_eq!(f.reads()["read"], 3);
    ax::run(
        Duration::from_secs(2),
        "rebuild under the zoom button",
        |_| {
            ax::fake::with(|s| s.retitled.insert(5, "rebuilt".into())).unwrap();
        },
    )
    .await
    .unwrap();
    let second = f.snapshot().await.unwrap();
    let reads = f.reads();
    assert_eq!(
        (
            reads["mode"].as_str(),
            reads["read"].as_u64(),
            reads["mismatched"].as_u64()
        ),
        (Some("reuse"), Some(3), Some(0)),
        "{reads}"
    );
    assert!(Harness::titles(&second).contains(&"rebuilt".to_owned()));
}

pub(super) fn person_owner(event: &crate::intervention::UserEvent) -> crate::intervention::Owner {
    match event.window {
        Some(0x7fff_fff0) => crate::intervention::Owner::Pid(std::process::id() as i32),
        _ => crate::intervention::Owner::Unknown,
    }
}

#[tokio::test]
async fn a_pause_ends_only_by_resume_after_a_snapshot_that_followed_the_persons_input() {
    let f = Harness::new(Some(1), None, false).await;
    let key = f.adapter.key;
    let pid = std::process::id() as i32;
    let _owners = crate::guard::test_input::Owners::new(person_owner);
    crate::intervention::register(key, pid, crate::guard::user_cursor());
    let resume = || {
        f.adapter.resume(qracer_core::adapter::ResumeRequest {
            session: f.context.clone(),
            state: Value::Null,
        })
    };
    assert_eq!(resume().await.unwrap().unwrap()["resumed"], false);

    let press = || {
        crate::guard::test_input::push(
            crate::intervention::UserInput::Press,
            (1.0, 1.0),
            Some(0x7fff_fff0),
            None,
        )
    };
    press();
    let refused = resume().await.unwrap_err();
    assert_eq!(refused.details["reason"], "resume_needs_snapshot");

    f.snapshot().await.unwrap();
    let notes = f.adapter.take_diagnostics().unwrap();
    let paused = notes["notes"]
        .as_array()
        .unwrap()
        .iter()
        .find_map(|n| n.get("user_intervention"))
        .unwrap()
        .clone();
    assert_eq!(paused["counts_for_resume"], true);
    assert_eq!(paused["next"], json!(["resume"]));

    press();
    assert_eq!(
        resume().await.unwrap_err().details["reason"],
        "resume_needs_snapshot",
        "input after the snapshot needs another one"
    );
    f.snapshot().await.unwrap();
    let resumed = resume().await.unwrap().unwrap();
    assert_eq!(resumed["resumed"], true);
    assert_eq!(resumed["interventions"], 2);
    assert!(crate::intervention::pid_paused(pid).is_none());
    crate::intervention::forget(key);
}

impl Harness {
    /// Every note since the last call.
    pub(super) fn notes(&self) -> Vec<Value> {
        let notes = self.adapter.take_diagnostics().unwrap_or_default();
        notes["notes"].as_array().cloned().unwrap_or_default()
    }

    pub(super) fn press(&self) {
        crate::guard::test_input::push(
            crate::intervention::UserInput::Press,
            (1.0, 1.0),
            Some(0x7fff_fff0),
            None,
        );
    }

    async fn resume(&self) -> Result<Option<Value>> {
        self.adapter
            .resume(qracer_core::adapter::ResumeRequest {
                session: self.context.clone(),
                state: Value::Null,
            })
            .await
    }
}

fn note<'a>(notes: &'a [Value], name: &str) -> &'a Value {
    notes
        .iter()
        .find_map(|n| n.get(name))
        .unwrap_or_else(|| panic!("no {name} note in {notes:?}"))
}

fn counts(reads: &Value) -> (Option<u64>, Option<u64>) {
    (reads["read"].as_u64(), reads["reused"].as_u64())
}

/// Harm if it fails: a fingerprint read partly from the cache differs from
/// one read in full only in how it was read, and every action reports a
/// change the app never made.
#[tokio::test]
async fn how_the_fingerprint_window_was_read_is_not_part_of_what_it_compares() {
    let f = Harness::new(Some(1), None, false).await;
    f.cache(0).await;
    let filled = f.fingerprint(None).await.unwrap().unwrap();
    let notes = f.notes();
    assert_eq!(note(&notes, "ax_reads")["reused"], 0);
    let reused = f.fingerprint(None).await.unwrap().unwrap();
    let notes = f.notes();
    let reads = note(&notes, "ax_reads");
    assert_eq!(reads["mode"], "reuse", "{reads}");
    assert!(reads["reused"].as_u64().unwrap() > 0, "{reads}");
    assert!(
        notes.iter().any(|n| n["read_by"] == "fingerprint"),
        "{notes:?}"
    );
    assert_eq!(filled["window"].get("ax_reads"), None);
    assert_eq!(
        qracer_core::adapter::fingerprint_changes(&filled, &reused),
        Some(vec![]),
        "{filled} vs {reused}"
    );
}

/// Harm if it fails: what a person changed comes back from reads cached
/// before their input, and that snapshot still lets the session resume.
#[tokio::test]
async fn after_a_persons_input_only_a_snapshot_read_in_full_counts_for_resume() {
    let f = Harness::new(Some(1), None, false).await;
    let key = f.adapter.key;
    let _owners = crate::guard::test_input::Owners::new(person_owner);
    crate::intervention::register(key, std::process::id() as i32, crate::guard::user_cursor());
    f.cache(0).await;
    f.snapshot().await.unwrap();
    f.notes();
    f.snapshot().await.unwrap();
    assert_eq!(counts(&f.reads()), (Some(1), Some(2)), "quiet: reused");

    f.press();
    f.snapshot().await.unwrap();
    let notes = f.notes();
    assert_eq!(
        counts(note(&notes, "ax_reads")),
        (Some(3), Some(0)),
        "after the person's input everything is read from the app"
    );
    assert_eq!(note(&notes, "user_intervention")["counts_for_resume"], true);
    assert_eq!(f.resume().await.unwrap().unwrap()["resumed"], true);
    crate::intervention::forget(key);
}

/// Harm if it fails: a recheck catches one silent change, but reads copied
/// from the cache earlier in the same walk are returned as they were.
#[tokio::test]
async fn a_caught_stale_read_has_the_whole_walk_read_again_from_the_app() {
    let f = Harness::new(Some(1), None, false).await;
    f.cache(1).await;
    f.snapshot().await.unwrap();
    f.notes();
    f.snapshot().await.unwrap();
    let reads = f.reads();
    assert_eq!(
        (reads["mode"].as_str(), reads["rechecked"].as_u64()),
        (Some("reuse"), Some(1)),
        "{reads}"
    );
    ax::run(Duration::from_secs(2), "change two titles silently", |_| {
        ax::fake::with(|s| {
            s.retitled.insert(3, "group now".into());
            s.retitled.insert(5, "leaf now".into());
        })
        .unwrap();
    })
    .await
    .unwrap();
    let caught = f.snapshot().await.unwrap();
    let reads = f.reads();
    assert_eq!(
        (reads["mismatched"].as_u64(), reads["reused"].as_u64()),
        (Some(1), Some(1)),
        "an earlier node was copied before the recheck caught the change: {reads}"
    );
    assert_eq!(reads["read"], 4, "the window, then all again: {reads}");
    let titles = Harness::titles(&caught);
    assert!(
        titles.contains(&"group now".to_owned()) && titles.contains(&"leaf now".to_owned()),
        "{titles:?}"
    );
}

/// Harm if it fails: a fully covered AppKit window is walked from cached
/// reads and that snapshot ends a person's pause, though nothing confirms
/// what it shows.
#[tokio::test]
async fn a_covered_appkit_window_is_read_in_full_and_does_not_count_for_resume() {
    let f = Harness::new(Some(1), None, false).await;
    let key = f.adapter.key;
    let _owners = crate::guard::test_input::Owners::new(person_owner);
    f.cache(0).await;
    f.snapshot().await.unwrap();
    f.notes();
    super::occlusion::cover_for_test(key, true);
    f.snapshot().await.unwrap();
    let notes = f.notes();
    let reads = note(&notes, "ax_reads");
    assert_eq!(
        (reads["mode"].as_str(), counts(reads)),
        (Some("fill"), (Some(3), Some(0))),
        "{reads}"
    );
    let occluded = notes
        .iter()
        .find(|n| n.get("window_occluded").is_some())
        .unwrap();
    assert_eq!(
        (&occluded["window_occluded"], &occluded["stale"]),
        (&json!("covered"), &json!(false))
    );

    crate::intervention::register(key, std::process::id() as i32, crate::guard::user_cursor());
    f.press();
    f.snapshot().await.unwrap();
    let notes = f.notes();
    assert_eq!(
        note(&notes, "user_intervention")["counts_for_resume"],
        false
    );
    let refused = f.resume().await.unwrap_err();
    assert_eq!(refused.details["reason"], "resume_needs_snapshot");
    assert_eq!(
        (
            &refused.details["latest_snapshot"]["basis"],
            &refused.details["latest_snapshot"]["counts_for_resume"]
        ),
        (&json!("window_covered"), &json!(false)),
        "{}",
        refused.details
    );

    super::occlusion::cover_for_test(key, false);
    f.snapshot().await.unwrap();
    let notes = f.notes();
    assert!(notes.iter().all(|n| n.get("window_occluded").is_none()));
    assert_eq!(note(&notes, "user_intervention")["counts_for_resume"], true);
    assert_eq!(f.resume().await.unwrap().unwrap()["resumed"], true);
    crate::intervention::forget(key);
    tokio::time::sleep(ax::QUIET).await;
    f.snapshot().await.unwrap();
    f.notes();
    f.snapshot().await.unwrap();
    assert_eq!(counts(&f.reads()), (Some(1), Some(2)), "uncovered: reused");
}

/// Harm if it fails: accessibility writes go on while a person uses the
/// app, or a stop after a focus change claims nothing reached the app.
#[tokio::test]
async fn accessibility_writes_stop_for_a_person_and_report_what_was_sent() {
    let f = Harness::new(Some(1), None, false).await;
    let key = f.adapter.key;
    let pid = std::process::id() as i32;
    crate::intervention::register(key, pid, crate::guard::user_cursor());
    ax::run(
        Duration::from_secs(5),
        "gated accessibility writes",
        move |world| {
            let _owners = crate::guard::test_input::Owners::new(person_owner);
            let act = |world: &mut World, op| {
                act_sync(
                    world,
                    key,
                    1,
                    4,
                    op,
                    Some("pick"),
                    None,
                    pid,
                    Toolkit::AppKit,
                    InputMode::Semantic,
                    None,
                    None,
                )
            };
            let set_value = |s: &mut ax::fake::State| {
                s.writes.iter().filter(|w| w.ends_with(":AXValue")).count()
            };
            {
                let gate = input::DeliveryGate::open(key, pid);
                act(world, ActionOp::Focus).unwrap();
                assert_eq!(gate.sent(), 1);
                crate::guard::test_input::push(
                    crate::intervention::UserInput::Press,
                    (1.0, 1.0),
                    Some(0x7fff_fff0),
                    None,
                );
                let error = match act(world, ActionOp::SetValue) {
                    Err(Failure::Other(error)) => error,
                    other => panic!("a write went on after the person's input: {other:?}"),
                };
                assert_eq!(error.details["reason"], "user_intervention", "{error:?}");
                assert_eq!(error.details["action_dispatched"], true, "{error:?}");
                assert_eq!(ax::fake::with(set_value).unwrap(), 0);
            }
            let _gate = input::DeliveryGate::open(key, pid);
            let error = match act(world, ActionOp::Focus) {
                Err(Failure::Other(error)) => error,
                other => panic!("a write went on while paused: {other:?}"),
            };
            assert_eq!(error.details["action_dispatched"], false, "{error:?}");
            let focus = ax::fake::with(|s| {
                s.writes
                    .iter()
                    .filter(|w| w.ends_with(":AXFocused"))
                    .count()
            });
            assert_eq!(focus, Some(1), "only the first focus was written");
        },
    )
    .await
    .unwrap();
    crate::intervention::forget(key);
}

/// Harm if it fails: `select-text`/`replace-text` keep setting a selection
/// or writing text while a person uses the app, or a stop after the
/// selection already moved claims nothing reached the app.
#[tokio::test]
async fn text_edits_stop_for_a_person_like_posted_keys() {
    let f = Harness::new(Some(1), None, false).await;
    let key = f.adapter.key;
    let pid = std::process::id() as i32;
    ax::run(Duration::from_secs(5), "gated text edits", move |world| {
        let _owners = crate::guard::test_input::Owners::new(person_owner);
        let replace = |world: &mut World| {
            let value = json!({"text": "old", "prefix": "a=", "with": "new"}).to_string();
            act_sync(
                world,
                key,
                1,
                4,
                ActionOp::ReplaceText,
                Some(&value),
                None,
                pid,
                Toolkit::AppKit,
                InputMode::Semantic,
                None,
                None,
            )
        };
        let prepare = |presses_after: Option<&'static str>| {
            ax::fake::with(|s| {
                s.put_text(3, "AXRole", "AXTextArea");
                s.put_text(3, "AXSubrole", "");
                s.put_text(3, "AXValue", "a=old b=old");
                s.person_presses_after = presses_after;
                s.writes.clear();
            })
            .unwrap();
        };
        let written = |name: &str| {
            let suffix = format!(":{name}");
            ax::fake::with(|s| s.writes.iter().filter(|w| w.ends_with(&suffix)).count()).unwrap()
        };
        let field = || {
            ax::fake::with(|s| s.attribute(&s.nodes[3].clone(), "AXValue"))
                .unwrap()
                .unwrap()
                .and_then(|v| v.downcast::<CFString>().ok())
                .map(|v| v.to_string())
        };

        // The person used the app before the edit: nothing is set.
        crate::intervention::register(key, pid, crate::guard::user_cursor());
        prepare(None);
        {
            let _gate = input::DeliveryGate::open(key, pid);
            crate::guard::test_input::push(
                crate::intervention::UserInput::Press,
                (1.0, 1.0),
                Some(0x7fff_fff0),
                None,
            );
            let error = match replace(world) {
                Err(Failure::Other(error)) => error,
                other => panic!("the edit went on after the person's input: {other:?}"),
            };
            assert_eq!(error.details["reason"], "user_intervention", "{error:?}");
            assert_eq!(error.details["action_dispatched"], false, "{error:?}");
        }
        assert_eq!(
            ax::fake::with(|s| s.writes.len()).unwrap(),
            0,
            "no focus, range or text was written"
        );
        crate::intervention::forget(key);

        // The person pressed right after the focus or the range was set:
        // nothing further is written, and the stop says something was sent.
        for (pressed_after, ranges) in [("AXFocused", 0), ("AXSelectedTextRange", 1)] {
            crate::intervention::register(key, pid, crate::guard::user_cursor());
            prepare(Some(pressed_after));
            {
                let _gate = input::DeliveryGate::open(key, pid);
                let error = match replace(world) {
                    Err(Failure::Other(error)) => error,
                    other => panic!("{pressed_after}: the edit went on: {other:?}"),
                };
                assert_eq!(error.details["reason"], "user_intervention", "{error:?}");
                assert_eq!(error.details["action_dispatched"], true, "{error:?}");
                let shown = format!("{error:?}");
                assert!(!shown.contains("old") && !shown.contains("new"), "{shown}");
            }
            assert_eq!(written("AXSelectedTextRange"), ranges, "{pressed_after}");
            assert_eq!(written("AXSelectedText"), 0, "{pressed_after}");
            assert_eq!(field().as_deref(), Some("a=old b=old"), "{pressed_after}");
            crate::intervention::forget(key);
        }
    })
    .await
    .unwrap();
}

#[test]
fn field_values_read_back_after_a_persons_input_keep_only_their_length() {
    let detail = without_field_values(json!({
        "value_after": "비밀번호123",
        "actual": "x",
        "value_before": null,
        "value": ["a"],
        "verified": false,
    }));
    assert_eq!(
        detail,
        json!({
            "value_after": {"redacted": true, "chars": 7},
            "actual": {"redacted": true, "chars": 1},
            "value_before": null,
            "value": {"redacted": true},
            "verified": false,
        })
    );
}

/// Harm if it fails: every session that ever started keeps a change feed
/// in a process-wide map for as long as the daemon runs.
#[tokio::test]
async fn a_dropped_session_leaves_no_change_feed_behind() {
    let adapter = MacosAdapter::new("fake-ax", json!({"cursor_overlay": false})).unwrap();
    let key = adapter.key;
    ax::watch::start_feed(key);
    assert!(ax::watch::has_feed(key));
    drop(adapter);
    assert!(!ax::watch::has_feed(key));
}

/// Harm if it fails: `resume` reports a quit app or a reused pid as resumed.
#[tokio::test]
async fn resume_refuses_an_app_that_is_no_longer_the_one_started() {
    let f = Harness::new(Some(1), None, false).await;
    f.adapter
        .live
        .lock()
        .await
        .as_mut()
        .unwrap()
        .app
        .stamp
        .started_us += 1;
    let error = f.resume().await.unwrap_err();
    assert_eq!(error.details["reason"], "pid_reused", "{error:?}");
}

/// Harm if it fails: the fingerprints an action compares are read from the
/// cache while the window is covered or a person's input pauses the
/// session, so a change nobody announced passes as no change.
#[tokio::test]
async fn a_fingerprint_reuses_no_read_of_a_covered_window_or_a_paused_session() {
    let f = Harness::new(Some(1), None, false).await;
    let key = f.adapter.key;
    let _owners = crate::guard::test_input::Owners::new(person_owner);
    f.cache(0).await;
    f.fingerprint(None).await.unwrap();
    f.notes();
    f.fingerprint(None).await.unwrap();
    let notes = f.notes();
    assert!(
        note(&notes, "ax_reads")["reused"].as_u64().unwrap() > 0,
        "quiet and visible: reused {notes:?}"
    );

    super::occlusion::cover_for_test(key, true);
    f.fingerprint(None).await.unwrap();
    let notes = f.notes();
    let reads = note(&notes, "ax_reads");
    assert_eq!(
        (&reads["mode"], &reads["reused"]),
        (&json!("fill"), &json!(0)),
        "covered: {reads}"
    );
    super::occlusion::cover_for_test(key, false);
    f.fingerprint(None).await.unwrap();
    f.notes();

    crate::intervention::register(key, std::process::id() as i32, crate::guard::user_cursor());
    f.press();
    crate::guard::poll_session(key, None);
    f.fingerprint(None).await.unwrap();
    let notes = f.notes();
    let reads = note(&notes, "ax_reads");
    assert_eq!(
        (&reads["mode"], &reads["reused"]),
        (&json!("fill"), &json!(0)),
        "paused: {reads}"
    );
    crate::intervention::forget(key);
}

/// Harm if it fails: a person types into the field right after qracer set
/// it, the read-back check fails, and the error carries their text.
#[tokio::test]
async fn a_failed_check_that_overlaps_a_persons_input_keeps_none_of_their_text() {
    let f = Harness::new(Some(1), None, false).await;
    let key = f.adapter.key;
    let _owners = crate::guard::test_input::Owners::new(person_owner);
    let act = |value: &str| {
        f.adapter.act(qracer_core::adapter::ActRequest {
            session: f.context.clone(),
            state: Value::Null,
            generation: 1,
            target: ActTarget::Element { element: 4 },
            op: ActionOp::SetValue,
            value: Some(value.into()),
            focus_policy: qracer_core::adapter::FocusPolicy::Strict,
            to: None,
            scroll: None,
            input: qracer_core::adapter::InputMode::Semantic,
            fallback: false,
            observe_effect: true,
        })
    };
    let overwrite = |text: &'static str| {
        ax::run(
            Duration::from_secs(2),
            "a person types over the field",
            move |_| {
                ax::fake::with(|s| s.person_overwrites = Some(text.into())).unwrap();
            },
        )
    };

    // Without a person watched, the read-back value explains the failure.
    overwrite("앱이 바꾼 값").await.unwrap();
    let rejected = act("pick").await.unwrap_err();
    assert_eq!(rejected.details["reason"], "value_rejected", "{rejected:?}");
    assert_eq!(rejected.details["actual"], "앱이 바꾼 값");

    crate::intervention::register(key, std::process::id() as i32, crate::guard::user_cursor());
    overwrite("사람이 쓴 비밀").await.unwrap();
    let error = act("pick").await.unwrap_err();
    assert_eq!(error.details["reason"], "user_intervention", "{error:?}");
    assert_eq!(error.details["phase"], "after_action");
    assert_eq!(error.details["action_dispatched"], true);
    assert_eq!(error.details["failure"]["reason"], "value_rejected");
    assert_eq!(
        error.details["failure"]["actual"],
        json!({"redacted": true, "chars": 8})
    );
    let shown = format!("{error:?}");
    assert!(!shown.contains("사람이 쓴 비밀"), "{shown}");
    crate::intervention::forget(key);
}

#[tokio::test]
async fn bound_window_id_survives_sibling_reordering_and_rejects_window_gone() {
    let _f = Harness::new(Some(1), None, false).await;
    ax::run(
        Duration::from_secs(2),
        "bound window re-identification",
        |_| {
            let app = ax::application(std::process::id() as i32);
            let initial = find_window_bound(&app, &WindowSelector::Index(1), None).unwrap();
            let bound_id = ax::window_id(&initial).unwrap();
            assert_eq!(bound_id, 1001);

            // The sibling (1002) takes index 1; the bound window moves to index 2.
            ax::fake::with(|s| s.windows = vec![2, 1]);
            let still_bound =
                find_window_bound(&app, &WindowSelector::Index(1), Some(bound_id)).unwrap();
            assert_eq!(ax::window_id(&still_bound), Some(1001));

            // The bound window is gone: an index never falls through to the sibling.
            ax::fake::with(|s| s.windows = vec![2]);
            match find_window_bound(&app, &WindowSelector::Index(1), Some(bound_id)) {
                Err(Failure::Other(err)) => {
                    assert_eq!(err.code, ErrorCode::StaleRef);
                    assert_eq!(err.details["reason"], "window_gone");
                    assert_eq!(err.details["window_id"], 1001);
                }
                other => panic!("expected StaleRef(window_gone), got {other:?}"),
            }

            // A title still names whichever window carries it.
            let by_title =
                find_window_bound(&app, &WindowSelector::Title("B".into()), Some(bound_id))
                    .unwrap();
            assert_eq!(ax::window_id(&by_title), Some(1002));
        },
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn walk_includes_related_sheets_and_shown_menu_without_duplication() {
    let _f = Harness::new(Some(1), None, false).await;
    ax::run(
        Duration::from_secs(2),
        "related sheets and shown menu walk",
        |_| {
            let (win1, node3, node4, node5) = ax::fake::with(|s| {
                (
                    s.nodes[1].clone(),
                    s.nodes[3].clone(),
                    s.nodes[4].clone(),
                    s.nodes[5].clone(),
                )
            })
            .unwrap();
            let sheets =
                objc2_core_foundation::CFArray::from_retained_objects(std::slice::from_ref(&node4));
            ax::set_attribute(&win1, "AXSheets", sheets.as_ref()).unwrap();
            ax::set_attribute(&node3, "AXShownMenuUIElement", node5.as_ref()).unwrap();

            let mut budget = Budget::new(100, 16, Duration::from_secs(1));
            let walk = ax::walk(&win1, &mut budget, Scope::Content).unwrap();
            assert!(walk.elements.contains(&node4));
            let node5_count = walk.elements.iter().filter(|e| **e == node5).count();
            assert_eq!(node5_count, 1);
        },
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn hover_observation_separates_dispatch_from_reaction() {
    let f = Harness::new(Some(1), None, false).await;
    let key = f.adapter.key;
    ax::run(
        Duration::from_secs(3),
        "hover observation detail",
        move |world| {
            let _probe = input::tests::TestTransport::new(&[]);
            let (detail, _) = pointer_sync(
                world,
                PointerJob {
                    key,
                    generation: 1,
                    pid: (std::process::id() as i32) + 1,
                    selector: Some(WindowSelector::Index(1)),
                    bound_window_id: Some(1001),
                    target: ActTarget::Point {
                        point: qracer_core::adapter::ShotPointTarget {
                            x: 20.0,
                            y: 30.0,
                            window: Bounds {
                                x: 100.0,
                                y: 100.0,
                                w: 800.0,
                                h: 632.0,
                            },
                            window_id: Some(1001),
                        },
                    },
                    op: ActionOp::Hover,
                    to: None,
                    scroll: None,
                    options: Default::default(),
                    toolkit: Toolkit::Flutter,
                    covered_flutter: false,
                    synthetic_active: None,
                    tracker: None,
                    approach: None,
                    observe_effect: true,
                },
            )
            .unwrap();
            let obs = &detail["hover_observation"];
            assert_eq!(obs["dispatched_moves"], 1);
            assert_eq!(obs["real_pointer_moved"], false);
            assert_eq!(obs["ax_changed"], false);
            assert_eq!(obs["tooltip_or_help_observed"], false);
        },
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn related_window_extras_excludes_sibling_window_dialogs_and_unrelated_menus() {
    let _f = Harness::new(Some(1), None, false).await;
    ax::run(Duration::from_secs(2), "related window scoping", |_| {
        let pid = std::process::id() as i32;
        let app = ax::application(pid);
        let (win1, win2, node4, node5) = ax::fake::with(|s| {
            (
                s.nodes[1].clone(),
                s.nodes[2].clone(),
                s.nodes[4].clone(),
                s.nodes[5].clone(),
            )
        })
        .unwrap();
        // A sibling dialog and a menu of the sibling belong to win2, not win1.
        ax::set_attribute(&win2, "AXSubrole", &CFString::from_str("AXDialog")).unwrap();
        ax::set_attribute(&app, "AXShownMenuUIElement", node4.as_ref()).unwrap();
        let extras_unrelated = related_window_extras(&app, &win1, pid);
        assert!(
            !extras_unrelated.contains(&win2),
            "sibling window dialog must not be attached to win1"
        );
        assert!(
            !extras_unrelated.contains(&node4),
            "menu belonging to win2 must not be attached to win1"
        );

        // Parented to win1, the dialog and win1's menu are attached.
        ax::set_attribute(&win2, "AXParent", win1.as_ref()).unwrap();
        ax::set_attribute(&app, "AXShownMenuUIElement", node5.as_ref()).unwrap();
        let extras_related = related_window_extras(&app, &win1, pid);
        assert!(extras_related.contains(&win2));
        assert!(extras_related.contains(&node5));
    })
    .await
    .unwrap();
}

/// Harm if it fails: a background Flutter click sends a double-down with
/// clickCount >= 1, which orders the background window above the owner's
/// frontmost window and triggers per-click active/inactive flicker.
#[tokio::test]
async fn background_flutter_click_uses_zero_click_count_without_keying_down() {
    let f = Harness::new(Some(1), None, false).await;
    let key = f.adapter.key;
    ax::run(
        Duration::from_secs(3),
        "background flutter click zero click count",
        move |world| {
            let probe = input::tests::TestTransport::new(&[]);
            ax::fake::with(|state| state.writes.clear()).unwrap();
            let (detail, _) = pointer_sync(
                world,
                PointerJob {
                    key,
                    generation: 1,
                    pid: (std::process::id() as i32) + 1,
                    selector: Some(WindowSelector::Index(1)),
                    bound_window_id: Some(1001),
                    target: ActTarget::Point {
                        point: qracer_core::adapter::ShotPointTarget {
                            x: 520.0,
                            y: 300.0,
                            window: Bounds {
                                x: 100.0,
                                y: 100.0,
                                w: 800.0,
                                h: 632.0,
                            },
                            window_id: Some(1001),
                        },
                    },
                    op: ActionOp::Click,
                    to: None,
                    scroll: None,
                    options: Default::default(),
                    toolkit: Toolkit::Flutter,
                    covered_flutter: false,
                    synthetic_active: None,
                    tracker: None,
                    approach: None,
                    observe_effect: true,
                },
            )
            .unwrap();
            assert_eq!(detail["keying_down"], false);
            assert_eq!(detail["keying_click"], false);
            let posted = probe.posted();
            let downs: Vec<_> = posted
                .iter()
                .filter(|e| e["type"] == "leftMouseDown")
                .collect();
            let ups: Vec<_> = posted
                .iter()
                .filter(|e| e["type"] == "leftMouseUp")
                .collect();
            assert_eq!(downs.len(), 1, "{posted:?}");
            assert_eq!(ups.len(), 1, "{posted:?}");
            assert_eq!(downs[0]["click_count"], 0, "{posted:?}");
            assert_eq!(ups[0]["click_count"], 0, "{posted:?}");
            let activations = ax::fake::with(|state| {
                state
                    .writes
                    .iter()
                    .filter(|w| *w == "input:activation")
                    .count()
            })
            .unwrap();
            assert_eq!(
                activations, 1,
                "first background click activates once without per-click deactivation"
            );
        },
    )
    .await
    .unwrap();
}

struct FlutterClick {
    detail: Value,
    activation: ActivationEffect,
    activations: usize,
    downs: usize,
    ups: usize,
    click_counts: Vec<i64>,
}

/// A Flutter click at a point of window 1 for `pid`; the fake app is frontmost
/// only for this process's pid.
fn flutter_click(
    world: &mut World,
    key: u64,
    pid: i32,
    synthetic_active: Option<input::Window>,
) -> FlutterClick {
    let probe = input::tests::TestTransport::new(&[]);
    ax::fake::with(|state| state.writes.clear()).unwrap();
    let (detail, activation) = pointer_sync(
        world,
        PointerJob {
            key,
            generation: 1,
            pid,
            selector: Some(WindowSelector::Index(1)),
            bound_window_id: Some(1001),
            target: ActTarget::Point {
                point: qracer_core::adapter::ShotPointTarget {
                    x: 520.0,
                    y: 300.0,
                    window: Bounds {
                        x: 100.0,
                        y: 100.0,
                        w: 800.0,
                        h: 632.0,
                    },
                    window_id: Some(1001),
                },
            },
            op: ActionOp::Click,
            to: None,
            scroll: None,
            options: Default::default(),
            toolkit: Toolkit::Flutter,
            covered_flutter: false,
            synthetic_active,
            tracker: None,
            approach: None,
            observe_effect: true,
        },
    )
    .unwrap();
    let activations = ax::fake::with(|state| {
        state
            .writes
            .iter()
            .filter(|w| *w == "input:activation")
            .count()
    })
    .unwrap();
    let count = |kind: &str| {
        detail["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["type"] == kind)
            .count()
    };
    let click_counts = probe
        .posted()
        .iter()
        .filter(|e| matches!(e["type"].as_str(), Some("leftMouseDown" | "leftMouseUp")))
        .map(|e| e["click_count"].as_i64().unwrap())
        .collect();
    FlutterClick {
        downs: count("leftMouseDown"),
        ups: count("leftMouseUp"),
        detail,
        activation,
        activations,
        click_counts,
    }
}

/// Harm if it fails: a click on a Flutter app that is already frontmost ends
/// with a synthetic deactivation; the app then believes it is inactive while
/// in front, so the text cursor goes out and the next coordinate click only
/// keys the window instead of pressing the button or menu item.
#[tokio::test]
async fn frontmost_flutter_click_sends_no_synthetic_activation() {
    let f = Harness::new(Some(1), None, false).await;
    let key = f.adapter.key;
    ax::run(
        Duration::from_secs(3),
        "frontmost flutter click",
        move |world| {
            let click = flutter_click(world, key, std::process::id() as i32, None);
            assert_eq!(click.detail["app_active"], true);
            assert_eq!(click.detail["synthetic_activation"], false);
            assert_eq!(click.activations, 0);
            assert!(
                click.activation.used.is_none(),
                "nothing to deactivate at cleanup"
            );
            assert!(click.activation.steady.is_none());
            assert_eq!(click.detail["keying_down"], false);
            assert_eq!((click.downs, click.ups), (1, 1));
            assert_eq!(click.click_counts, [1, 1]);
        },
    )
    .await
    .unwrap();
}

/// Harm if it fails: consecutive background Flutter clicks toggle active and
/// inactive on every click (causing visible flicker), or fail to re-activate
/// after the app temporarily becomes frontmost and returns to the background.
#[tokio::test]
async fn consecutive_flutter_clicks_hold_steady_activation_without_per_click_flicker() {
    let f = Harness::new(Some(1), None, false).await;
    let key = f.adapter.key;
    ax::run(
        Duration::from_secs(10),
        "flutter clicks across activation changes",
        move |world| {
            let front = std::process::id() as i32;
            let back = front + 1;
            let mut steady = None;
            let cases = [
                (back, 1),  // first background click activates once (no deactivation)
                (back, 0),  // steady: zero activation toggles -> zero flicker
                (back, 0),  // steady: zero activation toggles -> zero flicker
                (front, 0), // frontmost: clears steady state, normal clickCount=1
                (front, 0), // frontmost
                (back, 1),  // returned to background: re-activates once
                (front, 0), // frontmost again
            ];
            for (round, (pid, expected_activations)) in cases.into_iter().enumerate() {
                let click = flutter_click(world, key, pid, steady);
                let background = pid == back;
                assert_eq!(click.detail["app_active"], !background, "click {round}");
                assert_eq!(
                    click.detail["synthetic_activation"], background,
                    "click {round}"
                );
                assert_eq!(click.activations, expected_activations, "click {round}");
                assert_eq!(
                    click.activation.used.is_some(),
                    expected_activations > 0,
                    "click {round}"
                );
                assert_eq!(
                    click.activation.steady.is_some(),
                    background,
                    "click {round}"
                );
                assert_eq!(click.detail["keying_down"], false, "click {round}");
                assert_eq!((click.downs, click.ups), (1, 1), "click {round}");
                let expected_count = if background { 0 } else { 1 };
                assert_eq!(
                    click.click_counts,
                    [expected_count, expected_count],
                    "click {round}"
                );
                steady = click.activation.steady;
            }
        },
    )
    .await
    .unwrap();
}

/// Harm if it fails: background AppKit left-clicks arrive without a non-raising
/// activation bracket and order the background window above the owner's
/// frontmost window, or leak `appKitDefined` into recorded pointer events.
#[tokio::test]
async fn background_appkit_left_click_brackets_activation_without_recording_activation_events() {
    let f = Harness::new(Some(1), None, false).await;
    let key = f.adapter.key;
    ax::run(
        Duration::from_secs(3),
        "background appkit non-raising click",
        move |world| {
            let front = std::process::id() as i32;
            for (pid, op, expected_activations, expected_kinds, expected_counts) in [
                (
                    front,
                    ActionOp::Click,
                    0,
                    vec!["leftMouseDown", "leftMouseUp"],
                    vec![1, 1],
                ),
                (
                    front + 1,
                    ActionOp::Click,
                    2,
                    vec!["leftMouseDown", "leftMouseUp"],
                    vec![1, 1],
                ),
                (
                    front + 1,
                    ActionOp::DoubleClick,
                    4,
                    vec![
                        "leftMouseDown",
                        "leftMouseUp",
                        "leftMouseDown",
                        "leftMouseUp",
                    ],
                    vec![1, 1, 2, 2],
                ),
            ] {
                let probe = input::tests::TestTransport::new(&[]);
                ax::fake::with(|state| state.writes.clear()).unwrap();
                let (detail, activation) = pointer_sync(
                    world,
                    PointerJob {
                        key,
                        generation: 1,
                        pid,
                        selector: Some(WindowSelector::Index(1)),
                        bound_window_id: Some(1001),
                        target: ActTarget::Point {
                            point: qracer_core::adapter::ShotPointTarget {
                                x: 520.0,
                                y: 300.0,
                                window: Bounds {
                                    x: 100.0,
                                    y: 100.0,
                                    w: 800.0,
                                    h: 632.0,
                                },
                                window_id: Some(1001),
                            },
                        },
                        op,
                        to: None,
                        scroll: None,
                        options: Default::default(),
                        toolkit: Toolkit::AppKit,
                        covered_flutter: false,
                        synthetic_active: None,
                        tracker: None,
                        approach: None,
                        observe_effect: false,
                    },
                )
                .unwrap();
                let activations = ax::fake::with(|state| {
                    state
                        .writes
                        .iter()
                        .filter(|w| *w == "input:activation")
                        .count()
                })
                .unwrap();
                assert_eq!(activations, expected_activations, "pid={pid} op={op:?}");
                assert_eq!(detail["synthetic_activation"], expected_activations > 0);
                assert!(activation.used.is_none());
                assert!(activation.steady.is_none());
                let kinds: Vec<&str> = detail["events"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|e| e["type"].as_str().unwrap())
                    .collect();
                assert_eq!(kinds, expected_kinds, "pid={pid} op={op:?}");
                let click_counts: Vec<i64> = probe
                    .posted()
                    .iter()
                    .map(|e| e["click_count"].as_i64().unwrap())
                    .collect();
                assert_eq!(click_counts, expected_counts, "pid={pid} op={op:?}");
            }

            // Default human approach on a background AppKit double-click records
            // the approach mouseMoved + 4 button events (5 total) and 0 appKitDefined.
            ax::fake::with(|state| state.writes.clear()).unwrap();
            let probe = input::tests::TestTransport::new(&[]);
            let (detail, _activation) = pointer_sync(
                world,
                PointerJob {
                    key,
                    generation: 1,
                    pid: front + 1,
                    selector: Some(WindowSelector::Index(1)),
                    bound_window_id: Some(1001),
                    target: ActTarget::Point {
                        point: qracer_core::adapter::ShotPointTarget {
                            x: 520.0,
                            y: 300.0,
                            window: Bounds {
                                x: 100.0,
                                y: 100.0,
                                w: 800.0,
                                h: 632.0,
                            },
                            window_id: Some(1001),
                        },
                    },
                    op: ActionOp::DoubleClick,
                    to: None,
                    scroll: None,
                    options: Default::default(),
                    toolkit: Toolkit::AppKit,
                    covered_flutter: false,
                    synthetic_active: None,
                    tracker: None,
                    approach: Some(Approach {
                        from: None,
                        duration: Duration::ZERO,
                        started: Instant::now(),
                        pressed: None,
                    }),
                    observe_effect: false,
                },
            )
            .unwrap();
            assert_eq!(detail["synthetic_activation"], true);
            let kinds: Vec<&str> = detail["events"]
                .as_array()
                .unwrap()
                .iter()
                .map(|e| e["type"].as_str().unwrap())
                .collect();
            assert_eq!(
                kinds,
                [
                    "mouseMoved",
                    "leftMouseDown",
                    "leftMouseUp",
                    "leftMouseDown",
                    "leftMouseUp",
                ],
                "human double-click records approach mouseMoved + 4 button events and no appKitDefined"
            );
            assert_eq!(probe.posted().len(), 5);
        },
    )
    .await
    .unwrap();
}

/// Harm if it fails: a key or typed text sent to a Flutter or Electron app
/// that is already frontmost ends with a synthetic deactivation, which turns
/// off its text cursor and swallows the next click.
#[tokio::test]
async fn keys_to_a_frontmost_app_send_no_synthetic_activation() {
    let f = Harness::new(Some(1), Some(4), false).await;
    let key = f.adapter.key;
    ax::run(
        Duration::from_secs(5),
        "keys with and without activation",
        move |world| {
            let chord = keys::parse("a").unwrap();
            let front = std::process::id() as i32;
            for toolkit in [Toolkit::Flutter, Toolkit::Electron] {
                let back_expected = if toolkit.steady_background_activation() {
                    1
                } else {
                    2
                };
                for (pid, expected) in [(front, 0), (front + 1, back_expected)] {
                    ax::fake::with(|state| state.writes.clear()).unwrap();
                    let (detail, activation) = act_sync(
                        world,
                        key,
                        1,
                        4,
                        ActionOp::Key,
                        Some("a"),
                        Some(&chord),
                        pid,
                        toolkit,
                        InputMode::Human,
                        None,
                        None,
                    )
                    .unwrap();
                    let writes = ax::fake::with(|state| state.writes.clone()).unwrap();
                    let case = format!("{toolkit:?} frontmost={}", pid == front);
                    assert_eq!(
                        writes.iter().filter(|w| *w == "input:activation").count(),
                        expected,
                        "{case}: {writes:?}"
                    );
                    assert_eq!(detail["synthetic_activation"], expected > 0, "{case}");
                    assert_eq!(activation.used.is_some(), expected > 0, "{case}");
                    assert!(writes.contains(&"input:key".to_owned()), "{case}");
                    if toolkit.steady_background_activation() && pid != front {
                        ax::fake::with(|state| state.writes.clear()).unwrap();
                        let (second_detail, second_act) = act_sync(
                            world,
                            key,
                            1,
                            4,
                            ActionOp::Key,
                            Some("a"),
                            Some(&chord),
                            pid,
                            toolkit,
                            InputMode::Human,
                            activation.steady,
                            None,
                        )
                        .unwrap();
                        let second_writes = ax::fake::with(|state| state.writes.clone()).unwrap();
                        assert_eq!(
                            second_writes
                                .iter()
                                .filter(|w| *w == "input:activation")
                                .count(),
                            0,
                            "steady flutter key reuses active state without re-activating"
                        );
                        assert_eq!(second_detail["synthetic_activation"], true);
                        assert_eq!(second_act.steady, activation.steady);
                    }
                }
            }
        },
    )
    .await
    .unwrap();
}

/// Harm if it fails: text typed into a frontmost Flutter or Electron app goes
/// out with no pause between keys, so the engine can drop or reorder some of
/// them, and the result claims an activation that was never sent.
#[tokio::test]
async fn typed_text_keeps_the_key_pace_whether_or_not_the_app_is_frontmost() {
    let f = Harness::new(Some(1), Some(4), false).await;
    let key = f.adapter.key;
    ax::run(
        Duration::from_secs(10),
        "typed text pace and activation",
        move |world| {
            let front = std::process::id() as i32;
            for toolkit in [Toolkit::Flutter, Toolkit::Electron] {
                for pid in [front, front + 1] {
                    let background = pid != front;
                    ax::fake::with(|state| {
                        state.put_text(3, "AXValue", "");
                        state.typing_target = Some(3);
                        state.typing_paces.clear();
                        state.writes.clear();
                    })
                    .unwrap();
                    let result = act_sync(
                        world,
                        key,
                        1,
                        4,
                        ActionOp::TypeText,
                        Some("ok"),
                        None,
                        pid,
                        toolkit,
                        InputMode::Human,
                        None,
                        None,
                    );
                    let (writes, paces) = ax::fake::with(|state| {
                        state.typing_target = None;
                        (state.writes.clone(), state.typing_paces.clone())
                    })
                    .unwrap();
                    let case = format!("{toolkit:?} frontmost={}", !background);
                    let (detail, _) = result.unwrap_or_else(|f| panic!("{case}: {f:?}"));
                    assert_eq!(detail["verified"], true, "{case}");
                    assert_eq!(paces, [KEY_PACE], "{case}");
                    let expected_activations = if !background {
                        0
                    } else if toolkit.steady_background_activation() {
                        1
                    } else {
                        2
                    };
                    assert_eq!(
                        writes.iter().filter(|w| *w == "input:activation").count(),
                        expected_activations,
                        "{case}: {writes:?}"
                    );
                    assert_eq!(detail["synthetic_activation"], background, "{case}");
                    assert_eq!(
                        detail["activation_acknowledged"],
                        if background && toolkit == Toolkit::Flutter {
                            json!(true)
                        } else {
                            Value::Null
                        },
                        "{case}"
                    );
                }
            }
        },
    )
    .await
    .unwrap();
}

/// Harm if it fails: a background Flutter `type-text` that reuses steady
/// activation from a prior right-click sends zero new activation events yet
/// still claims `activation_acknowledged: true`, violating the contract.
#[tokio::test]
async fn flutter_type_text_reusing_steady_activation_omits_activation_acknowledged() {
    let f = Harness::new(Some(1), Some(4), false).await;
    let key = f.adapter.key;
    let back_pid = (std::process::id() as i32) + 1;
    ax::run(
        Duration::from_secs(5),
        "flutter right-click then steady type-text",
        move |world| {
            let _probe = input::tests::TestTransport::new(&[]);
            ax::fake::with(|state| state.writes.clear()).unwrap();
            let (_rc_detail, rc_act) = pointer_sync(
                world,
                PointerJob {
                    key,
                    generation: 1,
                    pid: back_pid,
                    selector: Some(WindowSelector::Index(1)),
                    bound_window_id: Some(1001),
                    target: ActTarget::Point {
                        point: qracer_core::adapter::ShotPointTarget {
                            x: 520.0,
                            y: 300.0,
                            window: Bounds {
                                x: 100.0,
                                y: 100.0,
                                w: 800.0,
                                h: 632.0,
                            },
                            window_id: Some(1001),
                        },
                    },
                    op: ActionOp::RightClick,
                    to: None,
                    scroll: None,
                    options: Default::default(),
                    toolkit: Toolkit::Flutter,
                    covered_flutter: false,
                    synthetic_active: None,
                    tracker: None,
                    approach: None,
                    observe_effect: false,
                },
            )
            .unwrap();
            assert!(rc_act.steady.is_some());

            ax::fake::with(|state| {
                state.put_text(3, "AXValue", "");
                state.typing_target = Some(3);
                state.writes.clear();
            })
            .unwrap();
            let (detail, _) = act_sync(
                world,
                key,
                1,
                4,
                ActionOp::TypeText,
                Some("ok"),
                None,
                back_pid,
                Toolkit::Flutter,
                InputMode::Human,
                rc_act.steady,
                None,
            )
            .unwrap();
            let writes = ax::fake::with(|state| {
                state.typing_target = None;
                state.writes.clone()
            })
            .unwrap();
            assert_eq!(detail["verified"], true);
            assert_eq!(
                writes.iter().filter(|w| *w == "input:activation").count(),
                0,
                "reused steady activation must send no new activation"
            );
            assert_eq!(
                detail["activation_acknowledged"],
                Value::Null,
                "activation_acknowledged must be absent when no new activation was sent"
            );
        },
    )
    .await
    .unwrap();
}

/// Harm if it fails: a timed-out background Flutter click activates the app on
/// the AX thread but leaves `Live` unaware of it, so `cleanup` skips
/// deactivation and leaves the background app stuck synthetically active.
#[tokio::test]
async fn timeout_after_flutter_background_activation_still_restores_on_cleanup() {
    let f = Harness::new(Some(1), None, false).await;
    let mut sleeper = std::process::Command::new("/bin/sleep")
        .arg("10")
        .spawn()
        .expect("spawn sleeper");
    let back_pid = sleeper.id() as i32;
    let stamp = identity::stamp(back_pid).unwrap();
    {
        let mut slot = f.adapter.live.lock().await;
        let live = slot.as_mut().unwrap();
        live.toolkit = Toolkit::Flutter;
        live.bound_window_id = Some(1001);
        live.app.stamp = stamp;
    }
    ax::run(Duration::from_secs(2), "clear fake writes", |_| {
        ax::fake::with(|state| state.writes.clear()).unwrap();
    })
    .await
    .unwrap();
    let req = qracer_core::adapter::ActRequest {
        session: f.context.clone(),
        state: Value::Null,
        generation: 1,
        target: ActTarget::Point {
            point: qracer_core::adapter::ShotPointTarget {
                x: 520.0,
                y: 300.0,
                window: Bounds {
                    x: 100.0,
                    y: 100.0,
                    w: 800.0,
                    h: 632.0,
                },
                window_id: Some(1001),
            },
        },
        op: ActionOp::Click,
        value: None,
        focus_policy: qracer_core::adapter::FocusPolicy::Strict,
        to: None,
        scroll: None,
        input: InputMode::Semantic,
        fallback: false,
        observe_effect: true,
    };
    let plan = f.adapter.entry_plan(&req).unwrap();
    // Simulate a short AX queue timeout (15 ms < 60 ms click_background sleep)
    // using a temporary adapter config timeout on the same session.
    let mut adapter_short = MacosAdapter::new(
        "fake-ax-timeout",
        json!({"cursor_overlay": false, "timeout_ms": 15}),
    )
    .unwrap();
    adapter_short.key = f.adapter.key;
    let mut live_taken = f.adapter.live.lock().await.take().unwrap();
    let err = adapter_short
        .deliver_entry(&mut live_taken, &req, plan, false, false, None)
        .await
        .unwrap_err();
    assert_eq!(err.details["reason"], "ax_queue_timeout", "{err:?}");
    assert!(
        live_taken.activation.has_pending_restore(),
        "activation must already be recorded in the tracker when click times out"
    );
    // Cleanup with the SAME short timeout (15 ms) must deactivate immediately
    // without queueing behind the still-busy AX thread, guaranteeing deactivation
    // before cleanup returns.
    let restore_started = std::time::Instant::now();
    let restored = adapter_short.restore(&live_taken).await;
    let restore_took = restore_started.elapsed();
    assert!(
        restore_took < Duration::from_millis(40),
        "short-timeout cleanup must not wait behind the timed-out 60ms AX click: {restore_took:?}"
    );
    assert!(
        !live_taken.activation.has_pending_restore(),
        "cleanup must have deactivated synchronously before returning"
    );
    *f.adapter.live.lock().await = Some(live_taken);
    let _ = sleeper.kill();
    let _ = sleeper.wait();
    let writes = f.stats().await.0;
    let activation_writes = writes.iter().filter(|w| *w == "input:activation").count();
    assert_eq!(
        activation_writes, 2,
        "timed-out click activated once and short-timeout cleanup must deactivate once: {writes:?}"
    );
    let entry = restored
        .iter()
        .find(|entry| entry["kind"] == "synthetic_activation")
        .expect("cleanup must report restoring synthetic activation after timeout");
    assert_eq!(entry["state"], "inactive", "{entry}");
    assert_eq!(entry["ok"], true, "{entry}");
    assert_eq!(entry["activations"], 1, "{entry}");
}

/// Harm if it fails: when a person interrupts an in-progress drag on a steady
/// background Flutter session, the adapter drops the button without immediately
/// sending synthetic deactivation, or sends a duplicate deactivation at cleanup.
#[tokio::test]
async fn user_intervention_during_steady_flutter_drag_deactivates_immediately() {
    let f = Harness::new(Some(1), None, false).await;
    let key = f.adapter.key;
    let mut sleeper = std::process::Command::new("/bin/sleep")
        .arg("30")
        .spawn()
        .unwrap();
    let back_pid = sleeper.id() as i32;
    let stamp = identity::stamp(back_pid).unwrap();
    let tracker = {
        let mut slot = f.adapter.live.lock().await;
        let live = slot.as_mut().unwrap();
        live.toolkit = Toolkit::Flutter;
        live.app.stamp = stamp;
        live.activation.clone()
    };
    static DRAG_TARGET_PID: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
    DRAG_TARGET_PID.store(back_pid, std::sync::atomic::Ordering::SeqCst);
    intervention::register(key, back_pid, crate::guard::user_cursor());
    ax::run(Duration::from_secs(2), "clear fake writes", |_| {
        ax::fake::with(|state| state.writes.clear()).unwrap();
    })
    .await
    .unwrap();
    let job_tracker = tracker.clone();
    ax::run(
        Duration::from_secs(5),
        "steady flutter drag interrupted by person",
        move |world| {
            const DRAG_PERSON_WINDOW: u32 = 0x7fff_fe80;
            let _front = crate::guard::test_input::Frontmost::set(Some(std::process::id() as i32));
            let _owners = crate::guard::test_input::Owners::new(|event| {
                if event.window == Some(DRAG_PERSON_WINDOW) {
                    crate::intervention::Owner::Pid(
                        DRAG_TARGET_PID.load(std::sync::atomic::Ordering::SeqCst),
                    )
                } else {
                    crate::intervention::Owner::Pid(std::process::id() as i32)
                }
            });

            // 1. First background click establishes steady synthetic activation.
            let _gate = input::DeliveryGate::open(key, back_pid);
            let (first_detail, first_act) = pointer_sync(
                world,
                PointerJob {
                    key,
                    generation: 1,
                    pid: back_pid,
                    selector: Some(WindowSelector::Index(1)),
                    bound_window_id: Some(1001),
                    target: ActTarget::Point {
                        point: qracer_core::adapter::ShotPointTarget {
                            x: 120.0,
                            y: 200.0,
                            window: Bounds {
                                x: 100.0,
                                y: 100.0,
                                w: 800.0,
                                h: 632.0,
                            },
                            window_id: Some(1001),
                        },
                    },
                    op: ActionOp::Click,
                    to: None,
                    scroll: None,
                    options: Default::default(),
                    toolkit: Toolkit::Flutter,
                    covered_flutter: false,
                    synthetic_active: None,
                    tracker: Some(job_tracker.clone()),
                    approach: None,
                    observe_effect: false,
                },
            )
            .unwrap();
            drop(_gate);
            assert_eq!(first_detail["synthetic_activation"], true);
            assert!(first_act.steady.is_some());
            assert!(job_tracker.steady().is_some());

            // 2. Start a drag while steady activation is held, then trigger a
            //    person's click on the target app on the 2nd posted event.
            let probe = input::tests::TestTransport::new(&[]);
            probe.person_after(2, || {
                crate::guard::test_input::push(
                    crate::intervention::UserInput::Press,
                    (10.0, 10.0),
                    Some(DRAG_PERSON_WINDOW),
                    None,
                );
            });
            let _gate = input::DeliveryGate::open(key, back_pid);
            let err = pointer_sync(
                world,
                PointerJob {
                    key,
                    generation: 1,
                    pid: back_pid,
                    selector: Some(WindowSelector::Index(1)),
                    bound_window_id: Some(1001),
                    target: ActTarget::Point {
                        point: qracer_core::adapter::ShotPointTarget {
                            x: 120.0,
                            y: 200.0,
                            window: Bounds {
                                x: 100.0,
                                y: 100.0,
                                w: 800.0,
                                h: 632.0,
                            },
                            window_id: Some(1001),
                        },
                    },
                    op: ActionOp::Drag,
                    to: Some(WindowPoint { x: 400.0, y: 200.0 }),
                    scroll: None,
                    options: crate::pointer_plan::PointerOptions {
                        duration: crate::overlay::FRAME * 6,
                        ..Default::default()
                    },
                    toolkit: Toolkit::Flutter,
                    covered_flutter: false,
                    synthetic_active: first_act.steady,
                    tracker: Some(job_tracker.clone()),
                    approach: None,
                    observe_effect: false,
                },
            )
            .unwrap_err();
            match err {
                Failure::Other(error) => {
                    assert_eq!(error.details["reason"], "user_intervention", "{error:?}");
                }
                other => panic!("expected user_intervention: {other:?}"),
            }
            let posted = probe.posted();
            let posted_types: Vec<&str> =
                posted.iter().map(|e| e["type"].as_str().unwrap()).collect();
            assert_eq!(
                posted_types,
                ["leftMouseDown", "leftMouseDragged", "leftMouseUp"],
                "drag button must be released"
            );
            let total_before_cleanup = ax::fake::with(|state| {
                state
                    .writes
                    .iter()
                    .filter(|w| *w == "input:activation")
                    .count()
            })
            .unwrap();
            assert_eq!(
                total_before_cleanup, 2,
                "1 initial activation + 1 immediate deactivation before cleanup"
            );
            assert!(
                job_tracker.steady().is_none(),
                "steady activation must be cleared immediately on intervention"
            );
        },
    )
    .await
    .unwrap();
    // 3. Cleanup must NOT send a duplicate deactivation (total stays 2, not 3).
    let restored = {
        let slot = f.adapter.live.lock().await;
        f.adapter.restore(slot.as_ref().unwrap()).await
    };
    let _ = sleeper.kill();
    let _ = sleeper.wait();
    let writes = f.stats().await.0;
    let total_after_cleanup = writes.iter().filter(|w| *w == "input:activation").count();
    assert_eq!(
        total_after_cleanup, 2,
        "cleanup must not send a 3rd duplicate deactivation: writes={writes:?}, restored={restored:?}"
    );
    intervention::forget(key);
}

/// Harm if it fails: after background actions, cleanup sends a synthetic
/// deactivation to an app the person has since brought to the front, and the
/// app stops taking their clicks as if it were inactive.
#[tokio::test]
async fn cleanup_does_not_deactivate_an_app_that_is_frontmost() {
    let f = Harness::new(Some(1), None, false).await;
    let front = std::process::id() as i32;
    for (pid, expected) in [(front, 0), (front + 1, 1)] {
        ax::run(Duration::from_secs(2), "clear fake writes", |_| {
            ax::fake::with(|state| state.writes.clear()).unwrap();
        })
        .await
        .unwrap();
        let mut slot = f.adapter.live.lock().await;
        let live = slot.as_mut().unwrap();
        live.activation
            .set_for_test(Some(input::Window { pid, number: 1001 }), 1, None);
        let restored = f.adapter.restore(live).await;
        drop(slot);
        let writes = f.stats().await.0;
        assert_eq!(
            writes.iter().filter(|w| *w == "input:activation").count(),
            expected,
            "frontmost={}: {writes:?}",
            pid == front
        );
        let entry = restored
            .iter()
            .find(|entry| entry["kind"] == "synthetic_activation")
            .expect("the activation entry is reported");
        assert_eq!(entry["ok"], true, "{entry}");
        assert_eq!(
            entry["state"],
            if pid == front {
                "frontmost"
            } else {
                "inactive"
            },
            "{entry}"
        );
    }
}

/// Harm if it fails: with the AX cache reusing a quiet window, a menu, sheet
/// or popover window that opened since the last snapshot is missing from the
/// next one, and an agent acts on a tree without it.
#[tokio::test]
async fn a_menu_sheet_or_popover_that_opened_is_found_while_the_cache_is_reused() {
    let f = Harness::new(Some(1), None, false).await;
    f.cache(0).await;
    f.snapshot().await.unwrap();
    f.notes();
    let quiet = f.snapshot().await.unwrap();
    assert_eq!(counts(&f.reads()), (Some(1), Some(2)), "quiet: reused");
    // Each element below the window (nodes 3 and 5, and node 4 once
    // attached) is named "content" in the fake app.
    let elements = |snapshot: &Snapshot| {
        Harness::titles(snapshot)
            .iter()
            .filter(|t| t.as_str() == "content")
            .count()
    };
    assert_eq!(elements(&quiet), 2, "{:?}", Harness::titles(&quiet));

    // A menu shown by an element whose read is reused (node 3), with no
    // notification: the cache cannot know.
    ax::run(Duration::from_secs(2), "show a menu silently", |_| {
        let (node3, node4) = ax::fake::with(|s| (s.nodes[3].clone(), s.nodes[4].clone())).unwrap();
        ax::set_attribute(&node3, "AXShownMenuUIElement", node4.as_ref()).unwrap();
    })
    .await
    .unwrap();
    let with_menu = f.snapshot().await.unwrap();
    let reads = f.reads();
    assert_eq!(reads["mode"], "reuse", "{reads}");
    assert_eq!(
        reads["reused"], 2,
        "node 3 itself still came from the cache: {reads}"
    );
    assert_eq!(elements(&with_menu), 3, "the menu is in the tree");

    // With the menu still open, the same element opens as a sheet of the
    // window, and a popover window owned by the window (holding it too)
    // appears: each is found, and the element is listed once.
    ax::run(Duration::from_secs(2), "open a sheet and a popover", |_| {
        let (win1, win2, node4) =
            ax::fake::with(|s| (s.nodes[1].clone(), s.nodes[2].clone(), s.nodes[4].clone()))
                .unwrap();
        let sheets =
            objc2_core_foundation::CFArray::from_retained_objects(std::slice::from_ref(&node4));
        ax::set_attribute(&win1, "AXSheets", sheets.as_ref()).unwrap();
        ax::set_attribute(&win2, "AXParent", win1.as_ref()).unwrap();
    })
    .await
    .unwrap();
    let with_popover = f.snapshot().await.unwrap();
    let reads = f.reads();
    assert_eq!(reads["mode"], "reuse", "{reads}");
    let titles = Harness::titles(&with_popover);
    assert!(
        titles.contains(&"B".to_owned()),
        "popover window: {titles:?}"
    );
    assert_eq!(
        elements(&with_popover),
        3,
        "the sheet once, though the popover holds it too: {titles:?}"
    );
}

/// Harm if it fails: preparing a Flutter app before its first window opens aborts
/// inside `MacosAdapter::prepare` before `wait_for_app` can wait for the window,
/// or conversely swallows a real minimized-window refusal.
#[tokio::test]
async fn prepare_occlusion_check_defers_missing_window_but_rejects_minimized_flutter_window() {
    let h = Harness::new(None, None, false).await;
    {
        let mut guard = h.adapter.live.lock().await;
        let live = guard.as_mut().unwrap();
        live.toolkit = Toolkit::Flutter;
        live.occlusion_checked = false;
    }

    // Remove all windows to simulate a Flutter process whose first window has not opened yet.
    ax::run(Duration::from_secs(2), "clear fake windows", |_| {
        ax::fake::with(|s| s.windows.clear()).unwrap();
    })
    .await
    .unwrap();

    {
        let guard = h.adapter.live.lock().await;
        let live = guard.as_ref().unwrap();
        let strict_err = h.adapter.check_occlusion(live).await.unwrap_err();
        assert_eq!(strict_err.details["reason"], "no_window");
        let deferred = h.adapter.check_occlusion_for_prepare(live).await.unwrap();
        assert!(
            deferred.is_none(),
            "missing window during prepare must defer to wait_for_app"
        );
    }

    // Restore a minimized window: prepare must still reject minimized windows immediately.
    ax::run(Duration::from_secs(2), "minimize fake window", |_| {
        let win = ax::fake::with(|s| {
            s.windows = vec![1];
            s.nodes[1].clone()
        })
        .unwrap();
        ax::set_attribute(
            &win,
            "AXMinimized",
            objc2_core_foundation::CFBoolean::new(true),
        )
        .unwrap();
    })
    .await
    .unwrap();

    {
        let guard = h.adapter.live.lock().await;
        let live = guard.as_ref().unwrap();
        let minimized_err = h
            .adapter
            .check_occlusion_for_prepare(live)
            .await
            .unwrap_err();
        assert_eq!(minimized_err.details["reason"], "window_minimized");
    }

    // Unminimize: prepare occlusion check succeeds with Some(Occlusion).
    ax::run(Duration::from_secs(2), "unminimize fake window", |_| {
        let win = ax::fake::with(|s| s.nodes[1].clone()).unwrap();
        ax::set_attribute(
            &win,
            "AXMinimized",
            objc2_core_foundation::CFBoolean::new(false),
        )
        .unwrap();
    })
    .await
    .unwrap();

    {
        let guard = h.adapter.live.lock().await;
        let live = guard.as_ref().unwrap();
        let ready = h.adapter.check_occlusion_for_prepare(live).await.unwrap();
        assert!(ready.is_some());
    }
}

/// Harm if it fails: human `type-text` omits inter-key window-order samples on
/// normal runs or `window_raised` failures, or alters the existing `window_raised`
/// error code/reason/dispatch/exit-code contract.
#[tokio::test]
async fn human_type_text_records_window_order_samples_on_success_and_window_raised() {
    let f = Harness::new(Some(1), Some(3), false).await;
    let owner_pid = (std::process::id() as i32) + 99;
    let below = policy::Reading {
        frontmost: Some(owner_pid),
        key_focus: Some(owner_pid),
        pointer: Some((10.0, 10.0)),
        global_events: Some(0),
        other_pointer_events: Some(0),
        window_order: Some(policy::WindowOrder {
            target_window: 1001,
            frontmost_window: 300,
            target_above_frontmost: false,
            windows_above_target: 2,
            frontmost_windows_above_target: vec![300],
            frontmost_windows_below_target: vec![],
            target_windows: vec![policy::TargetWindowOrder {
                window: 1001,
                frontmost_windows_above: vec![300],
                frontmost_windows_below: vec![],
            }],
        }),
    };
    let raised = policy::Reading {
        window_order: Some(policy::WindowOrder {
            target_window: 1001,
            frontmost_window: 300,
            target_above_frontmost: true,
            windows_above_target: 0,
            frontmost_windows_above_target: vec![],
            frontmost_windows_below_target: vec![300],
            target_windows: vec![policy::TargetWindowOrder {
                window: 1001,
                frontmost_windows_above: vec![],
                frontmost_windows_below: vec![300],
            }],
        }),
        ..below.clone()
    };

    ax::run(Duration::from_secs(2), "setup text field", |_| {
        ax::fake::with(|s| {
            s.put_text(3, "AXRole", "AXTextField");
            s.put_text(3, "AXValue", "");
            s.typing_target = Some(3);
        })
        .unwrap();
        let field = ax::fake::with(|s| s.nodes[3].clone()).unwrap();
        ax::set_attribute(&field, "AXFocused", CFBoolean::new(true)).unwrap();
    })
    .await
    .unwrap();

    {
        let _readings = crate::guard::test_input::Readings::queue([below.clone(), below.clone()]);
        let outcome = f
            .adapter
            .act(qracer_core::adapter::ActRequest {
                session: f.context.clone(),
                state: Value::Null,
                generation: 1,
                target: ActTarget::Element { element: 4 },
                op: ActionOp::TypeText,
                value: Some("hello".into()),
                focus_policy: qracer_core::adapter::FocusPolicy::Strict,
                to: None,
                scroll: None,
                input: InputMode::Human,
                fallback: true,
                observe_effect: true,
            })
            .await
            .unwrap();
        let samples = outcome.detail["window_order_samples"]
            .as_array()
            .expect("normal human type-text must record window_order_samples");
        assert!(
            samples.iter().any(|s| s["stage"] == "after_focus"),
            "{samples:?}"
        );
        assert!(
            samples
                .iter()
                .any(|s| s["stage"] == "after_key" && s["index"] == 0),
            "{samples:?}"
        );
        assert!(
            samples
                .iter()
                .any(|s| s["stage"] == "after_key" && s["index"] == 4),
            "{samples:?}"
        );
        assert!(
            samples.iter().any(|s| s["stage"] == "after_settle"),
            "{samples:?}"
        );
        assert!(
            samples.iter().all(|s| s["window_raised"] == false),
            "{samples:?}"
        );
    }

    {
        let _readings = crate::guard::test_input::Readings::queue([below.clone(), raised.clone()]);
        let error = f
            .adapter
            .act(qracer_core::adapter::ActRequest {
                session: f.context.clone(),
                state: Value::Null,
                generation: 1,
                target: ActTarget::Element { element: 4 },
                op: ActionOp::TypeText,
                value: Some("world".into()),
                focus_policy: qracer_core::adapter::FocusPolicy::Strict,
                to: None,
                scroll: None,
                input: InputMode::Human,
                fallback: true,
                observe_effect: true,
            })
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::AdapterFailed);
        assert_eq!(error.code.exit_code(), 1);
        assert_eq!(error.details["reason"], "window_raised");
        assert_eq!(error.details["action_dispatched"], true);
        assert_eq!(error.details["phase"], "post_action_guard");
        assert_eq!(error.details["retry"], "observe_only");
        let samples = error.details["detail"]["window_order_samples"]
            .as_array()
            .expect("window_raised error details must carry window_order_samples");
        let first_raised = samples
            .iter()
            .find(|s| s["window_raised"] == true)
            .expect("samples must identify the first raised stage");
        assert_eq!(first_raised["stage"], "after_settle");
        assert_eq!(first_raised["overtaken_frontmost_windows"], json!([300]));
        assert_eq!(first_raised["raised_target_windows"], json!([1001]));
    }

    {
        let _readings = crate::guard::test_input::Readings::queue([below.clone(), raised.clone()]);
        let _samples = crate::guard::test_input::WindowOrderSamples::queue([
            below.clone(),
            below.clone(),
            below.clone(),
            raised.clone(),
            raised.clone(),
            raised.clone(),
        ]);
        let error = f
            .adapter
            .act(qracer_core::adapter::ActRequest {
                session: f.context.clone(),
                state: Value::Null,
                generation: 1,
                target: ActTarget::Element { element: 4 },
                op: ActionOp::TypeText,
                value: Some("abcde".into()),
                focus_policy: qracer_core::adapter::FocusPolicy::Strict,
                to: None,
                scroll: None,
                input: InputMode::Human,
                fallback: true,
                observe_effect: true,
            })
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::AdapterFailed);
        assert_eq!(error.code.exit_code(), 1);
        assert_eq!(error.details["reason"], "window_raised");
        assert_eq!(error.details["action_dispatched"], true);
        assert_eq!(error.details["phase"], "post_action_guard");
        assert_eq!(error.details["retry"], "observe_only");
        let samples = error.details["detail"]["window_order_samples"]
            .as_array()
            .expect("mid-typing window_raised must record window_order_samples");
        let summary: Vec<(&str, Option<u64>, bool)> = samples
            .iter()
            .map(|s| {
                (
                    s["stage"].as_str().unwrap(),
                    s.get("index").and_then(Value::as_u64),
                    s["window_raised"].as_bool().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                ("after_focus", None, false),
                ("after_key", Some(0), false),
                ("after_key", Some(1), false),
                ("after_key", Some(2), true),
                ("after_key", Some(4), true),
                ("after_confirm", None, true),
                ("after_settle", None, true),
            ],
            "{samples:?}"
        );
        let first_raised = samples.iter().find(|s| s["window_raised"] == true).unwrap();
        assert_eq!(first_raised["stage"], "after_key");
        assert_eq!(first_raised["index"], 2);
        assert_eq!(first_raised["overtaken_frontmost_windows"], json!([300]));
        assert_eq!(first_raised["raised_target_windows"], json!([1001]));
    }
}

/// Harm if it fails: clearing a field via `set-value ""` on the
/// `end_and_delete` branch discards key-event `window_order_samples` and
/// misses `after_settle`.
#[tokio::test]
async fn human_set_value_empty_via_end_and_delete_preserves_window_order_samples() {
    let f = Harness::new(Some(1), Some(5), false).await;
    let owner_pid = (std::process::id() as i32) + 99;
    let below = policy::Reading {
        frontmost: Some(owner_pid),
        key_focus: Some(owner_pid),
        pointer: Some((10.0, 10.0)),
        global_events: Some(0),
        other_pointer_events: Some(0),
        window_order: Some(policy::WindowOrder {
            target_window: 1001,
            frontmost_window: 300,
            target_above_frontmost: false,
            windows_above_target: 2,
            frontmost_windows_above_target: vec![300],
            frontmost_windows_below_target: vec![],
            target_windows: vec![policy::TargetWindowOrder {
                window: 1001,
                frontmost_windows_above: vec![300],
                frontmost_windows_below: vec![],
            }],
        }),
    };
    let raised = policy::Reading {
        window_order: Some(policy::WindowOrder {
            target_window: 1001,
            frontmost_window: 300,
            target_above_frontmost: true,
            windows_above_target: 0,
            frontmost_windows_above_target: vec![],
            frontmost_windows_below_target: vec![300],
            target_windows: vec![policy::TargetWindowOrder {
                window: 1001,
                frontmost_windows_above: vec![],
                frontmost_windows_below: vec![300],
            }],
        }),
        ..below.clone()
    };

    ax::run(Duration::from_secs(2), "setup end_and_delete field", |_| {
        ax::fake::with(|s| {
            s.put_text(3, "AXRole", "AXTextField");
            s.put_text(3, "AXValue", "ab");
            s.put_text(5, "AXRole", "AXTextField");
            s.put_text(5, "AXValue", "");
            s.focus = Some(5);
        })
        .unwrap();
        let field = ax::fake::with(|s| s.nodes[3].clone()).unwrap();
        ax::set_attribute(&field, "AXFocused", CFBoolean::new(true)).unwrap();
    })
    .await
    .unwrap();

    {
        let _readings = crate::guard::test_input::Readings::queue([below.clone(), below.clone()]);
        let outcome = f
            .adapter
            .act(qracer_core::adapter::ActRequest {
                session: f.context.clone(),
                state: Value::Null,
                generation: 1,
                target: ActTarget::Element { element: 4 },
                op: ActionOp::SetValue,
                value: Some(String::new()),
                focus_policy: qracer_core::adapter::FocusPolicy::Strict,
                to: None,
                scroll: None,
                input: InputMode::Human,
                fallback: true,
                observe_effect: true,
            })
            .await
            .unwrap();
        assert_eq!(outcome.detail["cleared_by"], "end_and_delete");
        let samples = outcome.detail["window_order_samples"]
            .as_array()
            .expect("set-value empty end_and_delete must keep window_order_samples");
        assert!(
            samples.iter().any(|s| s["stage"] == "after_key"),
            "{samples:?}"
        );
        assert!(
            samples.last().is_some_and(|s| s["stage"] == "after_settle"),
            "{samples:?}"
        );
    }

    {
        let _readings = crate::guard::test_input::Readings::queue([below.clone(), raised.clone()]);
        let _samples = crate::guard::test_input::WindowOrderSamples::queue([
            below.clone(),
            below.clone(),
            below.clone(),
            below.clone(),
            below.clone(),
            raised.clone(),
            raised.clone(),
            raised.clone(),
        ]);
        let error = f
            .adapter
            .act(qracer_core::adapter::ActRequest {
                session: f.context.clone(),
                state: Value::Null,
                generation: 1,
                target: ActTarget::Element { element: 4 },
                op: ActionOp::SetValue,
                value: Some(String::new()),
                focus_policy: qracer_core::adapter::FocusPolicy::Strict,
                to: None,
                scroll: None,
                input: InputMode::Human,
                fallback: true,
                observe_effect: true,
            })
            .await
            .unwrap_err();
        assert_eq!(error.details["reason"], "window_raised", "{error:?}");
        let samples = error.details["detail"]["window_order_samples"]
            .as_array()
            .expect("end_and_delete window_raised must keep window_order_samples");
        let first = samples
            .iter()
            .find(|s| s["window_raised"] == true)
            .expect("first raise must be captured during delete keys");
        assert_eq!(first["stage"], "after_key", "{samples:?}");
        assert_eq!(first["overtaken_frontmost_windows"], json!([300]));
        assert_eq!(first["raised_target_windows"], json!([1001]));
        assert!(
            samples.last().is_some_and(|s| s["stage"] == "after_settle"),
            "{samples:?}"
        );
    }
}
