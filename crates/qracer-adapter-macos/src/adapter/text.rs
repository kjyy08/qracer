//! `select-text` and `replace-text`: the range is set through accessibility
//! and read back before anything goes into it, and the field must hold the
//! expected text afterwards. Nothing is ever sent twice. Neither the result
//! nor an error carries the field's content; key events are left out because
//! their key codes spell the typed text.

use objc2_core_foundation::CFEqual;
use qracer_core::text_edit::{TextEdit, TextRange, refusal, splice};

use super::*;

#[allow(clippy::too_many_arguments)]
pub(super) fn run(
    el: &CFRetained<AXUIElement>,
    what: &str,
    op: ActionOp,
    value: Option<&str>,
    pid: i32,
    toolkit: Toolkit,
    input: InputMode,
    app_frontmost: bool,
    synthetic_active: Option<input::Window>,
    tracker: Option<crate::activation::ActivationTracker>,
    window_order_baseline: Option<WindowOrderBaseline>,
) -> Step<(Value, ActivationEffect)> {
    let edit = TextEdit::parse(op, value)?;
    let text = |name: &str| ax::text_attribute(el, name).map_err(ax_step(what));
    if text("AXSubrole")?.as_deref() == Some("AXSecureTextField") {
        return Err(refuse(
            what,
            "secure_field",
            "a password field's text is not read or edited by context",
        ));
    }
    if !toolkit.ax_text_reaches_app() {
        return Err(refuse(
            what,
            "ax_selection_not_app_state",
            "this app does not take a selection set through accessibility",
        ));
    }
    let single_line = matches!(
        text("AXRole")?.as_deref(),
        Some("AXTextField" | "AXComboBox")
    );
    let keyboard = input == InputMode::Human;
    if let Some(with) = &edit.with {
        if single_line && with.contains('\n') {
            return Err(refuse(
                what,
                "newline_in_single_line",
                "a single-line field takes no line break; Return would submit it",
            ));
        }
        // Tab moves the focus out of a single-line field and out of many
        // multi-line views and editors too.
        if keyboard && with.contains('\t') {
            return Err(refuse(
                what,
                "tab_moves_focus",
                "Tab would leave the field; use --input semantic",
            ));
        }
    }
    let started = Instant::now();
    // A missing or repeated place is refused before the field is focused.
    find(el, what, &edit)?;
    let focused = has_focus(el, pid) || (set_focus(el, what)? && has_focus(el, pid));
    if !focused {
        return Err(refuse(
            what,
            "not_focused",
            "the element did not take the app's keyboard focus",
        ));
    }
    // An AppKit text field takes a selection only while it is being edited,
    // so what can be set is asked once it has the focus.
    if !ax::settable(el, "AXSelectedTextRange").map_err(ax_step(what))? {
        return Err(refuse(
            what,
            "selection_unsupported",
            "the element takes no text selection",
        ));
    }
    if edit.with.is_some()
        && !keyboard
        && !ax::settable(el, "AXSelectedText").map_err(ax_step(what))?
    {
        return Err(refuse(
            what,
            "selection_unsupported",
            "the selected text cannot be set; use --input human",
        ));
    }
    // Focusing may change the text, so the place is looked up again.
    let (content, range) = find(el, what, &edit)?;
    if splits_character(&content, range) {
        return Err(refuse(
            what,
            "splits_character",
            "the range would cut through an emoji or a composed character",
        ));
    }
    select(el, what, &edit, range)?;
    let select_ms = started.elapsed().as_millis();
    let mut detail = json!({
        "selection": "accessibility_range",
        "range_utf16": {"start": range.start, "length": range.len},
    });
    let Some(with) = &edit.with else {
        detail["verified"] = json!(true);
        detail["read_back"] = json!("matched");
        detail["timing_ms"] = json!({"select": select_ms});
        return Ok((
            detail,
            ActivationEffect::unchanged(if app_frontmost {
                None
            } else {
                synthetic_active
            }),
        ));
    };
    let expected = splice(&content, range, with);
    let sending = Instant::now();
    let mut activation = ActivationEffect::unchanged(if app_frontmost {
        None
    } else {
        synthetic_active
    });
    if keyboard {
        let chord = with.is_empty().then(|| keys::parse("Delete")).transpose()?;
        let (sent, effect) = post_keys_with_baseline(KeyDelivery {
            el,
            what,
            op: if with.is_empty() {
                ActionOp::Key
            } else {
                ActionOp::TypeText
            },
            text: with,
            chord: chord.as_ref(),
            pid,
            toolkit,
            app_frontmost,
            input: InputMode::Human,
            confirm: TextConfirm::CallerVerifiesFocused,
            synthetic_active,
            tracker,
            window_order_baseline,
        })
        .map_err(without_events)?;
        activation = effect;
        detail["text_delivery"] = json!("keyboard");
        for field in [
            "input_source",
            "synthetic_activation",
            "window_order_samples",
        ] {
            if !sent[field].is_null() {
                detail[field] = sent[field].clone();
            }
        }
    } else {
        detail["text_delivery"] = json!("AXSelectedText");
        // An error here may follow a partial write, so it is verified too.
        // The write is refused like posted keys while a person uses the app.
        if let Err(code) =
            ax_write(|| ax::set_attribute(el, "AXSelectedText", &CFString::from_str(with)))?
        {
            detail["ax_error"] = json!(code);
        }
    }
    let input_ms = sending.elapsed().as_millis();
    let verifying = Instant::now();
    verify(el, &content, &expected, &detail)?;
    detail["verified"] = json!(true);
    detail["read_back"] = json!("matched");
    detail["timing_ms"] = json!({
        "select": select_ms,
        "input": input_ms,
        "verify": verifying.elapsed().as_millis(),
    });
    Ok((detail, activation))
}

