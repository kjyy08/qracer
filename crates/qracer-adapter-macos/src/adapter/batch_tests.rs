use super::entry_tests::Harness;
use super::*;
use qracer_core::adapter::{FocusPolicy, ShotPointTarget};
use qracer_core::batch::{ActBatchRequest, BatchItem, StepStatus};
use std::cell::RefCell;

const PERSON_WINDOW: u32 = 0x7fff_fff0;

fn person_owner(event: &crate::intervention::UserEvent) -> crate::intervention::Owner {
    match event.window {
        Some(PERSON_WINDOW) => crate::intervention::Owner::Pid(std::process::id() as i32),
        _ => crate::intervention::Owner::Unknown,
    }
}

thread_local! {
    static PROBE: RefCell<Option<(input::tests::TestTransport, crate::guard::test_input::Owners)>> =
        const { RefCell::new(None) };
}

/// A person's press on the target app's window.
fn presses_target() {
    crate::guard::test_input::push(
        crate::intervention::UserInput::Press,
        (1.0, 1.0),
        Some(PERSON_WINDOW),
        None,
    );
}

/// A person's key routed to the target app.
fn types_into_target() {
    crate::guard::test_input::push(
        crate::intervention::UserInput::Key,
        (0.0, 0.0),
        None,
        Some(std::process::id() as i32),
    );
}

/// Catches what the AX thread posts for the rest of the test; `person`
/// acts once that many events were posted, when given.
async fn install_probe(person: Option<(usize, fn())>) {
    ax::run(Duration::from_secs(2), "install the probe", move |_| {
        let probe = input::tests::TestTransport::new(&[]);
        if let Some((posts, input)) = person {
            probe.person_after(posts, input);
        }
        let owners = crate::guard::test_input::Owners::new(person_owner);
        PROBE.with(|slot| *slot.borrow_mut() = Some((probe, owners)));
    })
    .await
    .unwrap();
}

/// What was posted, with when, and removes the probe.
async fn take_probe() -> Vec<(String, Instant)> {
    ax::run(Duration::from_secs(2), "read the probe", |_| {
        PROBE.with(|slot| {
            let (probe, _owners) = slot.borrow_mut().take().unwrap();
            probe
                .posted()
                .iter()
                .map(|e| e["type"].as_str().unwrap().to_owned())
                .zip(probe.posted_at())
                .collect()
        })
    })
    .await
    .unwrap()
}

fn click() -> BatchItem {
    BatchItem::Act {
        target: ActTarget::Point {
            point: ShotPointTarget {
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
        op: ActionOp::Click,
        value: None,
        scroll: None,
        input: InputMode::Human,
    }
}

fn request(f: &Harness, items: Vec<BatchItem>) -> ActBatchRequest {
    ActBatchRequest {
        session: f.context.clone(),
        state: Value::Null,
        generation: 1,
        items,
        focus_policy: FocusPolicy::Strict,
        fallback: true,
    }
}

fn of_type<'a>(events: &'a [(String, Instant)], kind: &str) -> Vec<&'a Instant> {
    events
        .iter()
        .filter(|(t, _)| t == kind)
        .map(|(_, at)| at)
        .collect()
}

/// Harm if it fails: the clicks of a batch land far apart because every
/// click still waits for the app to settle and checks the owner's focus, so
/// timing an app's double-tap or repeat window cannot be tested.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn five_clicks_land_the_requested_pause_apart_with_one_check_at_the_end() {
    let f = Harness::new(Some(1), None, false).await;
    install_probe(None).await;
    let pause = Duration::from_millis(250);
    let mut items = vec![click()];
    for _ in 0..4 {
        items.push(BatchItem::Wait { ms: 250 });
        items.push(click());
    }
    let started = Instant::now();
    let outcome = f.adapter.act_batch(request(&f, items)).await;
    let took = started.elapsed();
    let events = take_probe().await;
    let outcome = outcome.unwrap_or_else(|e| panic!("batch failed: {e:?}"));
    assert_eq!(qracer_core::batch::dispatched_count(&outcome.steps), 5);
    assert_eq!(outcome.steps[1].status, StepStatus::Waited);
    let downs = of_type(&events, "leftMouseDown");
    let ups = of_type(&events, "leftMouseUp");
    assert_eq!((downs.len(), ups.len()), (5, 5), "{events:?}");
    for i in 0..4 {
        let gap = downs[i + 1].duration_since(*ups[i]);
        assert!(
            gap >= pause && gap < pause + Duration::from_millis(120),
            "click {} came {gap:?} after the previous one was released",
            i + 1
        );
    }
    assert!(
        took < pause * 4 + Duration::from_millis(900),
        "the batch took {took:?}"
    );
    assert!(
        outcome.detail.get("guard").is_some(),
        "{:?}",
        outcome.detail
    );
    for step in &outcome.steps {
        assert!(step.detail.get("guard").is_none(), "{step:?}");
        assert!(step.detail.get("effect_latency_ms").is_none(), "{step:?}");
    }
    assert!(outcome.verification.is_some());
}

