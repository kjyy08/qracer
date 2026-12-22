use super::entry_tests::Harness;
use super::*;
use async_tungstenite::tungstenite::Message;
use futures_util::StreamExt;
use std::sync::Arc;

const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVQIHWP4z8DwHwAFgAI/ScLbtAAAAABJRU5ErkJggg==";

#[derive(Clone, Copy, PartialEq)]
enum Engine {
    Drawing,
    WakesOnActivation,
    NeverWakes,
    /// Another isolate of the same app draws; the target's does not.
    OtherIsolateDraws,
    /// The app shows views of two isolates.
    TwoViewIsolates,
    /// A person presses in the app after the frame started.
    PersonPressesDuringFrame,
}

impl Engine {
    fn draws(self) -> bool {
        match self {
            Engine::NeverWakes => false,
            Engine::WakesOnActivation => ax::fake::activations() > 0,
            _ => true,
        }
    }

    fn frame_isolate(self) -> &'static str {
        if self == Engine::OtherIsolateDraws {
            "isolates/2"
        } else {
            "isolates/1"
        }
    }
}

/// A Dart VM service of a Flutter app whose engine stopped drawing.
struct FlutterVm {
    url: String,
    seen: Arc<Mutex<Vec<String>>>,
    semantics: Arc<Mutex<String>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for FlutterVm {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl FlutterVm {
    async fn start(engine: Engine) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/token=/ws", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        let semantics = Arc::new(Mutex::new(dumped_semantics("content", "")));
        let dump = semantics.clone();
        let task = tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                tokio::spawn(serve(socket, engine, log.clone(), dump.clone()));
            }
        });
        Self {
            url,
            seen,
            semantics,
            task,
        }
    }

    fn show(&self, label: &str, field: &str) {
        *self.semantics.lock().unwrap() = dumped_semantics(label, field);
    }

    fn seen(&self) -> Vec<String> {
        self.seen.lock().unwrap().clone()
    }
}

/// As Flutter 3.47 dumps an app that shows `label` above a text field.
fn dumped_semantics(label: &str, field: &str) -> String {
    let value = if field.is_empty() {
        String::new()
    } else {
        format!("     value: \"{field}\"\n")
    };
    format!(
        "SemanticsNode#0\n │ Rect.fromLTRB(0.0, 0.0, 1600.0, 1264.0)\n │\n \
         ├─SemanticsNode#1\n │   Rect.fromLTRB(0.0, 0.0, 100.0, 20.0)\n │   label: \"{label}\"\n │   textDirection: ltr\n │\n \
         └─SemanticsNode#2\n     Rect.fromLTRB(0.0, 0.0, 800.0, 632.0)\n     actions: focus, tap\n     \
         flags: isTextField, hasEnabledState, isEnabled, isMultiline,\n       isFocusable\n     label: \"메시지를 입력하세요\"\n{value}     textDirection: ltr\n"
    )
}

