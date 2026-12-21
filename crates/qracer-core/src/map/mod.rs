//! The feature map: `features/*.md` (TOML front matter between `+++` lines
//! plus a Markdown body) and `scenes/*.toml` (explicit steps), loaded from a
//! map root such as `<project>/qracer/`.

pub mod definition;
pub mod element;
pub mod feature;
pub mod judge;
pub mod maintenance;
pub mod promote;
pub mod resolve;
pub mod run;
pub mod scene;
pub mod transaction;
pub mod validate;

use serde::{Deserialize, Serialize};

pub use feature::{Feature, FeatureFrontMatter, Surface};
pub use scene::{Scene, Step};
pub use validate::{FeatureMap, load};

/// `schema_version` values of feature and scene files: 1, and 2 with
/// statuses, sources and `[[elements]]`.
pub const MAP_SCHEMA_VERSIONS: std::ops::RangeInclusive<u32> = 1..=2;

/// One validation finding. `file` is relative to the map root, `line` is 1-based.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Issue {
    pub file: String,
    pub line: Option<usize>,
    pub code: String,
    pub message: String,
}

/// Validation result; warnings never make the map invalid.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    pub errors: Vec<Issue>,
    pub warnings: Vec<Issue>,
}

impl Report {
    pub fn is_valid(&self) -> bool {
        self.errors.is_empty()
    }

    pub(crate) fn error(
        &mut self,
        file: &str,
        line: Option<usize>,
        code: &str,
        message: impl Into<String>,
    ) {
        self.errors.push(Issue {
            file: file.to_owned(),
            line,
            code: code.to_owned(),
            message: message.into(),
        });
    }

    pub(crate) fn warning(
        &mut self,
        file: &str,
        line: Option<usize>,
        code: &str,
        message: impl Into<String>,
    ) {
        self.warnings.push(Issue {
            file: file.to_owned(),
            line,
            code: code.to_owned(),
            message: message.into(),
        });
    }
}

/// Whether `id` matches `[a-z0-9][a-z0-9.-]*`.
pub fn is_valid_id(id: &str) -> bool {
    let mut bytes = id.bytes();
    matches!(bytes.next(), Some(b) if b.is_ascii_lowercase() || b.is_ascii_digit())
        && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-')
}

/// 1-based line of byte `offset` in `text`, shifted by `first_line - 1`.
pub(crate) fn line_of(text: &str, offset: usize, first_line: usize) -> usize {
    let offset = offset.min(text.len());
    first_line
        + text.as_bytes()[..offset]
            .iter()
            .filter(|b| **b == b'\n')
            .count()
}

/// Line of a TOML deserialization error, if it carries a span.
pub(crate) fn toml_error_line(
    text: &str,
    error: &toml::de::Error,
    first_line: usize,
) -> Option<usize> {
    error
        .span()
        .map(|span| line_of(text, span.start, first_line))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn id_format() {
        for ok in ["create-note", "create-note.basic", "0x", "a"] {
            assert!(is_valid_id(ok), "{ok}");
        }
        for bad in ["", "-a", ".a", "Create", "a_b", "a b", "메모"] {
            assert!(!is_valid_id(bad), "{bad}");
        }
    }

    #[test]
    fn line_numbers_are_one_based() {
        let text = "a\nb\nc";
        assert_eq!(line_of(text, 0, 1), 1);
        assert_eq!(line_of(text, 2, 1), 2);
        assert_eq!(line_of(text, 4, 10), 12);
    }
}
