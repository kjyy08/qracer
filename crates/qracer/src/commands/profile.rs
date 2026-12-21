//! `qracer profile list|show|validate|trust|diff|revoke|cache`: trusted QA
//! profiles in `$QRACER_HOME/profiles/` and the project templates they are
//! installed from. Nothing here runs a profile's programs.

use std::fmt::Write as _;
use std::io::{BufRead, IsTerminal, Write as _};
use std::path::{Path, PathBuf};

use clap::{Args, Subcommand};
use qracer_core::config::UserConfig;
use qracer_core::evidence::now;
use qracer_core::profile::ProfileConfig;
use qracer_core::profile::trust::{Approval, TrustEntry, TrustStatus, approval, sha256_hex};
use qracer_core::{Error, ErrorCode, Result};
use qracer_daemon::Home;
use serde_json::{Value, json};

use crate::output::Output;

#[derive(Debug, Args)]
pub struct ProfileArgs {
    #[command(subcommand)]
    command: ProfileCommand,
}

#[derive(Debug, Subcommand)]
enum ProfileCommand {
    /// List the trusted profiles and whether their project templates drifted.
    List {
        /// Project working tree whose qracer/profiles/ templates are compared (default: the current directory).
        #[arg(long, value_name = "DIR")]
        workspace: Option<PathBuf>,
    },
    /// Show a trusted profile: what it runs, its trust record and template drift.
    Show {
        name: String,
        #[arg(long, value_name = "DIR")]
        workspace: Option<PathBuf>,
    },
    /// Check a profile file without running anything.
    Validate {
        path: PathBuf,
        /// Profile name to check it as (default: the file name).
        #[arg(long = "as", value_name = "NAME")]
        name: Option<String>,
    },
    /// Review a project template and install a copy as a trusted profile.
    /// Needs a person at a terminal; without one, the user config must set
    /// [profile_trust] allow_noninteractive_sha256 = true and --sha256 must match.
    Trust {
        path: PathBuf,
        #[arg(long = "as", value_name = "NAME")]
        name: Option<String>,
        /// The template's SHA-256 (64 hexadecimal digits), as reviewed.
        #[arg(long, value_name = "HEX")]
        sha256: Option<String>,
    },
    /// Compare a trusted profile with a project template, line by line.
    Diff {
        name: String,
        /// Template to compare (default: qracer/profiles/<NAME>.toml of --workspace, then the trusted origin).
        #[arg(long, value_name = "PATH")]
        template: Option<PathBuf>,
        #[arg(long, value_name = "DIR")]
        workspace: Option<PathBuf>,
    },
    /// Persistent component caches: status, warm, prune.
    Cache(crate::commands::profile_cache::CacheArgs),
    /// Remove a trusted profile and its trust record.
    Revoke {
        name: String,
        /// Also delete its persistent caches.
        #[arg(long)]
        purge_cache: bool,
    },
}

pub fn run(args: ProfileArgs, out: &Output) -> i32 {
    let home = Home::from_env();
    let result = match args.command {
        ProfileCommand::List { workspace } => list(&home, workspace),
        ProfileCommand::Show { name, workspace } => show(&home, &name, workspace),
        ProfileCommand::Validate { path, name } => validate(&path, name),
        ProfileCommand::Trust { path, name, sha256 } => trust(&home, &path, name, sha256),
        ProfileCommand::Diff {
            name,
            template,
            workspace,
        } => diff(&home, &name, template, workspace),
        ProfileCommand::Revoke { name, purge_cache } => revoke(&home, &name, purge_cache),
        ProfileCommand::Cache(args) => crate::commands::profile_cache::run(args, &home),
    };
    match result {
        Ok((data, text)) => out.success(&data, || printable(&text)),
        Err(error) => out.failure(&error),
    }
}

/// `text` with control characters other than newlines, and the invisible
/// direction and width marks, escaped, so text from a template cannot drive
/// or reorder the terminal it is reviewed on.
fn printable(text: &str) -> String {
    text.chars()
        .flat_map(|c| {
            let invisible = matches!(c, '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{FEFF}');
            if (c.is_control() && c != '\n') || invisible {
                c.escape_default().collect::<Vec<_>>()
            } else {
                vec![c]
            }
        })
        .collect()
}

