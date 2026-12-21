//! `qracer profile cache status|warm|prune`: the persistent component
//! caches of trusted profiles in `$QRACER_HOME/cache/<profile>/<id>/`.

use std::fmt::Write as _;
use std::path::PathBuf;

use clap::{Args, Subcommand};
use qracer_core::profile::ProfileConfig;
use qracer_core::{Error, Result};
use qracer_daemon::Home;
use qracer_daemon::sandboxes::cache::CacheStore;
use qracer_daemon::sandboxes::service::CommandBase;
use qracer_daemon::sandboxes::{base_context, cache_line, load_profile, merged_vars};
use serde_json::{Value, json};

use crate::commands::profile::workspace_dir;
use crate::commands::sandbox::parse_vars;

#[derive(Debug, Args)]
pub struct CacheArgs {
    #[command(subcommand)]
    command: CacheCommand,
}

#[derive(Debug, Subcommand)]
enum CacheCommand {
    /// Show each cache's fingerprint for the workspace and the entries on disk.
    Status {
        /// A trusted profile (default: every one).
        name: Option<String>,
        #[arg(long, value_name = "DIR")]
        workspace: Option<PathBuf>,
        #[arg(long = "var", value_name = "NAME=VALUE")]
        vars: Vec<String>,
    },
    /// Prepare the caches of a profile now, so the next sandbox hits them.
    Warm {
        name: String,
        /// Only this cache (repeatable; default: every cache).
        #[arg(long = "cache", value_name = "ID")]
        caches: Vec<String>,
        #[arg(long, value_name = "DIR")]
        workspace: Option<PathBuf>,
        #[arg(long = "var", value_name = "NAME=VALUE")]
        vars: Vec<String>,
        /// Prepare again even when the entry is ready.
        #[arg(long)]
        clean: bool,
    },
    /// Delete old entries, keeping the current fingerprint and the newest others.
    Prune {
        /// A trusted profile (default: every one).
        name: Option<String>,
        /// Entries to keep besides the current one.
        #[arg(long, default_value_t = 1)]
        keep: usize,
        #[arg(long, value_name = "DIR")]
        workspace: Option<PathBuf>,
        #[arg(long = "var", value_name = "NAME=VALUE")]
        vars: Vec<String>,
    },
}

type Reply = Result<(Value, String)>;

pub fn run(args: CacheArgs, home: &Home) -> Reply {
    match args.command {
        CacheCommand::Status {
            name,
            workspace,
            vars,
        } => status(home, name, workspace, &vars),
        CacheCommand::Warm {
            name,
            caches,
            workspace,
            vars,
            clean,
        } => {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| Error::invalid_args(format!("cannot start the async runtime: {e}")))?;
            runtime.block_on(warm(home, &name, &caches, workspace, &vars, clean))
        }
        CacheCommand::Prune {
            name,
            keep,
            workspace,
            vars,
        } => prune(home, name, keep, workspace, &vars),
    }
}

fn names(home: &Home, name: Option<String>) -> Vec<String> {
    match name {
        Some(name) => vec![name],
        None => {
            let mut names: Vec<String> = std::fs::read_dir(home.profiles_dir())
                .into_iter()
                .flatten()
                .flatten()
                .filter_map(|e| {
                    e.file_name()
                        .to_str()?
                        .strip_suffix(".toml")
                        .map(str::to_owned)
                })
                .collect();
            names.sort();
            names
        }
    }
}

/// The fingerprint of each cache of `profile` for the workspace and vars.
fn fingerprints(
    name: &str,
    profile: &ProfileConfig,
    workspace: &std::path::Path,
    vars: &[String],
) -> Result<Vec<(String, String)>> {
    let vars = merged_vars(profile, &parse_vars(vars)?)?;
    let ctx = base_context(name, workspace, &vars);
    let json_vars = vars.iter().map(|(k, v)| (k.clone(), json!(v))).collect();
    profile
        .caches
        .iter()
        .map(|(id, spec)| Ok((id.clone(), CacheStore::fingerprint(spec, &ctx, &json_vars)?)))
        .collect()
}

