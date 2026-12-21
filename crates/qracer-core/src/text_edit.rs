//! `select-text` and `replace-text`: a range of a field's text, named by the
//! text and what stands right before and after it. The range must be the only
//! one, or nothing is sent. No error here repeats the field's content or the
//! request's text.

use serde::Deserialize;
use serde_json::json;

use crate::adapter::ActionOp;
use crate::protocol::{Error, Result};

/// The `--value` of `select-text` and `replace-text`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextEdit {
    /// What to select. Empty puts the caret between `prefix` and `suffix`.
    pub text: String,
    pub prefix: String,
    pub suffix: String,
    /// The replacement; `replace-text` only. Line breaks are `\n`.
    pub with: Option<String>,
}

/// The JSON as given. `with` tells a missing key (`None`) from `null`
/// (`Some(None)`), so `select-text` refuses the key whatever its value.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Given {
    text: String,
    #[serde(default)]
    prefix: String,
    #[serde(default)]
    suffix: String,
    #[serde(default, deserialize_with = "present")]
    with: Option<Option<String>>,
}

fn present<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<Option<String>>, D::Error> {
    Option::<String>::deserialize(deserializer).map(Some)
}

/// A range in UTF-16 code units, the unit of macOS and DOM text ranges.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextRange {
    pub start: usize,
    pub len: usize,
}

impl TextEdit {
    pub fn parse(op: ActionOp, value: Option<&str>) -> Result<Self> {
        let invalid = |message: &str| {
            Error::invalid_args(format!("{}: {message}", op.as_str())).before_dispatch()
        };
        // serde's message would repeat parts of the value.
        let given: Given = serde_json::from_str(value.unwrap_or_default()).map_err(|_| {
            invalid("--value must be a JSON object of strings: text, prefix, suffix, with")
        })?;
        if given.text.is_empty() && given.prefix.is_empty() && given.suffix.is_empty() {
            return Err(invalid("text, prefix or suffix must not be empty"));
        }
        let with = match (op, given.with) {
            (ActionOp::ReplaceText, Some(Some(with))) => {
                if with.is_empty() && given.text.is_empty() {
                    return Err(invalid("there is nothing to insert or delete"));
                }
                Some(with.replace("\r\n", "\n").replace('\r', "\n"))
            }
            (ActionOp::ReplaceText, Some(None)) => {
                return Err(invalid("\"with\" must be a string"));
            }
            (ActionOp::ReplaceText, None) => return Err(invalid("\"with\" is required")),
            // Even `"with": null`: the request meant a replacement.
            (_, Some(_)) => return Err(invalid("\"with\" belongs to replace-text")),
            (_, None) => None,
        };
        Ok(TextEdit {
            text: given.text,
            prefix: given.prefix,
            suffix: given.suffix,
            with,
        })
    }

    /// The one place in `content` where `prefix`, `text` and `suffix` follow
    /// each other, as the range of `text`. Overlapping places count.
    pub fn locate(&self, content: &str) -> Result<TextRange> {
        let needle = format!("{}{}{}", self.prefix, self.text, self.suffix);
        let step = needle.chars().next().map_or(1, char::len_utf8);
        let mut from = 0;
        let mut first = None;
        let mut matches = 0usize;
        while let Some(found) = content.get(from..).and_then(|rest| rest.find(&needle)) {
            let at = from + found;
            first.get_or_insert(at);
            matches += 1;
            from = at + step;
        }
        let Some(at) = first else {
            return Err(refusal(
                "no_match",
                "the text with this context is not in the field",
            ));
        };
        if matches > 1 {
            let mut error = refusal(
                "ambiguous_match",
                "the text with this context occurs more than once; add prefix or suffix",
            );
            error.details["matches"] = json!(matches);
            return Err(error);
        }
        Ok(TextRange {
            start: utf16_len(&content[..at]) + utf16_len(&self.prefix),
            len: utf16_len(&self.text),
        })
    }
}

/// `content` with `range` replaced by `with`: what the field must hold after.
pub fn splice(content: &str, range: TextRange, with: &str) -> String {
    let units: Vec<u16> = content.encode_utf16().collect();
    let start = range.start.min(units.len());
    let end = (range.start + range.len).min(units.len());
    let mut out = String::from_utf16_lossy(&units[..start]);
    out.push_str(with);
    out.push_str(&String::from_utf16_lossy(&units[end..]));
    out
}

