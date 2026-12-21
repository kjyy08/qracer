//! Page-side checks and semantic actions, run with `Runtime.callFunctionOn`
//! on the element (`this`). The function returns `{ok, reason?, message?,
//! detail?}` by value.

use qracer_core::adapter::ActionOp;
use qracer_core::{Error, Result};
use serde_json::{Value, json};

use crate::refs::stale;

/// Arguments: `op` (an action name or `"shot"`), `value`.
pub const ELEMENT_FUNCTION: &str = r#"function(op, value) {
  const el = this;
  const fail = (reason, message, extra) => Object.assign({ok: false, reason, message}, extra || {});
  if (!el || !el.isConnected) return fail('detached', 'the element is no longer in the document');
  if (el.nodeType !== 1) return fail('not_element', 'the ref points at text, not at an element');
  const doc = el.ownerDocument;
  const win = doc.defaultView;
  const describe = (n) => {
    if (!n || n.nodeType !== 1) return String(n);
    let s = n.tagName.toLowerCase();
    if (n.id) s += '#' + n.id;
    const c = typeof n.className === 'string' ? n.className.trim().split(/\s+/).filter(Boolean).slice(0, 2) : [];
    if (c.length) s += '.' + c.join('.');
    return s;
  };
  const rendered = el.getClientRects().length > 0;
  if (op === 'scroll-into-view') {
    if (!rendered) return fail('hidden', 'the element is not rendered');
    el.scrollIntoView({block: 'center', inline: 'center'});
    const r = el.getBoundingClientRect();
    return {ok: true, detail: {rect: {x: r.x, y: r.y, width: r.width, height: r.height}}};
  }
  const visible = rendered && (el.checkVisibility ? el.checkVisibility({opacityProperty: true, visibilityProperty: true}) : true);
  const r0 = el.getBoundingClientRect();
  if (!visible) return fail('hidden', 'the element is not visible');
  if (r0.width < 1 || r0.height < 1) return fail('zero_size', 'the element has no area');
  if (op !== 'shot' && (el.matches(':disabled') || el.closest('[aria-disabled="true"]') || el.closest('[inert]'))) {
    return fail('disabled', 'the element is disabled');
  }
  if (el.scrollIntoViewIfNeeded) el.scrollIntoViewIfNeeded(true); else el.scrollIntoView({block: 'center', inline: 'center'});
  if (op === 'shot') return {ok: true, detail: {}};
  if (op !== 'focus') {
    const r = el.getBoundingClientRect();
    const x = r.left + r.width / 2, y = r.top + r.height / 2;
    if (x < 0 || y < 0 || x >= win.innerWidth || y >= win.innerHeight) {
      return fail('outside_viewport', 'the element could not be scrolled into view');
    }
    const root = el.getRootNode();
    const hit = (root.elementFromPoint ? root : doc).elementFromPoint(x, y);
    const label = hit && hit.closest ? hit.closest('label') : null;
    const reachable = hit === el || el.contains(hit) || (label !== null && label.control === el);
    if (!reachable) return fail('covered', 'the element is covered by ' + describe(hit), {covered_by: describe(hit)});
  }
  const tag = el.tagName;
  const fire = (type) => el.dispatchEvent(new win.Event(type, {bubbles: true}));
  const editable = () => {
    if (el.isContentEditable) return 'content';
    if (tag === 'TEXTAREA') return 'text';
    if (tag === 'INPUT') {
      const t = (el.type || 'text').toLowerCase();
      return ['checkbox', 'radio', 'file', 'button', 'submit', 'reset', 'image', 'hidden'].includes(t) ? null : 'text';
    }
    return null;
  };
  const focused = () => el.getRootNode().activeElement === el;
  switch (op) {
    case 'press':
      el.click();
      return {ok: true, detail: {}};
    case 'toggle': {
      const role = el.getAttribute('role');
      const native = tag === 'INPUT' && ['checkbox', 'radio'].includes((el.type || '').toLowerCase());
      if (!native && !['checkbox', 'switch', 'radio', 'menuitemcheckbox', 'menuitemradio'].includes(role)) {
        return fail('not_toggleable', 'the element is not a checkbox, radio button or switch');
      }
      el.click();
      return {ok: true, detail: {checked: native ? el.checked : el.getAttribute('aria-checked')}};
    }
    case 'toggle-target': {
      const role = el.getAttribute('role');
      const native = tag === 'INPUT' && ['checkbox', 'radio'].includes((el.type || '').toLowerCase());
      if (!native && !['checkbox', 'switch', 'radio', 'menuitemcheckbox', 'menuitemradio'].includes(role)) {
        return fail('not_toggleable', 'the element is not a checkbox, radio button or switch');
      }
      return {ok: true, detail: {}};
    }
    case 'focus':
      el.focus();
      if (!focused()) return fail('not_focusable', 'the element did not take focus');
      return {ok: true, detail: {}};
    case 'set-value': {
      const kind = editable();
      if (!kind) return fail('not_editable', 'the element is not a text field or editable element');
      if (el.readOnly) return fail('readonly', 'the element is read-only');
      if (kind === 'content') {
        el.textContent = value;
        el.dispatchEvent(new win.InputEvent('input', {bubbles: true}));
        return {ok: true, detail: {value: el.textContent}};
      }
      const proto = tag === 'INPUT' ? win.HTMLInputElement.prototype : win.HTMLTextAreaElement.prototype;
      Object.getOwnPropertyDescriptor(proto, 'value').set.call(el, value);
      fire('input');
      fire('change');
      if (el.value !== value) return fail('value_rejected', 'the element did not accept the value', {actual: el.value});
      return {ok: true, detail: {value: el.value}};
    }
    case 'select': {
      if (tag !== 'SELECT') return fail('not_select', 'the element is not a <select>');
      const options = Array.from(el.options);
      const option = options.find((o) => o.value === value)
        || options.find((o) => o.label.trim() === value || o.text.trim() === value);
      if (!option) {
        return fail('no_such_option', 'no option has that value or label',
          {options: options.slice(0, 50).map((o) => o.label.trim() || o.value)});
      }
      // :disabled also covers an option inside <optgroup disabled>.
      if (option.matches(':disabled')) return fail('disabled', 'the option is disabled');
      option.selected = true;
      fire('input');
      fire('change');
      return {ok: true, detail: {value: el.value, label: option.label.trim()}};
    }
    case 'type-text':
    case 'key':
      if (op === 'type-text') {
        if (!editable()) return fail('not_editable', 'the element is not a text field or editable element');
        if (el.readOnly) return fail('readonly', 'the element is read-only');
      }
      el.focus();
      if (!focused()) return fail('not_focusable', 'the element did not take focus');
      return {ok: true, detail: {}};
    case 'select-text':
    case 'replace-text':
      // Only the checks above; the text itself is handled by text.rs.
      return {ok: true, detail: {}};
    case 'click':
    case 'double-click':
    case 'right-click':
    case 'hover':
    case 'drag':
    case 'scroll':
      return {ok: true, detail: {}};
  }
  return fail('unknown_op', 'unknown action ' + op);
}"#;

