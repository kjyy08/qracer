//! Feature files: TOML front matter between `+++` lines, then a Markdown body.

use serde::{Deserialize, Serialize};
use toml::Spanned;

use super::element::{Element, FeatureStatus, Source};
use super::{Report, toml_error_line};

/// Surfaces a feature can be verified on.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Surface(pub String);

impl Surface {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FeatureFrontMatter {
    pub schema_version: Spanned<u32>,
    pub id: Spanned<String>,
    pub title: String,
    pub surfaces: Vec<Surface>,
    #[serde(default)]
    pub scenes: Vec<Spanned<String>>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub status: Option<FeatureStatus>,
    #[serde(default)]
    pub source: Option<Source>,
    #[serde(default)]
    pub elements: Vec<Spanned<Element>>,
}

/// A parsed feature file.
#[derive(Debug, Clone, PartialEq)]
pub struct Feature {
    /// Path relative to the map root, e.g. `features/create-note.md`.
    pub file: String,
    pub front: FeatureFrontMatter,
    /// Source of the front matter, for mapping spans to lines.
    pub front_source: String,
    pub body: String,
    /// 1-based line where the body starts.
    pub body_line: usize,
}

impl Feature {
    pub fn id(&self) -> &str {
        self.front.id.get_ref()
    }

    pub fn schema_version(&self) -> u32 {
        *self.front.schema_version.get_ref()
    }

    /// 1-based line of the `schema_version` value.
    pub fn schema_version_line(&self) -> usize {
        super::line_of(
            &self.front_source,
            self.front.schema_version.span().start,
            FRONT_FIRST_LINE,
        )
    }

    /// 1-based line of the `id` value.
    pub fn id_line(&self) -> usize {
        super::line_of(
            &self.front_source,
            self.front.id.span().start,
            FRONT_FIRST_LINE,
        )
    }

    /// 1-based line of the `scenes` entry at `index`.
    pub fn scene_line(&self, index: usize) -> usize {
        super::line_of(
            &self.front_source,
            self.front.scenes[index].span().start,
            FRONT_FIRST_LINE,
        )
    }

    /// 1-based line where element `index` starts.
    pub fn element_line(&self, index: usize) -> usize {
        super::line_of(
            &self.front_source,
            self.front.elements[index].span().start,
            FRONT_FIRST_LINE,
        )
    }

    pub fn elements(&self) -> impl Iterator<Item = &Element> {
        self.front.elements.iter().map(Spanned::get_ref)
    }

    pub fn scene_ids(&self) -> impl Iterator<Item = &str> {
        self.front.scenes.iter().map(|s| s.get_ref().as_str())
    }

    /// The first `# ` heading outside code fences, with its line.
    pub fn title_heading(&self) -> Option<(usize, &str)> {
        headings(&self.body, self.body_line)
            .find(|(_, level, _)| *level == 1)
            .map(|(line, _, text)| (line, text))
    }

    /// Text of every `## ` heading outside code fences.
    pub fn sections(&self) -> Vec<&str> {
        headings(&self.body, self.body_line)
            .filter(|(_, level, _)| *level == 2)
            .map(|(_, _, text)| text)
            .collect()
    }
}

/// The front matter source starts on line 2 (line 1 is `+++`).
const FRONT_FIRST_LINE: usize = 2;

/// Sections a feature file should have; missing ones produce warnings.
pub const RECOMMENDED_SECTIONS: [&str; 4] = ["하위 기능", "진입 경로", "조작 방법", "함정"];

/// Iterates `(line, level, text)` of ATX headings outside fenced code blocks.
fn headings(body: &str, first_line: usize) -> impl Iterator<Item = (usize, usize, &str)> {
    let mut in_fence = false;
    body.lines().enumerate().filter_map(move |(index, line)| {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            return None;
        }
        if in_fence {
            return None;
        }
        let level = line.bytes().take_while(|b| *b == b'#').count();
        let rest = &line[level..];
        if (1..=6).contains(&level) && rest.starts_with(' ') {
            Some((first_line + index, level, rest.trim()))
        } else {
            None
        }
    })
}