/// Harm if it fails: after a person clicks the target app, the batch keeps
/// clicking, or reports fewer or more clicks than reached the app.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_persons_click_stops_the_rest_and_reports_what_was_sent() {
    let f = Harness::new(Some(1), None, false).await;
    let key = f.adapter.key;
    crate::intervention::register(key, std::process::id() as i32, crate::guard::user_cursor());
    install_probe(None).await;
    let single = f.adapter.act_batch(request(&f, vec![click()])).await;
    let per_click = take_probe().await.len();
    single.unwrap();

    install_probe(Some((per_click * 2 + 1, presses_target))).await;
    let items = vec![click(), click(), click(), click(), click()];
    let error = f.adapter.act_batch(request(&f, items)).await.unwrap_err();
    let events = take_probe().await;
    crate::intervention::forget(key);
    assert_eq!(error.details["reason"], "user_intervention", "{error:?}");
    assert_eq!(error.details["action_dispatched"], true);
    assert_eq!(error.details["phase"], "partial_action");
    assert_eq!(error.details["retry"], "observe_only");
    assert_eq!(error.details["dispatched_count"], 2);
    assert_eq!(error.details["failed_index"], 2);
    assert_eq!(error.details["count"], 5);
    assert_eq!(events.len(), per_click * 2 + 1, "{events:?}");
    assert_eq!(
        of_type(&events, "leftMouseDown").len(),
        of_type(&events, "leftMouseUp").len(),
        "no button is left held: {events:?}"
    );
}

/// Harm if it fails: a person who starts typing into the app during a
/// batch's pause has the rest of the batch sent over their input. The input
/// arrives after the pause has looked once and found nobody, so only a
/// pause that keeps looking stops for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_persons_input_during_a_pause_stops_the_batch_there() {
    let f = Harness::new(Some(1), None, false).await;
    let key = f.adapter.key;
    let pid = std::process::id() as i32;
    crate::intervention::register(key, pid, crate::guard::user_cursor());
    install_probe(None).await;
    *super::batch::AFTER_PAUSE_LOOK.lock().unwrap() = Some(types_into_target);
    let started = Instant::now();
    let items = vec![click(), BatchItem::Wait { ms: 2_000 }, click()];
    let error = f.adapter.act_batch(request(&f, items)).await.unwrap_err();
    let took = started.elapsed();
    let unused = super::batch::AFTER_PAUSE_LOOK.lock().unwrap().take();
    let events = take_probe().await;
    crate::intervention::forget(key);
    assert!(unused.is_none(), "the person's input came during the pause");
    assert_eq!(error.details["reason"], "user_intervention", "{error:?}");
    assert_eq!(error.details["dispatched_count"], 1);
    assert_eq!(error.details["failed_index"], 1);
    assert_eq!(error.details["phase"], "partial_action");
    assert!(
        took < Duration::from_millis(1_000),
        "stopped after {took:?}"
    );
    assert_eq!(of_type(&events, "leftMouseDown").len(), 1, "{events:?}");
}

static BATCH_PAUSE_TARGET_PID: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

fn types_into_background_batch_target() {
    let pid = BATCH_PAUSE_TARGET_PID.load(std::sync::atomic::Ordering::SeqCst);
    crate::guard::test_input::push(
        crate::intervention::UserInput::Key,
        (0.0, 0.0),
        None,
        Some(pid),
    );
}

