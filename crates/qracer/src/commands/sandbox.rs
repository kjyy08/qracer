//! `qracer sandbox up|down|list|status|logs|prune`: sandboxes of trusted
//! profiles, run and owned by the daemon.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::PathBuf;
use std::time::Duration;

use clap::{Args, Subcommand};
use qracer_core::protocol::{
    SandboxDownParams, SandboxListParams, SandboxLogsParams, SandboxStatusParams, SandboxUpParams,
};
use qracer_core::sandbox::{
    SandboxDownReply, SandboxId, SandboxListReply, SandboxLogsReply, SandboxOwnership,
    SandboxSummary,
};
use qracer_core::{Error, Result};
use qracer_daemon::Home;
use serde_json::json;

use crate::commands::profile::workspace_dir;
use crate::commands::session::{call, to_params};
use crate::output::Output;

#[derive(Debug, Args)]
pub struct SandboxArgs {
    #[command(subcommand)]
    command: SandboxCommand,
}

#[derive(Debug, Subcommand)]
enum SandboxCommand {
    /// Start a sandbox of a trusted profile: ports, home, caches, setup, services and app.
    Up(UpArgs),
    /// Stop a sandbox (or all of them) and remove its directory.
    Down {
        sandbox: Option<String>,
        #[arg(long)]
        all: bool,
        /// Keep the logs/ directory of the sandbox.
        #[arg(long)]
        keep_logs: bool,
    },
    /// List the running sandboxes (with --all, also directories kept on disk).
    List {
        #[arg(long)]
        all: bool,
    },
    /// Show one sandbox: ports, caches, services, app, target and isolation.
    Status { sandbox: String },
    /// Print the end of a sandbox's logs (setup steps, services, app).
    Logs {
        sandbox: String,
        /// Only this service (or app, or setup-<id>).
        #[arg(long)]
        service: Option<String>,
        /// Lines per log (default 200).
        #[arg(long, value_name = "LINES")]
        tail: Option<usize>,
    },
    /// Delete sandbox directories kept on disk (failed or --keep-logs) older than a duration.
    Prune {
        /// Such as 30m, 24h or 7d; 0 deletes every kept directory.
        #[arg(long, value_name = "DURATION", default_value = "24h")]
        older_than: String,
    },
}

#[derive(Debug, Args)]
pub struct UpArgs {
    /// Name of a trusted profile in $QRACER_HOME/profiles/.
    pub profile: String,
    /// Project working tree, ${workspace} (default: the current directory).
    #[arg(long, value_name = "DIR")]
    pub workspace: Option<PathBuf>,
    /// A name to tell sandboxes apart in `sandbox list`.
    #[arg(long)]
    pub label: Option<String>,
    /// Override a var the profile declares (repeatable).
    #[arg(long = "var", value_name = "NAME=VALUE")]
    pub vars: Vec<String>,
    /// Prepare this cache again (repeatable; `all` for every cache).
    #[arg(long = "clean-cache", value_name = "ID|all")]
    pub clean_cache: Vec<String>,
    /// Fail when the project template changed since the profile was trusted.
    #[arg(long)]
    pub strict_template: bool,
    /// Keep the sandbox directory when starting fails.
    #[arg(long)]
    pub keep_on_failure: bool,
}

impl UpArgs {
    pub fn params(&self, ownership: SandboxOwnership) -> Result<SandboxUpParams> {
        Ok(SandboxUpParams {
            profile: self.profile.clone(),
            workspace: workspace_dir(self.workspace.clone())?,
            label: self.label.clone(),
            vars: parse_vars(&self.vars)?,
            clean_cache: self.clean_cache.clone(),
            strict_template: self.strict_template,
            keep_on_failure: self.keep_on_failure,
            ownership,
        })
    }
}

/// `NAME=VALUE` pairs of `--var`.
pub fn parse_vars(pairs: &[String]) -> Result<BTreeMap<String, String>> {
    pairs
        .iter()
        .map(|pair| {
            pair.split_once('=')
                .filter(|(name, _)| !name.is_empty())
                .map(|(name, value)| (name.to_owned(), value.to_owned()))
                .ok_or_else(|| Error::invalid_args(format!("--var {pair:?} must be NAME=VALUE")))
        })
        .collect()
}

