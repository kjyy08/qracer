//! The web adapter against a real headless Chrome and a local HTTP server.
//! Off unless QRACER_BROWSER_TESTS=1 (see tests/support/web.rs).

#[path = "../../../tests/support/web.rs"]
mod web;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use qracer_adapter_web::{WebAdapter, find_browser};
use qracer_core::ErrorCode;
use qracer_core::adapter::{
    ActOutcome, ActRequest, ActTarget, ActionOp, Adapter, CleanupRequest, FocusPolicy, InputClass,
    InputMode, Node, PrepareRequest, ScrollBy, SessionContext, Shot, ShotPointTarget, ShotRequest,
    SnapshotRequest, WindowPoint, WindowRequest,
};
use qracer_core::batch::{ActBatchRequest, BatchItem, StepStatus};
use qracer_core::session::SessionId;
use qracer_core::{Error, Result};
use serde_json::{Value, json};

struct Session {
    adapter: WebAdapter,
    context: SessionContext,
    state: Value,
    generation: u64,
}

fn config(extra: Value) -> Value {
    let mut config = json!({});
    if let Some(path) = web::browser_override() {
        config["browser_path"] = json!(path);
    }
    if let (Value::Object(base), Value::Object(extra)) = (&mut config, extra) {
        base.extend(extra);
    }
    config
}

impl Session {
    async fn open(config: Value, url: &str) -> Session {
        let adapter = WebAdapter::new("web", config).unwrap();
        let context = SessionContext {
            id: SessionId::generate(),
            feature_id: None,
            scene_id: None,
        };
        let prepared = adapter
            .prepare(PrepareRequest {
                session: context.clone(),
                target: json!(url),
            })
            .await
            .unwrap_or_else(|e| panic!("prepare failed: {e:?}"));
        Session {
            adapter,
            context,
            state: prepared.state,
            generation: 0,
        }
    }

    async fn snapshot(&mut self) -> Node {
        self.snapshot_limited(None).await.root
    }

    async fn snapshot_limited(&mut self, max_nodes: Option<u32>) -> qracer_core::adapter::Snapshot {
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
            .await
            .unwrap_or_else(|e| panic!("snapshot failed: {e:?}"));
        assert_eq!(snapshot.root.duplicate_element(), None);
        snapshot
    }

    async fn act(&self, element: u32, op: ActionOp, value: Option<&str>) -> Result<ActOutcome> {
        self.act_as(element, op, value, InputMode::Semantic).await
    }

    async fn act_as(
        &self,
        element: u32,
        op: ActionOp,
        value: Option<&str>,
        input: InputMode,
    ) -> Result<ActOutcome> {
        self.adapter
            .act(ActRequest {
                session: self.context.clone(),
                state: self.state.clone(),
                generation: self.generation,
                target: ActTarget::Element { element },
                op,
                value: value.map(str::to_owned),
                focus_policy: FocusPolicy::Strict,
                to: None,
                scroll: None,
                input,
                fallback: true,
                observe_effect: true,
            })
            .await
    }

    async fn act_on(
        &self,
        target: ActTarget,
        op: ActionOp,
        to: Option<WindowPoint>,
        scroll: Option<ScrollBy>,
    ) -> Result<ActOutcome> {
        self.adapter
            .act(ActRequest {
                session: self.context.clone(),
                state: self.state.clone(),
                generation: self.generation,
                target,
                op,
                value: None,
                focus_policy: FocusPolicy::Strict,
                to,
                scroll,
                input: qracer_core::adapter::InputMode::Semantic,
                fallback: true,
                observe_effect: true,
            })
            .await
    }

    async fn shot_full(&self, element: Option<u32>, dest: &Path) -> Shot {
        self.adapter
            .screenshot(ShotRequest {
                allow_system_capture: false,
                session: self.context.clone(),
                state: self.state.clone(),
                element,
                dest: dest.to_path_buf(),
            })
            .await
            .unwrap_or_else(|e| panic!("shot failed: {e:?}"))
    }

    async fn shot(&self, element: Option<u32>, dest: &Path) -> Result<PathBuf> {
        self.adapter
            .screenshot(ShotRequest {
                allow_system_capture: false,
                session: self.context.clone(),
                state: self.state.clone(),
                element,
                dest: dest.to_path_buf(),
            })
            .await
            .map(|shot| shot.path)
    }