async fn serve(
    socket: tokio::net::TcpStream,
    engine: Engine,
    log: Arc<Mutex<Vec<String>>>,
    semantics: Arc<Mutex<String>>,
) {
    let mut socket = async_tungstenite::tokio::accept_async(socket)
        .await
        .unwrap();
    let mut clock = 1_000_000_i64;
    let mut number = 40_u64;
    while let Some(Ok(Message::Text(text))) = socket.next().await {
        let request: Value = serde_json::from_str(&text).unwrap();
        let method = request["method"].as_str().unwrap().to_owned();
        let params = &request["params"];
        clock += 1_000;
        let mut frame = None;
        let result = match method.as_str() {
            "getVM" => json!({"type": "VM", "pid": std::process::id()}),
            "_flutter.listViews" if engine == Engine::TwoViewIsolates => json!({"views": [
                {"id": "v", "isolate": {"id": "isolates/1"}},
                {"id": "w", "isolate": {"id": "isolates/2"}},
            ]}),
            "_flutter.listViews" => {
                json!({"views": [{"id": "v", "isolate": {"id": "isolates/1"}}]})
            }
            "getIsolate" => json!({"extensionRPCs": [], "libraries": [
                {"uri": "dart:core", "id": "libraries/1"},
                {"uri": "package:flutter/src/scheduler/binding.dart", "id": "libraries/2"},
            ]}),
            "getObject" => match params["objectId"].as_str().unwrap() {
                "libraries/2" => {
                    json!({"classes": [{"name": "SchedulerBinding", "id": "classes/3"}]})
                }
                "classes/3" => {
                    json!({"fields": [{"name": "_instance", "id": "classes/3/fields/_instance"}]})
                }
                "classes/3/fields/_instance" => json!({"staticValue": {"id": "objects/4"}}),
                other => panic!("unexpected object: {other}"),
            },
            "streamListen" | "streamCancel" => json!({"type": "Success"}),
            "getVMTimelineMicros" => json!({"timestamp": clock}),
            "invoke" => {
                assert_eq!(params["targetId"], "objects/4");
                assert_eq!(params["selector"], "scheduleFrame");
                let drawing = engine.draws();
                number += u64::from(drawing);
                frame = Some((number, if drawing { clock } else { clock - 500_000 }));
                json!({"kind": "Null"})
            }
            "ext.flutter.debugDumpSemanticsTreeInTraversalOrder" => {
                assert_eq!(params["isolateId"], "isolates/1");
                json!({"data": *semantics.lock().unwrap()})
            }
            "_flutter.screenshot" => json!({"screenshot": PNG}),
            other => panic!("unexpected RPC: {other}"),
        };
        log.lock().unwrap().push(if method == "invoke" {
            format!("scheduleFrame:{}", ax::fake::activations())
        } else {
            method
        });
        let mut replies = vec![json!({"jsonrpc": "2.0", "id": request["id"], "result": result})];
        if let Some((number, start)) = frame {
            replies.push(
                json!({"jsonrpc": "2.0", "method": "streamNotify", "params": {
                    "streamId": "Extension",
                    "event": {
                        "isolate": {"id": engine.frame_isolate()},
                        "extensionKind": "Flutter.Frame",
                        "extensionData": {"number": number, "startTime": start},
                    },
                }}),
            );
            if engine == Engine::PersonPressesDuringFrame {
                crate::guard::test_input::push(
                    crate::intervention::UserInput::Press,
                    (1.0, 1.0),
                    Some(0x7fff_fff0),
                    None,
                );
            }
        }
        for reply in replies {
            if socket
                .send(Message::Text(reply.to_string().into()))
                .await
                .is_err()
            {
                return;
            }
        }
    }
}

async fn flutter(url: Option<&str>, covered: bool) -> Harness {
    let harness = Harness::new(Some(1), None, false).await;
    {
        let mut slot = harness.adapter.live.lock().await;
        let live = slot.as_mut().unwrap();
        live.toolkit = Toolkit::Flutter;
        live.target.capture_endpoint = url.map(str::to_owned);
    }
    super::occlusion::cover_for_test(harness.adapter.key, covered);
    harness
}

fn occlusion_note(notes: &[Value]) -> &Value {
    notes
        .iter()
        .find(|note| note.get("window_occluded").is_some())
        .unwrap_or_else(|| panic!("no occlusion note in {notes:?}"))
}

async fn semantics_follow_frames(engine: Engine) {
    ax::run(Duration::from_secs(2), "fake engine", move |_| {
        ax::fake::with(|state| {
            state.semantics = Some(match engine {
                Engine::WakesOnActivation => ax::fake::Semantics::WakesOnActivation,
                Engine::NeverWakes => ax::fake::Semantics::NeverWakes,
                _ => ax::fake::Semantics::Drawing,
            });
        })
        .unwrap()
    })
    .await
    .unwrap();
}

