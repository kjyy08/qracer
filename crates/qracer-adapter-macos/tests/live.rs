//! The macOS adapter against its AppKit fixture app. Runs only with
//! QRACER_MACOS_TESTS=1 (see tests/support/macos.rs); otherwise each test
//! prints a SKIPPED line.
//!
//! Every test launches and quits its own copy of the fixture, checks that
//! the frontmost app did not change, and never uses global input or
//! foreground switching.

#![cfg(target_os = "macos")]

#[path = "../../../tests/support/macos.rs"]
mod support;

use std::path::PathBuf;
use std::time::Duration;

use qracer_adapter_macos::MacosAdapter;
use qracer_core::adapter::{
    ActOutcome, ActRequest, ActTarget, ActionOp, Adapter, Bounds, CleanupOutcome, CleanupRequest,
    FocusPolicy, InputClass, InputMode, Node, PrepareOutcome, PrepareRequest, ScrollBy,
    SessionContext, Shot, ShotPointTarget, ShotRequest, Snapshot, SnapshotRequest, WindowPoint,
    WindowRequest,
};
use qracer_core::session::SessionId;
use qracer_core::{Error, ErrorCode};
use serde_json::{Value, json};

const EXAMPLE: &str = "qracer-macos-fixture";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn flutter_left_and_right_modifiers_reach_hardware_keyboard() {
    let Ok(pid) = std::env::var("QRACER_FLUTTER_TEST_PID") else {
        eprintln!("SKIPPED: QRACER_FLUTTER_TEST_PID is required");
        return;
    };
    let _serial = support::SERIAL.lock().await;
    let mut session = Session::new(visible());
    session
        .prepare(json!({"pid":pid.parse::<i32>().unwrap()}))
        .await
        .unwrap();
    for (chord, expected, sides) in [
        (
            "ShiftLeft+Down",
            "shift=true ctrl=false cmd=false",
            "S10/C00/M00/O00",
        ),
        (
            "ShiftRight+Down",
            "shift=true ctrl=false cmd=false",
            "S01/C00/M00/O00",
        ),
        (
            "CtrlLeft+a",
            "shift=false ctrl=true cmd=false",
            "S00/C10/M00/O00",
        ),
        (
            "CtrlRight+a",
            "shift=false ctrl=true cmd=false",
            "S00/C01/M00/O00",
        ),
        (
            "CmdLeft+a",
            "shift=false ctrl=false cmd=true",
            "S00/C00/M10/O00",
        ),
        (
            "CmdRight+a",
            "shift=false ctrl=false cmd=true",
            "S00/C00/M01/O00",
        ),
        (
            "Down",
            "shift=false ctrl=false cmd=false",
            "S00/C00/M00/O00",
        ),
    ] {
        let root = session.snapshot().await;
        let window = must(&root, "window", "input_probe").element;
        let outcome = session
            .act(window, ActionOp::Key, Some(chord))
            .await
            .unwrap();
        assert_undisturbed(&outcome, chord);
        let root = session.snapshot().await;
        let mut received = false;
        let mut received_sides = false;
        let expected_sides = format!("logical={sides} physical={sides}");
        root.walk(&mut |node| {
            received |= node
                .name
                .as_deref()
                .is_some_and(|name| name.contains(expected));
            received_sides |= node
                .name
                .as_deref()
                .is_some_and(|name| name.contains(&expected_sides));
        });
        assert!(received, "{chord}: {root:#?}");
        assert!(received_sides, "{chord}: {expected_sides}: {root:#?}");
    }
    session.cleanup().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn flutter_pointer_modifiers_preserve_sides_and_record_long_drag_release() {
    let (Ok(pid), Ok(log)) = (
        std::env::var("QRACER_FLUTTER_TEST_PID"),
        std::env::var("QRACER_FLUTTER_INPUT_LOG"),
    ) else {
        eprintln!("SKIPPED: isolated Flutter PID and input log are required");
        return;
    };
    let _serial = support::SERIAL.lock().await;
    let mut session = Session::new(visible());
    session
        .prepare(json!({"pid":pid.parse::<i32>().unwrap()}))
        .await
        .unwrap();
    for (modifier, sides) in [
        ("ShiftLeft", "S10/C00/M00/O00"),
        ("ShiftRight", "S01/C00/M00/O00"),
        ("CtrlLeft", "S00/C10/M00/O00"),
        ("CtrlRight", "S00/C01/M00/O00"),
        ("CmdLeft", "S00/C00/M10/O00"),
        ("CmdRight", "S00/C00/M01/O00"),
    ] {
        let root = session.snapshot().await;
        let mut pad = None;
        root.walk(&mut |node| {
            if node.value.as_deref() == Some("더블클릭 시험") {
                pad = Some(node.element);
            }
        });
        let offset = std::fs::metadata(&log).unwrap().len() as usize;
        let value = json!({"modifiers":[modifier]}).to_string();
        let outcome = session
            .act_human(pad.unwrap(), ActionOp::Click, Some(&value))
            .await
            .unwrap();
        assert_undisturbed(&outcome, modifier);
        let received = std::fs::read_to_string(&log).unwrap();
        let expected = format!("logical={sides} physical={sides}");
        assert!(
            received[offset..]
                .lines()
                .any(|line| line.contains("FRAMEWORK POINTER")
                    && line.contains("PointerDownEvent")
                    && line.contains(&expected)),
            "{modifier}: {}",
            &received[offset..]
        );
        assert!(
            outcome.detail["events"]
                .as_array()
                .unwrap()
                .iter()
                .any(|event| event["type"] == "flagsChanged" && event["flags"] == 0)
        );
    }
    let root = session.snapshot().await;
    let mut pad = None;
    root.walk(&mut |node| {
        if node.value.as_deref() == Some("더블클릭 시험") {
            pad = Some((node.element, node.bounds.unwrap()));
        }
    });
    let (element, bounds) = pad.unwrap();
    let value =
        json!({"modifiers":["ShiftRight","CtrlRight","CmdRight"],"duration_ms":5000}).to_string();
    let offset = std::fs::metadata(&log).unwrap().len() as usize;
    let mut request = session.request(ActTarget::Element { element }, ActionOp::Drag, Some(&value));
    request.input = InputMode::Human;
    request.to = Some(WindowPoint {
        x: bounds.x + bounds.w * 0.75,
        y: bounds.y + bounds.h * 0.5,
    });
    let outcome = session.adapter.act(request).await.unwrap();
    assert_undisturbed(&outcome, "long modified drag");
    let events = outcome.detail["events"].as_array().unwrap();
    assert_eq!(events.len(), 256);
    assert!(
        events
            .iter()
            .any(|e| e["type"] == "eventsTruncated" && e["dropped"].as_u64().unwrap() > 0)
    );
    assert!(events.iter().any(|e| e["type"] == "leftMouseUp"));
    assert!(
        events
            .iter()
            .any(|e| e["type"] == "flagsChanged" && e["flags"] == 0)
    );
    let received = std::fs::read_to_string(&log).unwrap();
    let pointer_moves: Vec<_> = received[offset..]
        .lines()
        .filter(|line| line.contains("FRAMEWORK POINTER") && line.contains("PointerMoveEvent"))
        .collect();
    assert!(!pointer_moves.is_empty());
    assert!(
        pointer_moves
            .iter()
            .all(|line| line.contains("logical=S01/C01/M01/O00 physical=S01/C01/M01/O00")),
        "{}",
        &received[offset..]
    );
    assert!(
        received[offset..]
            .lines()
            .any(|line| line.contains("FRAMEWORK POINTER")
                && line.contains("PointerUpEvent")
                && line.contains("logical=S01/C01/M01/O00 physical=S01/C01/M01/O00")),
        "{}",
        &received[offset..]
    );
    assert!(
        received[offset..]
            .lines()
            .any(|line| line.contains("FRAMEWORK POINTER")
                && line.contains("PointerMoveEvent")
                && line.contains("logical=S01/C01/M01/O00 physical=S01/C01/M01/O00")),
        "{}",
        &received[offset..]
    );
    let root = session.snapshot().await;
    let window = must(&root, "window", "input_probe").element;
    session
        .act(window, ActionOp::Key, Some("Down"))
        .await
        .unwrap();
    let root = session.snapshot().await;
    let mut released = false;
    root.walk(&mut |node| {
        released |= node
            .name
            .as_deref()
            .is_some_and(|s| s.contains("logical=S00/C00/M00/O00 physical=S00/C00/M00/O00"));
    });
    assert!(released, "{root:#?}");
    session.cleanup().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn flutter_modified_drop_repeats_last_move_up_accept_and_release_checks() {
    let (Ok(pid), Ok(log)) = (
        std::env::var("QRACER_FLUTTER_TEST_PID"),
        std::env::var("QRACER_FLUTTER_INPUT_LOG"),
    ) else {
        eprintln!("SKIPPED: isolated Flutter PID and input log are required");
        return;
    };
    let _serial = support::SERIAL.lock().await;
    let mut session = Session::new(visible());
    session
        .prepare(json!({"pid":pid.parse::<i32>().unwrap()}))
        .await
        .unwrap();
    for repetition in 0..2 {
        for (modifiers, sides) in [
            (["ShiftRight", "CtrlRight", "CmdRight"], "S01/C01/M01/O00"),
            (["ShiftLeft", "CtrlLeft", "CmdLeft"], "S10/C10/M10/O00"),
        ] {
            for duration in [150, 1200, 5000] {
                let root = session.snapshot().await;
                let mut source = None;
                let mut destination = None;
                root.walk(&mut |node| {
                    let Some(bounds) = node.bounds else {
                        return;
                    };
                    if !(100.0..=160.0).contains(&bounds.w) || !(40.0..=80.0).contains(&bounds.h) {
                        return;
                    }
                    let label = format!(
                        "{}\n{}",
                        node.name.as_deref().unwrap_or(""),
                        node.value.as_deref().unwrap_or("")
                    );
                    if label.lines().any(|line| line == "Drag source") {
                        source = Some(node.element);
                    }
                    if label.lines().any(|line| line == "Drop target") {
                        destination = Some(bounds);
                    }
                });
                let offset = std::fs::metadata(&log).unwrap().len() as usize;
                let value = json!({"modifiers":modifiers,"duration_ms":duration}).to_string();
                let mut request = session.request(
                    ActTarget::Element {
                        element: source.expect("drag source"),
                    },
                    ActionOp::Drag,
                    Some(&value),
                );
                request.input = InputMode::Human;
                let target = destination.expect("drop target");
                request.to = Some(WindowPoint {
                    x: target.x + target.w / 2.0,
                    y: target.y + target.h / 2.0,
                });
                let outcome = session.adapter.act(request).await.unwrap();
                assert_undisturbed(&outcome, "modified drop");
                assert_eq!(outcome.detail["modifier_release_wait_ms"], 80);
                let all = std::fs::read_to_string(&log).unwrap();
                let received = &all[offset..];
                let expected = format!("logical={sides} physical={sides}");
                let moves: Vec<_> = received
                    .lines()
                    .filter(|line| {
                        line.contains("FRAMEWORK POINTER") && line.contains("PointerMoveEvent")
                    })
                    .collect();
                assert!(!moves.is_empty(), "{repetition}/{duration}: {received}");
                assert!(
                    moves.iter().all(|line| line.contains(&expected)),
                    "{repetition}/{duration}: {received}"
                );
                assert!(
                    received
                        .lines()
                        .any(|line| line.contains("FRAMEWORK POINTER")
                            && line.contains("PointerUpEvent")
                            && line.contains(&expected)),
                    "{repetition}/{duration}: {received}"
                );
                assert!(
                    received
                        .lines()
                        .any(|line| line.starts_with("flutter: DROP count=")
                            && line.contains(&expected)),
                    "{repetition}/{duration}: {received}"
                );
                assert!(
                    received
                        .lines()
                        .any(|line| line.starts_with("flutter: DRAG_END accepted=true")
                            && line.contains(&expected)),
                    "{repetition}/{duration}: {received}"
                );
                let root = session.snapshot().await;
                let window = must(&root, "window", "input_probe").element;
                session
                    .act(window, ActionOp::Key, Some("Down"))
                    .await
                    .unwrap();
                let root = session.snapshot().await;
                let mut released = false;
                root.walk(&mut |node| {
                    released |= node.name.as_deref().is_some_and(|s| {
                        s.contains("logical=S00/C00/M00/O00 physical=S00/C00/M00/O00")
                    });
                });
                assert!(released, "{root:#?}");
            }
        }
    }
    session.cleanup().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn double_click_executes_a_standard_button_twice() {
    if !support::enabled("double_click_executes_a_standard_button_twice") {
        return;
    }
    let _serial = support::SERIAL.lock().await;
    let app = support::fixture_app(EXAMPLE);
    let _guard = support::KillFixtureOnDrop(app.clone());
    let mut session = Session::new(visible());
    session.prepare(launch_target(&app)).await.unwrap();
    let mut observed = Vec::new();
    for _ in 0..2 {
        let root = session.snapshot().await;
        let add = must(&root, "button", "Add item").element;
        let outcome = session.act(add, ActionOp::DoubleClick, None).await.unwrap();
        assert_undisturbed(&outcome, "standard button double click");
        observed.push(session.snapshot().await);
    }
    session.cleanup().await;
    for (root, expected) in observed.iter().zip([2, 4]) {
        assert!(
            has_value(root, "text", &format!("Items: {expected}")),
            "{root:#?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn flutter_file_row_preserves_received_double_click_interval() {
    let (Ok(pid), Ok(name), Ok(log)) = (
        std::env::var("QRACER_FLUTTER_TEST_PID"),
        std::env::var("QRACER_FLUTTER_ROW_NAME"),
        std::env::var("QRACER_FLUTTER_POINTER_LOG"),
    ) else {
        eprintln!("SKIPPED: isolated Flutter PID, row name and pointer log are required");
        return;
    };
    let _serial = support::SERIAL.lock().await;
    let mut session = Session::new(visible());
    session
        .prepare(json!({"pid": pid.parse::<i32>().unwrap()}))
        .await
        .unwrap();
    let close_name = format!("{name} 탭 닫기");
    let root = session.snapshot().await;
    let mut close = None;
    root.walk(&mut |n| {
        if n.name.as_deref() == Some(&close_name) {
            close = Some(n.element);
        }
    });
    if let Some(close) = close {
        session.act(close, ActionOp::Press, None).await.unwrap();
    }
    let root = session.snapshot().await;
    let mut row = None;
    root.walk(&mut |n| {
        if n.value.as_deref() == Some(&name) {
            row = Some(n.element);
        }
    });
    let offset = std::fs::metadata(&log).unwrap().len() as usize;
    let outcome = session
        .act(row.expect("file row"), ActionOp::DoubleClick, None)
        .await;
    let root = session.snapshot().await;
    let received = std::fs::read_to_string(&log).unwrap();
    session.cleanup().await;
    let downs: Vec<u64> = received[offset..]
        .lines()
        .filter(|line| line.contains("QA_POINTER ") && line.contains("type=PointerDownEvent"))
        .map(|line| {
            line.split("wall=")
                .nth(1)
                .unwrap()
                .split_whitespace()
                .next()
                .unwrap()
                .parse()
                .unwrap()
        })
        .collect();
    assert_eq!(downs.len(), 2, "{received}");
    assert!(
        downs[1] - downs[0] >= 40_000,
        "received down interval: {} us",
        downs[1] - downs[0]
    );
    let mut opened = false;
    root.walk(&mut |n| opened |= n.name.as_deref() == Some(&close_name));
    assert!(opened, "file preview did not open");
    assert_undisturbed(&outcome.unwrap(), "file row double click");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn flutter_double_click_reaches_the_double_tap_callback() {
    let Ok(pid) = std::env::var("QRACER_FLUTTER_TEST_PID") else {
        eprintln!("SKIPPED: QRACER_FLUTTER_TEST_PID is required");
        return;
    };
    let _serial = support::SERIAL.lock().await;
    let mut session = Session::new(visible());
    session
        .prepare(json!({"pid": pid.parse::<i32>().unwrap()}))
        .await
        .unwrap();
    for count in 1..=3 {
        let root = session.snapshot().await;
        let mut pad = None;
        root.walk(&mut |node| {
            if node.value.as_deref() == Some("더블클릭 시험") {
                pad = Some(node.element);
            }
        });
        let result = session
            .act(
                pad.expect("double tap surface"),
                ActionOp::DoubleClick,
                None,
            )
            .await
            .unwrap();
        let root = session.snapshot().await;
        assert!(
            has_displayed_line(&root, &format!("더블탭 횟수: {count}")),
            "{root:#?}"
        );
        assert!(has_displayed_line(&root, "누름 횟수: 0"), "{root:#?}");
        let mut gap = None;
        root.walk(&mut |node| {
            for text in [node.name.as_deref(), node.value.as_deref()]
                .into_iter()
                .flatten()
            {
                gap = text
                    .lines()
                    .find_map(|line| {
                        line.strip_prefix("누름 간격: ")
                            .and_then(|value| value.parse::<u64>().ok())
                    })
                    .or(gap);
            }
        });
        assert!(gap.expect("received down interval") >= 40_000);
        assert_undisturbed(&result, "Flutter double click");
        tokio::time::sleep(Duration::from_millis(400)).await;
    }
    session.cleanup().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn flutter_field_confirms_real_unicode_input() {
    let Ok(pid) = std::env::var("QRACER_FLUTTER_TEST_PID") else {
        eprintln!("SKIPPED: QRACER_FLUTTER_TEST_PID is required");
        return;
    };
    let pid: i32 = pid.parse().unwrap();
    let _serial = support::SERIAL.lock().await;
    let mut session = Session::new(visible());
    session.prepare(json!({"pid": pid})).await.unwrap();
    let root = session.snapshot().await;
    let mut field = None;
    root.walk(&mut |node| {
        if node.role == "textbox" {
            field = Some(node.element);
        }
    });
    let field = field.expect("the Flutter fixture must expose a text field");
    session.act(field, ActionOp::Click, None).await.unwrap();
    let root = session.snapshot().await;
    let mut field = None;
    root.walk(&mut |node| {
        if node.role == "textbox" {
            field = Some(node.element);
        }
    });
    let field = field.unwrap();
    let result = session
        .act(field, ActionOp::TypeText, Some("한글입력"))
        .await;
    let root = session.snapshot().await;
    session.cleanup().await;
    let typed = result.expect("real Flutter text delivery must be verified");
    assert_eq!(typed.detail["verified"], true);
    assert!(typed.detail["effect_latency_ms"].as_u64().unwrap() < 1000);
    assert!(has_value(&root, "textbox", "한글입력"));
    assert_undisturbed(&typed, "Flutter unicode input");
}

struct Session {
    adapter: MacosAdapter,
    context: SessionContext,
    state: Value,
    generation: u64,
}

impl Session {
    fn new(config: Value) -> Session {
        Session {
            adapter: MacosAdapter::new("macos", config).unwrap(),
            context: SessionContext {
                id: SessionId::generate(),
                feature_id: None,
                scene_id: None,
            },
            state: Value::Null,
            generation: 0,
        }
    }

    async fn prepare(&mut self, target: Value) -> Result<PrepareOutcome, Error> {
        let outcome = self
            .adapter
            .prepare(PrepareRequest {
                session: self.context.clone(),
                target,
            })
            .await?;
        self.state = outcome.state.clone();
        Ok(outcome)
    }

    async fn snapshot_limited(&mut self, max_nodes: Option<u32>) -> Result<Snapshot, Error> {
        self.generation += 1;
        let snapshot = self
            .adapter
            .snapshot(SnapshotRequest {
                session: self.context.clone(),
                state: self.state.clone(),
                generation: self.generation,
                max_nodes,
                depth: None,
                scope: None,
            })
            .await?;
        assert_eq!(snapshot.root.duplicate_element(), None);
        Ok(snapshot)
    }

    async fn snapshot(&mut self) -> Node {
        self.snapshot_limited(None).await.unwrap().root
    }

    fn request(&self, target: ActTarget, op: ActionOp, value: Option<&str>) -> ActRequest {
        ActRequest {
            session: self.context.clone(),
            state: self.state.clone(),
            generation: self.generation,
            target,
            op,
            value: value.map(str::to_owned),
            focus_policy: FocusPolicy::Strict,
            to: None,
            scroll: None,
            input: qracer_core::adapter::InputMode::Semantic,
            fallback: true,
            observe_effect: true,
        }
    }

    async fn act_with(
        &self,
        element: u32,
        op: ActionOp,
        value: Option<&str>,
        focus_policy: FocusPolicy,
    ) -> Result<ActOutcome, Error> {
        let mut request = self.request(ActTarget::Element { element }, op, value);
        request.focus_policy = focus_policy;
        self.adapter.act(request).await
    }

    async fn act_human(
        &self,
        element: u32,
        op: ActionOp,
        value: Option<&str>,
    ) -> Result<ActOutcome, Error> {
        let mut request = self.request(ActTarget::Element { element }, op, value);
        request.input = InputMode::Human;
        self.adapter.act(request).await
    }

    async fn window(&self) -> Bounds {
        self.adapter
            .window(WindowRequest {
                session: self.context.clone(),
                state: self.state.clone(),
            })
            .await
            .unwrap()
            .expect("the adapter reports its window")
    }

    async fn act(
        &self,
        element: u32,
        op: ActionOp,
        value: Option<&str>,
    ) -> Result<ActOutcome, Error> {
        self.act_with(element, op, value, FocusPolicy::Strict).await
    }

    async fn shot_full(&self, element: Option<u32>, dest: PathBuf) -> Result<Shot, Error> {
        self.adapter
            .screenshot(ShotRequest {
                allow_system_capture: false,
                session: self.context.clone(),
                state: self.state.clone(),
                element,
                dest,
            })
            .await
    }

    async fn shot(&self, element: Option<u32>, dest: PathBuf) -> Result<PathBuf, Error> {
        self.shot_full(element, dest).await.map(|shot| shot.path)
    }

    async fn cleanup_full(&self) -> CleanupOutcome {
        self.adapter
            .cleanup(CleanupRequest {
                session: self.context.clone(),
                state: self.state.clone(),
            })
            .await
            .unwrap()
    }

    async fn cleanup(&self) -> Vec<String> {
        self.cleanup_full().await.released
    }
}

fn find<'a>(root: &'a Node, role: &str, name: &str) -> Option<&'a Node> {
    let mut found = None;
    root.walk(&mut |node| {
        if found.is_none() && node.role == role && node.name.as_deref() == Some(name) {
            found = Some(node);
        }
    });
    found
}

fn must<'a>(root: &'a Node, role: &str, name: &str) -> &'a Node {
    find(root, role, name).unwrap_or_else(|| panic!("no {role} {name:?} in {root:#?}"))
}

fn has_displayed_line(root: &Node, expected: &str) -> bool {
    let mut found = false;
    root.walk(&mut |node| {
        found |= [node.name.as_deref(), node.value.as_deref()]
            .into_iter()
            .flatten()
            .any(|text| text.lines().any(|line| line == expected));
    });
    found
}

fn has_value(root: &Node, role: &str, value: &str) -> bool {
    let mut found = false;
    root.walk(&mut |node| found |= node.role == role && node.value.as_deref() == Some(value));
    found
}

fn reason(error: &Error) -> &str {
    error.details["reason"].as_str().unwrap_or_default()
}

fn launch_target(app: &std::path::Path) -> Value {
    json!({"app": app.display().to_string()})
}

/// Visible windows: the fixture's window must be on screen to be captured.
fn visible() -> Value {
    json!({"hidden": false})
}

/// Harm if it fails: a button hidden under another element of the same app
/// is reported as pressed by human input although a person cannot reach it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn human_press_reaches_the_button_and_stops_at_one_the_app_covers() {
    if !support::enabled("human_press_reaches_the_button_and_stops_at_one_the_app_covers") {
        return;
    }
    let _serial = support::SERIAL.lock().await;
    let app = support::fixture_app(EXAMPLE);
    let _guard = support::KillFixtureOnDrop(app.clone());
    let front = support::frontmost_pid();
    let mut session = Session::new(visible());
    session.prepare(launch_target(&app)).await.unwrap();

    let root = session.snapshot().await;
    let add = must(&root, "button", "Add item").element;
    let pressed = session.act_human(add, ActionOp::Press, None).await.unwrap();
    assert_eq!(pressed.input_path, Some(InputMode::Human), "{pressed:?}");
    assert_eq!(pressed.input_class, InputClass::TargetedInput);
    assert_eq!(
        pressed.detail["hit_test"]["result"], "target",
        "{pressed:?}"
    );
    let kinds: Vec<&str> = pressed.detail["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["type"].as_str().unwrap())
        .collect();
    assert!(kinds.contains(&"mouseMoved"), "{kinds:?}");
    assert!(
        kinds.ends_with(&["leftMouseDown", "leftMouseUp"]),
        "{kinds:?}"
    );
    assert_undisturbed(&pressed, "human press");

    let covered = must(&root, "button", "Covered").element;
    let error = session
        .act_human(covered, ActionOp::Press, None)
        .await
        .unwrap_err();
    assert_eq!(reason(&error), "covered", "{error:?}");
    assert_eq!(
        error.details["covered_by"]["role"], "AXStaticText",
        "{error:?}"
    );

    let root = session.snapshot().await;
    assert!(has_value(&root, "text", "Items: 1"), "{root:#?}");
    assert_eq!(support::frontmost_pid(), front, "the frontmost app changed");
    session.cleanup().await;
}

/// Harm if it fails: re-setting a text field to its current value fails with text_not_verified
/// in a real AppKit app, or human type-text stops reporting targeted keyboard input.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn human_set_value_accepts_same_text_and_types_with_targeted_input() {
    if !support::enabled("human_set_value_accepts_same_text_and_types_with_targeted_input") {
        return;
    }
    let _serial = support::SERIAL.lock().await;
    let app = support::fixture_app(EXAMPLE);
    let _guard = support::KillFixtureOnDrop(app.clone());
    let front = support::frontmost_pid();
    let mut session = Session::new(visible());
    session.prepare(launch_target(&app)).await.unwrap();

    let root = session.snapshot().await;
    let title = must(&root, "textbox", "Title").element;
    let first = session
        .act_human(title, ActionOp::SetValue, Some("테스트123"))
        .await
        .unwrap();
    assert_eq!(first.input_path, Some(InputMode::Human), "{first:?}");
    assert_eq!(first.input_class, InputClass::TargetedInput);
    assert_eq!(first.detail["value_after"], "테스트123");
    assert_undisturbed(&first, "human set-value initial");

    let repeat = session
        .act_human(title, ActionOp::SetValue, Some("테스트123"))
        .await
        .unwrap();
    assert_eq!(repeat.input_path, Some(InputMode::Human), "{repeat:?}");
    assert_eq!(repeat.input_class, InputClass::TargetedInput);
    assert_eq!(repeat.detail["value_after"], "테스트123");
    assert_eq!(repeat.detail["verified"], true);
    assert_undisturbed(&repeat, "human set-value repeat");

    let typed = session
        .act_human(title, ActionOp::TypeText, Some("!"))
        .await
        .unwrap();
    assert_eq!(typed.input_path, Some(InputMode::Human), "{typed:?}");
    assert_eq!(typed.input_class, InputClass::TargetedInput);
    assert!(typed.detail.get("ax_attribute").is_none(), "{typed:?}");
    assert_undisturbed(&typed, "human type-text");

    let root = session.snapshot().await;
    assert_eq!(
        must(&root, "textbox", "Title").value.as_deref(),
        Some("테스트123!")
    );
    assert_eq!(support::frontmost_pid(), front, "the frontmost app changed");
    session.cleanup().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fixture_session_reads_acts_captures_and_quits() {
    if !support::enabled("fixture_session_reads_acts_captures_and_quits") {
        return;
    }
    let _serial = support::SERIAL.lock().await;
    let app = support::fixture_app(EXAMPLE);
    let _guard = support::KillFixtureOnDrop(app.clone());
    let front = support::frontmost_pid();
    assert!(front.is_some(), "cannot read the frontmost app");
    let dir = tempfile::tempdir().unwrap();

    let mut session = Session::new(visible());
    let prepared = session.prepare(launch_target(&app)).await.unwrap();
    assert_eq!(prepared.target.identity, support::BUNDLE_ID);
    assert_eq!(prepared.target.version.as_deref(), Some("1.0"));
    assert_eq!(prepared.state["launched"], true);
    let pid = prepared.state["pid"].as_i64().unwrap() as i32;
    assert_eq!(support::fixture_pids(&app), vec![pid]);
    assert_eq!(
        support::frontmost_pid(),
        front,
        "prepare changed the frontmost app"
    );

    let root = session.snapshot().await;
    assert_eq!(root.role, "application");
    must(&root, "window", "qracer fixture");
    assert!(has_value(&root, "text", "Items: 0"), "{root:#?}");
    let add = must(&root, "button", "Add item").element;
    let title = must(&root, "textbox", "Title").element;
    let done = must(&root, "checkbox", "Done").element;
    let level = must(&root, "slider", "Level").clone();

    // Semantic actions.
    let pressed = session.act(add, ActionOp::Press, None).await.unwrap();
    assert_eq!(
        pressed.input_class,
        qracer_core::adapter::InputClass::Semantic
    );
    assert!(!pressed.foreground_switched);
    assert_eq!(pressed.focus_change_observed, Some(false), "{pressed:?}");
    assert_eq!(pressed.detail["ax_action"], "AXPress");
    let set = session
        .act(title, ActionOp::SetValue, Some("hello"))
        .await
        .unwrap();
    assert_eq!(set.detail["value"], "hello");
    let toggled = session.act(done, ActionOp::Toggle, None).await.unwrap();
    assert_eq!(toggled.detail["value"], 1, "{toggled:?}");
    session
        .act(level.element, ActionOp::Increment, None)
        .await
        .unwrap();

    // A ref of the previous snapshot is stale once a new one is taken.
    let root = session.snapshot().await;
    let old = session.generation - 1;
    let mut request = session.request(ActTarget::Element { element: add }, ActionOp::Press, None);
    request.generation = old;
    let stale = session.adapter.act(request).await.unwrap_err();
    assert_eq!(stale.code, ErrorCode::StaleRef, "{stale:?}");
    assert_eq!(reason(&stale), "old_generation");
    assert!(has_value(&root, "text", "Items: 1"), "{root:#?}");
    assert_eq!(
        must(&root, "textbox", "Title").value.as_deref(),
        Some("hello")
    );
    assert!(
        must(&root, "checkbox", "Done")
            .states
            .contains(&"checked".to_owned())
    );
    assert_ne!(
        must(&root, "slider", "Level").value,
        level.value,
        "increment did not move the slider"
    );

    let title = must(&root, "textbox", "Title").element;
    let focused = session.act(title, ActionOp::Focus, None).await.unwrap();
    assert_eq!(
        focused.input_class,
        qracer_core::adapter::InputClass::Semantic
    );
    let typed = session
        .act(title, ActionOp::TypeText, Some("!"))
        .await
        .unwrap();
    assert_eq!(
        typed.input_class,
        qracer_core::adapter::InputClass::Semantic
    );
    assert_eq!(typed.input_path, Some(InputMode::Semantic), "{typed:?}");
    assert_eq!(typed.detail["ax_attribute"], "AXSelectedText", "{typed:?}");
    assert!(!typed.foreground_switched);
    assert!(typed.detail["delivery"].is_string(), "{typed:?}");
    let key = session
        .act(title, ActionOp::Key, Some("End"))
        .await
        .unwrap();
    assert_eq!(
        key.input_class,
        qracer_core::adapter::InputClass::TargetedInput
    );
    let bad_key = session
        .act(title, ActionOp::Key, Some("Hyper+Q"))
        .await
        .unwrap_err();
    assert_eq!(bad_key.code, ErrorCode::InvalidArgs);
    let after_typing = session.snapshot().await;
    eprintln!(
        "OBSERVED type-text into a background app: Title value is {:?}",
        must(&after_typing, "textbox", "Title").value
    );

    // An element that left the UI: its ref is stale, with the reason.
    let remove = must(&after_typing, "button", "Remove me").element;
    session.act(remove, ActionOp::Press, None).await.unwrap();
    let gone = session
        .act(remove, ActionOp::Press, None)
        .await
        .unwrap_err();
    assert_eq!(gone.code, ErrorCode::StaleRef, "{gone:?}");
    assert_eq!(reason(&gone), "element_gone");
    let after_typing = session.snapshot().await;
    assert!(find(&after_typing, "button", "Remove me").is_none());

    let window = must(&after_typing, "window", "qracer fixture").element;
    let add = must(&after_typing, "button", "Add item").element;
    let error = session
        .act(window, ActionOp::Raise, None)
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Unsupported, "{error:?}");
    // An action the element does not have is refused, not replaced by
    // input.
    let error = session
        .act(add, ActionOp::Increment, None)
        .await
        .unwrap_err();
    assert_eq!(reason(&error), "not_supported_by_element", "{error:?}");

    // Screenshots: the window, then one element.
    let window_png = dir.path().join("window.png");
    let shot = session.shot_full(None, window_png.clone()).await.unwrap();
    assert!(shot.scale.unwrap() >= 1.0, "{shot:?}");
    assert_eq!(shot.window.unwrap().w, session.window().await.w, "{shot:?}");
    assert_eq!(shot.region, None);
    let window_bytes = std::fs::read(&window_png).unwrap();
    assert!(window_bytes.starts_with(b"\x89PNG"));
    let notes = session.adapter.take_diagnostics().unwrap_or_default();
    let width = notes["notes"]
        .as_array()
        .and_then(|n| n.iter().find_map(|n| n["image"]["width"].as_u64()))
        .unwrap_or_else(|| panic!("no image size in {notes:#}"));
    assert!(width >= 340, "{notes:#}");
    let button_png = dir.path().join("button.png");
    session.shot(Some(add), button_png.clone()).await.unwrap();
    let button_bytes = std::fs::read(&button_png).unwrap();
    assert!(button_bytes.starts_with(b"\x89PNG"));
    assert!(button_bytes.len() < window_bytes.len());
    // The destination is never overwritten.
    let again = session.shot(None, window_png.clone()).await.unwrap_err();
    assert_eq!(again.code, ErrorCode::AdapterFailed);

    // Limits.
    let small = session.snapshot_limited(Some(3)).await.unwrap();
    assert!(small.truncated);
    assert!(small.root.count() <= 3);

    assert_eq!(
        support::frontmost_pid(),
        front,
        "the session changed the frontmost app"
    );

    let released = session.cleanup().await;
    let text = released.join("\n");
    eprintln!("OBSERVED cleanup released: {released:?}");
    assert!(text.contains("cached AX elements"), "{text}");
    assert!(
        text.contains(&format!("app pid {pid} (launched by qracer)")),
        "{text}"
    );
    let left = support::wait_no_fixture(&app, Duration::from_secs(5));
    assert!(left.is_empty(), "fixture still running: {left:?}");
    let after = session.snapshot_limited(None).await.unwrap_err();
    assert_eq!(after.code, ErrorCode::SessionNotFound);
    assert_eq!(
        support::frontmost_pid(),
        front,
        "cleanup changed the frontmost app"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attached_apps_are_left_running_and_a_quit_app_makes_refs_stale() {
    if !support::enabled("attached_apps_are_left_running_and_a_quit_app_makes_refs_stale") {
        return;
    }
    let _serial = support::SERIAL.lock().await;
    let app = support::fixture_app(EXAMPLE);
    let _guard = support::KillFixtureOnDrop(app.clone());
    let front = support::frontmost_pid();

    let mut owner = Session::new(visible());
    let prepared = owner.prepare(launch_target(&app)).await.unwrap();
    let pid = prepared.state["pid"].as_i64().unwrap() as i32;

    // A second session attaches to the same process by pid and by bundle id.
    for target in [
        json!({"pid": pid}),
        json!(format!("bundle_id={}", support::BUNDLE_ID)),
    ] {
        let mut attached = Session::new(json!({}));
        let outcome = attached.prepare(target.clone()).await.unwrap();
        assert_eq!(outcome.state["launched"], false, "{target}");
        assert_eq!(outcome.state["pid"], pid);
        let root = attached.snapshot().await;
        must(&root, "button", "Add item");
        let released = attached.cleanup().await.join("\n");
        assert!(released.contains("left the attached app"), "{released}");
        assert_eq!(
            support::fixture_pids(&app),
            vec![pid],
            "an attached app was quit"
        );
    }

    // The app goes away under the session: refs are stale, with a reason.
    let root = owner.snapshot().await;
    let add = must(&root, "button", "Add item").element;
    std::process::Command::new("kill")
        .arg("-9")
        .arg(pid.to_string())
        .status()
        .unwrap();
    assert!(support::wait_no_fixture(&app, Duration::from_secs(5)).is_empty());
    let gone = owner.act(add, ActionOp::Press, None).await.unwrap_err();
    assert_eq!(gone.code, ErrorCode::StaleRef, "{gone:?}");
    assert_eq!(reason(&gone), "app_exited");
    let gone = owner.snapshot_limited(None).await.unwrap_err();
    assert_eq!(reason(&gone), "app_exited");
    let released = owner.cleanup().await.join("\n");
    assert!(released.contains("had already quit"), "{released}");
    assert_eq!(support::frontmost_pid(), front);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_targets_fail_without_launching_anything() {
    if !support::enabled("missing_targets_fail_without_launching_anything") {
        return;
    }
    let _serial = support::SERIAL.lock().await;
    let mut session = Session::new(json!({}));
    let error = session
        .prepare(json!("bundle_id=dev.qracer.no-such-app"))
        .await
        .unwrap_err();
    assert_eq!(reason(&error), "app_not_running", "{error:?}");
    let error = session.prepare(json!({"pid": 999_999})).await.unwrap_err();
    assert_eq!(reason(&error), "app_not_running", "{error:?}");
    let error = session
        .prepare(json!({"app": "/nonexistent/Nope.app"}))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidArgs, "{error:?}");
}

fn pad_center(root: &Node) -> WindowPoint {
    let mut label = None;
    root.walk(&mut |node| {
        if label.is_none()
            && node.role == "text"
            && node.value.as_deref().is_some_and(|v| v.starts_with("Pad:"))
        {
            label = node.bounds;
        }
    });
    let label = label.unwrap_or_else(|| panic!("no pad label in {root:#?}"));
    WindowPoint {
        x: label.x + 150.0,
        y: label.y - 213.0,
    }
}

fn pad_says(root: &Node) -> String {
    let mut said = String::new();
    root.walk(&mut |node| {
        if node.role == "text"
            && let Some(value) = node.value.as_deref().filter(|v| v.starts_with("Pad:"))
        {
            said = value.to_owned();
        }
    });
    said
}

fn pointer() -> (f64, f64) {
    let event = objc2_core_graphics::CGEvent::new(None).unwrap();
    let at = objc2_core_graphics::CGEvent::location(Some(&event));
    (at.x, at.y)
}

fn assert_undisturbed(outcome: &ActOutcome, what: &str) {
    assert!(!outcome.foreground_switched, "{what}: {outcome:?}");
    let verification = outcome.verification.as_ref().unwrap();
    assert_eq!(
        verification.global_input_events,
        Some(0),
        "{what}: {outcome:?}"
    );
    let guard = &outcome.detail["guard"];
    let moved = guard["pointer_moved_px"].as_f64().unwrap();
    let owner = guard["owner_pointer_events"].as_u64().unwrap();
    assert!(
        moved == 0.0 || owner > 0,
        "{what}: the pointer moved with no owner input: {outcome:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn background_pointer_and_keyboard_input_leave_the_owner_alone() {
    if !support::enabled("background_pointer_and_keyboard_input_leave_the_owner_alone") {
        return;
    }
    let _serial = support::SERIAL.lock().await;
    let app = support::fixture_app(EXAMPLE);
    let _guard = support::KillFixtureOnDrop(app.clone());
    let front = support::frontmost_pid();
    assert!(front.is_some(), "cannot read the frontmost app");
    let cursor = pointer();

    let mut session = Session::new(json!({}));
    let prepared = session.prepare(launch_target(&app)).await.unwrap();
    let profile = prepared.profile.as_ref().unwrap();
    assert_eq!(profile.toolkit, "appkit", "{profile:?}");
    let root = session.snapshot().await;
    let window = session.window().await;
    let pad = pad_center(&root);
    let add = must(&root, "button", "Add item").clone();
    assert!(add.bounds.is_some(), "{add:?}");
    assert!(add.actions.contains(&"press".to_owned()), "{add:?}");
    assert_eq!(pad_says(&root), "Pad: none");

    let at = |point: WindowPoint| ActTarget::Point {
        point: ShotPointTarget {
            x: point.x,
            y: point.y,
            window,
            window_id: None,
        },
    };
    let clicked = session
        .adapter
        .act(session.request(
            ActTarget::Element {
                element: add.element,
            },
            ActionOp::Click,
            None,
        ))
        .await
        .unwrap();
    assert_eq!(clicked.input_class, InputClass::TargetedInput);
    assert_undisturbed(&clicked, "click");
    let root = session.snapshot().await;
    assert!(has_value(&root, "text", "Items: 1"), "{root:#?}");

    let mut said = Vec::new();
    for (op, expected) in [
        (ActionOp::Click, "Pad: click 1"),
        (ActionOp::DoubleClick, "Pad: click 2"),
        (ActionOp::RightClick, "Pad: right click"),
    ] {
        let outcome = session
            .adapter
            .act(session.request(at(pad), op, None))
            .await
            .unwrap();
        assert_undisturbed(&outcome, op.as_str());
        let root = session.snapshot().await;
        said.push(pad_says(&root));
        assert_eq!(pad_says(&root), expected, "{op:?}: {outcome:?}");
    }
    let mut drag = session.request(
        at(WindowPoint {
            x: pad.x - 100.0,
            y: pad.y,
        }),
        ActionOp::Drag,
        None,
    );
    drag.to = Some(WindowPoint {
        x: pad.x + 100.0,
        y: pad.y + 10.0,
    });
    let dragged = session.adapter.act(drag).await.unwrap();
    assert_undisturbed(&dragged, "drag");
    let root = session.snapshot().await;
    assert_eq!(pad_says(&root), "Pad: drag 9", "{dragged:?}");
    let mut scroll = session.request(at(pad), ActionOp::Scroll, None);
    scroll.scroll = Some(ScrollBy::Delta { dx: 0.0, dy: 40.0 });
    let scrolled = session.adapter.act(scroll).await.unwrap();
    assert_undisturbed(&scrolled, "scroll");
    let root = session.snapshot().await;
    let scroll_said = pad_says(&root);
    assert!(
        scroll_said.starts_with("Pad: scroll -"),
        "{scrolled:?} {scroll_said}"
    );

    let title = must(&root, "textbox", "Title").element;
    let focus = session
        .adapter
        .act(session.request(ActTarget::Element { element: title }, ActionOp::Click, None))
        .await
        .unwrap();
    assert_undisturbed(&focus, "click on the text field");
    for key in ["H", "i", "space", "한", "글"] {
        let typed = session.act(title, ActionOp::Key, Some(key)).await.unwrap();
        assert_undisturbed(&typed, key);
    }
    let root = session.snapshot().await;
    assert_eq!(
        must(&root, "textbox", "Title").value.as_deref(),
        Some("Hi 한글"),
        "keyboard events in the background"
    );
    let typed = session
        .act(title, ActionOp::TypeText, Some("!"))
        .await
        .unwrap();
    assert_undisturbed(&typed, "type-text");
    let deleted = session
        .act(title, ActionOp::Key, Some("Backspace"))
        .await
        .unwrap();
    assert_undisturbed(&deleted, "backspace");
    let root = session.snapshot().await;
    assert_eq!(
        must(&root, "textbox", "Title").value.as_deref(),
        Some("Hi 한글")
    );

    let add = must(&root, "button", "Add item").element;
    let pressed = session.act(add, ActionOp::Press, None).await.unwrap();
    assert_undisturbed(&pressed, "press");
    let root = session.snapshot().await;
    assert!(has_value(&root, "text", "Items: 2"), "{root:#?}");

    let hover = session
        .adapter
        .act(session.request(at(pad), ActionOp::Hover, None))
        .await
        .unwrap();
    assert_undisturbed(&hover, "hover");
    assert!(
        hover.detail["events"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e["type"] == "mouseMoved"),
        "{hover:?}"
    );
    let outside = session
        .adapter
        .act(session.request(
            at(WindowPoint {
                x: window.w + 5.0,
                y: 5.0,
            }),
            ActionOp::Click,
            None,
        ))
        .await
        .unwrap_err();
    assert_eq!(reason(&outside), "point_outside_window", "{outside:?}");
    let moved = Bounds {
        x: window.x + 30.0,
        ..window
    };
    let stale = session
        .adapter
        .act(session.request(
            ActTarget::Point {
                point: ShotPointTarget {
                    x: pad.x,
                    y: pad.y,
                    window: moved,
                    window_id: None,
                },
            },
            ActionOp::Click,
            None,
        ))
        .await
        .unwrap_err();
    assert_eq!(stale.code, ErrorCode::StaleRef, "{stale:?}");
    assert_eq!(reason(&stale), "window_moved");
    let root = session.snapshot().await;
    assert_eq!(
        pad_says(&root),
        scroll_said,
        "a refused action reached the app"
    );
    eprintln!("OBSERVED pad: {said:?}");

    let fixture = prepared.state["pid"].as_i64().map(|p| p as i32);
    assert!(fixture.is_some(), "{:?}", prepared.state);
    let now = support::frontmost_pid();
    assert_ne!(now, fixture, "the fixture took the foreground");
    eprintln!("OBSERVED frontmost before {front:?}, after {now:?}");
    eprintln!("OBSERVED pointer before {cursor:?}, after {:?}", pointer());
    let cleaned = session.cleanup_full().await;
    eprintln!("OBSERVED cleanup: {cleaned:?}");
    assert!(support::wait_no_fixture(&app, Duration::from_secs(5)).is_empty());
    assert_ne!(support::frontmost_pid(), fixture);
}

/// Harm if it fails: qracer's own clicks and keys sent to the app it drives
/// count as a person's input and pause every session after its first action,
/// or reach the session tap and fail every action as a global input leak.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn own_input_to_the_app_is_neither_a_leak_nor_a_persons_input() {
    use qracer_adapter_macos::guard;

    if !support::enabled("own_input_to_the_app_is_neither_a_leak_nor_a_persons_input") {
        return;
    }
    let _serial = support::SERIAL.lock().await;
    let app = support::fixture_app(EXAMPLE);
    let _guard = support::KillFixtureOnDrop(app.clone());
    let mut session = Session::new(json!({}));
    let prepared = session.prepare(launch_target(&app)).await.unwrap();
    let fixture = prepared.state["pid"].as_i64().unwrap() as i32;
    let root = session.snapshot().await;
    let add = must(&root, "button", "Add item").element;
    let title = must(&root, "textbox", "Title").element;
    assert!(guard::coverage().is_some(), "the input watch did not start");
    let leaks = guard::global_events();
    let cursor = guard::user_cursor();

    for (element, op, value) in [
        (add, ActionOp::Click, None),
        (title, ActionOp::Click, None),
        (title, ActionOp::TypeText, Some("ok")),
        (title, ActionOp::Key, Some("Backspace")),
        (add, ActionOp::Click, None),
    ] {
        let outcome = session.act(element, op, value).await.unwrap();
        assert_eq!(
            outcome.detail["guard"]["global_input_events"], 0,
            "{op:?}: {outcome:?}"
        );
    }
    assert_eq!(guard::global_events(), leaks);
    let (logged, _, _) = guard::user_events_since(cursor);
    let own: Vec<_> = logged
        .iter()
        .filter(|e| e.target_pid == Some(fixture))
        .collect();
    assert!(
        own.is_empty(),
        "own input was logged as a person's: {own:?}"
    );
    let root = session.snapshot().await;
    assert!(has_value(&root, "text", "Items: 2"), "{root:#?}");
    session.cleanup().await;
}