type Reply = Result<(Value, String)>;

pub(crate) fn workspace_dir(workspace: Option<PathBuf>) -> Result<PathBuf> {
    let dir = match workspace {
        Some(dir) => dir,
        None => std::env::current_dir()
            .map_err(|e| Error::invalid_args(format!("cannot read the current directory: {e}")))?,
    };
    std::path::absolute(&dir)
        .map_err(|e| Error::invalid_args(format!("bad workspace {}: {e}", dir.display())))
}

pub(crate) fn template_path(workspace: &Path, name: &str) -> PathBuf {
    qracer_daemon::sandboxes::template_path(workspace, name)
}

fn read_template(path: &Path) -> Result<Option<Vec<u8>>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(Error::invalid_args(format!(
            "cannot read {}: {error}",
            path.display()
        ))),
    }
}

/// The trusted profile `name`, parsed, with its bytes.
pub(crate) fn load_trusted(home: &Home, name: &str) -> Result<(ProfileConfig, Vec<u8>)> {
    qracer_daemon::sandboxes::load_profile(home, name)
}

fn status_text(status: &TrustStatus) -> String {
    match status {
        TrustStatus::Current => "template current".into(),
        TrustStatus::Drifted { template, .. } => format!(
            "template drifted: {} changed since it was trusted (see `qracer profile diff`)",
            template.display()
        ),
        TrustStatus::NoTemplate => "no template in this workspace".into(),
        TrustStatus::Local => "local profile (not installed from a template)".into(),
    }
}

fn list(home: &Home, workspace: Option<PathBuf>) -> Reply {
    let workspace = workspace_dir(workspace)?;
    let ledger = home.read_trust_ledger()?;
    let mut names: Vec<String> = match std::fs::read_dir(home.profiles_dir()) {
        Ok(entries) => entries
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                name.strip_suffix(".toml")
                    .filter(|stem| qracer_core::map::is_valid_id(stem))
                    .map(str::to_owned)
            })
            .collect(),
        Err(_) => Vec::new(),
    };
    names.sort();
    let mut profiles = Vec::new();
    let mut text = String::new();
    for name in names {
        let template = template_path(&workspace, &name);
        let status = ledger.status(&name, &template, read_template(&template)?.as_deref());
        let mut entry =
            json!({"name": name, "trust": status, "approved": ledger.profiles.get(&name)});
        match load_trusted(home, &name) {
            Ok((profile, _)) => {
                entry["adapter"] = json!(profile.adapter);
                entry["platforms"] = json!(profile.platforms);
                entry["description"] = json!(profile.description);
                let _ = writeln!(
                    text,
                    "{name}  {}  {}",
                    profile.adapter,
                    status_text(&status)
                );
            }
            Err(error) => {
                let _ = writeln!(text, "{name}  error[{}]: {}", error.code, error.message);
                entry["error"] = json!(error);
            }
        }
        profiles.push(entry);
    }
    if profiles.is_empty() {
        text.push_str("no trusted profiles\n");
    }
    Ok((json!({"profiles": profiles, "workspace": workspace}), text))
}

fn show(home: &Home, name: &str, workspace: Option<PathBuf>) -> Reply {
    let workspace = workspace_dir(workspace)?;
    let (profile, bytes) = load_trusted(home, name)?;
    let ledger = home.read_trust_ledger()?;
    let template = template_path(&workspace, name);
    let status = ledger.status(name, &template, read_template(&template)?.as_deref());
    let snapshot_sha256 = sha256_hex(&bytes);
    let entry = ledger.profiles.get(name);
    let snapshot_modified = entry.is_some_and(|e| e.snapshot_sha256 != snapshot_sha256);
    let review = profile.review();
    let mut text = format!(
        "profile {name}\npath {}\nsha256 {snapshot_sha256}\nadapter {}\n{}\n",
        home.profile_path(name).display(),
        profile.adapter,
        status_text(&status)
    );
    if snapshot_modified {
        text.push_str("the trusted copy was edited after it was trusted\n");
    }
    render_review(&review, &mut text);
    Ok((
        json!({
            "name": name,
            "path": home.profile_path(name),
            "sha256": snapshot_sha256,
            "approved": entry,
            "snapshot_modified": snapshot_modified,
            "trust": status,
            "review": review,
            "profile": profile,
        }),
        text,
    ))
}