fn press_request(f: &Harness) -> ActRequest {
    ActRequest {
        session: f.context.clone(),
        state: Value::Null,
        generation: 1,
        target: ActTarget::Element { element: 4 },
        op: ActionOp::Press,
        value: None,
        focus_policy: qracer_core::adapter::FocusPolicy::Strict,
        input: InputMode::Semantic,
        fallback: true,
        to: None,
        scroll: None,
        observe_effect: false,
    }
}

/// Harm if it fails: a person must bring the window of an app under test
/// to the front before it can be checked.
#[tokio::test]
async fn a_covered_flutter_window_that_stopped_drawing_is_woken_and_read_as_fresh() {
    let vm = FlutterVm::start(Engine::WakesOnActivation).await;
    let f = flutter(Some(&vm.url), true).await;
    f.snapshot().await.unwrap();
    let notes = f.notes();
    let note = occlusion_note(&notes);
    assert_eq!(
        (&note["window_occluded"], &note["stale"]),
        (&json!("covered"), &json!(false)),
        "{note}"
    );
    assert_eq!(note["drawn_frame"]["number"], 41, "{note}");
    assert_eq!(note["drawn_frame"]["woken"], true, "{note}");
    assert!(
        note["drawn_frame"]["started_us"].as_i64() >= note["drawn_frame"]["requested_us"].as_i64(),
        "{note}"
    );
    assert!(notes.iter().all(|note| note["stale"] != true), "{notes:?}");
}

/// Harm if it fails: every look at a covered window sends the app another
/// activation although it draws already.
#[tokio::test]
async fn a_covered_flutter_window_that_draws_is_not_activated_for_a_look() {
    let vm = FlutterVm::start(Engine::Drawing).await;
    let f = flutter(Some(&vm.url), true).await;
    f.snapshot().await.unwrap();
    f.snapshot().await.unwrap();
    let notes = f.notes();
    assert_eq!(occlusion_note(&notes)["stale"], false, "{notes:?}");
    assert_eq!(occlusion_note(&notes)["drawn_frame"]["woken"], false);
    assert_eq!(ax::fake::activations(), 0);
}

/// Harm if it fails: a frame drawn before the request arrives late and an
/// old picture passes as a new one.
#[tokio::test]
async fn a_late_event_of_an_older_frame_does_not_prove_a_covered_window_fresh() {
    let vm = FlutterVm::start(Engine::NeverWakes).await;
    let f = flutter(Some(&vm.url), true).await;
    f.snapshot().await.unwrap();
    let notes = f.notes();
    let note = occlusion_note(&notes);
    assert_eq!(
        (&note["window_occluded"], &note["stale"]),
        (&json!("flutter_frames_may_pause"), &json!(true)),
        "{note}"
    );
    assert_eq!(note["drawn_frame"], Value::Null, "{note}");
    assert_eq!(note["unproven"], "no_new_frame", "{note}");
    assert_eq!(ax::fake::activations(), 1);
}

/// Harm if it fails: a frame of another part of the app passes the target
/// window's old picture as new.
#[tokio::test]
async fn frames_of_another_isolate_do_not_prove_the_target_window_fresh() {
    for (engine, unproven) in [
        (Engine::OtherIsolateDraws, "no_new_frame"),
        (Engine::TwoViewIsolates, "frame_source_ambiguous"),
    ] {
        let vm = FlutterVm::start(engine).await;
        let f = flutter(Some(&vm.url), true).await;
        f.snapshot().await.unwrap();
        let notes = f.notes();
        let note = occlusion_note(&notes);
        assert_eq!(note["stale"], true, "{note}");
        assert_eq!(note["unproven"], unproven, "{note}");
    }
}