/// `30m`, `24h`, `7d`, `90s` or plain seconds.
fn parse_duration(text: &str) -> Result<Duration> {
    let (number, unit) = text
        .find(|c: char| !c.is_ascii_digit())
        .map_or((text, ""), |at| text.split_at(at));
    let seconds = match unit {
        "" | "s" => 1,
        "m" => 60,
        "h" => 3_600,
        "d" => 86_400,
        _ => 0,
    };
    number
        .parse::<u64>()
        .ok()
        .filter(|_| seconds > 0)
        .and_then(|n| n.checked_mul(seconds))
        .map(Duration::from_secs)
        .ok_or_else(|| {
            Error::invalid_args(format!("--older-than {text:?} must be like 30m, 24h or 7d"))
        })
}

fn sandbox_id(text: &str) -> Result<SandboxId> {
    SandboxId::parse(text)
}

pub async fn run(args: SandboxArgs, out: &Output) -> i32 {
    match args.command {
        SandboxCommand::Up(args) => {
            let result = async {
                let params = args.params(SandboxOwnership::Explicit)?;
                call::<SandboxSummary>("sandbox_up", to_params(&params)).await
            }
            .await;
            match result {
                Ok(summary) => out.success(&summary, || summary_text(&summary)),
                Err(error) => out.failure(&error),
            }
        }
        SandboxCommand::Down {
            sandbox,
            all,
            keep_logs,
        } => {
            let result = async {
                let params = SandboxDownParams {
                    sandbox: sandbox.as_deref().map(sandbox_id).transpose()?,
                    all,
                    keep_logs,
                };
                call::<SandboxDownReply>("sandbox_down", to_params(&params)).await
            }
            .await;
            match result {
                Ok(reply) => {
                    let code = out.success(&reply, || down_text(&reply));
                    if reply.sandboxes.iter().any(|s| !s.problems.is_empty()) {
                        1
                    } else {
                        code
                    }
                }
                Err(error) => out.failure(&error),
            }
        }
        SandboxCommand::List { all } => {
            match call::<SandboxListReply>("sandbox_list", to_params(&SandboxListParams { all }))
                .await
            {
                Ok(reply) => out.success(&reply, || list_text(&reply)),
                Err(error) => out.failure(&error),
            }
        }
        SandboxCommand::Status { sandbox } => {
            let result = async {
                let params = SandboxStatusParams {
                    sandbox: sandbox_id(&sandbox)?,
                };
                call::<SandboxSummary>("sandbox_status", to_params(&params)).await
            }
            .await;
            match result {
                Ok(summary) => out.success(&summary, || summary_text(&summary)),
                Err(error) => out.failure(&error),
            }
        }
        SandboxCommand::Logs {
            sandbox,
            service,
            tail,
        } => {
            let result = async {
                let params = SandboxLogsParams {
                    sandbox: sandbox_id(&sandbox)?,
                    service,
                    tail,
                };
                call::<SandboxLogsReply>("sandbox_logs", to_params(&params)).await
            }
            .await;
            match result {
                Ok(reply) => out.success(&reply, || {
                    let mut text = String::new();
                    for log in &reply.logs {
                        let _ = writeln!(
                            text,
                            "==> {} ({}){}",
                            log.name,
                            log.path.display(),
                            if log.truncated { " ..." } else { "" }
                        );
                        let _ = writeln!(text, "{}", log.text);
                    }
                    text
                }),
                Err(error) => out.failure(&error),
            }
        }
        SandboxCommand::Prune { older_than } => match prune(&older_than).await {
            Ok(data) => out.success(&data, || {
                let removed = data["removed"].as_array().map_or(0, Vec::len);
                format!("removed {removed} kept sandbox directories\n")
            }),
            Err(error) => out.failure(&error),
        },
    }
}

/// Removes kept directories older than `older_than`. The daemon lists
/// them: a directory it lists as kept is not used by a running or starting
/// sandbox, and never will be (ids are not reused).
async fn prune(older_than: &str) -> Result<serde_json::Value> {
    let age = parse_duration(older_than)?;
    let reply =
        call::<SandboxListReply>("sandbox_list", to_params(&SandboxListParams { all: true }))
            .await?;
    let sandboxes_dir = Home::from_env().sandboxes_dir();
    let cutoff = std::time::SystemTime::now()
        .checked_sub(age)
        .unwrap_or(std::time::UNIX_EPOCH);
    let mut removed = Vec::new();
    let mut problems = Vec::new();
    for kept in reply.kept {
        if SandboxId::parse(&kept.id).is_err() || kept.path != sandboxes_dir.join(&kept.id) {
            continue;
        }
        let modified = std::fs::symlink_metadata(&kept.path).and_then(|m| m.modified());
        let old = modified.as_ref().is_ok_and(|m| *m <= cutoff) || age.is_zero();
        if !old || !std::fs::symlink_metadata(&kept.path).is_ok_and(|m| m.is_dir()) {
            continue;
        }
        match std::fs::remove_dir_all(&kept.path) {
            Ok(()) => removed.push(kept.path),
            Err(error) => problems.push(format!("cannot remove {}: {error}", kept.path.display())),
        }
    }
    Ok(json!({"removed": removed, "problems": problems, "older_than_secs": age.as_secs()}))
}