/// Splits `+++`-delimited front matter from the body.
/// Returns `(front matter source, body, body start line)`.
pub fn split_front_matter(text: &str) -> Result<(&str, &str, usize), (usize, String)> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut lines = text.split_inclusive('\n');
    let first = lines.next().unwrap_or("");
    if first.trim_end_matches(['\r', '\n']) != "+++" {
        return Err((
            1,
            "a feature file must start with a `+++` line opening TOML front matter".into(),
        ));
    }
    let start = first.len();
    let mut offset = start;
    for (index, line) in lines.enumerate() {
        if line.trim_end_matches(['\r', '\n']) == "+++" {
            let front = &text[start..offset];
            let body = &text[offset + line.len()..];
            // line 1 is the opening `+++`, the closing one is line index + 2.
            return Ok((front, body, index + 3));
        }
        offset += line.len();
    }
    Err((1, "front matter is not closed by a `+++` line".into()))
}

/// Parses one feature file, recording problems in `report`.
pub fn parse(file: &str, text: &str, report: &mut Report) -> Option<Feature> {
    let (front_source, body, body_line) = match split_front_matter(text) {
        Ok(parts) => parts,
        Err((line, message)) => {
            report.error(file, Some(line), "front_matter", message);
            return None;
        }
    };
    match toml::from_str::<FeatureFrontMatter>(front_source) {
        Ok(front) => Some(Feature {
            file: file.to_owned(),
            front,
            front_source: front_source.to_owned(),
            body: body.to_owned(),
            body_line,
        }),
        Err(error) => {
            report.error(
                file,
                toml_error_line(front_source, &error, FRONT_FIRST_LINE),
                "parse_error",
                error.message().to_owned(),
            );
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "+++\nschema_version = 1\nid = \"create-note\"\ntitle = \"메모 만들기\"\nsurfaces = [\"web\", \"macos\"]\nscenes = [\"create-note.basic\"]\n+++\n\n# 메모 만들기\n\n## 하위 기능\n```\n# not a heading\n```\n## 함정\n";

    #[test]
    fn splits_and_parses_front_matter() {
        let mut report = Report::default();
        let feature = parse("features/create-note.md", SAMPLE, &mut report).unwrap();
        assert!(report.errors.is_empty(), "{report:?}");
        assert_eq!(feature.id(), "create-note");
        assert_eq!(feature.id_line(), 3);
        assert_eq!(feature.scene_line(0), 6);
        assert_eq!(feature.body_line, 8);
        assert_eq!(
            feature.front.surfaces,
            vec![Surface("web".into()), Surface("macos".into())]
        );
        assert_eq!(feature.title_heading(), Some((9, "메모 만들기")));
        assert_eq!(feature.sections(), vec!["하위 기능", "함정"]);
    }

    #[test]
    fn reports_unknown_field_with_line() {
        let text = "+++\nschema_version = 1\nid = \"x\"\ntitle = \"t\"\nsurfaces = [\"web\"]\nowner = \"me\"\n+++\n# x\n";
        let mut report = Report::default();
        assert!(parse("features/x.md", text, &mut report).is_none());
        let issue = &report.errors[0];
        assert_eq!(issue.code, "parse_error");
        assert_eq!(issue.line, Some(6), "{issue:?}");
        assert!(issue.message.contains("owner"), "{}", issue.message);
    }

    #[test]
    fn reports_wrong_type_with_line() {
        let text = "+++\nschema_version = \"one\"\nid = \"x\"\ntitle = \"t\"\nsurfaces = [\"web\"]\n+++\n# x\n";
        let mut report = Report::default();
        assert!(parse("features/x.md", text, &mut report).is_none());
        assert_eq!(report.errors[0].line, Some(2));
    }

    #[test]
    fn rejects_missing_or_unclosed_front_matter() {
        assert_eq!(split_front_matter("# title\n").unwrap_err().0, 1);
        assert!(split_front_matter("+++\nid = 1\n").is_err());
        assert!(split_front_matter("---\nid: 1\n---\n").is_err());
        let (front, body, line) = split_front_matter("+++\r\na = 1\r\n+++\r\nbody").unwrap();
        assert_eq!((front, body, line), ("a = 1\r\n", "body", 4));
    }
}