/// Harm if it fails: a visible window pays for frame checks or gets
/// activated by an observation.
#[tokio::test]
async fn a_visible_flutter_window_is_neither_probed_nor_activated() {
    let vm = FlutterVm::start(Engine::Drawing).await;
    let f = flutter(Some(&vm.url), false).await;
    f.snapshot().await.unwrap();
    let notes = f.notes();
    assert!(notes.iter().all(|n| n.get("window_occluded").is_none()));
    let seen = vm.seen();
    assert!(
        seen.iter()
            .all(|m| !m.starts_with("scheduleFrame") && !m.starts_with("stream")),
        "{seen:?}"
    );
    assert_eq!(ax::fake::activations(), 0);
}

/// Harm if it fails: a release build without a Dart VM service can only be
/// checked with its window in front.
#[tokio::test]
async fn without_a_vm_service_a_rebuilt_tree_proves_a_covered_window_fresh() {
    let f = flutter(None, true).await;
    semantics_follow_frames(Engine::WakesOnActivation).await;
    let snapshot = f.snapshot().await.unwrap();
    let notes = f.notes();
    let note = occlusion_note(&notes);
    assert_eq!(note["stale"], false, "{note}");
    assert_eq!(
        note["drawn_frame"]["basis"], "accessibility_tree_rebuilt",
        "{note}"
    );
    assert!(!snapshot.root.children[0].children.is_empty());
}

/// Harm if it fails: the tree that a stopped app kept passes as fresh.
#[tokio::test]
async fn without_a_vm_service_an_app_that_stays_asleep_is_reported_stale() {
    let f = flutter(None, true).await;
    semantics_follow_frames(Engine::NeverWakes).await;
    f.snapshot().await.unwrap();
    let notes = f.notes();
    let note = occlusion_note(&notes);
    assert_eq!(note["stale"], true, "{note}");
    assert_eq!(note["unproven"], "accessibility_tree_not_rebuilt", "{note}");
}

/// Harm if it fails: an action's effect in a covered window is reported
/// from the picture before the action.
#[tokio::test]
async fn an_action_in_a_covered_window_reports_the_frame_drawn_after_it() {
    for (engine, stale) in [
        (Engine::WakesOnActivation, Value::Null),
        (Engine::NeverWakes, json!(true)),
    ] {
        let vm = FlutterVm::start(engine).await;
        let f = flutter(Some(&vm.url), true).await;
        let _owners =
            crate::guard::test_input::Owners::new(|_| crate::intervention::Owner::Unknown);
        let outcome = f.adapter.act(press_request(&f)).await.unwrap();
        assert_eq!(outcome.detail["stale"], stale, "{}", outcome.detail);
        assert_eq!(
            outcome.detail["drawn_frame"].is_null(),
            stale == json!(true),
            "{}",
            outcome.detail
        );
        assert!(
            ax::fake::activations() > 0,
            "the app was not woken for the action"
        );
    }
}

/// Harm if it fails: a screenshot of a covered window shows the picture
/// from before the app was woken.
#[tokio::test]
async fn a_shot_of_a_covered_window_is_taken_after_a_new_frame() {
    let vm = FlutterVm::start(Engine::WakesOnActivation).await;
    let f = flutter(Some(&vm.url), true).await;
    ax::run(Duration::from_secs(2), "one window", |_| {
        ax::fake::with(|state| state.windows = vec![1]).unwrap()
    })
    .await
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    f.adapter
        .screenshot(ShotRequest {
            session: f.context.clone(),
            state: Value::Null,
            element: None,
            allow_system_capture: false,
            dest: dir.path().join("shot.png"),
        })
        .await
        .unwrap();
    let seen = vm.seen();
    let woken_frame = seen
        .iter()
        .position(|m| m == "scheduleFrame:1")
        .expect("no frame was asked for after the wake");
    let shot = seen
        .iter()
        .position(|m| m == "_flutter.screenshot")
        .unwrap();
    assert!(woken_frame < shot, "{seen:?}");
    assert_eq!(occlusion_note(&f.notes())["stale"], false);
}