fn render_review(review: &Value, text: &mut String) {
    if let Some(commands) = review["commands"].as_array() {
        text.push_str("runs:\n");
        for command in commands {
            let _ = writeln!(
                text,
                "  [{}] {}",
                command["at"].as_str().unwrap_or("-"),
                command["command"]
            );
            if command["env"]
                .as_object()
                .is_some_and(|env| !env.is_empty())
            {
                let _ = writeln!(text, "      env {}", command["env"]);
            }
        }
    }
    if let Some(vars) = review["vars"].as_object().filter(|vars| !vars.is_empty()) {
        let _ = writeln!(
            text,
            "vars (--var may override) {}",
            Value::Object(vars.clone())
        );
    }
    let _ = writeln!(text, "network {}", review["network"]);
    let _ = writeln!(text, "isolation {}", review["isolation"]);
}

fn profile_name(path: &Path, name: Option<String>) -> Result<String> {
    match name {
        Some(name) => Ok(name),
        None => path
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .ok_or_else(|| Error::invalid_args(format!("{} names no file", path.display()))),
    }
}

fn validate(path: &Path, name: Option<String>) -> Reply {
    let name = profile_name(path, name)?;
    let bytes = std::fs::read(path)
        .map_err(|e| Error::invalid_args(format!("cannot read {}: {e}", path.display())))?;
    let profile = ProfileConfig::parse(&String::from_utf8_lossy(&bytes), &name, path)?;
    let order = profile.service_order().unwrap_or_default();
    let review = profile.review();
    let sha256 = sha256_hex(&bytes);
    let mut text = format!(
        "{} is a valid profile {name}\nsha256 {sha256}\n",
        path.display()
    );
    render_review(&review, &mut text);
    Ok((
        json!({"name": name, "path": path, "valid": true, "sha256": sha256, "service_order": order, "review": review}),
        text,
    ))
}

fn trust(home: &Home, path: &Path, name: Option<String>, sha256: Option<String>) -> Reply {
    let name = profile_name(path, name)?;
    let origin = std::fs::canonicalize(path)
        .map_err(|e| Error::invalid_args(format!("cannot read {}: {e}", path.display())))?;
    let bytes = std::fs::read(&origin)
        .map_err(|e| Error::invalid_args(format!("cannot read {}: {e}", origin.display())))?;
    let profile = ProfileConfig::parse(&String::from_utf8_lossy(&bytes), &name, &origin)?;
    let actual = sha256_hex(&bytes);
    let policy = match home.read_user_config()? {
        Some(text) => UserConfig::parse(&text, &home.user_config_path())?.profile_trust,
        None => Default::default(),
    };
    let interactive = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
    let approved_via = approval(
        interactive,
        policy.allow_noninteractive_sha256,
        sha256.as_deref(),
        &actual,
    )?;
    let review = profile.review();
    if approved_via == Approval::Interactive {
        confirm(&name, &origin, &actual, &review, &bytes)?;
    }
    home.ensure_dirs().map_err(|e| {
        Error::invalid_args(format!("cannot create {}: {e}", home.root().display()))
    })?;
    let snapshot = home.profile_path(&name);
    home.write_private(&snapshot, &bytes)?;
    let mut ledger = home.read_trust_ledger()?;
    let entry = TrustEntry {
        origin_path: origin.clone(),
        origin_sha256: actual.clone(),
        snapshot_sha256: actual.clone(),
        approved_at: now(),
        approved_via,
    };
    ledger.profiles.insert(name.clone(), entry.clone());
    home.write_private(&home.trust_path(), ledger.to_json().as_bytes())?;
    let text = format!(
        "trusted {name}: {} -> {}\nsha256 {actual}\n",
        origin.display(),
        snapshot.display()
    );
    Ok((
        json!({"name": name, "path": snapshot, "approved": entry, "review": review}),
        text,
    ))
}

