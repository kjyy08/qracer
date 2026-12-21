//! Evidence bundle of one session:
//!
//! ```text
//! <evidence_root>/<session-id>/
//!   steps.jsonl         one line per step, appended and fsynced
//!   snapshots/0001.json
//!   shots/0001.png
//!   summary.json        written when the bundle is finalized
//!   manifest.json       [{path, bytes, sha256}] of every other file
//! ```
//!
//! The summary keeps three statuses apart: whether steps returned, whether
//! checked conditions were met, and whether the evidence is complete.
//!
//! Every write goes through the privacy rules of [`crate::privacy`]: the
//! bundle knows whether the session is protected, and steps and snapshots
//! are sanitized right before they reach the disk.

pub mod manifest;
pub mod record;
pub mod stats;

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde_json::Value;

pub use record::{
    ConditionRecord, ConditionStatus, Counts, EvidenceStatus, ManifestEntry, MissingItem,
    ReturnedStatus, StepRecord, StepResult, Summary, TargetRecord,
};

use crate::privacy::{self, Reason, StepPrivacy};
use crate::session::SessionId;

pub const STEPS_FILE: &str = "steps.jsonl";
pub const SUMMARY_FILE: &str = "summary.json";

const PROTECTED_MISSING: &str = "reason withheld while sensitive data was protected";

const HASH_NOTE: &str = "manifest hashes show the files are unchanged since the bundle was \
                         finalized; they do not prove that the content is true";

pub fn png_size(bytes: &[u8]) -> Option<(u32, u32)> {
    const SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'];
    if bytes.len() < 24 || bytes[..8] != SIGNATURE || &bytes[12..16] != b"IHDR" {
        return None;
    }
    let width = u32::from_be_bytes(bytes[16..20].try_into().ok()?);
    let height = u32::from_be_bytes(bytes[20..24].try_into().ok()?);
    (width > 0 && height > 0).then_some((width, height))
}

pub fn read_steps(dir: &Path) -> io::Result<Vec<StepRecord>> {
    fs::read_to_string(dir.join(STEPS_FILE))?
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|line| serde_json::from_str(line).map_err(io::Error::other))
        .collect()
}

/// Current time as RFC 3339 in UTC.
pub fn now() -> String {
    jiff::Timestamp::now().to_string()
}

/// Identity of the session a bundle belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BundleMeta {
    pub session: SessionId,
    pub feature_id: Option<String>,
    pub scene_id: Option<String>,
    pub target: TargetRecord,
}

/// Writer for one session's evidence directory.
#[derive(Debug)]
pub struct EvidenceBundle {
    dir: PathBuf,
    meta: BundleMeta,
    started_at: String,
    next_seq: u64,
    snapshots: u32,
    shots: u32,
    counts: Counts,
    errors: BTreeMap<crate::ErrorCode, u64>,
    missing: Vec<MissingItem>,
    summary: Option<Summary>,
    protection: BTreeSet<Reason>,
    /// Interval reasons applied to what is stored, but not to the session:
    /// see [`EvidenceBundle::hold`].
    held: BTreeSet<Reason>,
}