/// The `op` argument for an action.
pub fn op_name(op: ActionOp) -> &'static str {
    op.as_str()
}

/// Turns the function's answer into the action detail or an error.
pub fn outcome(element: u32, answer: &Value) -> Result<Value> {
    if answer["ok"].as_bool() == Some(true) {
        return Ok(answer.get("detail").cloned().unwrap_or_else(|| json!({})));
    }
    let reason = answer["reason"].as_str().unwrap_or("unknown");
    let message = format!(
        "e{element}: {}",
        answer["message"]
            .as_str()
            .unwrap_or("the page refused the action")
    );
    let mut details = answer.clone();
    if let Value::Object(map) = &mut details {
        map.remove("ok");
        map.remove("message");
    }
    if reason == "detached" {
        return Err(stale(message).with_details(details));
    }
    Err(Error::adapter_failed(message).with_details(details))
}

/// `Input.dispatchKeyEvent` parameters for a key name.
pub fn key_events(name: &str) -> Result<(Value, Value)> {
    let named: &[(&str, &str, &str, i64, Option<&str>)] = &[
        ("Enter", "Enter", "Enter", 13, Some("\r")),
        ("Return", "Enter", "Enter", 13, Some("\r")),
        ("Tab", "Tab", "Tab", 9, None),
        ("Escape", "Escape", "Escape", 27, None),
        ("Backspace", "Backspace", "Backspace", 8, None),
        ("Delete", "Delete", "Delete", 46, None),
        ("ArrowLeft", "ArrowLeft", "ArrowLeft", 37, None),
        ("ArrowUp", "ArrowUp", "ArrowUp", 38, None),
        ("ArrowRight", "ArrowRight", "ArrowRight", 39, None),
        ("ArrowDown", "ArrowDown", "ArrowDown", 40, None),
        ("Home", "Home", "Home", 36, None),
        ("End", "End", "End", 35, None),
        ("PageUp", "PageUp", "PageUp", 33, None),
        ("PageDown", "PageDown", "PageDown", 34, None),
        ("Space", " ", "Space", 32, Some(" ")),
        (" ", " ", "Space", 32, Some(" ")),
    ];
    let (key, code, vk, text) = if let Some(&(_, key, code, vk, text)) = named
        .iter()
        .find(|(accepted, ..)| accepted.eq_ignore_ascii_case(name))
    {
        (key.to_owned(), code.to_owned(), vk, text.map(str::to_owned))
    } else {
        let mut chars = name.chars();
        match (chars.next(), chars.next()) {
            (Some(c), None) => {
                let mut vk = if c.is_ascii_alphanumeric() {
                    c.to_ascii_uppercase() as i64
                } else {
                    0
                };
                let mut code = if c.is_ascii_alphabetic() {
                    format!("Key{}", c.to_ascii_uppercase())
                } else if c.is_ascii_digit() {
                    format!("Digit{c}")
                } else {
                    String::new()
                };
                for (characters, physical, virtual_code) in [
                    ("`~", "Backquote", 192),
                    ("-_", "Minus", 189),
                    ("=+", "Equal", 187),
                    ("[{", "BracketLeft", 219),
                    ("]}", "BracketRight", 221),
                    ("\\|", "Backslash", 220),
                    (";:", "Semicolon", 186),
                    ("'\"", "Quote", 222),
                    (",<", "Comma", 188),
                    (".>", "Period", 190),
                    ("/?", "Slash", 191),
                ] {
                    if characters.contains(c) {
                        code = physical.to_owned();
                        vk = virtual_code;
                        break;
                    }
                }
                (c.to_string(), code, vk, Some(c.to_string()))
            }
            _ => {
                let known: Vec<&str> = named
                    .iter()
                    .map(|(k, ..)| *k)
                    .filter(|k| *k != " ")
                    .collect();
                return Err(Error::invalid_args(format!(
                    "unknown key {name:?}; use one character or one of {}",
                    known.join(", ")
                )));
            }
        }
    };
    let mut down = json!({
        "type": if text.is_some() { "keyDown" } else { "rawKeyDown" },
        "key": key,
        "windowsVirtualKeyCode": vk,
    });
    if !code.is_empty() {
        down["code"] = json!(code);
    }
    if let Some(text) = text {
        down["text"] = json!(text);
    }
    add_editing_command(&mut down, 0);
    let mut up = json!({"type": "keyUp", "key": key, "windowsVirtualKeyCode": vk});
    if !code.is_empty() {
        up["code"] = json!(code);
    }
    Ok((down, up))
}

