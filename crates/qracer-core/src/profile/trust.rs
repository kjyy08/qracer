//! `$QRACER_HOME/trust/profiles.json`: which project template each trusted
//! profile was installed from, and its SHA-256 then.
//!
//! `qracer profile trust` copies a template's bytes to
//! `$QRACER_HOME/profiles/<name>.toml` after a person approved them. Only
//! that copy is ever run, so a template changed afterwards changes nothing
//! until it is trusted again; the recorded hash tells that it drifted.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::protocol::{Error, ErrorCode, Result};

pub const TRUST_SCHEMA_VERSION: u32 = 1;

pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Approval {
    /// A person confirmed the review at a terminal.
    Interactive,
    /// The exact SHA-256 was given, as the user config allows.
    Sha256,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrustEntry {
    pub origin_path: PathBuf,
    pub origin_sha256: String,
    pub snapshot_sha256: String,
    pub approved_at: String,
    pub approved_via: Approval,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrustLedger {
    pub schema_version: u32,
    #[serde(default)]
    pub profiles: BTreeMap<String, TrustEntry>,
}

/// How a trusted profile compares with its project template.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum TrustStatus {
    /// The template has the approved bytes.
    Current,
    /// The template changed since it was approved; the approved copy is still the one run.
    Drifted {
        template: PathBuf,
        template_sha256: String,
        approved_sha256: String,
    },
    /// The workspace has no template of this name.
    NoTemplate,
    /// Written in `$QRACER_HOME` by hand, not installed from a template.
    Local,
}

impl TrustLedger {
    pub fn new() -> Self {
        TrustLedger {
            schema_version: TRUST_SCHEMA_VERSION,
            profiles: BTreeMap::new(),
        }
    }

    pub fn parse(text: &str) -> Result<TrustLedger> {
        let ledger: TrustLedger = serde_json::from_str(text).map_err(|e| {
            Error::invalid_args(format!("the profile trust record is not valid: {e}"))
        })?;
        if ledger.schema_version != TRUST_SCHEMA_VERSION {
            return Err(Error::invalid_args(format!(
                "the profile trust record has schema_version {}, expected {TRUST_SCHEMA_VERSION}",
                ledger.schema_version
            )));
        }
        Ok(ledger)
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).expect("trust ledger serializes") + "\n"
    }

    /// Compares the template at `template` (its bytes, if it exists) with
    /// what was approved for `name`.
    pub fn status(
        &self,
        name: &str,
        template: &std::path::Path,
        bytes: Option<&[u8]>,
    ) -> TrustStatus {
        let Some(entry) = self.profiles.get(name) else {
            return TrustStatus::Local;
        };
        let Some(bytes) = bytes else {
            return TrustStatus::NoTemplate;
        };
        let template_sha256 = sha256_hex(bytes);
        if template_sha256 == entry.origin_sha256 {
            TrustStatus::Current
        } else {
            TrustStatus::Drifted {
                template: template.to_path_buf(),
                template_sha256,
                approved_sha256: entry.origin_sha256.clone(),
            }
        }
    }
}