fn refuse(what: &str, reason: &str, why: &str) -> Failure {
    Failure::Other(refusal(reason, &format!("{what}: {why}")))
}

fn find(el: &AXUIElement, what: &str, edit: &TextEdit) -> Step<(String, TextRange)> {
    let Some(content) = ax::text_attribute(el, "AXValue").map_err(ax_step(what))? else {
        return Err(refuse(
            what,
            "selection_unsupported",
            "the element reports no text",
        ));
    };
    let range = edit.locate(&content)?;
    Ok((content, range))
}

/// Whether keys sent to the app would land in `el`.
fn has_focus(el: &CFRetained<AXUIElement>, pid: i32) -> bool {
    match ax::element_attribute(&ax::application(pid), "AXFocusedUIElement") {
        Ok(Some(focused)) => CFEqual(Some(&focused), Some(el)),
        _ => ax::bool_attribute(el, "AXFocused").ok().flatten() == Some(true),
    }
}

fn splits_character(content: &str, range: TextRange) -> bool {
    let string = CFString::from_str(content);
    let length = string.length();
    [range.start, range.start + range.len]
        .into_iter()
        .map(|at| at as isize)
        .any(|at| {
            // SAFETY: the index is inside the string.
            at > 0
                && at < length
                && unsafe { string.range_of_composed_characters_at_index(at) }.location != at
        })
}

/// Sets the range and waits until the app reports exactly that text selected.
fn select(el: &AXUIElement, what: &str, edit: &TextEdit, range: TextRange) -> Step<()> {
    let wanted = (range.start as isize, range.len as isize);
    // Setting the selection changes the app: refused while a person uses it,
    // and once tried the action counts as sent.
    let applied = ax_write(|| ax::set_range(el, "AXSelectedTextRange", wanted))?.is_ok() && {
        let deadline = Instant::now() + TYPED_VALUE_WAIT;
        loop {
            let selected = ax::range_attribute(el, "AXSelectedTextRange") == Some(wanted)
                && (range.len == 0
                    || ax::text_attribute(el, "AXSelectedText")
                        .ok()
                        .flatten()
                        .as_deref()
                        == Some(edit.text.as_str()));
            if selected || Instant::now() >= deadline {
                break selected;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    if applied {
        Ok(())
    } else {
        Err(refuse(
            what,
            "selection_not_applied",
            "the app did not report the wanted text as selected, so nothing was typed",
        ))
    }
}

/// Waits while the field is still changing; a long text arrives over time.
fn verify(el: &AXUIElement, before: &str, expected: &str, sent: &Value) -> Step<()> {
    let limit = Instant::now() + Duration::from_secs(10);
    let mut deadline = Instant::now() + TYPED_VALUE_WAIT;
    let mut last = None;
    loop {
        let after = ax::text_attribute(el, "AXValue").ok().flatten();
        if after.as_deref() == Some(expected) {
            return Ok(());
        }
        if after != last {
            deadline = (Instant::now() + TYPED_VALUE_WAIT).min(limit);
            last = after;
        }
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let mut error = input::dispatch_failure(
        Error::adapter_failed(
            "the field does not hold the expected text after input; observe it, do not resend",
        ),
        true,
    );
    error.details["reason"] = json!("text_not_verified");
    error.details["value_unchanged"] = json!(last.as_deref() == Some(before));
    error.details["text_delivery"] = sent["text_delivery"].clone();
    if let Some(code) = sent.get("ax_error") {
        error.details["ax_error"] = code.clone();
    }
    if let Some(samples) = sent.get("window_order_samples") {
        error.details["window_order_samples"] = samples.clone();
    }
    Err(Failure::Other(error))
}

fn without_events(failure: Failure) -> Failure {
    match failure {
        Failure::Other(mut error) => {
            if let Some(details) = error.details.as_object_mut() {
                details.remove("events");
            }
            Failure::Other(error)
        }
        other => other,
    }
}
