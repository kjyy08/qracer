//! Schema 2 parts of the map: verification status, sources, named elements
//! (`[[elements]]` in feature files) and the evidence that backs them.

use serde::{Deserialize, Serialize};

use crate::condition::Find;

/// How far a feature is known to work.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FeatureStatus {
    CodeBacked,
    Partial,
    Verified,
    Stale,
    Deprecated,
}

/// What backs one element: code only, an observation, or a known mismatch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ElementStatus {
    CodeBacked,
    Verified,
    Mismatch,
    Stale,
}

impl ElementStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            ElementStatus::CodeBacked => "code-backed",
            ElementStatus::Verified => "verified",
            ElementStatus::Mismatch => "mismatch",
            ElementStatus::Stale => "stale",
        }
    }
}

/// Whether a scene has been run and passed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SceneStatus {
    CodeBacked,
    Verified,
    Failing,
    Stale,
}

impl SceneStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            SceneStatus::CodeBacked => "code-backed",
            SceneStatus::Verified => "verified",
            SceneStatus::Failing => "failing",
            SceneStatus::Stale => "stale",
        }
    }
}

/// Where a feature lives in the product's code.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Source {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourcePath {
    pub path: String,
    pub line: Option<usize>,
}

impl SourcePath {
    pub fn parse(value: &str) -> Result<Self, String> {
        let (path, line) = match value.rsplit_once(':') {
            Some((path, line)) => {
                let line = line.parse::<usize>().map_err(|_| "invalid source line")?;
                if line == 0 {
                    return Err("source line must be positive".into());
                }
                (path, Some(line))
            }
            None => (value, None),
        };
        if path.starts_with('/') || path.contains(['\\', ':', '*', '?', '[', ']']) {
            return Err("use a repository-relative path; glob patterns are unsupported".into());
        }
        let mut parts = Vec::new();
        for part in path.split('/') {
            match part {
                ".." => return Err("parent traversal is forbidden".into()),
                "" | "." => (),
                _ => parts.push(part),
            }
        }
        if parts.is_empty() {
            return Err("source path must not be empty".into());
        }
        Ok(Self {
            path: parts.join("/"),
            line,
        })
    }

    pub fn matches(&self, changed: &Self, prefix: bool) -> bool {
        self.path == changed.path
            || (prefix
                && changed
                    .path
                    .strip_prefix(&self.path)
                    .is_some_and(|rest| rest.starts_with('/')))
    }

    pub fn validate(&self, repo: &std::path::Path) -> Result<(), (&'static str, String)> {
        let root = repo
            .canonicalize()
            .map_err(|e| ("invalid_repo", e.to_string()))?;
        let path = root
            .join(&self.path)
            .canonicalize()
            .map_err(|e| ("missing_source_path", format!("{}: {e}", self.path)))?;
        if !path.starts_with(&root) {
            return Err((
                "source_path_escape",
                format!("{} escapes the repository", self.path),
            ));
        }
        if let Some(line) = self.line {
            let text =
                std::fs::read_to_string(&path).map_err(|e| ("source_read_error", e.to_string()))?;
            if line > text.lines().count() {
                return Err((
                    "missing_source_line",
                    format!("{}:{line} exceeds the file's lines", self.path),
                ));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod source_path_tests {
    use super::SourcePath;

    #[test]
    fn paths_normalize_and_match_at_component_boundaries() {
        let path = SourcePath::parse("./src//button.rs:2").unwrap();
        assert_eq!(path.path, "src/button.rs");
        assert_eq!(path.line, Some(2));
        let dir = SourcePath::parse("src/").unwrap();
        assert!(dir.matches(&path, true));
        assert!(!dir.matches(&path, false));
        assert!(!dir.matches(&SourcePath::parse("src-other/file").unwrap(), true));
        for invalid in [
            "../x", "src/../x", "/x", "src/*.rs", "x:0", "x:bad", "C:\\x", "",
        ] {
            assert!(SourcePath::parse(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn checks_existence_and_line_bounds() {
        let repo = tempfile::tempdir().unwrap();
        std::fs::write(repo.path().join("file"), "one\ntwo\n").unwrap();
        assert!(
            SourcePath::parse("file:2")
                .unwrap()
                .validate(repo.path())
                .is_ok()
        );
        assert_eq!(
            SourcePath::parse("file:3")
                .unwrap()
                .validate(repo.path())
                .unwrap_err()
                .0,
            "missing_source_line"
        );
        assert_eq!(
            SourcePath::parse("gone")
                .unwrap()
                .validate(repo.path())
                .unwrap_err()
                .0,
            "missing_source_path"
        );
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_escape() {
        let repo = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), repo.path().join("link")).unwrap();
        assert_eq!(
            SourcePath::parse("link")
                .unwrap()
                .validate(repo.path())
                .unwrap_err()
                .0,
            "source_path_escape"
        );
    }
}

/// The run that observed an element: an evidence bundle of `qracer map run`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Observed {
    pub session: String,
    pub generation: u64,
    pub identity: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qracer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
}

/// The last `qracer map run` of a scene, written by `qracer map promote`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LastRun {
    pub session: String,
    pub result: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qracer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
    /// How the run's act steps were sent: `human`, `semantic` or `mixed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<String>,
}

/// A named element of a feature, referenced from scenes by `element = "<id>"`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Element {
    pub id: String,
    pub find: Find,
    /// Element id whose subtree the search is limited to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub within: Option<String>,
    /// 1-based pick among several matches, in tree order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nth: Option<u32>,
    /// Element ids a user goes through to reach this one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub entry: Vec<String>,
    /// `path:line` in the product's code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<ElementStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed: Option<Observed>,
}

impl Element {
    /// Status as written, `unknown` when absent.
    pub fn status_name(&self) -> &'static str {
        self.status.map_or("unknown", ElementStatus::as_str)
    }
}

/// A pixel point of the screenshot `qracer map run` takes right before the step.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Point {
    pub x: f64,
    pub y: f64,
}

/// Scroll distance in points.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Delta {
    pub dx: f64,
    pub dy: f64,
}
