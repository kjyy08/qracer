//! The Windows adapter against its Win32 fixture program. Runs only with
//! QRACER_WINDOWS_TESTS=1 from an interactive desktop session (see
//! tests/support/windows.rs); otherwise each test prints a SKIPPED line.
//! The resource measurement also needs QRACER_WINDOWS_SOAK=1.
//!
//! Every test launches and closes its own copy of the fixture, checks that
//! the foreground window's process did not change, and never sends global
//! input or switches the foreground (actions that would are only checked
//! to be refused).

#![cfg(windows)]

#[path = "../../../tests/support/windows.rs"]
mod support;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use qracer_adapter_windows::WindowsAdapter;
use qracer_core::adapter::{
    ActOutcome, ActRequest, ActTarget, ActionOp, Adapter, CleanupRequest, FocusPolicy, InputClass,
    Node, PrepareOutcome, PrepareRequest, SessionContext, ShotRequest, Snapshot, SnapshotRequest,
};
use qracer_core::session::SessionId;
use qracer_core::{Error, ErrorCode};
use serde_json::{Value, json};

const EXAMPLE: &str = "qracer-windows-fixture";
const TITLE: &str = "qracer fixture";

struct Session {
    adapter: WindowsAdapter,
    context: SessionContext,
    state: Value,
    generation: u64,
}

