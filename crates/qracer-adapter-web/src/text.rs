//! `select-text` and `replace-text` on a page: the field's text is read, the
//! range is found from the text and its context (`qracer_core::text_edit`),
//! selected with the DOM selection API and read back before any text goes in.
//! Afterwards the field must hold exactly the expected text. The clipboard is
//! never used, nothing is sent twice, and neither results nor errors carry
//! the field's text or the requested text.

use qracer_core::text_edit::{TextEdit, TextRange, refusal};
use qracer_core::{Error, Result};
use serde_json::{Value, json};

/// Text operations without the visibility and hit-test checks of
/// `script::ELEMENT_FUNCTION` (those run first), so the field can be read
/// again while the page reacts to the input.
///
/// Arguments: `op` (`read`, `select`, `delete`), `value` (JSON for
/// `select`: `start`, `len`, `content`, `text`).
///
/// The text of an editable element (`contenteditable`) is its text nodes,
/// with `\n` for a `<br>` and between blocks; a `<br>` that only holds open
/// an otherwise filled line adds nothing. Ranges are UTF-16 code units, as in
/// `input.value`.
pub const TEXT_FUNCTION: &str = r#"function(op, value) {
  const fail = (reason, message) => ({ok: false, reason, message});
  let el = this;
  if (!el || !el.isConnected) return fail('detached', 'the element is no longer in the document');
  const doc = el.ownerDocument;
  const win = doc.defaultView;
  const tag = el.tagName;
  let kind = null, single = false;
  if (tag === 'TEXTAREA') kind = 'plain';
  else if (tag === 'INPUT') {
    const type = (el.type || 'text').toLowerCase();
    if (type === 'password') return fail('secure_field', 'a password field is not read or edited by context');
    if (['text', 'search', 'url', 'tel'].includes(type)) { kind = 'plain'; single = true; }
    else return fail('selection_unsupported', 'this input type has no text selection');
  } else if (el.isContentEditable) {
    kind = 'rich';
    while (el.parentElement && el.parentElement.isContentEditable) el = el.parentElement;
  }
  if (!kind) return fail('selection_unsupported', 'the element is not a text field or editable element');
  if (kind === 'plain' && (el.readOnly || el.disabled)) return fail('readonly', 'the field is read-only');
  const host = el;
  const blockish = (display) => /^(block|list-item|flex|grid|table|table-row|table-cell|flow-root)$/.test(display);
  const flatten = () => {
    let text = '';
    const starts = [], ends = [], textAt = new Map(), blocks = [0];
    let pending = false;
    const flush = () => {
      if (pending && text.length > 0) {
        text += '\n';
      }
      pending = false;
    };
    const walk = (node) => {
      for (const child of node.childNodes) {
        if (child.nodeType === 3) {
          const data = child.data;
          if (!data.length) continue;
          const space = win.getComputedStyle(node).whiteSpace;
          if (/^\s*$/.test(data) && data.includes('\n') && (space === 'normal' || space === 'nowrap')) continue;
          flush();
          const at = text.length;
          textAt.set(child, at);
          for (let j = 0; j < data.length; j++) {
            starts[at + j] = [child, j];
            ends[at + j + 1] = [child, j + 1];
          }
          if (ends[at] === undefined) ends[at] = [child, 0];
          text += data;
          continue;
        }
        if (child.nodeType !== 1) continue;
        const style = win.getComputedStyle(child);
        if (style.display === 'none') continue;
        if (child.tagName === 'BR') {
          let next = child.nextSibling;
          while (next && next.nodeType === 3 && next.data === '') next = next.nextSibling;
          const lastInBlock = !next && (node === host || blockish(win.getComputedStyle(node).display));
          const filled = text.length > blocks[blocks.length - 1];
          if (lastInBlock && filled) continue;
          flush();
          if (lastInBlock) continue;
          const index = Array.prototype.indexOf.call(node.childNodes, child);
          if (starts[text.length] === undefined) starts[text.length] = [node, index];
          if (ends[text.length] === undefined) ends[text.length] = [node, index];
          text += '\n';
          ends[text.length] = [node, index + 1];
          starts[text.length] = [node, index + 1];
          continue;
        }
        const block = blockish(style.display);
        if (block) {
          if (text.length > 0) pending = true;
          blocks.push(text.length + (pending ? 1 : 0));
        }
        walk(child);
        if (block) {
          blocks.pop();
          if (text.length > 0) pending = true;
        }
      }
    };
    walk(host);
    const at = (k, prefer) => (prefer[k] || (prefer === starts ? ends[k] : starts[k])
      || (k === 0 ? [host, 0] : [host, host.childNodes.length]));
    const offsetOf = (node, offset) => {
      if (textAt.has(node)) return textAt.get(node) + offset;
      for (let k = 0; k <= text.length; k++) {
        for (const p of [starts[k], ends[k]]) if (p && p[0] === node && p[1] === offset) return k;
      }
      if (node === host && offset === 0) return 0;
      if (node === host && offset === host.childNodes.length) return text.length;
      return -1;
    };
    return {text, start: (k) => at(k, starts), end: (k) => at(k, ends), offsetOf};
  };
  const content = () => kind === 'plain' ? el.value : flatten().text;
  const focused = () => {
    const active = host.getRootNode().activeElement;
    return active === host || (kind === 'rich' && active && host.contains(active));
  };
  switch (op) {
    case 'read':
      return {ok: true, detail: {kind, single_line: single, content: content()}};
    case 'select': {
      const want = JSON.parse(value);
      if (!focused()) host.focus({preventScroll: true});
      if (!focused()) return fail('not_focused', 'the element did not take focus');
      const now = content();
      if (now !== want.content) return fail('text_changed', 'the text changed after it was read; observe it again');
      const end = want.start + want.len;
      if (win.Intl && Intl.Segmenter) {
        const cuts = new Set([now.length]);
        for (const part of new Intl.Segmenter(undefined, {granularity: 'grapheme'}).segment(now)) cuts.add(part.index);
        if (!cuts.has(want.start) || !cuts.has(end)) {
          return fail('splits_character', 'the range would cut through an emoji or a composed character');
        }
      }
      if (kind === 'plain') {
        el.setSelectionRange(want.start, end, 'forward');
        const applied = el.selectionStart === want.start && el.selectionEnd === end
          && el.value.slice(want.start, end) === want.text;
        if (!applied) return fail('selection_not_applied', 'the field did not report the wanted text as selected');
        return {ok: true, detail: {selection: 'input_selection'}};
      }
      const model = flatten();
      const range = doc.createRange();
      range.setStart(...model.start(want.start));
      range.setEnd(...(want.len === 0 ? model.start(want.start) : model.end(end)));
      const selection = doc.getSelection();
      selection.removeAllRanges();
      selection.addRange(range);
      const got = selection.rangeCount === 1 ? selection.getRangeAt(0) : null;
      // The place itself must match: the same words elsewhere (a repeated
      // word) select the same string at the wrong place.
      const strip = (s) => s.replace(/[\r\n]/g, '');
      const applied = got !== null
        && model.offsetOf(got.startContainer, got.startOffset) === want.start
        && model.offsetOf(got.endContainer, got.endOffset) === end
        && (want.len === 0 || strip(selection.toString()) === strip(want.text));
      if (!applied) return fail('selection_not_applied', 'the editor did not report the wanted text as selected');
      return {ok: true, detail: {selection: 'dom_range'}};
    }
    case 'delete': {
      if (!focused()) return fail('not_focused', 'the element lost focus');
      return {ok: true, detail: {executed: doc.execCommand('delete', false)}};
    }
  }
  return fail('unknown_op', 'unknown text operation');
}"#;