pub fn modifier_bit(key: &str) -> i64 {
    match key {
        "Alt" => 1,
        "Control" => 2,
        "Meta" => 4,
        "Shift" => 8,
        _ => 0,
    }
}

fn add_editing_command(down: &mut Value, modifiers: i64) {
    if !cfg!(target_os = "macos") {
        return;
    }
    let key = down["key"].as_str().unwrap_or_default();
    let command = match (modifiers, key.to_ascii_lowercase().as_str()) {
        (0, "arrowleft") => "moveLeft",
        (0, "arrowright") => "moveRight",
        (0, "arrowup") => "moveUp",
        (0, "arrowdown") => "moveDown",
        (8, "arrowleft") => "moveLeftAndModifySelection",
        (8, "arrowright") => "moveRightAndModifySelection",
        (8, "arrowup") => "moveUpAndModifySelection",
        (8, "arrowdown") => "moveDownAndModifySelection",
        (1, "arrowleft") => "moveWordLeft",
        (1, "arrowright") => "moveWordRight",
        (9, "arrowleft") => "moveWordLeftAndModifySelection",
        (9, "arrowright") => "moveWordRightAndModifySelection",
        (4, "arrowleft") => "moveToLeftEndOfLine",
        (4, "arrowright") => "moveToRightEndOfLine",
        (12, "arrowleft") => "moveToLeftEndOfLineAndModifySelection",
        (12, "arrowright") => "moveToRightEndOfLineAndModifySelection",
        (4, "arrowup") => "moveToBeginningOfDocument",
        (4, "arrowdown") => "moveToEndOfDocument",
        (12, "arrowup") => "moveToBeginningOfDocumentAndModifySelection",
        (12, "arrowdown") => "moveToEndOfDocumentAndModifySelection",
        (0 | 8, "backspace") => "deleteBackward",
        (0 | 8, "delete") => "deleteForward",
        (1 | 9, "backspace") => "deleteWordBackward",
        (1 | 9, "delete") => "deleteWordForward",
        (4 | 12, "backspace") => "deleteToBeginningOfLine",
        (4, "a") => "selectAll",
        (4, "z") => "undo",
        (12, "z") => "redo",
        _ => {
            down.as_object_mut().expect("key object").remove("commands");
            return;
        }
    };
    down["commands"] = json!([command]);
}