    async fn cleanup(&self) -> Vec<String> {
        self.adapter
            .cleanup(CleanupRequest {
                session: self.context.clone(),
                state: self.state.clone(),
            })
            .await
            .unwrap()
            .released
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
    find(root, role, name).unwrap_or_else(|| {
        panic!(
            "no {role} {name:?} in {}",
            serde_json::to_string(root).unwrap()
        )
    })
}

fn has_text(root: &Node, text: &str) -> bool {
    let mut found = false;
    root.walk(&mut |node| found |= node.name.as_deref() == Some(text));
    found
}

fn reason(error: &Error) -> &str {
    error.details["reason"].as_str().unwrap_or_default()
}

fn png_size(path: &Path) -> (u32, u32) {
    let bytes = std::fs::read(path).unwrap();
    qracer_adapter_web::png::dimensions(&bytes).unwrap()
}

/// Checks that the browser `state` describes is gone: process group and profile.
fn assert_browser_gone(state: &Value) {
    let profile = state["profile"]
        .as_str()
        .expect("launch state has a profile");
    assert!(
        !Path::new(profile).exists(),
        "profile {profile} left behind"
    );
    let left = web::wait_no_processes(profile, Duration::from_secs(5));
    assert!(left.is_empty(), "browser processes left:\n{left}");
    #[cfg(unix)]
    {
        let pgid = state["browser_pid"].as_i64().unwrap() as libc::pid_t;
        // SAFETY: signal 0 only checks for existence.
        let alive = unsafe { libc::killpg(pgid, 0) == 0 };
        assert!(!alive, "process group {pgid} still exists");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn launch_session_observes_acts_captures_and_cleans_up() {
    if !web::enabled("launch_session_observes_acts_captures_and_cleans_up") {
        return;
    }
    let _serial = web::SERIAL.lock().await;
    let base = web::serve_fixtures();
    let mut session = Session::open(config(json!({})), &base).await;
    assert_eq!(session.state["mode"], "launch");
    assert_eq!(session.state["headless"], true);
    let info = session.adapter.describe();
    assert_eq!(
        info.capabilities.actions[&ActionOp::Click].input_class,
        InputClass::TargetedInput
    );
    assert!(!info.capabilities.actions[&ActionOp::Click].needs_foreground);

    let root = session.snapshot().await;
    assert_eq!(root.role, "RootWebArea");
    assert_eq!(root.name.as_deref(), Some("qracer fixture"));

    // A bad key name is refused before the element is focused.
    let title = must(&root, "textbox", "Title").element;
    let error = session
        .act(title, ActionOp::Key, Some("Bogus"))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidArgs, "{error:?}");
    let root = session.snapshot().await;
    assert!(
        !must(&root, "textbox", "Title")
            .states
            .contains(&"focused".to_owned()),
        "a refused key must not focus the element"
    );
    let add = must(&root, "button", "Add item").element;

    // Semantic press.
    let pressed = session.act(add, ActionOp::Press, None).await.unwrap();
    assert_eq!(pressed.input_class, InputClass::Semantic);
    assert!(!pressed.foreground_switched);
    assert_eq!(pressed.focus_change_observed, None);
    let root = session.snapshot().await;
    assert!(has_text(&root, "Item 1"), "list item after press");
    assert_eq!(
        must(&root, "button", "Add item").element,
        add,
        "same node, same element number"
    );

    // Text field, number field, read-only field.
    let title = must(&root, "textbox", "Title").element;
    let set = session
        .act(title, ActionOp::SetValue, Some("hello"))
        .await
        .unwrap();
    assert_eq!(set.detail["value"], "hello");
    let count = must(&root, "spinbutton", "Count").element;
    let rejected = session
        .act(count, ActionOp::SetValue, Some("abc"))
        .await
        .unwrap_err();
    assert_eq!(reason(&rejected), "value_rejected");
    let fixed = must(&root, "textbox", "Fixed").element;
    let readonly = session
        .act(fixed, ActionOp::SetValue, Some("x"))
        .await
        .unwrap_err();
    assert_eq!(reason(&readonly), "readonly");

    // Select and checkbox.
    let color = must(&root, "combobox", "Color").element;
    let selected = session
        .act(color, ActionOp::Select, Some("Green"))
        .await
        .unwrap();
    assert_eq!(selected.detail["value"], "g");
    let disabled_option = session
        .act(color, ActionOp::Select, Some("Blue"))
        .await
        .unwrap_err();
    assert_eq!(reason(&disabled_option), "disabled");
    // An option is disabled by its <optgroup disabled> too.
    let disabled_group = session
        .act(color, ActionOp::Select, Some("Black"))
        .await
        .unwrap_err();
    assert_eq!(reason(&disabled_group), "disabled", "{disabled_group:?}");
    let missing = session
        .act(color, ActionOp::Select, Some("Purple"))
        .await
        .unwrap_err();
    assert_eq!(reason(&missing), "no_such_option");
    assert_eq!(
        missing.details["options"],
        json!(["Red", "Green", "Blue", "Black"])
    );
    let done = must(&root, "checkbox", "Done").element;
    let toggled = session.act(done, ActionOp::Toggle, None).await.unwrap();
    assert_eq!(toggled.detail["checked"], true);
    assert_eq!(
        reason(&session.act(add, ActionOp::Toggle, None).await.unwrap_err()),
        "not_toggleable"
    );

    // Focus, then targeted input into the focused field.
    session.act(title, ActionOp::Focus, None).await.unwrap();
    let typed = session
        .act(title, ActionOp::TypeText, Some(" world"))
        .await
        .unwrap();
    assert_eq!(typed.input_class, InputClass::TargetedInput);
    assert!(!typed.foreground_switched);
    session
        .act(title, ActionOp::Key, Some("Enter"))
        .await
        .unwrap();
    let root = session.snapshot().await;
    let field = must(&root, "textbox", "Title");
    assert_eq!(field.value.as_deref(), Some("hello world"));
    assert!(
        field.states.contains(&"focused".to_owned()),
        "{:?}",
        field.states
    );
    let add = must(&root, "button", "Add item").element;
    let clicked = session.act(add, ActionOp::Click, None).await.unwrap();
    assert_eq!(clicked.input_class, InputClass::TargetedInput);
    let root = session.snapshot().await;
    assert!(
        must(&root, "button", "Add item")
            .states
            .contains(&"focused".to_owned()),
        "a real click moves focus to the button"
    );
    assert!(has_text(&root, "Item 2"), "list item after click");
    assert!(
        must(&root, "checkbox", "Done")
            .states
            .contains(&"checked".to_owned())
    );
    assert!(
        must(&root, "button", "Locked")
            .states
            .contains(&"disabled".to_owned())
    );

    // Elements that must not be acted on.
    let locked = must(&root, "button", "Locked").element;
    let error = session
        .act(locked, ActionOp::Press, None)
        .await
        .unwrap_err();
    assert_eq!(
        (error.code, reason(&error)),
        (ErrorCode::AdapterFailed, "disabled")
    );
    let faded = must(&root, "button", "Faded").element;
    let error = session.act(faded, ActionOp::Press, None).await.unwrap_err();
    assert_eq!(reason(&error), "hidden");
    let covered = must(&root, "button", "Covered").element;
    let error = session
        .act(covered, ActionOp::Click, None)
        .await
        .unwrap_err();
    assert_eq!(reason(&error), "covered");
    assert_eq!(error.details["covered_by"], "div.overlay");

    // Scrolling and a node that removes itself.
    let bottom = must(&root, "button", "Bottom").element;
    let scrolled = session
        .act(bottom, ActionOp::ScrollIntoView, None)
        .await
        .unwrap();
    assert!(scrolled.detail["rect"]["y"].as_f64().unwrap() < 800.0);
    let remove = must(&root, "button", "Remove me").element;
    session.act(remove, ActionOp::Press, None).await.unwrap();
    let gone = session
        .act(remove, ActionOp::Press, None)
        .await
        .unwrap_err();
    assert_eq!(gone.code, ErrorCode::StaleRef, "{gone:?}");
    assert_eq!(reason(&gone), "detached", "{gone:?}");

    // Console messages and an uncaught error reach the diagnostics.
    let throw = must(&root, "button", "Throw").element;
    session.act(throw, ActionOp::Press, None).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let diagnostics = session.adapter.take_diagnostics().expect("diagnostics");
    let console = diagnostics["console"].to_string();
    assert!(console.contains("fixture loaded"), "{diagnostics:#}");
    assert!(console.contains("added item 1"), "{diagnostics:#}");
    assert!(
        console.contains("enter in title hello world"),
        "{diagnostics:#}"
    );
    assert!(
        diagnostics["page_errors"]
            .to_string()
            .contains("fixture failure"),
        "{diagnostics:#}"
    );

    // Screenshots: whole page and one element.
    let shots = tempfile::tempdir().unwrap();
    let page = session
        .shot(None, &shots.path().join("page.png"))
        .await
        .unwrap();
    let (width, height) = png_size(&page);
    assert!(width >= 1000 && height >= 600, "{width}x{height}");
    let root = session.snapshot().await;
    let add = must(&root, "button", "Add item").element;
    let button = session
        .shot(Some(add), &shots.path().join("button.png"))
        .await
        .unwrap();
    let (width, height) = png_size(&button);
    assert!((118..=122).contains(&width), "{width}x{height}");
    assert!((28..=32).contains(&height), "{width}x{height}");
    let faded = must(&root, "button", "Faded").element;
    let error = session
        .shot(Some(faded), &shots.path().join("faded.png"))
        .await
        .unwrap_err();
    assert_eq!(reason(&error), "hidden");

    let released = session.cleanup().await;
    assert!(
        released
            .iter()
            .any(|r| r.starts_with("browser process group")),
        "{released:?}"
    );
    assert!(
        released
            .iter()
            .any(|r| r.starts_with("profile ") && !r.contains("not removed")),
        "{released:?}"
    );
    assert_browser_gone(&session.state);
    assert!(
        session.cleanup().await.is_empty(),
        "second cleanup is a no-op"
    );
    let error = session.act(add, ActionOp::Press, None).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::SessionNotFound);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replaced_iframe_document_makes_its_refs_stale() {
    if !web::enabled("replaced_iframe_document_makes_its_refs_stale") {
        return;
    }
    let _serial = web::SERIAL.lock().await;
    let base = web::serve_fixtures();
    let mut session = Session::open(config(json!({})), &base).await;

    let root = session.snapshot().await;
    let frame = must(&root, "Iframe", "Inner");
    let inner_doc = frame
        .children
        .iter()
        .find(|c| c.role == "RootWebArea")
        .expect("the frame's document is attached under its iframe");
    assert_eq!(inner_doc.name.as_deref(), Some("Inner page"));
    let inner = must(inner_doc, "button", "Inner button").element;
    session.act(inner, ActionOp::Press, None).await.unwrap();

    let root = session.snapshot().await;
    let inner = must(&root, "button", "Inner pressed").element;
    let swap = must(&root, "button", "Swap frame").element;
    session.act(swap, ActionOp::Press, None).await.unwrap();
    // Wait until the new document has loaded in the frame.
    let deadline = Instant::now() + Duration::from_secs(5);
    let error = loop {
        let error = session.act(inner, ActionOp::Press, None).await.unwrap_err();
        if error.details["reason"] == "document_replaced" || Instant::now() >= deadline {
            break error;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert_eq!(error.code, ErrorCode::StaleRef);
    assert_eq!(reason(&error), "document_replaced", "{error:?}");

    let root = session.snapshot().await;
    assert!(find(&root, "RootWebArea", "Second inner page").is_some());
    let renewed = must(&root, "button", "Inner button").element;
    assert_ne!(renewed, inner, "a new document gets new element numbers");
    session.act(renewed, ActionOp::Press, None).await.unwrap();

    session.cleanup().await;
    assert_browser_gone(&session.state);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delayed_content_shows_up_in_a_later_snapshot() {
    if !web::enabled("delayed_content_shows_up_in_a_later_snapshot") {
        return;
    }
    let _serial = web::SERIAL.lock().await;
    let base = web::serve_fixtures();
    let mut session = Session::open(config(json!({})), &base).await;
    let first = session.snapshot().await;
    assert!(
        find(&first, "button", "Late").is_none(),
        "rendered 800 ms after load"
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let root = session.snapshot().await;
        if find(&root, "button", "Late").is_some() {
            break;
        }
        assert!(Instant::now() < deadline, "the late button never appeared");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    session.cleanup().await;
    assert_browser_gone(&session.state);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn busy_page_times_out_and_cleanup_still_ends_the_browser() {
    if !web::enabled("busy_page_times_out_and_cleanup_still_ends_the_browser") {
        return;
    }
    let _serial = web::SERIAL.lock().await;
    let base = web::serve_fixtures();
    let mut session = Session::open(config(json!({"timeout_ms": 2000})), &base).await;
    let root = session.snapshot().await;
    let hang = must(&root, "button", "Hang").element;
    let started = Instant::now();
    let error = session.act(hang, ActionOp::Press, None).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::Timeout, "{error:?}");
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(2000) && elapsed < Duration::from_secs(5),
        "{elapsed:?}"
    );
    let started = Instant::now();
    session.cleanup().await;
    assert!(started.elapsed() < Duration::from_secs(15));
    assert_browser_gone(&session.state);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keyboard_chords_reverse_search_focus_release_and_isolate_tabs() {
    if !web::enabled("keyboard_chords_reverse_search_focus_release_and_isolate_tabs") {
        return;
    }
    let _serial = web::SERIAL.lock().await;
    let base = web::serve_fixtures();
    let mut session = Session::open(config(json!({})), &format!("{base}keyboard.html")).await;
    let profile = session.state["profile"].as_str().unwrap();
    let port_file = std::fs::read_to_string(Path::new(profile).join("DevToolsActivePort")).unwrap();
    let mut lines = port_file.lines();
    let endpoint = format!(
        "ws://127.0.0.1:{}{}",
        lines.next().unwrap(),
        lines.next().unwrap()
    );
    let (observer, mut handler) = chromiumoxide::Browser::connect(endpoint).await.unwrap();
    let observer_task = tokio::spawn(async move { while handler.next().await.is_some() {} });
    let sibling = observer
        .new_page(
            chromiumoxide::cdp::browser_protocol::target::CreateTargetParams::builder()
                .url(format!("{base}keyboard.html?sibling"))
                .background(true)
                .build()
                .unwrap(),
        )
        .await
        .unwrap();
    let sibling_state = "JSON.stringify({text:document.body.innerText, focus:document.activeElement.id, value:document.getElementById('query').value})";
    let before: String = sibling
        .evaluate(sibling_state)
        .await
        .unwrap()
        .into_value()
        .unwrap();
    let mut root = session.snapshot().await;
    for (source, chord, destination) in [
        ("Search query", "Tab", "Run search"),
        ("Run search", "Tab", "Close search"),
        ("Close search", "Shift+Tab", "Run search"),
        ("Run search", "Shift+Tab", "Search query"),
        ("Search query", "Shift+Tab", "Close search"),
        ("Close search", "Tab", "Search query"),
    ] {
        let role = if source == "Search query" {
            "textbox"
        } else {
            "button"
        };
        let outcome = session
            .act(
                must(&root, role, source).element,
                ActionOp::Key,
                Some(chord),
            )
            .await
            .unwrap();
        assert!(!outcome.foreground_switched);
        root = session.snapshot().await;
        let role = if destination == "Search query" {
            "textbox"
        } else {
            "button"
        };
        assert!(
            must(&root, role, destination)
                .states
                .contains(&"focused".to_owned()),
            "{chord}: {root:?}"
        );
        assert!(has_text(&root, "Held keys: none"));
    }
    for (index, chord) in ["Ctrl+Shift+k", "Meta+Shift+k", "Alt+ArrowLeft"]
        .iter()
        .enumerate()
    {
        session
            .act(
                must(&root, "textbox", "Search query").element,
                ActionOp::Key,
                Some(chord),
            )
            .await
            .unwrap();
        root = session.snapshot().await;
        assert!(
            has_text(&root, &format!("Shortcut count: {}", index + 1)),
            "{root:?}"
        );
        assert!(has_text(&root, "Held keys: none"));
        assert_eq!(
            must(&root, "textbox", "Search query").value.as_deref(),
            Some("astra sample")
        );
    }
    let close = must(&root, "button", "Close search").element;
    let invalid = session
        .act(close, ActionOp::Key, Some("Shift+Shift+Tab"))
        .await
        .unwrap_err();
    assert_eq!(invalid.code, ErrorCode::InvalidArgs);
    root = session.snapshot().await;
    assert!(
        must(&root, "textbox", "Search query")
            .states
            .contains(&"focused".to_owned())
    );
    let query = must(&root, "textbox", "Search query").element;
    for _ in 0..12 {
        session
            .act(query, ActionOp::Key, Some("ArrowRight"))
            .await
            .unwrap();
    }
    session
        .act(
            must(&root, "textbox", "Search query").element,
            ActionOp::Key,
            Some("Shift+ArrowLeft"),
        )
        .await
        .unwrap();
    root = session.snapshot().await;
    let main = observer
        .get_page(session.state["tab"].as_str().unwrap().to_owned().into())
        .await
        .unwrap();
    let selection: Value = main.evaluate("({start:document.getElementById('query').selectionStart,end:document.getElementById('query').selectionEnd,focus:document.hasFocus(),visibility:document.visibilityState})").await.unwrap().into_value().unwrap();
    assert_eq!(selection["start"], 11, "{selection:?}");
    assert_eq!(selection["end"], 12, "{selection:?}");
    session
        .act_as(
            must(&root, "textbox", "Search query").element,
            ActionOp::TypeText,
            Some("z"),
            InputMode::Human,
        )
        .await
        .unwrap();
    root = session.snapshot().await;
    assert_eq!(
        must(&root, "textbox", "Search query").value.as_deref(),
        Some("astra samplz")
    );
    assert!(has_text(&root, "Held keys: none"));
    let query = must(&root, "textbox", "Search query").element;
    session
        .act(
            query,
            ActionOp::Key,
            Some(if cfg!(target_os = "macos") {
                "Meta+a"
            } else {
                "Ctrl+a"
            }),
        )
        .await
        .unwrap();
    session
        .act_as(
            query,
            ActionOp::TypeText,
            Some("replacement"),
            InputMode::Human,
        )
        .await
        .unwrap();
    root = session.snapshot().await;
    assert_eq!(
        must(&root, "textbox", "Search query").value.as_deref(),
        Some("replacement")
    );
    let after: String = sibling
        .evaluate(sibling_state)
        .await
        .unwrap()
        .into_value()
        .unwrap();
    assert_eq!(before, after, "keyboard input reached a sibling tab");
    session.cleanup().await;
    observer_task.abort();
    assert_browser_gone(&session.state);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keyboard_timeout_recovers_before_the_next_input() {
    if !web::enabled("keyboard_timeout_recovers_before_the_next_input") {
        return;
    }
    let _serial = web::SERIAL.lock().await;
    let base = web::serve_fixtures();
    let mut session = Session::open(
        config(json!({"timeout_ms": 500})),
        &format!("{base}keyboard.html"),
    )
    .await;
    let root = session.snapshot().await;
    let query = must(&root, "textbox", "Search query").element;
    let error = session
        .act(query, ActionOp::Key, Some("Ctrl+Shift+j"))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Timeout, "{error:?}");
    assert_eq!(error.details["action_dispatched"], true, "{error:?}");
    tokio::time::sleep(Duration::from_millis(1200)).await;
    session
        .act_as(query, ActionOp::TypeText, Some("z"), InputMode::Human)
        .await
        .unwrap();
    let root = session.snapshot().await;
    assert!(has_text(&root, "Held keys: none"), "{root:?}");
    assert!(
        must(&root, "textbox", "Search query")
            .value
            .as_deref()
            .unwrap()
            .contains('z')
    );
    session
        .act(
            must(&root, "textbox", "Search query").element,
            ActionOp::Key,
            Some("Tab"),
        )
        .await
        .unwrap();
    let root = session.snapshot().await;
    assert!(
        must(&root, "button", "Run search")
            .states
            .contains(&"focused".to_owned())
    );
    session.cleanup().await;
    assert_browser_gone(&session.state);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keyboard_pending_release_blocks_actions_until_the_page_recovers() {
    if !web::enabled("keyboard_pending_release_blocks_actions_until_the_page_recovers") {
        return;
    }
    let _serial = web::SERIAL.lock().await;
    let base = web::serve_fixtures();
    let mut session = Session::open(
        config(json!({"timeout_ms": 500})),
        &format!("{base}keyboard.html?stall=3000"),
    )
    .await;
    let root = session.snapshot().await;
    let query = must(&root, "textbox", "Search query").element;
    let close = must(&root, "button", "Close search").element;
    let interrupted = session
        .act(query, ActionOp::Key, Some("Ctrl+Shift+j"))
        .await
        .unwrap_err();
    assert_eq!(interrupted.code, ErrorCode::Timeout, "{interrupted:?}");
    assert_eq!(
        interrupted.details["action_dispatched"], true,
        "{interrupted:?}"
    );
    assert_eq!(
        interrupted.details["key_recovery"]["released"], false,
        "{interrupted:?}"
    );
    assert!(
        !interrupted.details["key_recovery"]["pending"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    let blocked = session.act(close, ActionOp::Focus, None).await.unwrap_err();
    assert_eq!(blocked.code, ErrorCode::Timeout, "{blocked:?}");
    assert_eq!(
        blocked.details["reason"], "key_release_pending",
        "{blocked:?}"
    );
    assert_eq!(blocked.details["action_dispatched"], false, "{blocked:?}");
    assert!(
        !blocked.details["pending_key_releases"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    tokio::time::sleep(Duration::from_millis(3200)).await;
    let root = session.snapshot().await;
    assert!(
        must(&root, "textbox", "Search query")
            .states
            .contains(&"focused".to_owned())
    );
    assert_eq!(
        must(&root, "textbox", "Search query").value.as_deref(),
        Some("astra sample")
    );
    let query = must(&root, "textbox", "Search query").element;
    session
        .act_as(
            query,
            ActionOp::TypeText,
            Some("recovered"),
            InputMode::Human,
        )
        .await
        .unwrap();
    let root = session.snapshot().await;
    let value = must(&root, "textbox", "Search query")
        .value
        .as_deref()
        .unwrap();
    assert_eq!(value.matches("recovered").count(), 1);
    assert_eq!(value.replace("recovered", ""), "astra sample");
    assert!(has_text(&root, "Held keys: none"));
    session
        .act(
            must(&root, "textbox", "Search query").element,
            ActionOp::Key,
            Some("Tab"),
        )
        .await
        .unwrap();
    let root = session.snapshot().await;
    assert!(
        must(&root, "button", "Run search")
            .states
            .contains(&"focused".to_owned())
    );
    session.cleanup().await;
    assert_browser_gone(&session.state);
}

struct OwnChrome {
    child: std::process::Child,
    port: u16,
    _profile: tempfile::TempDir,
}

impl OwnChrome {
    fn start() -> OwnChrome {
        OwnChrome::start_at("about:blank")
    }

    fn start_at(url: &str) -> OwnChrome {
        let program = match web::browser_override() {
            Some(path) => path,
            None => find_browser(&qracer_adapter_web::WebAdapterConfig::default())
                .expect("Chrome for the connect test"),
        };
        let profile = tempfile::Builder::new()
            .prefix("qracer-test-own-chrome-")
            .tempdir()
            .unwrap();
        let mut command = std::process::Command::new(program);
        command
            .arg("--headless=new")
            .arg("--remote-debugging-port=0")
            .arg(format!("--user-data-dir={}", profile.path().display()))
            .args(["--no-first-run", "--use-mock-keychain", url])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        let child = command.spawn().unwrap();
        let port_file = profile.path().join("DevToolsActivePort");
        let deadline = Instant::now() + Duration::from_secs(20);
        let port = loop {
            if let Some(port) = std::fs::read_to_string(&port_file)
                .ok()
                .and_then(|t| t.lines().next().and_then(|l| l.trim().parse().ok()))
            {
                break port;
            }
            assert!(Instant::now() < deadline, "test Chrome did not start");
            std::thread::sleep(Duration::from_millis(50));
        };
        OwnChrome {
            child,
            port,
            _profile: profile,
        }
    }

    fn alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }
}

impl Drop for OwnChrome {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            // SAFETY: killpg on the group this test created.
            unsafe {
                libc::killpg(self.child.id() as libc::pid_t, libc::SIGKILL);
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Harm if it fails: a button a person cannot press (covered, or never
/// reached by the pointer) is reported as pressed by human input.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn human_input_moves_presses_and_types_like_a_person() {
    if !web::enabled("human_input_moves_presses_and_types_like_a_person") {
        return;
    }
    let _serial = web::SERIAL.lock().await;
    let base = web::serve_fixtures();
    let mut session = Session::open(config(json!({})), &base).await;
    let info = session.adapter.describe();
    assert_eq!(info.capabilities.default_input, InputMode::Human);
    let root = session.snapshot().await;

    let add = must(&root, "button", "Add item").element;
    let pressed = session
        .act_as(add, ActionOp::Press, None, InputMode::Human)
        .await
        .unwrap();
    assert_eq!(pressed.input_path, Some(InputMode::Human));
    assert_eq!(pressed.input_class, InputClass::TargetedInput);
    let kinds: Vec<&str> = pressed.detail["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["type"].as_str().unwrap())
        .collect();
    assert!(kinds.len() > 2, "{kinds:?}");
    assert!(kinds[..kinds.len() - 2].iter().all(|k| *k == "mouseMoved"));
    assert_eq!(&kinds[kinds.len() - 2..], ["mousePressed", "mouseReleased"]);
    let root = session.snapshot().await;
    assert!(has_text(&root, "Item 1"), "list item after a human press");
    assert!(
        must(&root, "button", "Add item")
            .states
            .contains(&"focused".to_owned()),
        "a pointer press focuses the button, a click() does not"
    );

    let covered = must(&root, "button", "Covered").element;
    let error = session
        .act_as(covered, ActionOp::Press, None, InputMode::Human)
        .await
        .unwrap_err();
    assert_eq!(reason(&error), "covered");

    let done = must(&root, "checkbox", "Done").element;
    session
        .act_as(done, ActionOp::Toggle, None, InputMode::Human)
        .await
        .unwrap();
    let title = must(&root, "textbox", "Title").element;
    session
        .act_as(title, ActionOp::Focus, None, InputMode::Human)
        .await
        .unwrap();
    let typed = session
        .act_as(
            title,
            ActionOp::TypeText,
            Some("hi there"),
            InputMode::Human,
        )
        .await
        .unwrap();
    assert_eq!(typed.input_path, Some(InputMode::Human));
    let inserted = session
        .act_as(title, ActionOp::TypeText, Some("!"), InputMode::Semantic)
        .await
        .unwrap();
    assert_eq!(inserted.input_path, Some(InputMode::Semantic));
    let root = session.snapshot().await;
    assert!(
        must(&root, "checkbox", "Done")
            .states
            .contains(&"checked".to_owned())
    );
    assert_eq!(
        must(&root, "textbox", "Title").value.as_deref(),
        Some("hi there!")
    );
    session.cleanup().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connect_mode_closes_only_its_own_tab() {
    if !web::enabled("connect_mode_closes_only_its_own_tab") {
        return;
    }
    let _serial = web::SERIAL.lock().await;
    let base = web::serve_fixtures();
    let mut chrome = OwnChrome::start();
    let cdp = format!("http://127.0.0.1:{}", chrome.port);
    let mut session = Session::open(
        json!({"mode": "connect", "cdp_url": cdp}),
        &format!("{base}?connect"),
    )
    .await;
    assert_eq!(session.state["mode"], "connect");
    assert!(session.state.get("profile").is_none());
    let caps = session.adapter.describe().capabilities;
    assert!(caps.actions[&ActionOp::Click].needs_foreground);
    assert!(caps.actions[&ActionOp::Key].needs_foreground);
    assert!(!caps.actions[&ActionOp::Press].needs_foreground);
    let tab = session.state["tab"].as_str().unwrap().to_owned();
    assert!(web::http_get(chrome.port, "/json/list").contains(&tab));

    let root = session.snapshot().await;
    let add = must(&root, "button", "Add item").element;
    let pressed = session.act(add, ActionOp::Press, None).await.unwrap();
    assert!(!pressed.foreground_switched);
    // The adapter itself refuses foreground actions under the strict policy
    // (the core checks first, but the adapter must not rely on it).
    for op in [ActionOp::Click, ActionOp::Key] {
        let error = session.act(add, op, Some("Enter")).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::FocusRequired, "{op:?}: {error:?}");
    }

    let released = session.cleanup().await;
    assert!(
        released.iter().any(|r| r == &format!("tab {tab}")),
        "{released:?}"
    );
    assert!(
        released.iter().any(|r| r.starts_with("connection to ")),
        "{released:?}"
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while web::http_get(chrome.port, "/json/list").contains(&tab) {
        assert!(
            Instant::now() < deadline,
            "the session's tab was not closed"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        chrome.alive(),
        "connect cleanup must not end the user's browser"
    );
    assert!(web::http_get(chrome.port, "/json/version").contains("Browser"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connect_mode_attaches_to_an_open_page_and_leaves_it_open() {
    if !web::enabled("connect_mode_attaches_to_an_open_page_and_leaves_it_open") {
        return;
    }
    let _serial = web::SERIAL.lock().await;
    let base = web::serve_fixtures();
    let page_url = format!("{base}?existing");
    let mut chrome = OwnChrome::start_at(&page_url);
    let cdp = format!("http://127.0.0.1:{}", chrome.port);
    let deadline = Instant::now() + Duration::from_secs(10);
    while !web::http_get(chrome.port, "/json/list").contains("?existing") {
        assert!(Instant::now() < deadline, "the page did not open");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let before = web::http_get(chrome.port, "/json/list");

    let missing = WebAdapter::new("web", json!({"mode": "connect", "cdp_url": cdp}))
        .unwrap()
        .prepare(PrepareRequest {
            session: SessionContext {
                id: SessionId::generate(),
                feature_id: None,
                scene_id: None,
            },
            target: json!({"attach": format!("{base}?nothing")}),
        })
        .await
        .unwrap_err();
    assert_eq!(missing.details["reason"], "no_matching_page", "{missing:?}");

    let mut session = Session::open(
        json!({"mode": "connect", "cdp_url": cdp}),
        &format!("attach={base}?exist"),
    )
    .await;
    assert_eq!(session.state["attached"], true);
    let tab = session.state["tab"].as_str().unwrap().to_owned();
    assert!(before.contains(&tab), "{before}");

    let root = session.snapshot().await;
    let add = must(&root, "button", "Add item").element;
    session.act(add, ActionOp::Press, None).await.unwrap();
    let root = session.snapshot().await;
    assert!(has_text(&root, "Item 1"), "list item after press");

    let released = session.cleanup().await;
    assert!(
        released
            .iter()
            .any(|r| r == &format!("page {tab} (attached; left open)")),
        "{released:?}"
    );
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(web::http_get(chrome.port, "/json/list").contains(&tab));
    assert!(chrome.alive());
}

#[tokio::test]
async fn attach_needs_connect_mode() {
    let adapter = WebAdapter::new("web", json!({})).unwrap();
    let error = adapter
        .prepare(PrepareRequest {
            session: SessionContext {
                id: SessionId::generate(),
                feature_id: None,
                scene_id: None,
            },
            target: json!("attach=http://127.0.0.1/"),
        })
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidArgs);
}

#[tokio::test]
async fn prepare_needs_a_url_and_a_reachable_page() {
    // No browser is started for a bad target, so this runs without the gate.
    let adapter = WebAdapter::new("web", json!({})).unwrap();
    let context = SessionContext {
        id: SessionId::generate(),
        feature_id: None,
        scene_id: None,
    };
    let error = adapter
        .prepare(PrepareRequest {
            session: context,
            target: json!("example.com"),
        })
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidArgs);
}

/// Temporary profiles of qracer-launched browsers in the temp directory.
fn profiles() -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = std::fs::read_dir(std::env::temp_dir())
        .unwrap()
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|path| {
            path.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("qracer-chrome-"))
        })
        .collect();
    found.sort();
    found
}

#[tokio::test]
async fn unreachable_page_fails_prepare_without_leaving_a_browser() {
    if !web::enabled("unreachable_page_fails_prepare_without_leaving_a_browser") {
        return;
    }
    let _serial = web::SERIAL.lock().await;
    // A port nothing listens on.
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let before = profiles();
    let adapter = WebAdapter::new("web", config(json!({}))).unwrap();
    let error = adapter
        .prepare(PrepareRequest {
            session: SessionContext {
                id: SessionId::generate(),
                feature_id: None,
                scene_id: None,
            },
            target: json!(format!("http://127.0.0.1:{port}/")),
        })
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::AdapterFailed, "{error:?}");
    assert_eq!(error.details["reason"], "navigation_failed", "{error:?}");
    let left = web::wait_no_processes("qracer-chrome-", Duration::from_secs(5));
    assert!(
        left.is_empty(),
        "Chrome left after a failed prepare: {left}"
    );
    assert_eq!(profiles(), before, "a failed prepare left its profile");
}

#[tokio::test]
async fn frames_outside_the_snapshot_do_not_use_the_node_budget() {
    if !web::enabled("frames_outside_the_snapshot_do_not_use_the_node_budget") {
        return;
    }
    let _serial = web::SERIAL.lock().await;
    let base = web::serve_fixtures();
    let mut session = Session::open(config(json!({})), &format!("{base}hidden-frame.html")).await;
    // Let both frames load.
    let deadline = Instant::now() + Duration::from_secs(10);
    let full = loop {
        let full = session.snapshot_limited(None).await;
        if has_text(&full.root, "Second inner page") || Instant::now() > deadline {
            break full;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert!(!full.truncated);
    assert!(
        has_text(&full.root, "Second inner page"),
        "{:#?}",
        full.root
    );
    assert!(
        find(&full.root, "RootWebArea", "Inner page").is_none(),
        "the frame of the undisplayed iframe is not in the snapshot"
    );
    // Exactly as many nodes as the snapshot shows: the hidden frame's
    // document must not take any of them.
    let exact = session
        .snapshot_limited(Some(full.root.count() as u32))
        .await;
    assert!(!exact.truncated, "{:#?}", exact.root);
    assert_eq!(exact.root.count(), full.root.count());
    let notes = session.adapter.take_diagnostics().unwrap_or_default();
    assert!(
        notes
            .to_string()
            .contains("its iframe element is not in the snapshot"),
        "{notes:#}"
    );
    session.cleanup().await;
    assert_browser_gone(&session.state);
}

/// A local HTTPS server with a freshly made self-signed certificate
/// (`openssl` and `python3` from PATH); killed on drop.
struct SelfSignedServer {
    child: std::process::Child,
    port: u16,
    _dir: tempfile::TempDir,
}

impl SelfSignedServer {
    fn start() -> SelfSignedServer {
        use std::io::BufRead;
        let dir = tempfile::tempdir().unwrap();
        let status = std::process::Command::new("openssl")
            .args([
                "req",
                "-x509",
                "-newkey",
                "rsa:2048",
                "-nodes",
                "-days",
                "2",
                "-subj",
                "/CN=127.0.0.1",
                "-addext",
                "subjectAltName=IP:127.0.0.1",
                "-keyout",
                "key.pem",
                "-out",
                "cert.pem",
            ])
            .current_dir(dir.path())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .expect("this test needs openssl on PATH");
        assert!(status.success(), "openssl failed");
        std::fs::write(
            dir.path().join("index.html"),
            "<title>secure</title><h1>secure</h1>",
        )
        .unwrap();
        let script = "import http.server, ssl, sys\n\
            srv = http.server.HTTPServer(('127.0.0.1', 0), http.server.SimpleHTTPRequestHandler)\n\
            ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)\n\
            ctx.load_cert_chain('cert.pem', 'key.pem')\n\
            srv.socket = ctx.wrap_socket(srv.socket, server_side=True)\n\
            print(srv.server_address[1], flush=True)\n\
            srv.serve_forever()\n";
        let mut child = std::process::Command::new("python3")
            .args(["-c", script])
            .current_dir(dir.path())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("this test needs python3 on PATH");
        let mut line = String::new();
        std::io::BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let port = line.trim().parse().expect("server port");
        SelfSignedServer {
            child,
            port,
            _dir: dir,
        }
    }
}

impl Drop for SelfSignedServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[tokio::test]
async fn pages_with_invalid_certificates_are_not_loaded() {
    if !web::enabled("pages_with_invalid_certificates_are_not_loaded") {
        return;
    }
    let _serial = web::SERIAL.lock().await;
    let server = SelfSignedServer::start();
    let before = profiles();
    let adapter = WebAdapter::new("web", config(json!({}))).unwrap();
    let result = adapter
        .prepare(PrepareRequest {
            session: SessionContext {
                id: SessionId::generate(),
                feature_id: None,
                scene_id: None,
            },
            target: json!(format!("https://127.0.0.1:{}/", server.port)),
        })
        .await;
    let error = match result {
        Ok(prepared) => {
            adapter
                .cleanup(CleanupRequest {
                    session: SessionContext {
                        id: SessionId::generate(),
                        feature_id: None,
                        scene_id: None,
                    },
                    state: prepared.state,
                })
                .await
                .unwrap();
            panic!("a self-signed certificate was accepted: certificate errors are being ignored");
        }
        Err(error) => error,
    };
    assert_eq!(error.code, ErrorCode::AdapterFailed, "{error:?}");
    assert_eq!(reason(&error), "navigation_failed", "{error:?}");
    assert!(error.message.contains("CERT"), "{error:?}");
    let left = web::wait_no_processes("qracer-chrome-", Duration::from_secs(5));
    assert!(left.is_empty(), "Chrome left: {left}");
    assert_eq!(profiles(), before);
}

#[cfg(target_os = "macos")]
mod owner {
    use qracer_adapter_macos::guard;
    use qracer_adapter_macos::policy::Reading;
    use serde_json::{Value, json};

    pub struct Mark {
        front: String,
        reading: Reading,
    }

    fn front() -> String {
        let out = std::process::Command::new("lsappinfo")
            .arg("front")
            .output()
            .expect("lsappinfo front");
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    pub fn mark() -> Mark {
        assert!(
            guard::coverage().is_some(),
            "the input watch needs Accessibility for the test binary"
        );
        Mark {
            front: front(),
            reading: guard::read(None, None),
        }
    }

    pub fn check(before: &Mark) -> Value {
        let after = mark();
        let delta = |b: Option<u64>, a: Option<u64>| a.unwrap().saturating_sub(b.unwrap());
        let global = delta(before.reading.global_events, after.reading.global_events);
        let owner = delta(
            before.reading.other_pointer_events,
            after.reading.other_pointer_events,
        );
        let (bx, by) = before.reading.pointer.unwrap();
        let (ax, ay) = after.reading.pointer.unwrap();
        let moved = (ax - bx).hypot(ay - by);
        let evidence = json!({
            "front_before": before.front,
            "front_after": after.front,
            "global_input_events": global,
            "pointer_moved_px": moved,
            "owner_pointer_events": owner,
            "input_watch": guard::coverage(),
        });
        assert_eq!(before.front, after.front, "{evidence}");
        assert_eq!(global, 0, "{evidence}");
        assert!(moved <= 1.0 || owner > 0, "{evidence}");
        evidence
    }
}

#[cfg(not(target_os = "macos"))]
mod owner {
    pub struct Mark;

    pub fn mark() -> Mark {
        Mark
    }

    pub fn check(_before: &Mark) -> serde_json::Value {
        serde_json::Value::Null
    }
}

async fn wait_text(session: &mut Session, text: &str) -> Node {
    let started = Instant::now();
    loop {
        let root = session.snapshot().await;
        if has_text(&root, text) || started.elapsed() > Duration::from_secs(3) {
            assert!(
                has_text(&root, text),
                "no text {text:?} in {}",
                serde_json::to_string(&root).unwrap()
            );
            return root;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pointer_actions_reach_only_the_tab_and_leave_the_owner_alone() {
    if !web::enabled("pointer_actions_reach_only_the_tab_and_leave_the_owner_alone") {
        return;
    }
    let _serial = web::SERIAL.lock().await;
    let base = web::serve_fixtures();
    let mut session = Session::open(config(json!({})), &format!("{base}pad.html")).await;
    let caps = session.adapter.describe().capabilities;
    for op in [
        ActionOp::Click,
        ActionOp::DoubleClick,
        ActionOp::RightClick,
        ActionOp::Hover,
        ActionOp::Drag,
        ActionOp::Scroll,
    ] {
        let declared = caps.actions[&op];
        assert!(declared.point && !declared.needs_foreground, "{op:?}");
        assert_eq!(declared.input_class, InputClass::TargetedInput);
    }
    let root = session.snapshot().await;
    let pad = must(&root, "button", "Pad").element;
    let shots = tempfile::tempdir().unwrap();
    let shot = session
        .shot_full(None, &shots.path().join("full.png"))
        .await;
    let window = shot.window.expect("a viewport shot has the viewport frame");
    let scale = shot.scale.expect("a viewport shot has a scale");
    let (width, _) = png_size(&shot.path);
    assert_eq!(
        scale, 1.0,
        "headless Chromium draws one pixel per CSS pixel"
    );
    assert!(f64::from(width) >= window.w);
    assert_eq!((window.x, window.y), (0.0, 0.0));
    assert!(shot.region.is_none());
    let current = session
        .adapter
        .window(WindowRequest {
            session: session.context.clone(),
            state: session.state.clone(),
        })
        .await
        .unwrap();
    assert_eq!(current, Some(window));
    let element_shot = session
        .shot_full(Some(pad), &shots.path().join("pad.png"))
        .await;
    let region = element_shot.region.expect("an element shot has its region");
    assert_eq!(
        (region.x, region.y, region.w, region.h),
        (20.0, 20.0, 300.0, 120.0)
    );
    assert_eq!(element_shot.window, Some(window));

    let at = |px: f64, py: f64| ActTarget::Point {
        point: ShotPointTarget {
            x: px / scale,
            y: py / scale,
            window,
            window_id: None,
        },
    };
    let mark = owner::mark();
    let mut outcomes = Vec::new();
    for (op, px, py, to, expected) in [
        (ActionOp::Hover, 170.0, 80.0, None, "Pad: hover"),
        (ActionOp::Click, 170.0, 80.0, None, "Pad: click 1"),
        (
            ActionOp::DoubleClick,
            170.0,
            80.0,
            None,
            "Pad: double click",
        ),
        (ActionOp::RightClick, 170.0, 80.0, None, "Pad: right click"),
        (
            ActionOp::Drag,
            60.0,
            60.0,
            Some(WindowPoint { x: 200.0, y: 100.0 }),
            "Pad: drag 1 to 200,100",
        ),
    ] {
        let outcome = session
            .act_on(at(px * scale, py * scale), op, to, None)
            .await
            .unwrap_or_else(|e| panic!("{op:?}: {e:?}"));
        assert_eq!(outcome.input_class, InputClass::TargetedInput);
        assert!(!outcome.foreground_switched);
        assert_eq!(outcome.detail["at"]["x"], px);
        wait_text(&mut session, expected).await;
        outcomes.push(json!({"op": op, "detail": outcome.detail}));
    }
    let scrolled = session
        .act_on(
            at(170.0 * scale, 210.0 * scale),
            ActionOp::Scroll,
            None,
            Some(ScrollBy::Delta { dx: 0.0, dy: 300.0 }),
        )
        .await
        .unwrap();
    assert_eq!(scrolled.detail["scroll"]["dy"], 300.0);
    wait_text(&mut session, "Pad: scroll 300").await;
    let clicked = session
        .act_on(
            ActTarget::Element { element: pad },
            ActionOp::RightClick,
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(clicked.detail["at"]["x"], 170.0);
    let root = wait_text(&mut session, "Pad: right click").await;

    let outside = session
        .act_on(
            at((window.w + 5.0) * scale, 10.0),
            ActionOp::Click,
            None,
            None,
        )
        .await
        .unwrap_err();
    assert_eq!(reason(&outside), "point_outside_window", "{outside:?}");
    let far = must(&root, "button", "Far").element;
    session
        .act(far, ActionOp::ScrollIntoView, None)
        .await
        .unwrap();
    let moved = session
        .act_on(at(170.0 * scale, 80.0 * scale), ActionOp::Click, None, None)
        .await
        .unwrap_err();
    assert_eq!(
        (moved.code, reason(&moved)),
        (ErrorCode::StaleRef, "window_moved"),
        "{moved:?}"
    );
    let evidence = owner::check(&mark);
    eprintln!(
        "qracer-evidence {}",
        json!({"owner": evidence, "shot": {"scale": scale, "window": window, "region": region}, "outcomes": outcomes})
    );
    session.cleanup().await;
    assert_browser_gone(&session.state);
}

/// Harm if it fails: a long multi-line document, a single-line field or a
/// formatted editor is edited in the wrong place, a password is read, the
/// clipboard is used, or a guess is made among several places.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn text_is_selected_and_replaced_by_context_without_the_clipboard() {
    if !web::enabled("text_is_selected_and_replaced_by_context_without_the_clipboard") {
        return;
    }
    let _serial = web::SERIAL.lock().await;
    let base = web::serve_fixtures();
    let mut session = Session::open(config(json!({})), &format!("{base}text.html")).await;
    let root = session.snapshot().await;
    let notes = must(&root, "textbox", "Notes").element;
    let line = must(&root, "textbox", "Line").element;
    let secret = must(&root, "textbox", "Secret").element;
    let rich = must(&root, "textbox", "Rich").element;
    let capabilities = session.adapter.describe().capabilities;
    assert_eq!(
        capabilities.actions[&ActionOp::SelectText].input_class,
        InputClass::Semantic
    );
    assert_eq!(
        capabilities.actions[&ActionOp::ReplaceText].input_class,
        InputClass::TargetedInput
    );

    let with = "새 값\n둘째 줄 🎉";
    let value = json!({"text": "old07", "prefix": "값=", "suffix": ";\n줄 08", "with": with});
    let replaced = session
        .act(notes, ActionOp::ReplaceText, Some(&value.to_string()))
        .await
        .unwrap();
    eprintln!("semantic replace timing: {}", replaced.detail["timing_ms"]);
    assert_eq!(replaced.input_path, Some(InputMode::Semantic));
    assert_eq!(replaced.detail["text_delivery"], "Input.insertText");
    assert_eq!(replaced.detail["read_back"], "matched");
    assert_eq!(
        replaced.verification.as_ref().map(|v| v.basis.clone()),
        Some(vec!["value_read_back".to_owned()])
    );
    let shown = replaced.detail.to_string();
    for secret in ["한글", "old07", "새 값", "🎉"] {
        assert!(!shown.contains(secret), "{shown}");
    }
    // The new text is there exactly once, right after its prefix.
    let check = json!({"text": with, "prefix": "값=", "suffix": ";\n줄 08"});
    session
        .act(notes, ActionOp::SelectText, Some(&check.to_string()))
        .await
        .unwrap();

    let typed = session
        .act_as(
            notes,
            ActionOp::ReplaceText,
            Some(&json!({"text": "old03", "prefix": "값=", "with": "사람 입력\n다음"}).to_string()),
            InputMode::Human,
        )
        .await
        .unwrap();
    eprintln!("keyboard replace timing: {}", typed.detail["timing_ms"]);
    assert_eq!(typed.detail["text_delivery"], "keyboard");
    assert_eq!(typed.input_path, Some(InputMode::Semantic));
    assert_eq!(typed.fallback_reason.as_deref(), Some("selection_by_dom"));
    assert!(typed.detail.get("events").is_none());

    let refused = |error: Error, wanted: &str| {
        assert_eq!(reason(&error), wanted, "{error:?}");
        assert_eq!(error.details["action_dispatched"], false, "{error:?}");
        let shown = format!("{} {}", error.message, error.details);
        for secret in ["old", "synthetic-secret", "한글", "👩"] {
            assert!(!shown.contains(secret), "{wanted}: {shown}");
        }
    };
    for (element, value, wanted) in [
        (line, json!({"text": "old", "with": "x"}), "ambiguous_match"),
        (
            line,
            json!({"text": "old", "prefix": "; 값=", "with": "a\nb"}),
            "newline_in_single_line",
        ),
        (line, json!({"text": "none", "with": "x"}), "no_match"),
        (
            secret,
            json!({"text": "secret", "with": "x"}),
            "secure_field",
        ),
        (
            notes,
            json!({"text": "👩", "prefix": "확인 ", "suffix": "\u{200d}💻 값=old10", "with": "x"}),
            "splits_character",
        ),
    ] {
        let error = session
            .act(element, ActionOp::ReplaceText, Some(&value.to_string()))
            .await
            .unwrap_err();
        refused(error, wanted);
    }
    let error = session
        .adapter
        .act(ActRequest {
            session: session.context.clone(),
            state: session.state.clone(),
            generation: session.generation,
            target: ActTarget::Element { element: line },
            op: ActionOp::ReplaceText,
            value: Some(json!({"text": "old", "prefix": "; 값=", "with": "x"}).to_string()),
            focus_policy: FocusPolicy::Strict,
            to: None,
            scroll: None,
            input: InputMode::Human,
            fallback: false,
            observe_effect: true,
        })
        .await
        .unwrap_err();
    assert_eq!(reason(&error), "human_path_unavailable");

    let rich_value = json!({"text": "old", "prefix": "👩‍💻 값=", "with": "새것"});
    let edited = session
        .act(rich, ActionOp::ReplaceText, Some(&rich_value.to_string()))
        .await
        .unwrap();
    assert_eq!(edited.detail["selection"], "dom_range");
    let across = json!({"text": "값=old;\n둘째", "prefix": "굵게 "});
    session
        .act(rich, ActionOp::SelectText, Some(&across.to_string()))
        .await
        .unwrap();
    let after = json!({"text": "새것", "prefix": "👩‍💻 값=", "suffix": ";"});
    session
        .act(rich, ActionOp::SelectText, Some(&after.to_string()))
        .await
        .unwrap();
    // The same word in the first paragraph was left alone.
    let untouched = json!({"text": "old", "prefix": "굵게 값=", "suffix": ";\n둘째"});
    session
        .act(rich, ActionOp::SelectText, Some(&untouched.to_string()))
        .await
        .unwrap();

    let root = session.snapshot().await;
    assert!(
        has_text(&root, "Clipboard events: 0"),
        "the clipboard was used"
    );
    session.cleanup().await;
}

/// Harm if it fails: a batch reorders, drops or merges its entries, or its
/// waits do not hold, so the page ends in a state no single step produced.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_batch_clicks_waits_and_types_in_order() {
    if !web::enabled("a_batch_clicks_waits_and_types_in_order") {
        return;
    }
    let _serial = web::SERIAL.lock().await;
    let base = web::serve_fixtures();
    let mut session = Session::open(config(json!({})), &base).await;
    assert_eq!(
        session.adapter.describe().capabilities.batch,
        qracer_core::adapter::Support::Supported
    );
    let root = session.snapshot().await;
    let add = must(&root, "button", "Add item").element;
    let title = must(&root, "textbox", "Title").element;
    let act = |element: u32, op: ActionOp, value: Option<&str>| BatchItem::Act {
        target: ActTarget::Element { element },
        op,
        value: value.map(str::to_owned),
        scroll: None,
        input: InputMode::Human,
    };
    let items = vec![
        act(add, ActionOp::Click, None),
        BatchItem::Wait { ms: 120 },
        act(add, ActionOp::Click, None),
        BatchItem::Wait { ms: 120 },
        act(add, ActionOp::Click, None),
        act(title, ActionOp::Click, None),
        act(title, ActionOp::TypeText, Some("abc")),
    ];
    let outcome = session
        .adapter
        .act_batch(ActBatchRequest {
            session: session.context.clone(),
            state: session.state.clone(),
            generation: session.generation,
            items,
            focus_policy: FocusPolicy::Strict,
            fallback: true,
        })
        .await
        .unwrap_or_else(|e| panic!("batch failed: {e:?}"));
    assert_eq!(qracer_core::batch::dispatched_count(&outcome.steps), 5);
    let statuses: Vec<StepStatus> = outcome.steps.iter().map(|s| s.status).collect();
    assert_eq!(
        statuses,
        [
            StepStatus::Dispatched,
            StepStatus::Waited,
            StepStatus::Dispatched,
            StepStatus::Waited,
            StepStatus::Dispatched,
            StepStatus::Dispatched,
            StepStatus::Dispatched,
        ]
    );
    for pair in outcome.steps.windows(2) {
        assert!(pair[0].ended_ms <= pair[1].started_ms, "{pair:?}");
    }
    for wait in [&outcome.steps[1], &outcome.steps[3]] {
        assert!(wait.ended_ms - wait.started_ms >= 120, "{wait:?}");
    }
    assert!(
        outcome.steps[2].started_ms - outcome.steps[0].ended_ms >= 120,
        "the wait holds between the clicks"
    );
    if let Some(state) = outcome.state.clone() {
        session.state = state;
    }
    let root = session.snapshot().await;
    for item in ["Item 1", "Item 2", "Item 3"] {
        assert!(has_text(&root, item), "{item} after the batch");
    }
    assert!(!has_text(&root, "Item 4"));
    assert_eq!(
        must(&root, "textbox", "Title").value.as_deref(),
        Some("abc")
    );
    session.cleanup().await;
}

/// Harm if it fails: a key the browser cannot press, placed first or after
/// other entries, leaves the clicks before it sent or the batch "maybe
/// sent".
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_batch_with_a_bad_key_sends_nothing() {
    if !web::enabled("a_batch_with_a_bad_key_sends_nothing") {
        return;
    }
    let _serial = web::SERIAL.lock().await;
    let base = web::serve_fixtures();
    let mut session = Session::open(config(json!({})), &base).await;
    let root = session.snapshot().await;
    let add = must(&root, "button", "Add item").element;
    let title = must(&root, "textbox", "Title").element;
    let click = BatchItem::Act {
        target: ActTarget::Element { element: add },
        op: ActionOp::Click,
        value: None,
        scroll: None,
        input: InputMode::Human,
    };
    let bad_key = BatchItem::Act {
        target: ActTarget::Element { element: title },
        op: ActionOp::Key,
        value: Some("Hyper+a".into()),
        scroll: None,
        input: InputMode::Human,
    };
    for index in [0, 2] {
        let mut items = vec![click.clone(), BatchItem::Wait { ms: 50 }, click.clone()];
        items.insert(index, bad_key.clone());
        let error = session
            .adapter
            .act_batch(ActBatchRequest {
                session: session.context.clone(),
                state: session.state.clone(),
                generation: session.generation,
                items,
                focus_policy: FocusPolicy::Strict,
                fallback: true,
            })
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidArgs, "{error:?}");
        assert_eq!(error.details["index"], index);
        assert_eq!(error.details["action_dispatched"], false);
    }
    let root = session.snapshot().await;
    assert!(!has_text(&root, "Item 1"), "no click was sent");
    session.cleanup().await;
}