/// How `qracer profile trust` may approve a template whose SHA-256 is
/// `actual`. At a terminal a person confirms the review. Anywhere else
/// (an agent's shell, CI) only the user config's
/// `[profile_trust] allow_noninteractive_sha256 = true` together with the
/// exact `--sha256` approves it, so an agent cannot trust what it cloned.
pub fn approval(
    interactive: bool,
    allow_noninteractive_sha256: bool,
    given_sha256: Option<&str>,
    actual: &str,
) -> Result<Approval> {
    let refuse = |reason: &str, message: String| {
        Err(Error::new(ErrorCode::UntrustedProfile, message)
            .with_details(json!({"reason": reason, "sha256": actual})))
    };
    if let Some(given) = given_sha256 {
        if given.len() != 64 || !given.bytes().all(|b| b.is_ascii_hexdigit()) {
            return refuse(
                "sha256_malformed",
                "--sha256 must be the 64 hexadecimal digits of the template's SHA-256".into(),
            );
        }
        if !given.eq_ignore_ascii_case(actual) {
            return refuse(
                "sha256_mismatch",
                format!("--sha256 {given} is not the template's SHA-256 {actual}"),
            );
        }
    }
    if interactive {
        return Ok(Approval::Interactive);
    }
    if !allow_noninteractive_sha256 {
        return refuse(
            "noninteractive_trust_disabled",
            "profile trust needs a person at a terminal to review and confirm it; to approve without one, \
             set [profile_trust] allow_noninteractive_sha256 = true in $QRACER_HOME/config.toml and pass --sha256"
                .into(),
        );
    }
    if given_sha256.is_none() {
        return refuse(
            "sha256_required",
            format!(
                "without a terminal, profile trust needs --sha256 {actual} after the template was reviewed"
            ),
        );
    }
    Ok(Approval::Sha256)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    const HASH: &str = "8f434346648f6b96df89dda901c5176b10a6d83961dd3c1ac88b59b2dc327aa4";

    /// Harm if it fails: an agent approves a template it cloned itself, and
    /// qracer runs whatever that repository wants.
    #[test]
    fn without_a_terminal_only_the_user_policy_and_the_exact_hash_approve() {
        let code = |result: Result<Approval>| result.unwrap_err().details["reason"].clone();
        assert_eq!(
            code(approval(false, false, None, HASH)),
            "noninteractive_trust_disabled"
        );
        assert_eq!(
            code(approval(false, false, Some(HASH), HASH)),
            "noninteractive_trust_disabled"
        );
        assert_eq!(code(approval(false, true, None, HASH)), "sha256_required");
        assert_eq!(
            code(approval(false, true, Some(&HASH.replace('8', "9")), HASH)),
            "sha256_mismatch"
        );
        assert_eq!(
            code(approval(false, true, Some("abc"), HASH)),
            "sha256_malformed"
        );
        assert_eq!(
            approval(false, true, Some(HASH), HASH).unwrap(),
            Approval::Sha256
        );
        assert_eq!(
            approval(false, true, Some(&HASH.to_uppercase()), HASH).unwrap(),
            Approval::Sha256
        );
        assert_eq!(
            approval(true, false, None, HASH).unwrap(),
            Approval::Interactive
        );
        assert_eq!(
            code(approval(true, false, Some("0".repeat(64).as_str()), HASH)),
            "sha256_mismatch"
        );
        let error = approval(false, false, None, HASH).unwrap_err();
        assert_eq!(error.code, ErrorCode::UntrustedProfile);
        assert_eq!(error.code.exit_code(), 2);
    }

    /// Harm if it fails: a template changed after approval looks approved,
    /// and a person never reviews the change.
    #[test]
    fn one_changed_byte_of_the_template_is_drift() {
        let template = b"schema_version = 1\n";
        let mut ledger = TrustLedger::new();
        ledger.profiles.insert(
            "app".into(),
            TrustEntry {
                origin_path: "/w/qracer/profiles/app.toml".into(),
                origin_sha256: sha256_hex(template),
                snapshot_sha256: sha256_hex(template),
                approved_at: "2026-12-14T00:00:00Z".into(),
                approved_via: Approval::Interactive,
            },
        );
        let path = Path::new("/w2/qracer/profiles/app.toml");
        assert_eq!(
            ledger.status("app", path, Some(template)),
            TrustStatus::Current
        );
        let changed = b"schema_version = 2\n";
        match ledger.status("app", path, Some(changed)) {
            TrustStatus::Drifted {
                template_sha256,
                approved_sha256,
                ..
            } => {
                assert_eq!(template_sha256, sha256_hex(changed));
                assert_eq!(approved_sha256, sha256_hex(template));
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(ledger.status("app", path, None), TrustStatus::NoTemplate);
        assert_eq!(
            ledger.status("other", path, Some(template)),
            TrustStatus::Local
        );
        let round = TrustLedger::parse(&ledger.to_json()).unwrap();
        assert_eq!(round, ledger);
        assert!(TrustLedger::parse("{\"schema_version\":2}").is_err());
    }

    #[test]
    fn hashes_are_lower_case_hex() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
