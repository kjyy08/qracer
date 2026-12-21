//! `${name}` substitution in single argv elements, environment values and
//! paths. No shell is involved: a value is inserted as it is, so `;`, `|`,
//! `` ` `` or `$(...)` in it never become commands. `$${` writes a literal `${`.

use std::collections::BTreeMap;

use serde_json::json;

use crate::protocol::{Error, Result};

/// The values a profile's templates are rendered with, by variable name
/// (`workspace`, `sandbox.home`, `ports.api`, ...).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TemplateContext {
    values: BTreeMap<String, String>,
}

impl TemplateContext {
    pub fn new() -> Self {
        TemplateContext::default()
    }

    pub fn set(&mut self, name: impl Into<String>, value: impl Into<String>) {
        self.values.insert(name.into(), value.into());
    }

    pub fn with(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.set(name, value);
        self
    }

    /// The same names with every value passed through `escape`, to render
    /// into another syntax (such as JSON strings) without values breaking it.
    pub fn escaped(&self, escape: impl Fn(&str) -> String) -> TemplateContext {
        TemplateContext {
            values: self
                .values
                .iter()
                .map(|(name, value)| (name.clone(), escape(value)))
                .collect(),
        }
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.values.get(name).map(String::as_str)
    }

    /// `text` with every `${name}` replaced; an unknown name fails with
    /// `invalid_args` (`details.reason = "undefined_variable"`).
    pub fn render(&self, text: &str) -> Result<String> {
        let mut out = String::with_capacity(text.len());
        for piece in pieces(text).map_err(|problem| template_error(text, &problem))? {
            match piece {
                Piece::Text(text) => out.push_str(text),
                Piece::Variable(name) => match self.values.get(name) {
                    Some(value) => out.push_str(value),
                    None => {
                        return Err(Error::invalid_args(format!(
                            "undefined template variable ${{{name}}} in {text:?}"
                        ))
                        .with_details(json!({"reason": "undefined_variable", "variable": name})));
                    }
                },
            }
        }
        Ok(out)
    }

    pub fn render_all(&self, texts: &[String]) -> Result<Vec<String>> {
        texts.iter().map(|text| self.render(text)).collect()
    }

    pub fn render_map(&self, map: &BTreeMap<String, String>) -> Result<BTreeMap<String, String>> {
        map.iter()
            .map(|(key, value)| Ok((key.clone(), self.render(value)?)))
            .collect()
    }
}

fn template_error(text: &str, problem: &str) -> Error {
    Error::invalid_args(format!("bad template {text:?}: {problem}"))
        .with_details(json!({"reason": "bad_template"}))
}

/// The variable names `text` refers to, in order; a problem with the
/// syntax (an unclosed `${`, an empty or malformed name) as a message.
pub fn placeholders(text: &str) -> std::result::Result<Vec<&str>, String> {
    Ok(pieces(text)?
        .into_iter()
        .filter_map(|piece| match piece {
            Piece::Variable(name) => Some(name),
            Piece::Text(_) => None,
        })
        .collect())
}

enum Piece<'a> {
    Text(&'a str),
    Variable(&'a str),
}

fn pieces(text: &str) -> std::result::Result<Vec<Piece<'_>>, String> {
    let mut pieces = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find('$') {
        let after = &rest[start + 1..];
        if let Some(literal) = after.strip_prefix("${") {
            pieces.push(Piece::Text(&rest[..start]));
            pieces.push(Piece::Text("${"));
            rest = literal;
        } else if let Some(body) = after.strip_prefix('{') {
            let end = body
                .find('}')
                .ok_or_else(|| "a ${ is not closed with }".to_owned())?;
            let name = &body[..end];
            if !is_variable_name(name) {
                return Err(format!(
                    "${{{name}}} is not a variable name ([A-Za-z0-9_.-], 1 to 128 characters)"
                ));
            }
            pieces.push(Piece::Text(&rest[..start]));
            pieces.push(Piece::Variable(name));
            rest = &body[end + 1..];
        } else {
            pieces.push(Piece::Text(&rest[..=start]));
            rest = after;
        }
    }
    pieces.push(Piece::Text(rest));
    Ok(pieces)
}

fn is_variable_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context() -> TemplateContext {
        TemplateContext::new()
            .with("workspace", "/w")
            .with("ports.api", "4100")
            .with("vars.name", "a; rm -rf / `x` $(y)")
    }

    /// Harm if it fails: a value with shell metacharacters becomes a
    /// second command, or a typo silently runs with an empty argument.
    #[test]
    fn values_are_inserted_verbatim_and_unknown_names_are_refused() {
        let ctx = context();
        assert_eq!(
            ctx.render("http://127.0.0.1:${ports.api}/health").unwrap(),
            "http://127.0.0.1:4100/health"
        );
        assert_eq!(
            ctx.render("--name=${vars.name}").unwrap(),
            "--name=a; rm -rf / `x` $(y)"
        );
        let error = ctx.render("${ports.ap}").unwrap_err();
        assert_eq!(error.details["reason"], "undefined_variable");
        assert_eq!(error.details["variable"], "ports.ap");
    }

    #[test]
    fn dollars_outside_placeholders_stay_and_the_escape_writes_a_literal() {
        let ctx = context();
        assert_eq!(ctx.render("cost $5 $").unwrap(), "cost $5 $");
        assert_eq!(ctx.render("$${workspace}").unwrap(), "${workspace}");
        assert_eq!(placeholders("a ${x} b ${y.z}").unwrap(), vec!["x", "y.z"]);
        assert!(placeholders("${unclosed").is_err());
        assert!(placeholders("${}").is_err());
        assert!(placeholders("${a b}").is_err());
    }
}