fn modifier(name: &str) -> Option<(&'static str, &'static str, i64)> {
    match name.to_ascii_lowercase().as_str() {
        "alt" | "option" => Some(("Alt", "AltLeft", 18)),
        "ctrl" | "control" => Some(("Control", "ControlLeft", 17)),
        "cmd" | "command" | "meta" | "super" => Some(("Meta", "MetaLeft", 91)),
        "shift" => Some(("Shift", "ShiftLeft", 16)),
        _ => None,
    }
}

pub fn key_chord(name: &str) -> Result<Vec<(Value, Value)>> {
    if name == "+" || !name.contains('+') {
        return key_events(name).map(|pair| vec![pair]);
    }
    let (prefix, primary) = if let Some(prefix) = name.strip_suffix("++") {
        (prefix, "+")
    } else {
        name.rsplit_once('+').expect("contains separator")
    };
    let mut modifiers = 0;
    let mut presses = Vec::new();
    for part in prefix.split('+') {
        let (key, code, vk) = modifier(part.trim()).ok_or_else(|| {
            Error::invalid_args(format!(
                "unknown modifier {part:?}; use Ctrl, Alt, Shift or Meta"
            ))
        })?;
        let bit = modifier_bit(key);
        if modifiers & bit != 0 {
            return Err(Error::invalid_args(format!("duplicate modifier {part:?}")));
        }
        modifiers |= bit;
        presses.push((
            json!({"type": "rawKeyDown", "key": key, "code": code, "windowsVirtualKeyCode": vk, "location": 1, "modifiers": modifiers}),
            json!({"type": "keyUp", "key": key, "code": code, "windowsVirtualKeyCode": vk, "location": 1}),
        ));
    }
    let primary = if primary == " " {
        primary
    } else {
        primary.trim()
    };
    let (mut down, mut up) = key_events(primary)?;
    down["modifiers"] = json!(modifiers);
    up["modifiers"] = json!(modifiers);
    if modifiers & 8 != 0 && primary.len() == 1 && primary.is_ascii() {
        let c = primary.chars().next().expect("one character");
        let shifted = if c.is_ascii_lowercase() {
            c.to_ascii_uppercase()
        } else {
            let plain = "`1234567890-=[]\\;',./";
            let shifted = "~!@#$%^&*()_+{}|:\"<>?";
            plain
                .find(c)
                .and_then(|i| shifted.chars().nth(i))
                .unwrap_or(c)
        };
        down["key"] = json!(shifted.to_string());
        up["key"] = down["key"].clone();
        if down.get("text").is_some() {
            down["text"] = down["key"].clone();
        }
    }
    if modifiers & 7 != 0 {
        down["type"] = json!("rawKeyDown");
        down.as_object_mut().expect("key object").remove("text");
    }
    add_editing_command(&mut down, modifiers);
    presses.push((down, up));
    Ok(presses)
}