/// Harm if it fails: when a person interrupts a steady background Flutter batch
/// during a wait step, synthetic activation stays active until cleanup instead
/// of being deactivated immediately (or cleanup sends a duplicate deactivation).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_persons_input_during_a_steady_flutter_batch_pause_deactivates_immediately() {
    let f = Harness::new(Some(1), None, false).await;
    let key = f.adapter.key;
    let mut sleeper = std::process::Command::new("/bin/sleep")
        .arg("30")
        .spawn()
        .unwrap();
    let back_pid = sleeper.id() as i32;
    let stamp = identity::stamp(back_pid).unwrap();
    {
        let mut slot = f.adapter.live.lock().await;
        let live = slot.as_mut().unwrap();
        live.toolkit = Toolkit::Flutter;
        live.app.stamp = stamp;
        live.bound_window_id = Some(1001);
    }
    ax::run(Duration::from_secs(2), "clear fake writes", |_| {
        ax::fake::with(|state| state.writes.clear()).unwrap();
    })
    .await
    .unwrap();
    BATCH_PAUSE_TARGET_PID.store(back_pid, std::sync::atomic::Ordering::SeqCst);
    crate::intervention::register(key, back_pid, crate::guard::user_cursor());
    install_probe(None).await;
    *super::batch::AFTER_PAUSE_LOOK.lock().unwrap() = Some(types_into_background_batch_target);
    let items = vec![click(), BatchItem::Wait { ms: 300 }, click()];
    let error = f.adapter.act_batch(request(&f, items)).await.unwrap_err();
    let unused = super::batch::AFTER_PAUSE_LOOK.lock().unwrap().take();
    let _events = take_probe().await;
    crate::intervention::forget(key);
    assert!(unused.is_none(), "person input must fire during wait");
    assert_eq!(error.details["reason"], "user_intervention", "{error:?}");
    assert_eq!(error.details["dispatched_count"], 1);
    assert_eq!(error.details["failed_index"], 1);

    // Immediately after batch stops (BEFORE cleanup), activation must already be deactivated.
    let writes_before_cleanup = f.stats().await.0;
    let count_before = writes_before_cleanup
        .iter()
        .filter(|w| *w == "input:activation")
        .count();
    assert_eq!(
        count_before, 2,
        "1 activation on first click + 1 immediate deactivation during pause: {writes_before_cleanup:?}"
    );
    {
        let slot = f.adapter.live.lock().await;
        let live = slot.as_ref().unwrap();
        assert!(
            live.activation.steady().is_none(),
            "steady activation must be cleared on pause intervention"
        );
        // Cleanup must not send a 3rd duplicate deactivation.
        let _ = f.adapter.restore(live).await;
    }
    let _ = sleeper.kill();
    let _ = sleeper.wait();
    let writes_after_cleanup = f.stats().await.0;
    let count_after = writes_after_cleanup
        .iter()
        .filter(|w| *w == "input:activation")
        .count();
    assert_eq!(
        count_after, 2,
        "cleanup must not duplicate deactivation after batch pause intervention: {writes_after_cleanup:?}"
    );
}

/// Harm if it fails: a batch with a malformed entry sends the entries
/// before it, so a request that could never finish leaves a partial action.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bad_entry_refuses_the_whole_batch_before_any_input() {
    let f = Harness::new(Some(1), None, false).await;
    install_probe(None).await;
    let key_entry = BatchItem::Act {
        target: ActTarget::Element { element: 4 },
        op: ActionOp::Key,
        value: Some("Hyper+a".into()),
        scroll: None,
        input: InputMode::Human,
    };
    let error = f
        .adapter
        .act_batch(request(&f, vec![click(), key_entry]))
        .await
        .unwrap_err();
    let events = take_probe().await;
    assert_eq!(error.details["action_dispatched"], false, "{error:?}");
    assert_eq!(error.details["phase"], "pre_action_validation");
    assert_eq!(error.details["index"], 1);
    assert!(events.is_empty(), "{events:?}");
}

/// Harm if it fails: an app that quit (or whose pid now belongs to another
/// process) before the first entry is reported as "maybe sent", so the
/// daemon keeps the request id and the agent cannot tell nothing happened.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_app_gone_before_the_first_entry_is_refused_as_not_sent() {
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
    install_probe(None).await;
    let error = f
        .adapter
        .act_batch(request(&f, vec![click(), click()]))
        .await
        .unwrap_err();
    let events = take_probe().await;
    assert_eq!(error.details["reason"], "pid_reused", "{error:?}");
    assert_eq!(error.details["action_dispatched"], false);
    assert_eq!(error.details["phase"], "pre_action_validation");
    assert!(events.is_empty(), "{events:?}");
}

/// Harm if it fails: when entry 2 of a batch fails after entry 1 already
/// dispatched and raised the background window above the owner's frontmost
/// window, the batch skips the post-dispatch Z-order guard and hides the raise.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mid_batch_error_after_dispatch_still_runs_the_z_order_guard() {
    let f = Harness::new(Some(1), None, false).await;
    let owner_pid = (std::process::id() as i32) + 99;
    let before = policy::Reading {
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
    let after = policy::Reading {
        frontmost: Some(owner_pid),
        key_focus: Some(owner_pid),
        pointer: Some((10.0, 10.0)),
        global_events: Some(0),
        other_pointer_events: Some(0),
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
    };
    let _readings = crate::guard::test_input::Readings::queue([before, after]);
    install_probe(None).await;
    let missing_window_click = BatchItem::Act {
        target: ActTarget::Point {
            point: ShotPointTarget {
                x: 20.0,
                y: 30.0,
                window: Bounds {
                    x: 100.0,
                    y: 100.0,
                    w: 800.0,
                    h: 632.0,
                },
                window_id: Some(9999),
            },
        },
        op: ActionOp::Click,
        value: None,
        scroll: None,
        input: InputMode::Human,
    };
    let error = f
        .adapter
        .act_batch(request(&f, vec![click(), missing_window_click]))
        .await
        .unwrap_err();
    let events = take_probe().await;
    assert!(
        !events.is_empty(),
        "entry 1 dispatched before entry 2 failed"
    );
    assert_eq!(error.details["reason"], "window_raised", "{error:?}");
    assert_eq!(error.details["guard"]["window_raised"], true, "{error:?}");
    assert_eq!(error.details["dispatched_count"], 1, "{error:?}");
    assert_eq!(error.details["failed_index"], 1, "{error:?}");
    assert_eq!(
        error.details["prior_error"]["reason"], "window_gone",
        "{error:?}"
    );
}