pub fn summary_text(summary: &SandboxSummary) -> String {
    let mut text = format!(
        "sandbox {} ({}{}) {}\nadapter {}\nrun_dir {}\n",
        summary.id,
        summary.profile,
        summary
            .label
            .as_deref()
            .map(|l| format!(", {l}"))
            .unwrap_or_default(),
        json!(summary.state).as_str().unwrap_or("-"),
        summary.adapter,
        summary.run_dir.display(),
    );
    if !summary.ports.is_empty() {
        let ports: Vec<String> = summary
            .ports
            .iter()
            .map(|(name, port)| format!("{name}={port}"))
            .collect();
        let _ = writeln!(text, "ports {}", ports.join(" "));
    }
    for cache in &summary.caches {
        let _ = writeln!(
            text,
            "cache {} {} {} ({}) {}",
            cache.id,
            cache.status,
            cache.fingerprint,
            cache
                .actual_mount_mode
                .as_deref()
                .unwrap_or(&cache.mount_mode),
            cache.dir.display()
        );
    }
    for process in summary.services.iter().chain(summary.app.as_ref()) {
        let _ = writeln!(
            text,
            "{} {} {} pid {}",
            process.role,
            process.id,
            process.status,
            process.pid.map_or("-".into(), |pid| pid.to_string())
        );
    }
    if !summary.target.is_null() {
        let _ = writeln!(text, "target {}", summary.target);
    }
    if let Some(at) = &summary.expires_at {
        let _ = writeln!(text, "expires {at}");
    }
    text
}

fn down_text(reply: &SandboxDownReply) -> String {
    let mut text = String::new();
    for entry in &reply.sandboxes {
        let _ = writeln!(
            text,
            "stopped sandbox {} ({}): {}",
            entry.id,
            entry.profile,
            if entry.stopped.is_empty() {
                "-".into()
            } else {
                entry.stopped.join(", ")
            }
        );
        if let Some(kept) = &entry.kept {
            let _ = writeln!(text, "kept {}", kept.display());
        }
        for problem in &entry.problems {
            let _ = writeln!(text, "problem: {problem}");
        }
    }
    if reply.sandboxes.is_empty() {
        text.push_str("no running sandboxes\n");
    }
    text
}

fn list_text(reply: &SandboxListReply) -> String {
    let mut text = String::new();
    for summary in &reply.sandboxes {
        let ports: Vec<String> = summary
            .ports
            .iter()
            .map(|(name, port)| format!("{name}={port}"))
            .collect();
        let _ = writeln!(
            text,
            "{}  {}  {}  {}  {}",
            summary.id,
            summary.profile,
            json!(summary.state).as_str().unwrap_or("-"),
            json!(summary.ownership).as_str().unwrap_or("-"),
            ports.join(" ")
        );
    }
    if reply.sandboxes.is_empty() {
        text.push_str("no running sandboxes\n");
    }
    for kept in &reply.kept {
        let _ = writeln!(text, "kept {}  {}", kept.id, kept.path.display());
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vars_and_durations_parse() {
        let vars = parse_vars(&["a=1".into(), "b=x=y".into()]).unwrap();
        assert_eq!(vars["b"], "x=y");
        assert!(parse_vars(&["=1".into()]).is_err());
        assert!(parse_vars(&["a".into()]).is_err());
        assert_eq!(parse_duration("90").unwrap(), Duration::from_secs(90));
        assert_eq!(parse_duration("30m").unwrap(), Duration::from_secs(1800));
        assert_eq!(
            parse_duration("7d").unwrap(),
            Duration::from_secs(7 * 86_400)
        );
        assert!(parse_duration("1w").is_err());
        assert!(parse_duration("").is_err());
    }
}
