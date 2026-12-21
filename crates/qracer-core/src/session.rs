//! Session identifiers, observation generations and element references.
//!
//! Every snapshot starts a new observation generation. Elements returned by a
//! snapshot are addressed as `@<generation>:e<n>`. A reference from any other
//! generation is rejected with `stale_ref`, so an action can never silently
//! land on a different element after the UI changed. The short form `@e12` is
//! not accepted for the same reason.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::protocol::{Error, ErrorCode, Result};

/// Opaque session identifier (a ULID).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SessionId(String);

impl SessionId {
    pub fn generate() -> Self {
        SessionId(ulid::Ulid::generate().to_string())
    }

    /// Accepts identifiers made of ASCII letters, digits, `-` and `_` (1..=64 chars),
    /// which keeps them safe to use as directory names.
    pub fn parse(text: &str) -> Result<Self> {
        let valid = !text.is_empty()
            && text.len() <= 64
            && text
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
        if valid {
            Ok(SessionId(text.to_owned()))
        } else {
            Err(Error::invalid_args(format!(
                "invalid session id {text:?}: expected 1-64 characters of [A-Za-z0-9_-]"
            )))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for SessionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A reference to element `e<element>` observed in snapshot generation `generation`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ElementRef {
    pub generation: u64,
    pub element: u32,
}

impl ElementRef {
    pub fn new(generation: u64, element: u32) -> Self {
        ElementRef {
            generation,
            element,
        }
    }
}

impl fmt::Display for ElementRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "@{}:e{}", self.generation, self.element)
    }
}

impl FromStr for ElementRef {
    type Err = Error;

    fn from_str(text: &str) -> Result<Self> {
        let invalid = |why: &str| {
            Error::invalid_args(format!(
                "invalid element ref: {why}; expected @<generation>:e<n> such as @3:e12"
            ))
        };
        let rest = text
            .strip_prefix('@')
            .ok_or_else(|| invalid("missing leading '@'"))?;
        let Some((generation, element)) = rest.split_once(':') else {
            if rest.starts_with('e') {
                return Err(invalid(
                    "the short form without a generation is not accepted",
                ));
            }
            return Err(invalid("missing ':'"));
        };
        let generation = parse_number::<u64>(generation)
            .filter(|g| *g > 0)
            .ok_or_else(|| invalid("generation must be a positive integer"))?;
        let element = element
            .strip_prefix('e')
            .and_then(parse_number::<u32>)
            .ok_or_else(|| invalid("element must be e<n>"))?;
        Ok(ElementRef::new(generation, element))
    }
}

/// Parses a plain decimal number without sign, whitespace or leading `+`.
fn parse_number<T: FromStr>(text: &str) -> Option<T> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

impl Serialize for ElementRef {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for ElementRef {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.parse().map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ShotPoint {
    pub shot: u64,
    pub x: f64,
    pub y: f64,
}

impl ShotPoint {
    pub fn shot_id(&self) -> String {
        format!("s{}", self.shot)
    }
}

impl fmt::Display for ShotPoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "s{}:{},{}", self.shot, self.x, self.y)
    }
}

impl FromStr for ShotPoint {
    type Err = Error;

    fn from_str(text: &str) -> Result<Self> {
        let invalid = |why: &str| {
            Error::invalid_args(format!(
                "invalid screenshot point {text:?}: {why}; expected s<shot>:<x>,<y> such as s2:412,88"
            ))
        };
        let (shot, xy) = text.split_once(':').ok_or_else(|| invalid("missing ':'"))?;
        let shot = shot
            .strip_prefix('s')
            .and_then(parse_number::<u64>)
            .filter(|n| *n > 0)
            .ok_or_else(|| invalid("the shot must be s<n> with n > 0"))?;
        let (x, y) = xy.split_once(',').ok_or_else(|| invalid("missing ','"))?;
        let coordinate = |part: &str| {
            part.parse::<f64>()
                .ok()
                .filter(|v| v.is_finite() && *v >= 0.0 && !part.starts_with('+'))
                .ok_or_else(|| invalid("coordinates must be non-negative pixel numbers"))
        };
        Ok(ShotPoint {
            shot,
            x: coordinate(x)?,
            y: coordinate(y)?,
        })
    }
}

