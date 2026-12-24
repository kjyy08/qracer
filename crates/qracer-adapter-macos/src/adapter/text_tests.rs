//! `select-text` and `replace-text` through the real dispatcher on the fake
//! AX transport. The fake field behaves like a text view: a write of
//! `AXSelectedText` replaces the selected range and leaves the caret after it.

use super::entry_tests::Harness;
use super::*;

const FIELD: u32 = 4;
/// The fake node behind `FIELD` (`e4` is the fourth element, index 3).
const NODE: usize = FIELD as usize - 1;

/// More than 500 characters over many lines, with Hangul, a ZWJ emoji and
/// repeated words, so only the context tells the places apart.
fn long_text() -> String {
    (0..24)
        .map(|i| format!("줄 {i:02}: 한글 조합 확인 👩‍💻 값=old{i:02};\n"))
        .collect()
}

fn utf16(text: &str) -> usize {
    text.encode_utf16().count()
}

struct Run {
    result: Step<(Value, ActivationEffect)>,
    value: Option<String>,
    range: Option<(isize, isize)>,
    writes: Vec<String>,
}

/// One text action on the fake field: what the field holds and is, and the
/// request.
struct Ask {
    role: &'static str,
    content: String,
    op: ActionOp,
    value: serde_json::Value,
    toolkit: Toolkit,
    input: InputMode,
    setup: fn(&mut ax::fake::State),
}

impl Ask {
    /// An AppKit field and a semantic request.
    fn new(role: &'static str, content: String, op: ActionOp, value: serde_json::Value) -> Self {
        Ask {
            role,
            content,
            op,
            value,
            toolkit: Toolkit::AppKit,
            input: InputMode::Semantic,
            setup: |_| {},
        }
    }
    fn toolkit(self, toolkit: Toolkit) -> Self {
        Ask { toolkit, ..self }
    }
    fn input(self, input: InputMode) -> Self {
        Ask { input, ..self }
    }
    fn setup(self, setup: fn(&mut ax::fake::State)) -> Self {
        Ask { setup, ..self }
    }
}

/// Puts the content in the field, runs the request and returns what
/// happened. Writes made while setting up are not counted.
async fn run(f: &Harness, ask: Ask) -> Run {
    let Ask {
        role,
        content,
        op,
        value,
        toolkit,
        input,
        setup,
    } = ask;
    let key = f.adapter.key;
    ax::run(
        Duration::from_secs(20),
        "text action on the fake field",
        move |world| {
            ax::fake::with(|state| {
                state.put_text(NODE, "AXRole", role);
                state.put_text(NODE, "AXValue", &content);
                // Cases share the fake; each starts as a plain field.
                state.put_text(NODE, "AXSubrole", "");
                state.selection_needs_focus = false;
                setup(state);
                state.writes.clear();
            })
            .unwrap();
            let value = value.to_string();
            let result = act_sync(
                world,
                key,
                1,
                FIELD,
                op,
                Some(&value),
                None,
                std::process::id() as i32,
                toolkit,
                input,
                None,
                None,
            );
            let el = world.element(key, 1, FIELD).unwrap();
            let after = ax::text_attribute(&el, "AXValue").unwrap();
            let range = ax::range_attribute(&el, "AXSelectedTextRange");
            let writes = ax::fake::with(|state| state.writes.clone()).unwrap();
            Run {
                result,
                value: after,
                range,
                writes,
            }
        },
    )
    .await
    .unwrap()
}

/// reason, role, value, toolkit, setup
type Case = (
    &'static str,
    &'static str,
    serde_json::Value,
    Toolkit,
    fn(&mut ax::fake::State),
);

fn refused(run: &Run) -> Error {
    match &run.result {
        Err(Failure::Other(error)) => error.clone(),
        other => panic!("expected a refusal, got {other:?}"),
    }
}

fn shown(error: &Error) -> String {
    format!("{} {}", error.message, error.details)
}