/// A refusal made before anything was changed or sent.
pub fn refusal(reason: &str, message: &str) -> Error {
    Error::adapter_failed(message)
        .with_details(json!({"reason": reason}))
        .before_dispatch()
}

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ErrorCode;

    fn edit(value: serde_json::Value) -> TextEdit {
        TextEdit::parse(ActionOp::SelectText, Some(&value.to_string())).unwrap()
    }

    /// Harm if it fails: the wrong characters of the user's document are
    /// selected and overwritten, above all after Hangul or emoji.
    #[test]
    fn ranges_count_utf16_units_and_splice_only_the_named_text() {
        let content = "안녕 👨‍👩‍👧 값=old;\n값=old!";
        let selector = edit(json!({"text": "old", "prefix": "값=", "suffix": "!"}));
        let range = selector.locate(content).unwrap();
        assert_eq!(
            range,
            TextRange {
                start: content[..content.rfind("old").unwrap()]
                    .encode_utf16()
                    .count(),
                len: 3
            }
        );
        assert_eq!(
            splice(content, range, "새 값\n🎉"),
            "안녕 👨‍👩‍👧 값=old;\n값=새 값\n🎉!"
        );
        let caret = edit(json!({"text": "", "prefix": "안녕"}))
            .locate(content)
            .unwrap();
        assert_eq!(caret, TextRange { start: 2, len: 0 });
    }

    /// Harm if it fails: one of several places is edited by guess.
    #[test]
    fn missing_and_repeated_places_are_refused_before_dispatch_without_content() {
        for (content, text, reason, matches) in [
            ("비밀 aaa", "없음", "no_match", None),
            ("비밀 aaa", "aa", "ambiguous_match", Some(2)),
            ("비밀 비밀", "비밀", "ambiguous_match", Some(2)),
        ] {
            let error = edit(json!({"text": text})).locate(content).unwrap_err();
            assert_eq!(error.details["reason"], reason);
            assert_eq!(error.details["matches"].as_u64(), matches);
            assert_eq!(error.details["action_dispatched"], false);
            let shown = format!("{} {}", error.message, error.details);
            assert!(!shown.contains("비밀") && !shown.contains(text), "{shown}");
        }
    }

    /// Harm if it fails: a mistyped request edits something else, or its
    /// secret text is written into the evidence by the error.
    #[test]
    fn malformed_requests_are_refused_without_repeating_them() {
        let cases = [
            (ActionOp::SelectText, r#"{"text":""}"#),
            (ActionOp::SelectText, r#"{"text":"s3cret","with":"x"}"#),
            (ActionOp::SelectText, r#"{"text":"s3cret","with":null}"#),
            (ActionOp::ReplaceText, r#"{"text":"s3cret","with":null}"#),
            (ActionOp::SelectText, r#"{"text":"s3cret","prefx":"x"}"#),
            (ActionOp::SelectText, r#""s3cret""#),
            (ActionOp::ReplaceText, r#"{"text":"s3cret"}"#),
            (
                ActionOp::ReplaceText,
                r#"{"text":"","prefix":"a","with":""}"#,
            ),
        ];
        for (op, value) in cases {
            let error = TextEdit::parse(op, Some(value)).unwrap_err();
            assert_eq!(error.code, ErrorCode::InvalidArgs, "{value}");
            assert_eq!(error.details["action_dispatched"], false, "{value}");
            assert!(!error.message.contains("s3cret"), "{}", error.message);
        }
        // `"with": null` is not a missing key: select-text still refuses it.
        let null =
            TextEdit::parse(ActionOp::SelectText, Some(r#"{"text":"a","with":null}"#)).unwrap_err();
        assert!(
            null.message.contains("belongs to replace-text"),
            "{}",
            null.message
        );
        let crlf = TextEdit::parse(
            ActionOp::ReplaceText,
            Some(r#"{"text":"a","with":"1\r\n2\r3"}"#),
        )
        .unwrap();
        assert_eq!(crlf.with.as_deref(), Some("1\n2\n3"));
    }
}