/// What `read` reports about the field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Field {
    pub rich: bool,
    pub single_line: bool,
    pub content: String,
}

impl Field {
    pub fn from_detail(detail: &Value) -> Result<Field> {
        let content = detail["content"]
            .as_str()
            .ok_or_else(|| refusal("selection_unsupported", "the element reports no text"))?;
        Ok(Field {
            rich: detail["kind"] == "rich",
            single_line: detail["single_line"] == true,
            content: content.to_owned(),
        })
    }
}

/// How the text goes in once the range is selected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Delivery {
    /// Key presses for each character (`human`).
    Keys(String),
    /// Backspace, which deletes the selection (`human`, empty `with`).
    Backspace,
    /// `Input.insertText`, as an input method commits text (`semantic`).
    Insert(String),
    /// `document.execCommand('delete')` (`semantic`, empty `with`).
    Delete,
}

impl Delivery {
    pub fn name(&self) -> &'static str {
        match self {
            Delivery::Keys(_) | Delivery::Backspace => "keyboard",
            Delivery::Insert(_) => "Input.insertText",
            Delivery::Delete => "execCommand_delete",
        }
    }
}

/// Refuses what the field cannot take before anything is selected, and
/// returns the range and how the text will go in.
pub fn plan(edit: &TextEdit, field: &Field, human: bool) -> Result<(TextRange, Option<Delivery>)> {
    if let Some(with) = &edit.with {
        if field.single_line && with.contains('\n') {
            return Err(refusal(
                "newline_in_single_line",
                "a single-line field takes no line break; Enter would submit it",
            ));
        }
        if human && with.contains('\t') {
            return Err(refusal(
                "tab_moves_focus",
                "Tab would leave the field; use --input semantic",
            ));
        }
    }
    let range = edit.locate(&field.content)?;
    let delivery = edit
        .with
        .as_ref()
        .map(|with| match (human, with.is_empty()) {
            (true, true) => Delivery::Backspace,
            (true, false) => Delivery::Keys(with.clone()),
            (false, true) => Delivery::Delete,
            (false, false) => Delivery::Insert(with.clone()),
        });
    Ok((range, delivery))
}