/// Harm if it fails: a long multi-line document with Hangul and emoji is
/// edited in the wrong place, or the edit is reported without being read
/// back, or the document's text leaks into the evidence.
#[tokio::test]
async fn semantic_replace_edits_only_the_named_place_in_long_multiline_text() {
    let f = Harness::new(Some(1), None, false).await;
    let content = long_text();
    assert!(
        content.chars().count() >= 500,
        "{}",
        content.chars().count()
    );
    let with = "새 값\n둘째 줄 🎉";
    let done = run(
        &f,
        Ask::new(
            "AXTextArea",
            content.clone(),
            ActionOp::ReplaceText,
            json!({"text": "old07", "prefix": "값=", "suffix": ";\n줄 08", "with": with}),
        ),
    )
    .await;
    let (detail, window) = done.result.unwrap();
    assert!(window.used.is_none() && window.steady.is_none());
    let at = content.find("old07").unwrap();
    let expected = format!("{}{with}{}", &content[..at], &content[at + 5..]);
    assert_eq!(done.value.as_deref(), Some(expected.as_str()));
    assert_eq!(detail["read_back"], "matched");
    assert_eq!(detail["text_delivery"], "AXSelectedText");
    assert_eq!(detail["selection"], "accessibility_range");
    assert_eq!(detail["range_utf16"]["start"], utf16(&content[..at]));
    assert_eq!(detail["range_utf16"]["length"], 5);
    for phase in ["select", "input", "verify"] {
        assert!(detail["timing_ms"][phase].is_u64(), "{detail}");
    }
    let detail = detail.to_string();
    for secret in ["한글", "old07", "새 값", "🎉"] {
        assert!(!detail.contains(secret), "{detail}");
    }
    let field = |name: &str| format!("set:{NODE}:{name}");
    assert_eq!(
        done.writes,
        vec![
            field("AXFocused"),
            field("AXSelectedTextRange"),
            field("AXSelectedText"),
        ],
        "the text is written once, after the selection"
    );
    assert_eq!(
        done.range,
        Some((utf16(&content[..at]) as isize + utf16(with) as isize, 0))
    );
}

/// Harm if it fails: a partial selection lands on a neighbouring copy of the
/// same word, or selecting changes the text.
#[tokio::test]
async fn select_text_selects_the_middle_copy_and_changes_nothing() {
    let f = Harness::new(Some(1), None, false).await;
    let content = "값=old; 값=old; 값=old;".to_owned();
    let done = run(
        &f,
        Ask::new(
            "AXTextArea",
            content.clone(),
            ActionOp::SelectText,
            json!({"text": "old", "prefix": "; 값=", "suffix": "; 값"}),
        ),
    )
    .await;
    let (detail, _) = done.result.unwrap();
    assert_eq!(detail["read_back"], "matched");
    assert_eq!(done.value.as_deref(), Some(content.as_str()));
    assert_eq!(done.range, Some((9, 3)));
    assert!(!done.writes.iter().any(|w| w.ends_with(":AXSelectedText")));
    assert!(!done.writes.iter().any(|w| w.starts_with("input:")));
}