impl Session {
    fn new(config: Value) -> Session {
        Session {
            adapter: WindowsAdapter::new("windows", config).unwrap(),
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

    /// Snapshots until `check` holds (posted messages and UIA events land
    /// a little later than the call that caused them), at most 5 s.
    async fn snapshot_until(&mut self, what: &str, check: impl Fn(&Node) -> bool) -> Node {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let root = self.snapshot().await;
            if check(&root) {
                return root;
            }
            assert!(Instant::now() < deadline, "never saw {what} in {root:#?}");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    async fn act_with(
        &self,
        element: u32,
        op: ActionOp,
        value: Option<&str>,
        focus_policy: FocusPolicy,
    ) -> Result<ActOutcome, Error> {
        self.adapter
            .act(ActRequest {
                session: self.context.clone(),
                state: self.state.clone(),
                generation: self.generation,
                target: ActTarget::Element { element },
                op,
                value: value.map(str::to_owned),
                focus_policy,
                to: None,
                scroll: None,
                input: qracer_core::adapter::InputMode::Semantic,
                fallback: true,
                observe_effect: true,
            })
            .await
    }

    async fn act(
        &self,
        element: u32,
        op: ActionOp,
        value: Option<&str>,
    ) -> Result<ActOutcome, Error> {
        self.act_with(element, op, value, FocusPolicy::Strict).await
    }

    async fn shot(&self, element: Option<u32>, dest: PathBuf) -> Result<PathBuf, Error> {
        self.adapter
            .screenshot(ShotRequest {
                allow_system_capture: false,
                session: self.context.clone(),
                state: self.state.clone(),
                element,
                dest,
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
    find(root, role, name).unwrap_or_else(|| panic!("no {role} {name:?} in {root:#?}"))
}

/// The node whose children include the first node with `role` and `name`.
fn container_of<'a>(root: &'a Node, role: &str, name: &str) -> Option<&'a Node> {
    let mut found = None;
    root.walk(&mut |node| {
        if found.is_none()
            && node
                .children
                .iter()
                .any(|child| child.role == role && child.name.as_deref() == Some(name))
        {
            found = Some(node);
        }
    });
    found
}

fn reason(error: &Error) -> &str {
    error.details["reason"].as_str().unwrap_or_default()
}

fn launch_target(exe: &Path, extra: &[&str]) -> Value {
    let mut args = vec!["--exit-after-secs".to_owned(), "300".to_owned()];
    args.extend(extra.iter().map(|a| (*a).to_owned()));
    json!({"exe": exe.display().to_string(), "launch": true, "args": args})
}

fn screenshot_note(notes: &Value) -> Value {
    notes["notes"]
        .as_array()
        .and_then(|n| n.iter().rev().find_map(|n| n.get("screenshot").cloned()))
        .unwrap_or_else(|| panic!("no screenshot note in {notes:#}"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fixture_session_reads_acts_captures_and_closes() {
    if !support::enabled("fixture_session_reads_acts_captures_and_closes") {
        return;
    }
    let _serial = support::SERIAL.lock().await;
    let exe = support::fixture_exe(EXAMPLE);
    let _guard = support::KillFixtureOnDrop(exe.clone());
    let front = support::foreground_pid();
    let dir = tempfile::tempdir().unwrap();

    let mut session = Session::new(json!({}));
    let prepared = session.prepare(launch_target(&exe, &[])).await.unwrap();
    assert_eq!(prepared.target.identity, format!("{EXAMPLE}.exe"));
    assert_eq!(prepared.state["launched"], true);
    let pid = prepared.state["pid"].as_u64().unwrap() as u32;
    assert_eq!(support::fixture_pids(&exe), vec![pid]);
    assert_eq!(prepared.owned.len(), 1);
    assert_eq!(prepared.owned[0].pid, pid);
    assert!(!prepared.owned[0].group);
    support::assert_foreground(front, "after prepare");

    // One window: it is the root. Nodes carry the UIA identifiers.
    let root = session.snapshot().await;
    assert_eq!(root.role, "window", "{root:#?}");
    assert_eq!(root.name.as_deref(), Some(TITLE));
    must(&root, "text", "Items: 0");
    let add = must(&root, "button", "Add item");
    assert_eq!(add.platform.as_ref().unwrap()["control_type"], 50000);
    assert!(
        add.platform.as_ref().unwrap()["patterns"]
            .as_array()
            .unwrap()
            .contains(&json!("invoke")),
        "{add:#?}"
    );
    // press on a classic Win32 button activates its window: the node says
    // so, and the strict policy refuses it before anything is sent.
    assert_eq!(
        add.platform.as_ref().unwrap()["needs_foreground"],
        json!(["press"]),
        "{add:#?}"
    );
    let add = add.element;
    let title_node = must(&root, "textbox", "Title");
    assert!(
        title_node
            .platform
            .as_ref()
            .unwrap()
            .get("needs_foreground")
            .is_none(),
        "{title_node:#?}"
    );
    let title = title_node.element;
    let done = must(&root, "checkbox", "Done").element;
    let level = must(&root, "slider", "Level").clone();
    // A list box's items are in the tree (a collapsed combo box's are not).
    let small = must(&root, "listitem", "Small");
    assert!(small.states.contains(&"selected".to_owned()), "{small:#?}");
    let medium = must(&root, "listitem", "Medium");
    assert!(
        !medium.states.contains(&"selected".to_owned()),
        "{medium:#?}"
    );
    let size = container_of(&root, "listitem", "Medium")
        .unwrap_or_else(|| panic!("no list holds Medium in {root:#?}"));
    assert_eq!(size.role, "list", "{size:#?}");
    let size = size.element;

    let refused = session.act(add, ActionOp::Press, None).await.unwrap_err();
    assert_eq!(refused.code, ErrorCode::FocusRequired, "{refused:?}");
    assert_eq!(reason(&refused), "activates_window", "{refused:?}");
    assert_eq!(refused.details["class_name"], "Button", "{refused:?}");
    assert_eq!(refused.details["needs_foreground"], true, "{refused:?}");
    support::assert_foreground(front, "after the refused press");

    // Semantic actions through UIA patterns. After each, the adapter has
    // watched the foreground for a while (Invoke and others may act after
    // the call returned) and reports no switch; the test checks the same.
    let set = session
        .act(title, ActionOp::SetValue, Some("hello"))
        .await
        .unwrap();
    assert_eq!(set.input_class, InputClass::Semantic);
    assert!(!set.foreground_switched, "{set:?}");
    support::assert_foreground(front, "after set-value");
    let toggled = session.act(done, ActionOp::Toggle, None).await.unwrap();
    assert_eq!(toggled.detail["pattern"], "Toggle", "{toggled:?}");
    assert!(!toggled.foreground_switched, "{toggled:?}");
    support::assert_foreground(front, "after toggle");
    let raised = session
        .act(level.element, ActionOp::Increment, None)
        .await
        .unwrap();
    assert_eq!(raised.input_class, InputClass::Semantic);
    assert!(!raised.foreground_switched, "{raised:?}");
    support::assert_foreground(front, "after increment");
    // select names the item below the element, as on macOS and the web.
    let selected = session
        .act(size, ActionOp::Select, Some("Medium"))
        .await
        .unwrap();
    assert_eq!(selected.input_class, InputClass::Semantic);
    assert_eq!(selected.detail["pattern"], "SelectionItem");
    assert_eq!(selected.detail["selected"], "Medium");
    assert!(!selected.foreground_switched, "{selected:?}");
    support::assert_foreground(front, "after select in the list box");
    let missing = session
        .act(size, ActionOp::Select, Some("Huge"))
        .await
        .unwrap_err();
    assert_eq!(reason(&missing), "no_such_option", "{missing:?}");
    assert_eq!(
        missing.details["options"],
        json!(["Small", "Medium", "Large"]),
        "{missing:?}"
    );
    assert!(missing.details.get("hint").is_none(), "{missing:?}");

    // A ref of the previous snapshot is stale once a new one is taken.
    let root = session
        .snapshot_until("the title hello", |root| {
            find(root, "textbox", "Title").and_then(|t| t.value.as_deref()) == Some("hello")
        })
        .await;
    // The refused press did nothing.
    must(&root, "text", "Items: 0");
    let stale = session
        .adapter
        .act(ActRequest {
            session: session.context.clone(),
            state: session.state.clone(),
            generation: session.generation - 1,
            target: ActTarget::Element { element: add },
            op: ActionOp::Press,
            value: None,
            focus_policy: FocusPolicy::Strict,
            to: None,
            scroll: None,
            input: qracer_core::adapter::InputMode::Semantic,
            fallback: true,
            observe_effect: true,
        })
        .await
        .unwrap_err();
    assert_eq!(stale.code, ErrorCode::StaleRef, "{stale:?}");
    assert_eq!(reason(&stale), "old_generation");
    assert_eq!(
        must(&root, "textbox", "Title").value.as_deref(),
        Some("hello")
    );
    assert!(
        must(&root, "checkbox", "Done")
            .states
            .contains(&"checked".to_owned()),
        "{root:#?}"
    );
    assert_ne!(
        must(&root, "slider", "Level").value,
        level.value,
        "increment did not move the trackbar"
    );
    assert!(
        must(&root, "listitem", "Medium")
            .states
            .contains(&"selected".to_owned()),
        "{root:#?}"
    );
    assert!(
        !must(&root, "listitem", "Small")
            .states
            .contains(&"selected".to_owned()),
        "{root:#?}"
    );
    assert_eq!(
        must(&root, "combobox", "Color").value.as_deref(),
        Some("Red"),
        "{root:#?}"
    );

    // A collapsed combo box: its items are not in the tree, and select on
    // the combo box itself says to expand it first.
    let color = must(&root, "combobox", "Color");
    assert!(color.states.contains(&"collapsed".to_owned()), "{color:#?}");
    assert!(find(&root, "listitem", "Green").is_none(), "{root:#?}");
    let collapsed = session
        .act(color.element, ActionOp::Select, Some("Green"))
        .await
        .unwrap_err();
    assert_eq!(collapsed.code, ErrorCode::AdapterFailed, "{collapsed:?}");
    assert_eq!(reason(&collapsed), "no_such_option", "{collapsed:?}");
    assert!(
        collapsed.details["hint"]
            .as_str()
            .is_some_and(|hint| hint.contains("show-menu")),
        "{collapsed:?}"
    );
    assert!(collapsed.message.contains("show-menu"), "{collapsed:?}");

    // Expanded (ExpandCollapse, semantic), its items appear; one is selected.
    let expanded = session
        .act(color.element, ActionOp::ShowMenu, None)
        .await
        .unwrap();
    assert_eq!(expanded.input_class, InputClass::Semantic);
    assert_eq!(expanded.detail["pattern"], "ExpandCollapse", "{expanded:?}");
    assert!(!expanded.foreground_switched, "{expanded:?}");
    support::assert_foreground(front, "after expanding the combo box");
    let root = session
        .snapshot_until("the combo box's items", |root| {
            find(root, "listitem", "Green").is_some()
        })
        .await;
    // The list that holds the items: under the combo box or a window of its
    // own, depending on the UIA proxy; printed so a run shows which.
    let list = container_of(&root, "listitem", "Green")
        .unwrap_or_else(|| panic!("no list holds Green in {root:#?}"));
    let under_combo = find(&root, "combobox", "Color")
        .is_some_and(|c| container_of(c, "listitem", "Green").is_some());
    eprintln!(
        "OBSERVED open combo box list: role {}, under the combo box {under_combo}",
        list.role
    );
    let picked = session
        .act(list.element, ActionOp::Select, Some("Green"))
        .await
        .unwrap();
    assert_eq!(picked.input_class, InputClass::Semantic);
    assert_eq!(picked.detail["pattern"], "SelectionItem", "{picked:?}");
    assert_eq!(picked.detail["selected"], "Green", "{picked:?}");
    assert!(!picked.foreground_switched, "{picked:?}");
    support::assert_foreground(front, "after selecting in the combo box");
    // The list may stay open; Return posted to the combo box closes it and
    // keeps the selection (Escape would cancel it).
    let root = session.snapshot().await;
    let color = must(&root, "combobox", "Color");
    let still_open = color.states.contains(&"expanded".to_owned());
    eprintln!(
        "OBSERVED combo box after select: value {:?}, expanded {still_open}",
        color.value
    );
    if still_open {
        session
            .act(color.element, ActionOp::Key, Some("Return"))
            .await
            .unwrap();
        support::assert_foreground(front, "after Return on the combo box");
    }
    let root = session
        .snapshot_until("the combo box closed on Green", |root| {
            find(root, "combobox", "Color").is_some_and(|c| {
                c.value.as_deref() == Some("Green") && c.states.contains(&"collapsed".to_owned())
            })
        })
        .await;
    assert!(find(&root, "listitem", "Green").is_none(), "{root:#?}");

    // Characters and keys posted to the edit's window only.
    let title = must(&root, "textbox", "Title").element;
    let typed = session
        .act(title, ActionOp::TypeText, Some("!"))
        .await
        .unwrap();
    assert_eq!(typed.input_class, InputClass::TargetedInput);
    assert!(!typed.foreground_switched, "{typed:?}");
    support::assert_foreground(front, "after type-text");
    assert!(
        typed.detail["note"].as_str().unwrap().contains("WPF"),
        "{typed:?}"
    );
    let key = session
        .act(title, ActionOp::Key, Some("End"))
        .await
        .unwrap();
    assert_eq!(key.input_class, InputClass::TargetedInput);
    assert!(!key.foreground_switched, "{key:?}");
    support::assert_foreground(front, "after key");
    let chord = session
        .act(title, ActionOp::Key, Some("Ctrl+A"))
        .await
        .unwrap_err();
    assert_eq!(chord.code, ErrorCode::InvalidArgs, "{chord:?}");
    let root = session
        .snapshot_until("the posted character", |root| {
            find(root, "textbox", "Title")
                .and_then(|t| t.value.as_deref())
                .is_some_and(|v| v.contains('!') && v.contains("hello"))
        })
        .await;

    // An element that left the UI: its ref is stale, with the reason. The
    // title "remove" makes the program remove the button; until then a
    // press on it is refused (it would activate the window).
    let remove = must(&root, "button", "Remove me").element;
    let title = must(&root, "textbox", "Title").element;
    session
        .act(title, ActionOp::SetValue, Some("remove"))
        .await
        .unwrap();
    support::assert_foreground(front, "after set-value remove");
    let deadline = Instant::now() + Duration::from_secs(5);
    let gone = loop {
        tokio::time::sleep(Duration::from_millis(100)).await;
        match session.act(remove, ActionOp::Press, None).await {
            Err(error) if error.code == ErrorCode::FocusRequired => {
                assert!(Instant::now() < deadline, "the button was never removed")
            }
            Err(error) => break error,
            Ok(pressed) => panic!("a press on a Win32 button was not refused: {pressed:?}"),
        }
    };
    assert_eq!(gone.code, ErrorCode::StaleRef, "{gone:?}");
    assert_eq!(reason(&gone), "element_gone", "{gone:?}");
    let root = session.snapshot().await;
    assert!(find(&root, "button", "Remove me").is_none());

    // Actions that need the foreground are refused under the strict
    // policy by the adapter itself, before anything is touched.
    let add = must(&root, "button", "Add item").element;
    for (element, op) in [
        (root.element, ActionOp::Raise),
        (add, ActionOp::Focus),
        (add, ActionOp::Click),
        (add, ActionOp::DoubleClick),
        (add, ActionOp::RightClick),
        (add, ActionOp::Scroll),
    ] {
        let error = session.act(element, op, None).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::FocusRequired, "{op:?}: {error:?}");
    }
    // No UIA pattern for confirm and cancel on Windows.
    let error = session.act(add, ActionOp::Confirm, None).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::Unsupported, "{error:?}");
    let error = session.act(add, ActionOp::Hover, None).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::Unsupported, "{error:?}");
    // A pattern the element lacks is refused, never replaced by input.
    let error = session
        .act(add, ActionOp::Increment, None)
        .await
        .unwrap_err();
    assert_eq!(reason(&error), "not_supported_by_element", "{error:?}");
    assert_eq!(error.details["pattern"], "RangeValue", "{error:?}");

    // Screenshots: the window, then one element. The window is behind the
    // user's windows, so this is PrintWindow.
    let window_png = dir.path().join("window.png");
    session.shot(None, window_png.clone()).await.unwrap();
    let window_bytes = std::fs::read(&window_png).unwrap();
    assert!(window_bytes.starts_with(b"\x89PNG"));
    let note = screenshot_note(&session.adapter.take_diagnostics().unwrap_or_default());
    eprintln!("OBSERVED window screenshot: {note}");
    assert!(note["width"].as_u64().unwrap() >= 300, "{note}");
    assert!(note["dpi"].as_u64().unwrap() >= 96, "{note}");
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

    support::assert_foreground(front, "during the session");

    let released = session.cleanup().await;
    let text = released.join("\n");
    eprintln!("OBSERVED cleanup released: {released:?}");
    assert!(text.contains("UIA thread stopped"), "{text}");
    assert!(
        text.contains(&format!("pid {pid} launched by qracer: closed")),
        "{text}"
    );
    let left = support::wait_no_fixture(&exe, Duration::from_secs(5));
    assert!(left.is_empty(), "fixture still running: {left:?}");
    let after = session.snapshot_limited(None).await.unwrap_err();
    assert_eq!(after.code, ErrorCode::SessionNotFound);
    support::assert_foreground(front, "after cleanup");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attached_programs_are_left_running_and_an_exited_one_makes_refs_stale() {
    if !support::enabled("attached_programs_are_left_running_and_an_exited_one_makes_refs_stale") {
        return;
    }
    let _serial = support::SERIAL.lock().await;
    let exe = support::fixture_exe(EXAMPLE);
    let _guard = support::KillFixtureOnDrop(exe.clone());
    let front = support::foreground_pid();
    let title = format!("{TITLE} {}", std::process::id());

    let mut owner = Session::new(json!({}));
    let prepared = owner
        .prepare(launch_target(&exe, &["--title", &title]))
        .await
        .unwrap();
    let pid = prepared.state["pid"].as_u64().unwrap() as u32;

    // Other sessions attach by pid, by image path and by window title.
    for target in [
        json!({"pid": pid}),
        json!(format!("exe={}", exe.display())),
        json!(format!("window={title}")),
    ] {
        let mut attached = Session::new(json!({}));
        let outcome = attached.prepare(target.clone()).await.unwrap();
        assert_eq!(outcome.state["launched"], false, "{target}");
        assert_eq!(outcome.state["pid"], pid, "{target}");
        assert!(outcome.owned.is_empty(), "{target}");
        let root = attached.snapshot().await;
        must(&root, "button", "Add item");
        let released = attached.cleanup().await.join("\n");
        assert!(released.contains("attached, left running"), "{released}");
        assert_eq!(
            support::fixture_pids(&exe),
            vec![pid],
            "an attached program was closed"
        );
    }

    // The program goes away under the session: refs are stale, with a
    // reason.
    let root = owner.snapshot().await;
    let add = must(&root, "button", "Add item").element;
    support::kill(pid);
    assert!(support::wait_no_fixture(&exe, Duration::from_secs(5)).is_empty());
    let gone = owner.act(add, ActionOp::Press, None).await.unwrap_err();
    assert_eq!(gone.code, ErrorCode::StaleRef, "{gone:?}");
    assert_eq!(reason(&gone), "target_exited");
    let gone = owner.snapshot_limited(None).await.unwrap_err();
    assert_eq!(reason(&gone), "target_exited");
    let released = owner.cleanup().await.join("\n");
    assert!(released.contains("already exited"), "{released}");
    support::assert_foreground(front, "by the end of the test");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_targets_fail_without_launching_anything() {
    if !support::enabled("missing_targets_fail_without_launching_anything") {
        return;
    }
    let _serial = support::SERIAL.lock().await;
    let exe = support::fixture_exe(EXAMPLE);
    let mut session = Session::new(json!({}));
    let error = session.prepare(json!({"pid": 999_999})).await.unwrap_err();
    assert_eq!(reason(&error), "target_not_found", "{error:?}");
    let error = session
        .prepare(json!(format!("exe={}", exe.display())))
        .await
        .unwrap_err();
    assert_eq!(reason(&error), "target_not_found", "{error:?}");
    let error = session
        .prepare(json!("window=no such qracer window"))
        .await
        .unwrap_err();
    assert_eq!(reason(&error), "window_not_found", "{error:?}");
    let error = session
        .prepare(json!("exe=relative\\thing.exe"))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidArgs, "{error:?}");
    assert!(support::fixture_pids(&exe).is_empty());
}

/// A click on a minimized window is refused before anything is raised or
/// clicked, and so is a screenshot of it. (The click itself and the checks
/// after raising are not run live: they switch the foreground and send
/// global input. Those checks are unit-tested in policy.rs.)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_minimized_window_is_neither_clicked_nor_captured() {
    if !support::enabled("a_minimized_window_is_neither_clicked_nor_captured") {
        return;
    }
    let _serial = support::SERIAL.lock().await;
    let exe = support::fixture_exe(EXAMPLE);
    let _guard = support::KillFixtureOnDrop(exe.clone());
    let front = support::foreground_pid();
    let title = format!("{TITLE} min {}", std::process::id());
    let dir = tempfile::tempdir().unwrap();

    let mut session = Session::new(json!({}));
    let mut target = launch_target(&exe, &["--title", &title]);
    target["window"] = json!(title);
    let prepared = session.prepare(target).await.unwrap();
    let window = prepared.state["window"].as_str().unwrap();
    let hwnd = u64::from_str_radix(window.trim_start_matches("0x"), 16).unwrap();
    let root = session.snapshot().await;
    let add = must(&root, "button", "Add item").element;

    support::minimize_without_activation(hwnd);
    let refused = session
        .act_with(add, ActionOp::Click, None, FocusPolicy::AllowForeground)
        .await
        .unwrap_err();
    assert_eq!(reason(&refused), "window_minimized", "{refused:?}");
    assert_eq!(refused.details["clicked"], false);
    let shot = session
        .shot(None, dir.path().join("min.png"))
        .await
        .unwrap_err();
    assert_eq!(reason(&shot), "window_minimized", "{shot:?}");
    support::assert_foreground(front, "after a refused click");
    let root = session.snapshot().await;
    must(&root, "text", "Items: 0");

    let released = session.cleanup().await.join("\n");
    assert!(released.contains("launched by qracer"), "{released}");
    assert!(support::wait_no_fixture(&exe, Duration::from_secs(5)).is_empty());
    support::assert_foreground(front, "by the end of the test");
}

/// A program whose UI thread hangs inside a set-value (the fixture blocks
/// in the edit's change notification): the request returns within its limit, the session is marked abnormal and refuses further
/// work, and cleanup still ends the program and returns.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hung_program_bounds_the_request_and_marks_the_session_abnormal() {
    if !support::enabled("a_hung_program_bounds_the_request_and_marks_the_session_abnormal") {
        return;
    }
    let _serial = support::SERIAL.lock().await;
    let exe = support::fixture_exe(EXAMPLE);
    let _guard = support::KillFixtureOnDrop(exe.clone());
    let front = support::foreground_pid();

    let config = json!({
        "timeout_ms": 3000,
        "uia_transaction_timeout_ms": 1000,
        "snapshot_timeout_ms": 2000,
        "quit_timeout_ms": 1000,
    });
    let mut session = Session::new(config);
    let prepared = session
        .prepare(launch_target(&exe, &["--hang-ms", "20000"]))
        .await
        .unwrap();
    let pid = prepared.state["pid"].as_u64().unwrap() as u32;
    let root = session.snapshot().await;
    let title = must(&root, "textbox", "Title").element;

    // The set-value waits for the hung program (or returns, if the proxy
    // does not wait); either way every request returns within its limit.
    let started = Instant::now();
    let hanging = session.act(title, ActionOp::SetValue, Some("hang")).await;
    eprintln!(
        "OBSERVED set-value that hangs the program: {hanging:?} after {:?}",
        started.elapsed()
    );
    assert!(
        started.elapsed() < Duration::from_secs(6),
        "{:?}",
        started.elapsed()
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    let started = Instant::now();
    let next = session.act(title, ActionOp::SetValue, Some("again")).await;
    eprintln!(
        "OBSERVED set-value while the program hangs: {next:?} after {:?}",
        started.elapsed()
    );
    assert!(
        started.elapsed() < Duration::from_secs(6),
        "{:?}",
        started.elapsed()
    );
    let started = Instant::now();
    let snapshot = session.snapshot_limited(None).await;
    eprintln!(
        "OBSERVED snapshot while the program hangs: {:?} after {:?}",
        snapshot.as_ref().map(|s| s.root.count()),
        started.elapsed()
    );
    assert!(
        started.elapsed() < Duration::from_secs(6),
        "{:?}",
        started.elapsed()
    );
    assert!(
        hanging.is_err() || next.is_err() || snapshot.is_err(),
        "a hung program answered every request"
    );

    let started = Instant::now();
    let released = session.cleanup().await.join("\n");
    eprintln!(
        "OBSERVED cleanup of a hung program: {released} after {:?}",
        started.elapsed()
    );
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "{:?}",
        started.elapsed()
    );
    assert!(
        released.contains(&format!("pid {pid} launched by qracer")),
        "{released}"
    );
    assert!(support::wait_no_fixture(&exe, Duration::from_secs(5)).is_empty());
    support::assert_foreground(front, "by the end of the test");
}

/// Many snapshots and screenshots on one session, then many short
/// sessions, printing handles, GDI and USER objects, working set and
/// threads of this process (where the adapter runs) over time.
/// Observations only: nothing here decides whether anything leaks.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repeated_snapshots_shots_and_sessions_resource_observation() {
    let name = "repeated_snapshots_shots_and_sessions_resource_observation";
    if !support::enabled(name) || !support::soak_enabled(name) {
        return;
    }
    let rounds: usize = std::env::var("QRACER_WINDOWS_SOAK_ROUNDS")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(200);
    let _serial = support::SERIAL.lock().await;
    let exe = support::fixture_exe(EXAMPLE);
    let _guard = support::KillFixtureOnDrop(exe.clone());
    let front = support::foreground_pid();
    let dir = tempfile::tempdir().unwrap();
    let started = Instant::now();
    let mut rows = Vec::new();
    let sample = |phase: &str, round: usize, rows: &mut Vec<String>| {
        let r = support::own_resources().expect("own resources");
        rows.push(format!(
            "| {phase} | {round} | {:.0} | {} | {} | {} | {} | {} |",
            started.elapsed().as_secs_f64(),
            r.handles,
            r.gdi,
            r.user,
            r.rss_kib,
            r.threads
        ));
    };

    let mut session = Session::new(json!({}));
    let prepared = session.prepare(launch_target(&exe, &[])).await.unwrap();
    let pid = prepared.state["pid"].as_u64().unwrap() as u32;
    let fixture_before = support::resources(pid);
    sample("snapshot+shot", 0, &mut rows);
    for round in 1..=rounds {
        session.snapshot().await;
        let out = dir.path().join(format!("{round}.png"));
        session.shot(None, out.clone()).await.unwrap();
        std::fs::remove_file(&out).unwrap();
        let _ = session.adapter.take_diagnostics();
        if round % (rounds / 10).max(1) == 0 {
            sample("snapshot+shot", round, &mut rows);
        }
    }
    let fixture_after = support::resources(pid);

    // Sessions attached to the same program, each with its own UIA thread.
    let sessions = (rounds / 4).max(10);
    for round in 1..=sessions {
        let mut attached = Session::new(json!({}));
        attached.prepare(json!({"pid": pid})).await.unwrap();
        attached.snapshot().await;
        attached.cleanup().await;
        if round % (sessions / 5).max(1) == 0 {
            // The UIA threads end after cleanup returns.
            tokio::time::sleep(Duration::from_millis(200)).await;
            sample("attach+cleanup", round, &mut rows);
        }
    }
    session.cleanup().await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    sample("after cleanup", rounds, &mut rows);

    eprintln!(
        "SOAK test process pid {}, {rounds} rounds of snapshot + shot, {sessions} sessions",
        std::process::id()
    );
    eprintln!(
        "SOAK | phase | round | seconds | handles | GDI | USER | working set KiB | threads |"
    );
    eprintln!("SOAK |---|---|---|---|---|---|---|---|");
    for row in &rows {
        eprintln!("SOAK {row}");
    }
    eprintln!("SOAK fixture pid {pid} before: {fixture_before:?}");
    eprintln!("SOAK fixture pid {pid} after:  {fixture_after:?}");
    assert!(support::wait_no_fixture(&exe, Duration::from_secs(5)).is_empty());
    support::assert_foreground(front, "by the end of the test");
}