/// Harm if it fails: after a person touched the app and covered it again,
/// the session stays paused until they uncover the window.
#[tokio::test]
async fn a_proven_snapshot_of_a_covered_flutter_window_counts_for_resume() {
    let vm = FlutterVm::start(Engine::Drawing).await;
    let f = flutter(Some(&vm.url), true).await;
    let key = f.adapter.key;
    let _owners = crate::guard::test_input::Owners::new(super::entry_tests::person_owner);
    crate::intervention::register(key, std::process::id() as i32, crate::guard::user_cursor());
    f.press();
    f.snapshot().await.unwrap();
    let notes = f.notes();
    let paused = notes
        .iter()
        .find_map(|n| n.get("user_intervention"))
        .unwrap();
    assert_eq!(paused["counts_for_resume"], true, "{paused}");
    crate::intervention::forget(key);
}

/// Harm if it fails: what a person changed while the proof was collected is
/// never looked at, and the session goes on from the picture before it.
#[tokio::test]
async fn an_observation_during_which_a_person_acted_does_not_allow_resuming() {
    let vm = FlutterVm::start(Engine::PersonPressesDuringFrame).await;
    let f = flutter(Some(&vm.url), true).await;
    let key = f.adapter.key;
    let _owners = crate::guard::test_input::Owners::new(super::entry_tests::person_owner);
    crate::intervention::register(key, std::process::id() as i32, crate::guard::user_cursor());
    f.snapshot().await.unwrap();
    let resumed = f
        .adapter
        .resume(qracer_core::adapter::ResumeRequest {
            session: f.context.clone(),
            state: Value::Null,
        })
        .await;
    crate::intervention::forget(key);
    assert_eq!(
        resumed.unwrap_err().details["reason"],
        "resume_needs_snapshot"
    );
}

/// Harm if it fails: a tree that came back by itself, or that the app never
/// dropped, passes as drawn since the window was covered.
#[tokio::test]
async fn only_a_tree_switched_off_and_filled_again_by_the_tool_counts() {
    let rebuilt = json!({
        "attributes": [{"name": "AXEnhancedUserInterface", "set_error": -25208, "now": true}],
        "toggled": true, "switched_off": true, "emptied": true, "content_opened": true,
    });
    let changed = |key: &str, value: Value| {
        let mut ladder = rebuilt.clone();
        ladder[key] = value;
        ladder
    };
    for (ladder, stale) in [
        (rebuilt.clone(), false),
        (changed("toggled", json!(false)), true),
        (changed("switched_off", json!(false)), true),
        (changed("switched_off", Value::Null), true),
        (changed("emptied", json!(false)), true),
        (changed("content_opened", json!(false)), true),
        (
            changed("attributes", json!([{"set_error": -25205, "now": false}])),
            true,
        ),
    ] {
        let f = flutter(None, true).await;
        let slot = f.adapter.live.lock().await;
        let live = slot.as_ref().unwrap();
        let mut occlusion = f.adapter.read_occlusion(live).await.unwrap();
        f.adapter.prove_drawing(live, &mut occlusion).await;
        occlusion.accept_rebuilt_tree(&ladder);
        assert_eq!(occlusion.stale(), stale, "{ladder}");
    }
}

/// Harm if it fails: preparing a covered app warns of an earlier state
/// although the tool had its tree filled only now, or takes the tree of an
/// app that ignores the switch as new.
#[tokio::test]
async fn preparing_a_covered_window_has_its_tree_rebuilt() {
    for (ignores_switch, stale) in [(false, false), (true, true)] {
        let f = flutter(None, true).await;
        semantics_follow_frames(Engine::WakesOnActivation).await;
        ax::run(Duration::from_secs(2), "tree before", move |_| {
            ax::fake::with(|state| {
                state.shell = false;
                state.ignores_accessibility_off = ignores_switch;
            })
            .unwrap()
        })
        .await
        .unwrap();
        let mut slot = f.adapter.live.lock().await;
        let live = slot.as_mut().unwrap();
        let mut occlusion = f
            .adapter
            .check_occlusion_for_prepare(live)
            .await
            .unwrap()
            .unwrap();
        let names = live.toolkit.ladder();
        let ladder = f
            .adapter
            .ladder(
                live,
                names,
                occlusion.needs_rebuilt_tree(),
                Duration::from_secs(1),
            )
            .await
            .unwrap();
        occlusion.accept_rebuilt_tree(&ladder);
        assert_eq!(occlusion.stale(), stale, "{ladder}");
    }
}