/// Shows the review and the whole template on the controlling terminal and
/// asks the person there to type a random code shown with it. A program that only pipes input
/// cannot answer; one that drives a pseudo-terminal can, so keep agents
/// from running `profile trust` where that matters.
fn confirm(name: &str, origin: &Path, sha256: &str, review: &Value, bytes: &[u8]) -> Result<()> {
    use std::hash::{BuildHasher, Hasher};
    let code = format!(
        "{:06X}",
        std::collections::hash_map::RandomState::new()
            .build_hasher()
            .finish()
            & 0xFF_FFFF
    );
    let mut text = format!(
        "Trust profile {name} from {}?\nsha256 {sha256}\nadapter {}\n",
        origin.display(),
        review["adapter"]
    );
    render_review(review, &mut text);
    text.push_str("template:\n");
    text.push_str(&numbered(&String::from_utf8_lossy(bytes)));
    let prompt = format!("{}Type {code} to trust it: ", printable(&text));
    let answer = ask_terminal(&prompt)
        .map_err(|e| Error::invalid_args(format!("cannot ask at the terminal: {e}")))?;
    if answer.trim() == code {
        Ok(())
    } else {
        Err(Error::new(
            ErrorCode::UntrustedProfile,
            format!("profile {name} was not trusted"),
        )
        .with_details(json!({"reason": "declined", "profile": name})))
    }
}

fn numbered(template: &str) -> String {
    template
        .lines()
        .enumerate()
        .map(|(n, line)| format!("{:>4} | {line}\n", n + 1))
        .collect()
}

#[cfg(unix)]
fn ask_terminal(prompt: &str) -> std::io::Result<String> {
    let mut tty = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")?;
    tty.write_all(prompt.as_bytes())?;
    tty.flush()?;
    let mut answer = String::new();
    std::io::BufReader::new(tty).read_line(&mut answer)?;
    Ok(answer)
}

#[cfg(not(unix))]
fn ask_terminal(prompt: &str) -> std::io::Result<String> {
    let mut stderr = std::io::stderr();
    stderr.write_all(prompt.as_bytes())?;
    stderr.flush()?;
    let mut answer = String::new();
    std::io::stdin().lock().read_line(&mut answer)?;
    Ok(answer)
}

fn diff(home: &Home, name: &str, template: Option<PathBuf>, workspace: Option<PathBuf>) -> Reply {
    let (_, bytes) = load_trusted(home, name)?;
    let ledger = home.read_trust_ledger()?;
    let template = match template {
        Some(path) => path,
        None => {
            let local = template_path(&workspace_dir(workspace)?, name);
            match ledger.profiles.get(name) {
                Some(entry) if !local.is_file() => entry.origin_path.clone(),
                _ => local,
            }
        }
    };
    let template_bytes = read_template(&template)?.ok_or_else(|| {
        Error::invalid_args(format!("no template at {}", template.display()))
            .with_details(json!({"reason": "no_template", "template": template}))
    })?;
    let trusted = String::from_utf8_lossy(&bytes);
    let candidate = String::from_utf8_lossy(&template_bytes);
    let lines = line_diff(&trusted, &candidate);
    let same = lines.iter().all(|line| line.starts_with(' '));
    let status = ledger.status(name, &template, Some(&template_bytes));
    let mut text = format!(
        "--- trusted {}\n+++ template {}\n",
        home.profile_path(name).display(),
        template.display()
    );
    if same {
        text.push_str("no differences\n");
    } else {
        for line in lines.iter().filter(|line| !line.starts_with(' ')) {
            let _ = writeln!(text, "{line}");
        }
    }
    Ok((
        json!({
            "name": name,
            "trusted": home.profile_path(name),
            "template": template,
            "same": same,
            "trust": status,
            "trusted_sha256": sha256_hex(&bytes),
            "template_sha256": sha256_hex(&template_bytes),
            "lines": lines,
        }),
        text,
    ))
}