impl EvidenceBundle {
    /// Creates `<root>/<session-id>/` with its `snapshots/` and `shots/` folders.
    pub fn create(root: &Path, meta: BundleMeta) -> io::Result<Self> {
        let dir = root.join(meta.session.as_str());
        if dir.exists() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("evidence directory {} already exists", dir.display()),
            ));
        }
        fs::create_dir_all(dir.join("snapshots"))?;
        fs::create_dir_all(dir.join("shots"))?;
        File::create(dir.join(STEPS_FILE))?.sync_all()?;
        Ok(EvidenceBundle {
            dir,
            meta,
            started_at: now(),
            next_seq: 1,
            snapshots: 0,
            shots: 0,
            counts: Counts::default(),
            errors: BTreeMap::new(),
            missing: Vec::new(),
            summary: None,
            protection: BTreeSet::new(),
            held: BTreeSet::new(),
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn meta(&self) -> &BundleMeta {
        &self.meta
    }

    pub fn is_finalized(&self) -> bool {
        self.summary.is_some()
    }

    /// Updates the target once the adapter has identified it.
    pub fn set_target(&mut self, target: TargetRecord) {
        self.meta.target = target;
    }

    /// Reserves the next step sequence number.
    pub fn next_seq(&mut self) -> u64 {
        let seq = self.next_seq;
        self.next_seq += 1;
        seq
    }

    /// Starts protecting the session for `reason` (an interval reason:
    /// explicit or private window). Returns whether it was not already
    /// protected for that reason.
    pub fn protect(&mut self, reason: Reason) -> bool {
        reason.is_interval() && self.protection.insert(reason)
    }

    /// Ends every protection and returns the reasons that were active.
    pub fn release(&mut self) -> BTreeSet<Reason> {
        std::mem::take(&mut self.protection)
    }

    /// Why the session is protected now; empty when it is not.
    pub fn protection(&self) -> &BTreeSet<Reason> {
        &self.protection
    }

    pub fn is_protected(&self) -> bool {
        !self.protection.is_empty()
    }

    /// Stores what follows as if the session were protected for the interval
    /// reasons among `reasons`, until [`EvidenceBundle::unhold`], without
    /// protecting the session itself (`shot` and recordings are not
    /// affected). Used while reobserving an action sent under protection
    /// after the interval ended.
    pub fn hold(&mut self, reasons: impl IntoIterator<Item = Reason>) {
        self.held
            .extend(reasons.into_iter().filter(|r| r.is_interval()));
    }

    /// Ends [`EvidenceBundle::hold`].
    pub fn unhold(&mut self) {
        self.held.clear();
    }

    /// The interval reasons applied to what is stored now.
    /// The interval reasons steps are stored under now: the session's
    /// protection and any hold.
    pub fn storage_protection(&self) -> BTreeSet<Reason> {
        self.protection.union(&self.held).copied().collect()
    }

    /// The step as it will be stored: the session's protection is added to
    /// its privacy reasons and the privacy rules are applied.
    pub fn prepare_step(&self, mut step: StepRecord) -> StepRecord {
        let protection = self.storage_protection();
        if !protection.is_empty() {
            step.privacy
                .get_or_insert_with(StepPrivacy::default)
                .reasons
                .extend(protection);
        }
        privacy::sanitize_step(&mut step);
        step
    }

    /// Writes `snapshots/NNNN.json` and returns its relative path. Values of
    /// sensitive nodes are withheld, and all text while protected.
    pub fn write_snapshot(&mut self, snapshot: &Value) -> io::Result<String> {
        let mut snapshot = snapshot.clone();
        privacy::sanitize_snapshot(&mut snapshot, &self.storage_protection());
        self.snapshots += 1;
        let rel = format!("snapshots/{:04}.json", self.snapshots);
        let mut file = File::create(self.dir.join(&rel))?;
        serde_json::to_writer_pretty(&mut file, &snapshot).map_err(io::Error::other)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        Ok(rel)
    }

    /// Reserves `shots/NNNN.png` and returns `(relative path, absolute path)`.
    pub fn reserve_shot(&mut self) -> (String, PathBuf) {
        self.shots += 1;
        let rel = format!("shots/{:04}.png", self.shots);
        let abs = self.dir.join(&rel);
        (rel, abs)
    }

    pub fn shot_number(&self) -> u32 {
        self.shots
    }

    pub fn write_shot_meta(&mut self, png_rel: &str, meta: &Value) -> io::Result<String> {
        let rel = png_rel
            .strip_suffix(".png")
            .map_or_else(|| format!("{png_rel}.json"), |stem| format!("{stem}.json"));
        write_json(&self.dir.join(&rel), meta)?;
        Ok(rel)
    }

    /// Records that an expected artifact could not be written.
    pub fn record_missing(&mut self, item: impl Into<String>, reason: impl Into<String>) {
        let reason = if !self.storage_protection().is_empty() {
            PROTECTED_MISSING.to_owned()
        } else {
            reason.into()
        };
        self.missing.push(MissingItem {
            item: item.into(),
            reason,
        });
    }

    /// Appends one line to `steps.jsonl` and fsyncs it. The line is the step
    /// as [`EvidenceBundle::prepare_step`] returns it.
    pub fn append_step(&mut self, step: &StepRecord) -> io::Result<()> {
        let step = &self.prepare_step(step.clone());
        let mut line = serde_json::to_vec(step).map_err(io::Error::other)?;
        line.push(b'\n');
        let mut file = OpenOptions::new()
            .append(true)
            .open(self.dir.join(STEPS_FILE))?;
        file.write_all(&line)?;
        file.sync_data()?;
        self.counts.add(step);
        if let Some(error) = &step.result.error {
            *self.errors.entry(error.code).or_default() += 1;
        }
        Ok(())
    }

    /// The summary as it would be written now.
    pub fn current_summary(&self) -> Summary {
        Summary {
            session: self.meta.session.clone(),
            feature_id: self.meta.feature_id.clone(),
            scene_id: self.meta.scene_id.clone(),
            target: self.meta.target.clone(),
            started_at: self.started_at.clone(),
            finished_at: now(),
            returned: self.counts.returned_status(),
            conditions: self.counts.condition_status(),
            evidence: self.evidence_status(),
            counts: self.counts.clone(),
            errors: self.errors.clone(),
            missing: self.missing.clone(),
            note: HASH_NOTE.to_owned(),
        }
    }

    fn evidence_status(&self) -> EvidenceStatus {
        if self.missing.is_empty() {
            EvidenceStatus::Complete
        } else if self.counts.artifacts == 0 {
            EvidenceStatus::Missing
        } else {
            EvidenceStatus::Partial
        }
    }

    /// Writes `summary.json` and `manifest.json`. Calling it again returns the
    /// first summary without rewriting anything.
    pub fn finalize(&mut self) -> io::Result<Summary> {
        if let Some(summary) = &self.summary {
            return Ok(summary.clone());
        }
        let summary = self.current_summary();
        write_json(&self.dir.join(SUMMARY_FILE), &summary)?;
        let entries = manifest::build(&self.dir)?;
        write_json(&self.dir.join(manifest::MANIFEST_FILE), &entries)?;
        self.summary = Some(summary.clone());
        Ok(summary)
    }
}

fn write_json(path: &Path, value: &impl serde::Serialize) -> io::Result<()> {
    let mut file = File::create(path)?;
    serde_json::to_writer_pretty(&mut file, value).map_err(io::Error::other)?;
    file.write_all(b"\n")?;
    file.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{Error, ErrorCode};

    #[test]
    fn png_size_reads_the_header_only_of_a_png() {
        let mut bytes = vec![0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'];
        bytes.extend_from_slice(&13u32.to_be_bytes());
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&640u32.to_be_bytes());
        bytes.extend_from_slice(&480u32.to_be_bytes());
        assert_eq!(png_size(&bytes), Some((640, 480)));
        assert_eq!(png_size(&bytes[..20]), None);
        assert_eq!(png_size(b"GIF89a not a png at all"), None);
    }
    use serde_json::json;

    fn meta() -> BundleMeta {
        BundleMeta {
            session: SessionId::parse("S1").unwrap(),
            feature_id: Some("create-note".into()),
            scene_id: None,
            target: TargetRecord {
                adapter: "fake".into(),
                identity: Some("demo".into()),
                version: None,
            },
        }
    }

    fn step(bundle: &mut EvidenceBundle, op: &str, result: StepResult) -> StepRecord {
        StepRecord {
            seq: bundle.next_seq(),
            ts_start: now(),
            ts_end: now(),
            session: bundle.meta().session.clone(),
            feature_id: None,
            scene_id: None,
            target: bundle.meta().target.clone(),
            op: op.into(),
            request: json!({}),
            producer: None,
            generation: None,
            result,
            input_class: None,
            input_path: None,
            fallback_reason: None,
            foreground_switched: None,
            focus_change_observed: None,
            condition: None,
            artifacts: vec![],
            diagnostics: None,
            verification: None,
            shot: None,
            target_profile: None,
            restored: None,
            detail: None,
            privacy: None,
        }
    }

    #[test]
    fn reads_serving_build_metadata_and_legacy_steps() {
        let root = tempfile::tempdir().unwrap();
        let mut bundle = EvidenceBundle::create(root.path(), meta()).unwrap();
        let mut prepared = step(&mut bundle, "prepare", StepResult::ok());
        prepared.producer = Some(serde_json::json!({"version": "0.1.0 (abcdef0 2026-12-10)"}));
        bundle.append_step(&prepared).unwrap();
        let legacy = step(&mut bundle, "snapshot", StepResult::ok());
        bundle.append_step(&legacy).unwrap();
        let raw = std::fs::read_to_string(bundle.dir().join(STEPS_FILE)).unwrap();
        let lines: Vec<Value> = raw
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert!(lines[0]["request"].get("producer").is_none());
        assert!(lines[1].get("producer").is_none());
        let loaded = read_steps(bundle.dir()).unwrap();
        assert_eq!(loaded[0], prepared);
        assert_eq!(loaded[1], legacy);
    }

    #[test]
    fn writes_steps_summary_and_verifiable_manifest() {
        let root = tempfile::tempdir().unwrap();
        let mut bundle = EvidenceBundle::create(root.path(), meta()).unwrap();
        assert_eq!(bundle.dir(), root.path().join("S1"));

        let mut first = step(&mut bundle, "snapshot", StepResult::ok());
        first.artifacts.push(
            bundle
                .write_snapshot(&json!({"root": {"element": 1}}))
                .unwrap(),
        );
        bundle.append_step(&first).unwrap();

        let mut second = step(&mut bundle, "act", StepResult::ok());
        second.condition = Some(ConditionRecord {
            expectation: json!({"find": {"name": "x"}}),
            met: false,
            generation: Some(2),
        });
        bundle.append_step(&second).unwrap();

        let third = step(
            &mut bundle,
            "act",
            StepResult::failed(Error::new(ErrorCode::FocusRequired, "no")),
        );
        bundle.append_step(&third).unwrap();
        let fourth = step(
            &mut bundle,
            "act",
            StepResult::failed(Error::new(ErrorCode::Unsupported, "no")),
        );
        bundle.append_step(&fourth).unwrap();
        let fifth = step(
            &mut bundle,
            "shot",
            StepResult::failed(Error::new(ErrorCode::Timeout, "slow")),
        );
        bundle.append_step(&fifth).unwrap();
        bundle.record_missing("shots/0001.png", "adapter timed out");

        let summary = bundle.finalize().unwrap();
        assert_eq!(summary.returned, ReturnedStatus::Partial);
        assert_eq!(summary.conditions, ConditionStatus::Unmet);
        assert_eq!(summary.evidence, EvidenceStatus::Partial);
        assert_eq!(
            (
                summary.counts.steps,
                summary.counts.returned,
                summary.counts.skipped,
                summary.counts.unsupported,
                summary.counts.failed
            ),
            (5, 2, 1, 1, 1)
        );
        assert_eq!(summary.errors[&ErrorCode::Timeout], 1);

        let lines = fs::read_to_string(bundle.dir().join(STEPS_FILE)).unwrap();
        let seqs: Vec<u64> = lines
            .lines()
            .map(|l| serde_json::from_str::<StepRecord>(l).unwrap().seq)
            .collect();
        assert_eq!(seqs, vec![1, 2, 3, 4, 5]);

        let on_disk: Summary =
            serde_json::from_slice(&fs::read(bundle.dir().join(SUMMARY_FILE)).unwrap()).unwrap();
        assert_eq!(on_disk, summary);
        assert!(manifest::verify(bundle.dir()).unwrap().is_empty());
        let listed: Vec<ManifestEntry> =
            serde_json::from_slice(&fs::read(bundle.dir().join(manifest::MANIFEST_FILE)).unwrap())
                .unwrap();
        let paths: Vec<&str> = listed.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(
            paths,
            vec!["snapshots/0001.json", "steps.jsonl", "summary.json"]
        );

        // finalize is idempotent
        assert_eq!(bundle.finalize().unwrap(), summary);
    }

    #[test]
    fn statuses_for_clean_and_empty_bundles() {
        let root = tempfile::tempdir().unwrap();
        let mut bundle = EvidenceBundle::create(root.path(), meta()).unwrap();
        let summary = bundle.current_summary();
        assert_eq!(summary.returned, ReturnedStatus::None);
        assert_eq!(summary.conditions, ConditionStatus::NotChecked);
        assert_eq!(summary.evidence, EvidenceStatus::Complete);

        let ok = step(&mut bundle, "prepare", StepResult::ok());
        bundle.append_step(&ok).unwrap();
        bundle.record_missing("snapshots/0001.json", "disk full");
        let summary = bundle.finalize().unwrap();
        assert_eq!(summary.returned, ReturnedStatus::All);
        assert_eq!(summary.evidence, EvidenceStatus::Missing);
    }

    #[test]
    fn a_protected_bundle_writes_no_screen_or_input_text_anywhere() {
        const MARK: &str = "SYNTH-SECRET-3XW8";
        let root = tempfile::tempdir().unwrap();
        let mut bundle = EvidenceBundle::create(root.path(), meta()).unwrap();
        assert!(bundle.protect(Reason::Explicit));
        assert!(!bundle.protect(Reason::Explicit), "already protected");
        assert!(
            !bundle.protect(Reason::SensitiveTarget),
            "not an interval reason"
        );

        let mut checked = step(&mut bundle, "act", StepResult::ok());
        checked.request =
            json!({"session": "S1", "op": "press", "expect": {"find": {"name": MARK}}});
        checked.detail = Some(json!({"delivery": {"status": "adapter_returned"}, "echo": MARK}));
        checked.artifacts.push(
            bundle
                .write_snapshot(&json!({"generation": 1, "root": {"ref": "@1:e1", "role": "text", "name": MARK}}))
                .unwrap(),
        );
        bundle.append_step(&checked).unwrap();
        bundle.record_missing("shots/0001.png", format!("capture of {MARK} failed"));

        let released = bundle.release();
        assert_eq!(released, BTreeSet::from([Reason::Explicit]));
        let mut ordinary = step(&mut bundle, "act", StepResult::ok());
        ordinary.request =
            json!({"session": "S1", "op": "press", "expect": {"find": {"name": "Visible"}}});
        bundle.append_step(&ordinary).unwrap();
        let summary = bundle.finalize().unwrap();
        assert_eq!(summary.counts.privacy_applied, 1);

        for entry in fs::read_dir(bundle.dir().join("snapshots"))
            .unwrap()
            .chain(fs::read_dir(bundle.dir()).unwrap())
        {
            let path = entry.unwrap().path();
            if path.is_file() {
                let text = fs::read_to_string(&path).unwrap();
                assert!(!text.contains(MARK), "{} has the marker", path.display());
            }
        }
        let stored = read_steps(bundle.dir()).unwrap();
        assert!(stored[0].privacy.as_ref().unwrap().protected());
        assert_eq!(
            stored[0].detail,
            Some(json!({"delivery": {"status": "adapter_returned"}}))
        );
        assert_eq!(stored[1].request["expect"]["find"]["name"], "Visible");
        assert!(stored[1].privacy.is_none());
        assert!(manifest::verify(bundle.dir()).unwrap().is_empty());
    }

    #[test]
    fn refuses_to_reuse_an_existing_directory() {
        let root = tempfile::tempdir().unwrap();
        EvidenceBundle::create(root.path(), meta()).unwrap();
        let error = EvidenceBundle::create(root.path(), meta()).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
    }
}