/// Harm if it fails: macOS offers AutoFill for the field that was focused to
/// type into it, in a child window that lifts the app under test above the
/// person's windows; or every key interrupts the app's activation.
#[tokio::test]
async fn focusing_a_field_of_a_background_flutter_window_is_followed_by_a_renewed_activation() {
    let f = flutter(None, true).await;
    let key = f.adapter.key;
    let tracker = crate::activation::ActivationTracker::new_fake();
    let held = tracker.clone();
    let writes = ax::run(Duration::from_secs(4), "typing", move |world| {
        let el = world.element(key, 1, 3).unwrap();
        ax::fake::with(|state| state.writes.clear()).unwrap();
        for _ in 0..2 {
            post_keys(
                &el,
                "typing",
                ActionOp::TypeText,
                "ab",
                None,
                std::process::id() as i32,
                Toolkit::Flutter,
                false,
                InputMode::Human,
                TextConfirm::CallerVerifies,
                None,
                Some(tracker.clone()),
            )
            .unwrap();
        }
        ax::fake::with(|state| state.writes.clone()).unwrap()
    })
    .await
    .unwrap();
    let activation = "input:activation";
    assert_eq!(
        writes,
        [
            "set:2:AXFocused",
            activation,
            activation,
            activation,
            "input:text",
            "input:text"
        ]
    );
    assert!(held.steady().is_some(), "typing lost the activation");
}

async fn text_field(value: &'static str) {
    ax::run(Duration::from_secs(2), "text field", move |_| {
        ax::fake::with(|state| state.text_field = Some(value.to_owned())).unwrap()
    })
    .await
    .unwrap();
}

/// Another session on the same app ended and this one switched the app's
/// accessibility on again.
async fn reconnect(f: &Harness) {
    let mut slot = f.adapter.live.lock().await;
    let live = slot.as_mut().unwrap();
    let names = live.toolkit.ladder();
    f.adapter
        .ladder(live, names, true, Duration::from_secs(1))
        .await
        .unwrap();
}

fn typed_text(state: &str) -> qracer_core::condition::Expectation {
    let state = format!("state={state}");
    qracer_core::condition::Expectation::from_pairs(&["role=textbox", "value=QA 입력", &state])
        .unwrap()
}

/// Harm if it fails: after reconnecting, `wait state=absent` succeeds for a
/// text that the app still shows, in a covered window or a visible one.
#[tokio::test]
async fn a_text_that_the_app_still_shows_does_not_count_as_absent_after_reconnecting() {
    for covered in [true, false] {
        let vm = FlutterVm::start(Engine::Drawing).await;
        vm.show("content", "QA 입력");
        let f = flutter(Some(&vm.url), covered).await;
        text_field("QA 입력").await;
        semantics_follow_frames(Engine::Drawing).await;
        reconnect(&f).await;
        let root = f.snapshot().await.unwrap().root;
        assert!(typed_text("absent").needs_unknown_value(&root), "{root:#?}");
        let notes = f.notes();
        assert!(notes.iter().all(|note| note["stale"] != true), "{notes:?}");
        assert!(
            notes.iter().any(|note| note["text_values_unverified"] == 1),
            "{notes:?}"
        );

        text_field("QA 입력").await;
        let root = f.snapshot().await.unwrap().root;
        assert!(typed_text("exists").evaluate(&root).met, "{root:#?}");
        assert!(!typed_text("exists").needs_unknown_value(&root));
    }
}