fn status(home: &Home, name: Option<String>, workspace: Option<PathBuf>, vars: &[String]) -> Reply {
    let workspace = workspace_dir(workspace)?;
    let store = CacheStore::new(home.cache_dir());
    let mut profiles = Vec::new();
    let mut text = String::new();
    for name in names(home, name) {
        let (profile, _) = load_profile(home, &name)?;
        let mut caches = Vec::new();
        for (id, fingerprint) in fingerprints(&name, &profile, &workspace, vars)? {
            let entries: Vec<Value> = store
                .ready_entries(&name, &id)
                .into_iter()
                .map(|(fp, path, _)| json!({"fingerprint": fp, "path": path, "current": fp == fingerprint}))
                .collect();
            let ready = CacheStore::is_ready(&store.entry_dir(&name, &id, &fingerprint));
            let _ = writeln!(
                text,
                "{name} {id} {fingerprint} {} ({} on disk)",
                if ready { "ready" } else { "missing" },
                entries.len()
            );
            caches.push(
                json!({"id": id, "fingerprint": fingerprint, "ready": ready, "entries": entries}),
            );
        }
        profiles.push(json!({"name": name, "caches": caches}));
    }
    if profiles.is_empty() {
        text.push_str("no trusted profiles\n");
    }
    Ok((json!({"profiles": profiles, "workspace": workspace}), text))
}

async fn warm(
    home: &Home,
    name: &str,
    only: &[String],
    workspace: Option<PathBuf>,
    vars: &[String],
    clean: bool,
) -> Reply {
    let workspace = workspace_dir(workspace)?;
    let (profile, _) = load_profile(home, name)?;
    if let Some(unknown) = only.iter().find(|id| !profile.caches.contains_key(*id)) {
        return Err(Error::invalid_args(format!(
            "profile {name} has no cache {unknown:?}"
        )));
    }
    let merged = merged_vars(&profile, &parse_vars(vars)?)?;
    let ctx = base_context(name, &workspace, &merged);
    let base = CommandBase {
        inherit_env: profile.isolation.inherit_env.clone(),
        allow_path_lookup: profile.allow_path_lookup,
    };
    home.ensure_dirs().map_err(|e| {
        Error::invalid_args(format!("cannot create {}: {e}", home.root().display()))
    })?;
    let store = CacheStore::new(home.cache_dir());
    let mut caches = Vec::new();
    let mut warnings = Vec::new();
    let mut text = String::new();
    let json_vars = merged.iter().map(|(k, v)| (k.clone(), json!(v))).collect();
    for (id, spec) in &profile.caches {
        if !only.is_empty() && !only.contains(id) {
            continue;
        }
        let entry = store
            .ensure(
                name,
                id,
                spec,
                || CacheStore::fingerprint(spec, &ctx, &json_vars),
                clean,
                |staging, work| cache_line(&base, &ctx, spec, staging, work, &mut warnings),
            )
            .await?;
        let fingerprint = &entry.fingerprint;
        let status = if entry.prepared { "prepared" } else { "hit" };
        let _ = writeln!(
            text,
            "{name} {id} {fingerprint} {status} {}",
            entry.dir.display()
        );
        caches.push(
            json!({"id": id, "fingerprint": fingerprint, "status": status, "dir": entry.dir}),
        );
    }
    Ok((
        json!({"name": name, "caches": caches, "warnings": warnings}),
        text,
    ))
}

fn prune(
    home: &Home,
    name: Option<String>,
    keep: usize,
    workspace: Option<PathBuf>,
    vars: &[String],
) -> Reply {
    let workspace = workspace_dir(workspace)?;
    let store = CacheStore::new(home.cache_dir());
    let mut removed = Vec::new();
    for name in names(home, name) {
        let (profile, _) = load_profile(home, &name)?;
        for (id, fingerprint) in fingerprints(&name, &profile, &workspace, vars)? {
            removed.extend(store.prune(&name, &id, Some(&fingerprint), keep));
        }
    }
    let text = format!("removed {} cache entries\n", removed.len());
    Ok((json!({"removed": removed, "keep": keep}), text))
}