impl Serialize for ShotPoint {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for ShotPoint {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.parse().map_err(serde::de::Error::custom)
    }
}

/// Tracks the observation generation of one session.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Observation {
    generation: u64,
    /// Whether the snapshot of `generation` succeeded. Refs of a failed
    /// snapshot's generation point at nothing the agent has seen.
    observed: bool,
    /// The generation was raised because the session moved to another tab
    /// or window, not by a snapshot.
    moved: bool,
}

impl Observation {
    /// Generation of the latest snapshot; 0 before the first snapshot.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Starts a new observation. Called before the adapter is asked for a
    /// snapshot, so references from earlier generations become stale even if
    /// the snapshot itself fails.
    pub fn begin_snapshot(&mut self) -> u64 {
        self.generation += 1;
        self.observed = false;
        self.moved = false;
        self.generation
    }

    /// The session now works on another tab or window: every earlier ref
    /// names an element of a page it no longer works on.
    pub fn moved(&mut self) -> u64 {
        self.generation += 1;
        self.observed = false;
        self.moved = true;
        self.generation
    }

    /// Marks the snapshot of the current generation as taken; only then are
    /// its refs accepted.
    pub fn snapshot_succeeded(&mut self) {
        self.observed = true;
    }

    /// Returns the element number if `reference` belongs to the current generation.
    pub fn resolve(&self, reference: &ElementRef) -> Result<u32> {
        if self.generation == 0 {
            return Err(Error::new(
                ErrorCode::StaleRef,
                format!("{reference} cannot be used: no snapshot has been taken in this session"),
            )
            .with_details(serde_json::json!({"ref": reference, "current_generation": 0})));
        }
        if reference.generation != self.generation {
            let mut details = serde_json::json!({
                "ref": reference,
                "current_generation": self.generation,
            });
            let moved = if self.moved {
                details["reason"] = "tab_switched".into();
                " (the session switched tabs since)"
            } else {
                ""
            };
            return Err(Error::new(
                ErrorCode::StaleRef,
                format!(
                    "{reference} is from generation {}, current generation is {}{moved}; take a new snapshot",
                    reference.generation, self.generation
                ),
            )
            .with_details(details));
        }
        if !self.observed && self.moved {
            return Err(Error::new(
                ErrorCode::StaleRef,
                format!(
                    "{reference} cannot be used: the session switched tabs after generation {}; take a new snapshot",
                    self.generation - 1
                ),
            )
            .with_details(serde_json::json!({
                "ref": reference,
                "current_generation": self.generation,
                "reason": "tab_switched",
            })));
        }
        if !self.observed {
            return Err(Error::new(
                ErrorCode::StaleRef,
                format!(
                    "{reference} cannot be used: the snapshot of generation {} failed; take a new snapshot",
                    self.generation
                ),
            )
            .with_details(serde_json::json!({
                "ref": reference,
                "current_generation": self.generation,
                "snapshot_failed": true,
            })));
        }
        Ok(reference.element)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_full_reference() {
        let r: ElementRef = "@3:e12".parse().unwrap();
        assert_eq!(r, ElementRef::new(3, 12));
        assert_eq!(r.to_string(), "@3:e12");
    }

    #[test]
    fn rejects_short_form_and_malformed_references() {
        for text in [
            "@e12", "e12", "@3", "@3:12", "@0:e1", "@-1:e1", "@3:e", "@3:e-1", "@+3:e1", "@3:e1x",
            "@ 3:e1", "",
        ] {
            let error = text.parse::<ElementRef>().unwrap_err();
            assert_eq!(error.code, ErrorCode::InvalidArgs, "{text:?}");
        }
        let short = "@e12".parse::<ElementRef>().unwrap_err();
        assert!(short.message.contains("short form"), "{}", short.message);
    }

    #[test]
    fn reference_serializes_as_string() {
        let r = ElementRef::new(2, 5);
        assert_eq!(serde_json::to_string(&r).unwrap(), "\"@2:e5\"");
        let back: ElementRef = serde_json::from_str("\"@2:e5\"").unwrap();
        assert_eq!(back, r);
        assert!(serde_json::from_str::<ElementRef>("\"@e5\"").is_err());
    }

    /// Harm if it fails: a ref read in one tab presses an element of the
    /// tab the session switched to.
    #[test]
    fn a_tab_switch_makes_every_earlier_ref_stale_until_the_next_snapshot() {
        let mut obs = Observation::default();
        obs.begin_snapshot();
        obs.snapshot_succeeded();
        assert_eq!(obs.moved(), 2);
        let old = obs.resolve(&ElementRef::new(1, 3)).unwrap_err();
        assert_eq!(old.code, ErrorCode::StaleRef);
        assert_eq!(old.details["reason"], "tab_switched");
        let current = obs.resolve(&ElementRef::new(2, 3)).unwrap_err();
        assert_eq!(current.details["reason"], "tab_switched");
        assert_eq!(obs.begin_snapshot(), 3);
        obs.snapshot_succeeded();
        assert_eq!(obs.resolve(&ElementRef::new(3, 3)).unwrap(), 3);
        let after = obs.resolve(&ElementRef::new(2, 3)).unwrap_err();
        assert!(after.details.get("reason").is_none());
    }

    #[test]
    fn resolve_accepts_only_current_generation() {
        let mut obs = Observation::default();
        let before = obs.resolve(&ElementRef::new(1, 1)).unwrap_err();
        assert_eq!(before.code, ErrorCode::StaleRef);

        assert_eq!(obs.begin_snapshot(), 1);
        obs.snapshot_succeeded();
        assert_eq!(obs.resolve(&ElementRef::new(1, 4)).unwrap(), 4);

        assert_eq!(obs.begin_snapshot(), 2);
        obs.snapshot_succeeded();
        let stale = obs.resolve(&ElementRef::new(1, 4)).unwrap_err();
        assert_eq!(stale.code, ErrorCode::StaleRef);
        assert_eq!(stale.details["current_generation"], 2);
        assert_eq!(stale.details["ref"], "@1:e4");

        let future = obs.resolve(&ElementRef::new(9, 4)).unwrap_err();
        assert_eq!(future.code, ErrorCode::StaleRef);
    }

    #[test]
    fn refs_of_a_failed_snapshot_are_stale() {
        let mut obs = Observation::default();
        obs.begin_snapshot();
        obs.snapshot_succeeded();
        assert_eq!(obs.begin_snapshot(), 2);
        // The snapshot of generation 2 failed: neither its refs nor older ones work.
        let failed = obs.resolve(&ElementRef::new(2, 4)).unwrap_err();
        assert_eq!(failed.code, ErrorCode::StaleRef);
        assert_eq!(failed.details["snapshot_failed"], true);
        assert_eq!(
            obs.resolve(&ElementRef::new(1, 4)).unwrap_err().code,
            ErrorCode::StaleRef
        );
        // A later successful snapshot makes its own generation usable again.
        assert_eq!(obs.begin_snapshot(), 3);
        obs.snapshot_succeeded();
        assert_eq!(obs.resolve(&ElementRef::new(3, 4)).unwrap(), 4);
    }

    #[test]
    fn screenshot_points_parse_and_print() {
        let point: ShotPoint = "s2:412,88.5".parse().unwrap();
        assert_eq!((point.shot, point.x, point.y), (2, 412.0, 88.5));
        assert_eq!(point.to_string(), "s2:412,88.5");
        assert_eq!(point.shot_id(), "s2");
        for bad in [
            "2:1,1", "s0:1,1", "s1:1", "s1:-1,2", "s1:a,2", "s1:+1,2", "s1:inf,2", "s:1,1",
        ] {
            assert_eq!(
                bad.parse::<ShotPoint>().unwrap_err().code,
                ErrorCode::InvalidArgs,
                "{bad}"
            );
        }
    }

    #[test]
    fn session_ids_are_path_safe() {
        let id = SessionId::generate();
        assert_eq!(SessionId::parse(id.as_str()).unwrap(), id);
        for bad in ["", "../x", "a/b", "a b", &"x".repeat(65)] {
            assert_eq!(
                SessionId::parse(bad).unwrap_err().code,
                ErrorCode::InvalidArgs
            );
        }
    }
}