/// One key press per character of `text`, as `Input.dispatchKeyEvent`
/// pairs: a line break is Enter, a tab is Tab, anything else is typed as
/// its own key with that text.
pub fn text_key_events(text: &str) -> Vec<(Value, Value)> {
    text.chars()
        .map(|c| match c {
            '\n' | '\r' => key_events("Enter").expect("named key"),
            '\t' => key_events("Tab").expect("named key"),
            ' ' => key_events("Space").expect("named key"),
            c => key_events(&c.to_string()).expect("one character"),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_text_is_one_key_press_per_character() {
        let events = text_key_events("a 한\n");
        assert_eq!(events.len(), 4);
        assert_eq!(events[0].0["text"], "a");
        assert_eq!(events[1].0["key"], " ");
        assert_eq!(events[2].0["text"], "한");
        assert_eq!(events[3].0["key"], "Enter");
        assert!(events.iter().all(|(_, up)| up["type"] == "keyUp"));
    }
    use qracer_core::ErrorCode;

    #[test]
    fn maps_page_answers() {
        assert_eq!(
            outcome(3, &json!({"ok": true, "detail": {"value": "x"}})).unwrap()["value"],
            "x"
        );
        let stale = outcome(
            3,
            &json!({"ok": false, "reason": "detached", "message": "gone"}),
        )
        .unwrap_err();
        assert_eq!(stale.code, ErrorCode::StaleRef);
        let covered = outcome(
            3,
            &json!({"ok": false, "reason": "covered", "message": "covered by div#x", "covered_by": "div#x"}),
        )
        .unwrap_err();
        assert_eq!(covered.code, ErrorCode::AdapterFailed);
        assert_eq!(covered.details["reason"], "covered");
        assert_eq!(covered.details["covered_by"], "div#x");
        assert!(covered.message.starts_with("e3: "));
    }

    #[test]
    fn key_names() {
        for space in ["Space", "space", " "] {
            let (down, up) = key_events(space).unwrap();
            assert_eq!(down["key"], " ", "{space:?}");
            assert_eq!(down["code"], "Space", "{space:?}");
            assert_eq!(down["windowsVirtualKeyCode"], 32, "{space:?}");
            assert_eq!(down["text"], " ", "{space:?}");
            assert_eq!(down["type"], "keyDown", "{space:?}");
            assert_eq!(up["key"], " ", "{space:?}");
            assert_eq!(up["code"], "Space", "{space:?}");
        }
        let (down, up) = key_events("enter").unwrap();
        assert_eq!(down["type"], "keyDown");
        assert_eq!(down["text"], "\r");
        assert_eq!(up["type"], "keyUp");
        let (down, _) = key_events("Tab").unwrap();
        assert_eq!(down["type"], "rawKeyDown");
        let (down, _) = key_events("a").unwrap();
        assert_eq!(down["windowsVirtualKeyCode"], 65);
        assert_eq!(key_chord("Ctrl+A").unwrap().len(), 2);
    }

    #[test]
    fn chords_keep_modifiers_and_printable_text_separate() {
        let presses = key_chord("Ctrl+Shift+k").unwrap();
        assert_eq!(presses[0].0["key"], "Control");
        assert_eq!(presses[0].0["modifiers"], 2);
        assert_eq!(presses[1].0["key"], "Shift");
        assert_eq!(presses[1].0["modifiers"], 10);
        assert_eq!(presses[2].0["key"], "K");
        assert_eq!(presses[2].0["code"], "KeyK");
        assert_eq!(presses[2].0["modifiers"], 10);
        assert!(presses[2].0.get("text").is_none());
        assert_eq!(presses[2].0["type"], "rawKeyDown");
        assert_eq!(key_chord("Shift+Tab").unwrap()[1].0["modifiers"], 8);
        assert_eq!(key_chord("Shift+a").unwrap()[1].0["text"], "A");
        assert_eq!(key_chord("Shift+1").unwrap()[1].0["key"], "!");
        assert_eq!(key_chord("Ctrl++").unwrap()[1].0["code"], "Equal");
        assert_eq!(key_chord("+").unwrap()[0].0["text"], "+");
        assert_eq!(key_chord("Ctrl+ ").unwrap()[1].0["key"], " ");
        if cfg!(target_os = "macos") {
            assert_eq!(
                key_chord("Meta+a").unwrap()[1].0["commands"],
                json!(["selectAll"])
            );
            assert_eq!(
                key_chord("Shift+ArrowLeft").unwrap()[1].0["commands"],
                json!(["moveLeftAndModifySelection"])
            );
            assert!(
                key_chord("Ctrl+ArrowLeft").unwrap()[1]
                    .0
                    .get("commands")
                    .is_none()
            );
        }
        for alias in ["Meta", "Cmd", "Command", "Super"] {
            assert_eq!(
                key_chord(&format!("{alias}+a")).unwrap()[1].0["modifiers"],
                4
            );
        }
        assert_eq!(
            key_chord("control+option+ArrowLeft").unwrap()[2].0["modifiers"],
            3
        );
        for invalid in [
            "",
            "Ctrl+",
            "+Tab",
            "Hyper+Tab",
            "Shift+Shift+Tab",
            "Ctrl+Control+a",
            "Ctrl+a+b",
        ] {
            assert_eq!(
                key_chord(invalid).unwrap_err().code,
                ErrorCode::InvalidArgs,
                "{invalid}"
            );
        }
    }
}