/// Lines of `a` and `b` marked ` ` (both), `-` (only `a`) or `+` (only `b`).
fn line_diff(a: &str, b: &str) -> Vec<String> {
    let a: Vec<&str> = a.lines().collect();
    let b: Vec<&str> = b.lines().collect();
    if a.len().saturating_mul(b.len()) > 4_000_000 {
        return a
            .iter()
            .map(|line| format!("-{line}"))
            .chain(b.iter().map(|line| format!("+{line}")))
            .collect();
    }
    let mut common = vec![vec![0u32; b.len() + 1]; a.len() + 1];
    for i in (0..a.len()).rev() {
        for j in (0..b.len()).rev() {
            common[i][j] = if a[i] == b[j] {
                common[i + 1][j + 1] + 1
            } else {
                common[i + 1][j].max(common[i][j + 1])
            };
        }
    }
    let (mut i, mut j, mut lines) = (0, 0, Vec::new());
    while i < a.len() || j < b.len() {
        if i < a.len() && j < b.len() && a[i] == b[j] {
            lines.push(format!(" {}", a[i]));
            i += 1;
            j += 1;
        } else if j < b.len() && (i == a.len() || common[i][j + 1] >= common[i + 1][j]) {
            lines.push(format!("+{}", b[j]));
            j += 1;
        } else {
            lines.push(format!("-{}", a[i]));
            i += 1;
        }
    }
    lines
}

fn revoke(home: &Home, name: &str, purge_cache: bool) -> Reply {
    let path = home.profile_path(name);
    if !qracer_core::map::is_valid_id(name) {
        return Err(Error::invalid_args(format!(
            "profile name {name:?} must match [a-z0-9][a-z0-9.-]*"
        )));
    }
    let removed = match std::fs::remove_file(&path) {
        Ok(()) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => {
            return Err(Error::invalid_args(format!(
                "cannot remove {}: {error}",
                path.display()
            )));
        }
    };
    let mut ledger = home.read_trust_ledger()?;
    let forgotten = ledger.profiles.remove(name).is_some();
    if forgotten {
        home.write_private(&home.trust_path(), ledger.to_json().as_bytes())?;
    }
    let cache = home.cache_dir().join(name);
    let purged = purge_cache
        && cache.is_dir()
        && qracer_daemon::sandboxes::cache::remove_tree(&cache).is_ok();
    if !removed && !forgotten {
        return Err(Error::new(
            ErrorCode::UntrustedProfile,
            format!("no trusted profile {name:?}"),
        )
        .with_details(json!({"reason": "not_trusted", "profile": name})));
    }
    let text = format!(
        "revoked {name}{}\n",
        if purged { " and purged its caches" } else { "" }
    );
    Ok((
        json!({"name": name, "removed": removed, "forgotten": forgotten, "cache_purged": purged}),
        text,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Harm if it fails: a template's escape sequences rewrite what the
    /// person sees in the trust review.
    #[test]
    fn control_characters_are_escaped_for_the_terminal() {
        assert_eq!(printable("a\u{1b}[2Jb\nc\r"), "a\\u{1b}[2Jb\nc\\r");
        assert_eq!(printable("x\u{202E}y"), "x\\u{202e}y");
    }

    /// Harm if it fails: a person trusts a profile after seeing only the
    /// summary, while a field it leaves out runs something else.
    #[test]
    fn the_review_shows_every_line_of_the_template() {
        assert_eq!(
            numbered("a = 1\n\nb = 2"),
            "   1 | a = 1\n   2 | \n   3 | b = 2\n"
        );
    }

    #[test]
    fn line_diff_marks_changed_lines() {
        assert_eq!(
            line_diff("a\nb\nc\n", "a\nx\nc\nd\n"),
            vec![" a", "+x", "-b", " c", "+d"]
        );
        assert!(
            line_diff("same\n", "same\n")
                .iter()
                .all(|l| l.starts_with(' '))
        );
    }
}