/// Harm if it fails: the accessibility tree lost the whole field, and `wait
/// state=absent` succeeds for a text that the app still shows.
#[tokio::test]
async fn a_text_field_missing_from_the_tree_does_not_count_as_absent() {
    let vm = FlutterVm::start(Engine::Drawing).await;
    vm.show("content", "QA 입력");
    let f = flutter(Some(&vm.url), true).await;
    text_field("").await;
    ax::run(Duration::from_secs(2), "lost field", |_| {
        ax::fake::with(|state| state.lacks_text_field = true).unwrap()
    })
    .await
    .unwrap();
    let root = f.snapshot().await.unwrap().root;
    assert!(typed_text("absent").evaluate(&root).met, "{root:#?}");
    assert!(typed_text("absent").needs_unknown_value(&root), "{root:#?}");
    let notes = f.notes();
    assert!(
        notes.iter().any(|note| note["text_values_unverified"] == 1),
        "{notes:?}"
    );
}

/// Harm if it fails: without a VM service, an empty value of a field that the
/// app still fills passes as the app's value.
#[tokio::test]
async fn without_a_vm_service_the_value_of_an_unfocused_field_is_unknown() {
    let f = flutter(None, true).await;
    text_field("QA 입력").await;
    semantics_follow_frames(Engine::Drawing).await;
    reconnect(&f).await;
    let root = f.snapshot().await.unwrap().root;
    assert!(typed_text("absent").needs_unknown_value(&root), "{root:#?}");
    let notes = f.notes();
    assert!(
        notes.iter().any(|note| note["text_values_unverified"] == 1),
        "{notes:?}"
    );
}

/// Harm if it fails: the engine rejected the semantics of a new screen, and
/// the tree of the screen before it passes as what the app shows.
#[tokio::test]
async fn a_tree_that_stayed_at_an_earlier_screen_is_reported_stale() {
    let vm = FlutterVm::start(Engine::Drawing).await;
    vm.show("설정", "");
    let f = flutter(Some(&vm.url), true).await;
    text_field("").await;
    let key = f.adapter.key;
    let _owners = crate::guard::test_input::Owners::new(super::entry_tests::person_owner);
    crate::intervention::register(key, std::process::id() as i32, crate::guard::user_cursor());
    f.press();
    f.snapshot().await.unwrap();
    crate::intervention::forget(key);
    let notes = f.notes();
    let differs = notes
        .iter()
        .find(|note| note["unproven"] == "accessibility_tree_differs")
        .unwrap_or_else(|| panic!("{notes:?}"));
    assert_eq!(differs["stale"], true);
    assert_eq!(differs["difference"]["missing_examples"], json!(["설정"]));
    assert_eq!(
        differs["difference"]["unexpected_examples"],
        json!(["content"])
    );
    let paused = notes
        .iter()
        .find_map(|note| note.get("user_intervention"))
        .unwrap();
    assert_eq!(paused["counts_for_resume"], false, "{paused}");
}

/// Harm if it fails: a new frame stands in for the tree of a covered window
/// although the app did not tell what that tree should show.
#[tokio::test]
async fn a_new_frame_alone_does_not_prove_the_tree_of_a_covered_window() {
    for (covered, stale) in [(true, true), (false, false)] {
        let vm = FlutterVm::start(Engine::Drawing).await;
        *vm.semantics.lock().unwrap() = "Semantics not generated for _View#1.".into();
        let f = flutter(Some(&vm.url), covered).await;
        f.snapshot().await.unwrap();
        let notes = f.notes();
        let unproven = notes
            .iter()
            .any(|note| note["unproven"] == "app_semantics_unavailable" && note["stale"] == true);
        assert_eq!(unproven, stale, "{notes:?}");
    }
}