/// Harm if it fails: a guess edits one of several places, a password is read,
/// Return submits a single-line form, or Flutter receives a selection it never
/// applies. Each case must stop before the field is selected or written.
#[tokio::test]
async fn ambiguous_missing_secret_and_unsafe_requests_are_refused_before_input() {
    let f = Harness::new(Some(1), None, false).await;
    let content = long_text();
    let cases: [Case; 6] = [
        (
            "ambiguous_match",
            "AXTextArea",
            json!({"text": "old0", "with": "x"}),
            Toolkit::AppKit,
            |_| {},
        ),
        (
            "no_match",
            "AXTextArea",
            json!({"text": "old99", "with": "x"}),
            Toolkit::AppKit,
            |_| {},
        ),
        (
            "secure_field",
            "AXTextField",
            json!({"text": "old07", "with": "x"}),
            Toolkit::AppKit,
            |state| state.put_text(NODE, "AXSubrole", "AXSecureTextField"),
        ),
        (
            "newline_in_single_line",
            "AXTextField",
            json!({"text": "old07", "with": "a\nb"}),
            Toolkit::AppKit,
            |_| {},
        ),
        (
            "ax_selection_not_app_state",
            "AXTextArea",
            json!({"text": "old07", "with": "x"}),
            Toolkit::Flutter,
            |_| {},
        ),
        (
            "splits_character",
            "AXTextArea",
            json!({"text": "👩", "prefix": "확인 ", "suffix": "\u{200d}💻 값=old07", "with": "x"}),
            Toolkit::AppKit,
            |_| {},
        ),
    ];
    for (reason, role, value, toolkit, setup) in cases {
        let done = run(
            &f,
            Ask::new(role, content.clone(), ActionOp::ReplaceText, value)
                .toolkit(toolkit)
                .setup(setup),
        )
        .await;
        let error = refused(&done);
        assert_eq!(error.details["reason"], reason, "{error:?}");
        assert_eq!(error.details["action_dispatched"], false, "{reason}");
        assert_eq!(done.value.as_deref(), Some(content.as_str()), "{reason}");
        // Only the focus may have moved, and only once the place was found.
        let allowed: &[String] = if reason == "splits_character" {
            &[format!("set:{NODE}:AXFocused")]
        } else {
            &[]
        };
        assert_eq!(done.writes, allowed, "{reason}");
        let shown = shown(&error);
        for secret in ["한글", "old", "👩"] {
            assert!(!shown.contains(secret), "{reason}: {shown}");
        }
    }
    // A Tab key leaves many multi-line views too, so the human path refuses
    // it in any field; the semantic path writes the tab as text.
    let tab = json!({"text": "old07", "prefix": "값=", "with": "a\tb"});
    let done = run(
        &f,
        Ask::new(
            "AXTextArea",
            content.clone(),
            ActionOp::ReplaceText,
            tab.clone(),
        )
        .input(InputMode::Human),
    )
    .await;
    let error = refused(&done);
    assert_eq!(error.details["reason"], "tab_moves_focus", "{error:?}");
    assert_eq!(error.details["action_dispatched"], false);
    assert!(done.writes.is_empty(), "{:?}", done.writes);
    let typed = run(
        &f,
        Ask::new("AXTextArea", content, ActionOp::ReplaceText, tab),
    )
    .await;
    typed.result.unwrap();
}

/// Harm if it fails: an app that took the write but shows another value is
/// reported as edited, or the text is written a second time.
#[tokio::test]
async fn unconfirmed_semantic_write_is_reported_dispatched_and_never_resent() {
    let f = Harness::new(Some(1), None, false).await;
    let content = long_text();
    let done = run(
        &f,
        Ask::new(
            "AXTextArea",
            content.clone(),
            ActionOp::ReplaceText,
            json!({"text": "old07", "prefix": "값=", "with": "비밀값"}),
        )
        .setup(|state| state.ignore_selected_text = true),
    )
    .await;
    let error = refused(&done);
    assert_eq!(error.details["reason"], "text_not_verified");
    assert_eq!(error.details["action_dispatched"], true);
    assert_eq!(error.details["retry"], "observe_only");
    assert_eq!(error.details["value_unchanged"], true);
    assert_eq!(
        done.writes
            .iter()
            .filter(|w| w.ends_with(":AXSelectedText"))
            .count(),
        1
    );
    let shown = shown(&error);
    assert!(
        !shown.contains("비밀값") && !shown.contains("old07"),
        "{shown}"
    );
}

/// Harm if it fails: keyboard text that may have partly arrived is retried,
/// or the key events (which spell the text) are kept in the error.
#[tokio::test]
async fn unconfirmed_keyboard_input_is_not_retried_and_keeps_no_key_events() {
    let f = Harness::new(Some(1), None, false).await;
    let done = run(
        &f,
        Ask::new(
            "AXTextArea",
            long_text(),
            ActionOp::ReplaceText,
            json!({"text": "old07", "prefix": "값=", "with": "s3cret"}),
        )
        .input(InputMode::Human),
    )
    .await;
    let error = refused(&done);
    assert_eq!(error.details["reason"], "text_not_verified");
    assert_eq!(error.details["action_dispatched"], true);
    assert_eq!(error.details["text_delivery"], "keyboard");
    assert!(error.details.get("events").is_none(), "{}", error.details);
    assert_eq!(
        done.writes.iter().filter(|w| *w == "input:text").count(),
        1,
        "{:?}",
        done.writes
    );
    assert!(!done.writes.iter().any(|w| w.ends_with(":AXSelectedText")));
    assert!(!shown(&error).contains("s3cret"));
}