/// Harm if it fails: batch `act --actions` drops the pre-batch baseline,
/// omits `after_settle`, or loses inter-key `window_order_samples` on
/// complete or partial `window_raised` batch failures.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn batch_type_text_uses_batch_baseline_and_preserves_window_order_samples_across_outcomes() {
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

    ax::run(Duration::from_secs(2), "setup batch text field", |_| {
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

    let type_item = |text: &str| BatchItem::Act {
        target: ActTarget::Element { element: 4 },
        op: ActionOp::TypeText,
        value: Some(text.into()),
        scroll: None,
        input: InputMode::Human,
    };

    {
        let _readings = crate::guard::test_input::Readings::queue([below.clone(), below.clone()]);
        let _samples = crate::guard::test_input::WindowOrderSamples::queue([
            below.clone(),
            below.clone(),
            below.clone(),
            below.clone(),
            below.clone(),
        ]);
        let outcome = f
            .adapter
            .act_batch(request(&f, vec![type_item("abc")]))
            .await
            .unwrap();
        let samples = outcome.steps[0].detail["window_order_samples"]
            .as_array()
            .expect("batch success must keep window_order_samples on key step");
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
                .any(|s| s["stage"] == "after_key" && s["index"] == 2),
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
            raised.clone(),
            raised.clone(),
            raised.clone(),
        ]);
        let error = f
            .adapter
            .act_batch(request(&f, vec![type_item("def")]))
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::AdapterFailed);
        assert_eq!(error.details["reason"], "window_raised");
        assert_eq!(error.details["batch_state"], "complete");
        for samples in [
            &error.details["steps"][0]["detail"]["window_order_samples"],
            &error.details["detail"]["steps"][0]["detail"]["window_order_samples"],
        ] {
            let arr = samples
                .as_array()
                .expect("complete batch window_raised must preserve step window_order_samples");
            let first = arr
                .iter()
                .find(|s| s["window_raised"] == true)
                .expect("first raise must be present");
            assert_eq!(first["stage"], "after_key", "{arr:?}");
            assert_eq!(first["index"], 1, "{arr:?}");
            assert_eq!(first["overtaken_frontmost_windows"], json!([300]));
            assert_eq!(first["raised_target_windows"], json!([1001]));
            assert!(
                arr.last().is_some_and(|s| s["stage"] == "after_settle"),
                "{arr:?}"
            );
        }
    }

    {
        let _readings = crate::guard::test_input::Readings::queue([below.clone(), raised.clone()]);
        let _samples = crate::guard::test_input::WindowOrderSamples::queue([
            below.clone(),
            below.clone(),
            raised.clone(),
            raised.clone(),
            raised.clone(),
        ]);
        let missing_window_click = BatchItem::Act {
            target: ActTarget::Point {
                point: ShotPointTarget {
                    x: 20.0,
                    y: 30.0,
                    window: Bounds {
                        x: 100.0,
                        y: 100.0,
                        w: 800.0,
                        h: 632.0,
                    },
                    window_id: Some(9999),
                },
            },
            op: ActionOp::Click,
            value: None,
            scroll: None,
            input: InputMode::Human,
        };
        let error = f
            .adapter
            .act_batch(request(&f, vec![type_item("ghi"), missing_window_click]))
            .await
            .unwrap_err();
        assert_eq!(error.details["reason"], "window_raised", "{error:?}");
        assert_eq!(error.details["batch_state"], "partial", "{error:?}");
        let arr = error.details["steps"][0]["detail"]["window_order_samples"]
            .as_array()
            .expect("partial batch window_raised must preserve prior key step samples");
        let first = arr
            .iter()
            .find(|s| s["window_raised"] == true)
            .expect("first raise must be present");
        assert_eq!(first["stage"], "after_key", "{arr:?}");
        assert_eq!(first["index"], 1, "{arr:?}");
        assert!(
            arr.last().is_some_and(|s| s["stage"] == "after_settle"),
            "{arr:?}"
        );
    }
}