/// The `select` argument. `content` is the text the range was found in, so
/// a change in between is refused instead of selecting another place.
pub fn select_argument(edit: &TextEdit, field: &Field, range: TextRange) -> String {
    json!({
        "start": range.start,
        "len": range.len,
        "content": field.content,
        "text": edit.text,
    })
    .to_string()
}

/// A failed answer of `TEXT_FUNCTION` before any text went in.
pub fn page_refusal(element: u32, answer: &Value) -> Error {
    let reason = answer["reason"].as_str().unwrap_or("unknown");
    let message = answer["message"]
        .as_str()
        .unwrap_or("the page refused the text action");
    let mut error = refusal(reason, &format!("e{element}: {message}"));
    if reason == "detached" {
        error.code = qracer_core::ErrorCode::StaleRef;
    }
    error
}

/// The field did not end up holding the expected text after input that may
/// have arrived, in part or later.
pub fn not_verified(delivery: &Delivery, unchanged: Option<bool>) -> Error {
    Error::adapter_failed(
        "the field does not hold the expected text after input; observe it, do not resend",
    )
    .with_details(json!({
        "reason": "text_not_verified",
        "action_dispatched": true,
        "phase": "partial_action",
        "retry": "observe_only",
        "value_unchanged": unchanged,
        "text_delivery": delivery.name(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use qracer_core::adapter::ActionOp;

    fn edit(op: ActionOp, value: Value) -> TextEdit {
        TextEdit::parse(op, Some(&value.to_string())).unwrap()
    }

    fn field(content: &str, single_line: bool) -> Field {
        Field {
            rich: false,
            single_line,
            content: content.to_owned(),
        }
    }

    /// Harm if it fails: Enter submits a form or Tab leaves the field in the
    /// middle of an edit, after part of the text went in.
    #[test]
    fn line_breaks_and_tabs_that_would_leave_the_field_are_refused_first() {
        let replace = |with: &str| edit(ActionOp::ReplaceText, json!({"text": "b", "with": with}));
        let error = plan(&replace("x\ny"), &field("abc", true), false).unwrap_err();
        assert_eq!(error.details["reason"], "newline_in_single_line");
        assert_eq!(error.details["action_dispatched"], false);
        let error = plan(&replace("x\ty"), &field("abc", false), true).unwrap_err();
        assert_eq!(error.details["reason"], "tab_moves_focus");
        let (_, delivery) = plan(&replace("x\ty"), &field("abc", false), false).unwrap();
        assert_eq!(delivery, Some(Delivery::Insert("x\ty".into())));
        let (range, delivery) = plan(&replace("x\ny"), &field("abc", false), true).unwrap();
        assert_eq!(range, TextRange { start: 1, len: 1 });
        assert_eq!(delivery, Some(Delivery::Keys("x\ny".into())));
    }

    /// Harm if it fails: deleting types nothing, or selecting types text.
    #[test]
    fn delivery_follows_input_and_replacement() {
        let delete = edit(ActionOp::ReplaceText, json!({"text": "b", "with": ""}));
        let content = field("abc", false);
        assert_eq!(
            plan(&delete, &content, true).unwrap().1,
            Some(Delivery::Backspace)
        );
        assert_eq!(
            plan(&delete, &content, false).unwrap().1,
            Some(Delivery::Delete)
        );
        let select = edit(ActionOp::SelectText, json!({"text": "b"}));
        assert_eq!(plan(&select, &content, true).unwrap().1, None);
        assert_eq!(Delivery::Backspace.name(), "keyboard");
        assert_eq!(Delivery::Insert("x".into()).name(), "Input.insertText");
    }

    /// Harm if it fails: the page's text or the request's text is written
    /// into the evidence by an error, or a failed write is retried.
    #[test]
    fn errors_name_the_reason_without_any_text() {
        let error = page_refusal(
            4,
            &json!({"ok": false, "reason": "text_changed", "message": "the text changed"}),
        );
        assert_eq!(error.details["reason"], "text_changed");
        assert_eq!(error.details["action_dispatched"], false);
        let stale = page_refusal(4, &json!({"ok": false, "reason": "detached"}));
        assert_eq!(stale.code, qracer_core::ErrorCode::StaleRef);
        let error = not_verified(&Delivery::Keys("s3cret".into()), Some(false));
        assert_eq!(error.details["action_dispatched"], true);
        assert_eq!(error.details["retry"], "observe_only");
        assert_eq!(error.details["text_delivery"], "keyboard");
        assert!(!format!("{} {}", error.message, error.details).contains("s3cret"));
        let missing = Field::from_detail(&json!({"kind": "plain"})).unwrap_err();
        assert_eq!(missing.details["reason"], "selection_unsupported");
    }
}