/// Harm if it fails: a reference from an older snapshot edits whatever now
/// sits at that index.
#[tokio::test]
async fn an_old_reference_is_refused_before_the_field_is_read() {
    let f = Harness::new(Some(1), None, false).await;
    let key = f.adapter.key;
    let result = ax::run(Duration::from_secs(2), "stale text action", move |world| {
        act_sync(
            world,
            key,
            7,
            FIELD,
            ActionOp::ReplaceText,
            Some(r#"{"text":"a","with":"b"}"#),
            None,
            std::process::id() as i32,
            Toolkit::AppKit,
            InputMode::Semantic,
            None,
            None,
        )
        .map(|_| ())
    })
    .await
    .unwrap();
    match result {
        Err(Failure::Other(error)) => assert_eq!(error.code, ErrorCode::StaleRef),
        other => panic!("an old reference was used: {other:?}"),
    }
    assert!(f.stats().await.0.is_empty());
}

/// Harm if it fails: a single-line AppKit field, which takes a selection only
/// while it is being edited, is refused as unsupported, or its ambiguity is
/// hidden behind that refusal (found on the live text fixture).
#[tokio::test]
async fn a_field_that_takes_a_selection_only_when_focused_is_focused_first() {
    let f = Harness::new(Some(1), None, false).await;
    let content = "값=old; 값=old;".to_owned();
    let editing = |state: &mut ax::fake::State| state.selection_needs_focus = true;
    let ambiguous = run(
        &f,
        Ask::new(
            "AXTextField",
            content.clone(),
            ActionOp::ReplaceText,
            json!({"text": "old", "with": "x"}),
        )
        .setup(editing),
    )
    .await;
    assert_eq!(refused(&ambiguous).details["reason"], "ambiguous_match");
    assert!(ambiguous.writes.is_empty(), "{:?}", ambiguous.writes);
    let done = run(
        &f,
        Ask::new(
            "AXTextField",
            content,
            ActionOp::ReplaceText,
            json!({"text": "old", "prefix": "; 값=", "with": "new"}),
        )
        .setup(editing),
    )
    .await;
    done.result.unwrap();
    assert_eq!(done.value.as_deref(), Some("값=old; 값=new;"));
}

/// Harm if it fails: keyboard `replace-text` drops the pre-focus baseline from
/// `act_on` or omits `window_order_samples` when `text::verify` fails with
/// `text_not_verified`.
#[tokio::test]
async fn keyboard_replace_text_preserves_baseline_and_reports_samples_on_text_not_verified() {
    let f = Harness::new(Some(1), None, false).await;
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

    ax::run(Duration::from_secs(2), "setup replace-text field", |_| {
        ax::fake::with(|state| {
            state.put_text(NODE, "AXRole", "AXTextArea");
            state.put_text(NODE, "AXSubrole", "");
            state.put_text(NODE, "AXValue", "값=old; 값=keep;");
            state.typing_target = None;
        })
        .unwrap();
    })
    .await
    .unwrap();

    let _readings = crate::guard::test_input::Readings::queue([below.clone(), raised.clone()]);
    let _samples = crate::guard::test_input::WindowOrderSamples::queue([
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
            target: ActTarget::Element { element: FIELD },
            op: ActionOp::ReplaceText,
            value: Some(json!({"text": "old", "prefix": "값=", "with": "s3cret"}).to_string()),
            focus_policy: qracer_core::adapter::FocusPolicy::Strict,
            to: None,
            scroll: None,
            input: InputMode::Human,
            fallback: true,
            observe_effect: true,
        })
        .await
        .unwrap_err();
    assert_eq!(error.details["reason"], "text_not_verified", "{error:?}");
    assert_eq!(error.details["text_delivery"], "keyboard");
    assert!(!shown(&error).contains("s3cret"));
    let samples = error.details["window_order_samples"]
        .as_array()
        .expect("replace-text text_not_verified must carry window_order_samples");
    assert_eq!(samples[0]["stage"], "after_focus", "{samples:?}");
    assert_eq!(samples[0]["window_raised"], true, "{samples:?}");
    assert_eq!(samples[0]["overtaken_frontmost_windows"], json!([300]));
    assert_eq!(samples[0]["raised_target_windows"], json!([1001]));
}
