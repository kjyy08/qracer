//! Sandboxes: running instances of trusted profiles, owned by the daemon.
//!
//! `up` reads the trusted copy in `$QRACER_HOME/profiles/`, makes
//! `$QRACER_HOME/sandboxes/<id>/` (home, tmp, config, logs, caches),
//! reserves loopback ports, plans isolation, materializes caches, runs the
//! setup steps, starts the services in dependency order (each ready before
//! the next), starts a managed app and renders the target. Any failure
//! tears down what was started, in reverse. Every process and the
//! directory are recorded in `run/owned.json` so a daemon that was killed
//! leaves nothing behind for the next one.

pub mod cache;
pub mod isolation;
pub mod ports;
pub mod service;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsStr;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use qracer_core::config::UserConfig;
use qracer_core::evidence::now;
use qracer_core::profile::trust::TrustStatus;
use qracer_core::profile::{
    APP_PID_VARIABLE, CACHE_STAGING_VARIABLE, CacheNetwork, CacheSpec, IsolationSpec, LaunchMode,
    MountMode, NetworkMode, OnCleanup, PROJECT_TEMPLATE_DIR, ProfileConfig, SETUP_TIMEOUT_SECS,
    TemplateContext,
};
use qracer_core::protocol::{
    HttpCheck, PrepareChecks, SandboxDownParams, SandboxListParams, SandboxLogsParams,
    SandboxUpParams, Warning, WarningCode,
};
use qracer_core::sandbox::{
    CacheReport, KeptSandbox, LogExcerpt, SandboxDownEntry, SandboxDownReply, SandboxId,
    SandboxListReply, SandboxLogsReply, SandboxOwnership, SandboxState, SandboxSummary,
};
use qracer_core::session::SessionId;
use qracer_core::{Error, ErrorCode, Result};
use serde_json::{Value, json};
use tokio::sync::Mutex as AsyncMutex;

use crate::daemon_env::EnvAllowlist;
use crate::home::Home;
use crate::owned::OwnedLedger;
use cache::{CacheLease, CacheStore};
use isolation::IsolationPlan;
use ports::{PortAllocator, PortLease};
use service::{CommandBase, CommandLine, ManagedProcess, Probe, failed, run_once};

/// Lines `sandbox logs` returns per file unless told otherwise.
const LOG_LINES: usize = 200;
/// Bytes read from the end of a log for `sandbox logs`.
const LOG_READ_BYTES: u64 = 256 * 1024;
/// How long a managed app must stay up to count as started.
const APP_START: Duration = Duration::from_secs(30);

/// The directories of one sandbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxLayout {
    pub run_dir: PathBuf,
    pub home: PathBuf,
    pub tmp_dir: PathBuf,
    pub config_dir: PathBuf,
    pub log_dir: PathBuf,
    pub keychain_dir: PathBuf,
    pub caches_dir: PathBuf,
    /// Seatbelt profiles and the keychain password: written by the daemon,
    /// never by the sandbox's programs.
    pub policy_dir: PathBuf,
}

impl SandboxLayout {
    pub fn new(sandboxes_dir: &Path, id: &SandboxId) -> Self {
        SandboxLayout::at(sandboxes_dir.join(id.as_str()))
    }

    pub fn at(run_dir: PathBuf) -> Self {
        SandboxLayout {
            home: run_dir.join("home"),
            tmp_dir: run_dir.join("tmp"),
            config_dir: run_dir.join("config"),
            log_dir: run_dir.join("logs"),
            keychain_dir: run_dir.join("keychain"),
            caches_dir: run_dir.join("caches"),
            policy_dir: run_dir.join("policy"),
            run_dir,
        }
    }

    /// Creates every directory, private to the user.
    pub fn create(&self) -> io::Result<()> {
        for dir in [
            &self.run_dir,
            &self.home,
            &self.tmp_dir,
            &self.config_dir,
            &self.log_dir,
            &self.keychain_dir,
            &self.caches_dir,
            &self.policy_dir,
        ] {
            crate::private::create_dir_all(dir)?;
        }
        Ok(())
    }

    /// Writes `text` to `path`, a file in the sandbox, private to the user.
    /// The sandbox's programs can write in it, so no link is followed: a
    /// directory on the way that is a link (or not a directory) is refused,
    /// and the file is created anew without following one.
    pub fn write_inside(&self, path: &Path, text: &str) -> io::Result<()> {
        use std::io::Write;
        let relative = path
            .strip_prefix(&self.run_dir)
            .map_err(|_| io::Error::other(format!("{} is outside the sandbox", path.display())))?;
        let mut dir = self.run_dir.clone();
        for part in relative.parent().into_iter().flat_map(Path::components) {
            dir.push(part);
            match std::fs::symlink_metadata(&dir) {
                Ok(metadata) => crate::private::existing_dir(&metadata, &dir)?,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    crate::private::create_dir_all(&dir)?
                }
                Err(error) => return Err(error),
            }
        }
        match std::fs::symlink_metadata(path) {
            Ok(metadata) if metadata.file_type().is_file() => std::fs::remove_file(path)?,
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("{} exists and is not a file", path.display()),
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        options.open(path)?.write_all(text.as_bytes())?;
        crate::private::restrict(path)
    }

    /// `path` when it is absolute, has no `..` and lies in the sandbox.
    fn inside(&self, path: &str, at: &str) -> Result<PathBuf> {
        let path = PathBuf::from(path);
        if path.is_absolute()
            && !path.components().any(|c| c == Component::ParentDir)
            && path.starts_with(&self.run_dir)
        {
            Ok(path)
        } else {
            Err(Error::invalid_args(format!(
                "{at} {} must be inside the sandbox directory {}",
                path.display(),
                self.run_dir.display()
            ))
            .with_details(json!({"reason": "outside_sandbox", "at": at, "path": path})))
        }
    }
}

/// The trusted copy of profile `name`.
pub fn load_profile(home: &Home, name: &str) -> Result<(ProfileConfig, Vec<u8>)> {
    let bytes = home.read_trusted_profile(name)?.ok_or_else(|| {
        Error::new(
            ErrorCode::UntrustedProfile,
            format!(
                "no trusted profile {name:?} in {}; review and install it with `qracer profile trust <path>`",
                home.profiles_dir().display()
            ),
        )
        .with_details(json!({"reason": "not_trusted", "profile": name}))
    })?;
    let profile = ProfileConfig::parse(
        &String::from_utf8_lossy(&bytes),
        name,
        &home.profile_path(name),
    )?;
    Ok((profile, bytes))
}

/// The project template of `name` in `workspace`.
pub fn template_path(workspace: &Path, name: &str) -> PathBuf {
    workspace
        .join(PROJECT_TEMPLATE_DIR)
        .join(format!("{name}.toml"))
}

/// The value of `vars.*` a sandbox runs with: the profile's, overridden by
/// `--var` for names the profile declares.
pub fn merged_vars(
    profile: &ProfileConfig,
    given: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>> {
    let mut vars = profile.vars.clone();
    for (name, value) in given {
        if !profile.vars.contains_key(name) {
            return Err(Error::invalid_args(format!(
                "--var {name}: the profile declares no var {name:?} (declared: {})",
                profile.vars.keys().cloned().collect::<Vec<_>>().join(", ")
            ))
            .with_details(json!({"reason": "undeclared_var", "var": name})));
        }
        vars.insert(name.clone(), value.clone());
    }
    Ok(vars)
}

/// Variables every template sees: workspace, profile, platform and vars.
pub fn base_context(
    profile_name: &str,
    workspace: &Path,
    vars: &BTreeMap<String, String>,
) -> TemplateContext {
    let mut ctx = TemplateContext::new()
        .with("workspace", workspace.display().to_string())
        .with("profile.name", profile_name)
        .with("os", std::env::consts::OS)
        .with("arch", std::env::consts::ARCH);
    for (name, value) in vars {
        ctx.set(format!("vars.{name}"), value.clone());
    }
    ctx
}

/// The command line of a cache's prepare command, in work directory
/// `work` (its own home and tmp) writing into `staging`.
pub fn cache_line(
    base: &CommandBase,
    shared: &TemplateContext,
    spec: &CacheSpec,
    staging: &Path,
    work: &Path,
    warnings: &mut Vec<Warning>,
) -> Result<CommandLine> {
    let mut ctx = shared.clone();
    ctx.set(CACHE_STAGING_VARIABLE, staging.display().to_string());
    let plan = if spec.prepare.apply_isolation {
        let layout = SandboxLayout::at(work.to_path_buf());
        layout.create().map_err(|e| {
            failed(
                format!("cannot create {}: {e}", work.display()),
                json!({"reason": "cache_failed"}),
            )
        })?;
        let driver = isolation::driver();
        let network = IsolationSpec {
            network: match spec.network {
                CacheNetwork::Allow => NetworkMode::Allow,
                CacheNetwork::LoopbackOnly => NetworkMode::LoopbackOnly,
            },
            ..IsolationSpec::default()
        };
        let (wrapper, _, warning) =
            driver.network(&layout, &network, &[staging.to_path_buf()], &[])?;
        warnings.extend(warning);
        Some(IsolationPlan {
            env: driver.home_env(&layout),
            wrapper,
            ..IsolationPlan::default()
        })
    } else {
        None
    };
    base.line(
        &ctx,
        &spec.prepare.command,
        spec.prepare.cwd.as_deref(),
        &spec.prepare.env,
        plan.as_ref(),
    )
}

fn with_details(mut error: Error, extra: Value) -> Error {
    if !error.details.is_object() {
        error.details = json!({});
    }
    if let (Some(details), Some(extra)) = (error.details.as_object_mut(), extra.as_object()) {
        for (key, value) in extra {
            details.entry(key.clone()).or_insert_with(|| value.clone());
        }
    }
    error
}

fn not_found(id: &SandboxId, kept: Option<PathBuf>) -> Error {
    let message = match &kept {
        Some(path) => format!(
            "sandbox {id} is not running; its directory was kept at {}",
            path.display()
        ),
        None => format!("no sandbox {id} in this daemon (see `qracer sandbox list`)"),
    };
    Error::new(ErrorCode::SandboxNotFound, message)
        .with_details(json!({"sandbox": id, "kept": kept}))
}

/// What `prepare` with a sandbox takes from it.
#[derive(Debug, Clone)]
pub struct PrepareView {
    pub target: Value,
    pub checks: Option<PrepareChecks>,
    pub wait_for_app_secs: Option<u64>,
    pub record: Value,
}

/// `given` checks with a profile's `[preflight]` added.
pub fn merge_checks(
    given: Option<PrepareChecks>,
    profile: Option<PrepareChecks>,
) -> Option<PrepareChecks> {
    match (given, profile) {
        (None, profile) => profile,
        (given, None) => given,
        (Some(mut given), Some(profile)) => {
            given.observation |= profile.observation;
            for address in profile.connections {
                if !given.connections.contains(&address) {
                    given.connections.push(address);
                }
            }
            for file in profile.files {
                if !given.files.contains(&file) {
                    given.files.push(file);
                }
            }
            given.http.extend(profile.http);
            if given.expect.is_none() {
                given.expect = profile.expect;
            }
            Some(given)
        }
    }
}

/// What teardown leaves on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Keep {
    Nothing,
    Logs,
    All,
}

/// One running sandbox.
pub struct SandboxInstance {
    id: SandboxId,
    profile_name: String,
    profile: ProfileConfig,
    label: Option<String>,
    ownership: SandboxOwnership,
    workspace: PathBuf,
    layout: SandboxLayout,
    ctx: TemplateContext,
    base: CommandBase,
    ports: BTreeMap<String, PortLease>,
    caches: Vec<CacheReport>,
    /// Leases on the cache entries `symlink-ro` mounts point into.
    cache_leases: Vec<CacheLease>,
    services: Vec<ManagedProcess>,
    app: Option<ManagedProcess>,
    target: Value,
    isolation: IsolationPlan,
    sessions: Vec<SessionId>,
    /// Prepares between [`SandboxTable::prepare_view`] and their `bind` or
    /// `release_lease`: the sandbox does not expire while any runs.
    leases: usize,
    created_at: String,
    expires: Option<(Instant, String)>,
    warnings: Vec<Warning>,
    owned: Option<Arc<OwnedLedger>>,
}

impl SandboxInstance {
    pub fn id(&self) -> &SandboxId {
        &self.id
    }

    fn expired(&self) -> bool {
        self.sessions.is_empty()
            && self.leases == 0
            && self
                .expires
                .as_ref()
                .is_some_and(|(at, _)| *at <= Instant::now())
    }

    pub fn adapter(&self) -> &str {
        &self.profile.adapter
    }

    pub fn profile(&self) -> &ProfileConfig {
        &self.profile
    }

    pub fn ownership(&self) -> SandboxOwnership {
        self.ownership
    }

    pub fn target(&self) -> &Value {
        &self.target
    }

    pub fn context(&self) -> &TemplateContext {
        &self.ctx
    }

    /// `[preflight]` rendered for this sandbox.
    fn preflight_checks(&self) -> Result<Option<PrepareChecks>> {
        let Some(spec) = &self.profile.preflight else {
            return Ok(None);
        };
        let connections = spec
            .connections
            .iter()
            .map(|text| {
                let address = self.ctx.render(text)?;
                address.parse::<std::net::SocketAddr>().map_err(|e| {
                    Error::invalid_args(format!("[preflight] connections {address:?}: {e}"))
                        .with_details(json!({"reason": "bad_preflight", "address": address}))
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let files = spec
            .files
            .iter()
            .map(|text| self.ctx.render(text).map(PathBuf::from))
            .collect::<Result<Vec<_>>>()?;
        let http = spec
            .http
            .iter()
            .map(|check| {
                Ok(HttpCheck {
                    url: self.ctx.render(&check.url)?,
                    expect_status: check.expect_status.clone(),
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let expect = if spec.expect.is_empty() {
            None
        } else {
            Some(qracer_core::condition::Expectation::from_pairs(
                &spec.expect,
            )?)
        };
        Ok(Some(PrepareChecks {
            observation: spec.observation,
            connections,
            files,
            http,
            expect,
            target_identity: None,
        }))
    }

    fn state(&mut self) -> SandboxState {
        let exited = self
            .services
            .iter_mut()
            .chain(self.app.as_mut())
            .any(|p| p.exited().is_some());
        if exited {
            SandboxState::Degraded
        } else {
            SandboxState::Ready
        }
    }

    pub fn summary(&mut self) -> SandboxSummary {
        let state = self.state();
        SandboxSummary {
            id: self.id.clone(),
            profile: self.profile_name.clone(),
            adapter: self.profile.adapter.clone(),
            label: self.label.clone(),
            ownership: self.ownership,
            state,
            workspace: self.workspace.clone(),
            run_dir: self.layout.run_dir.clone(),
            ports: self
                .ports
                .iter()
                .map(|(name, lease)| (name.clone(), lease.port()))
                .collect(),
            caches: self.caches.clone(),
            services: self
                .services
                .iter_mut()
                .map(ManagedProcess::status)
                .collect(),
            app: self.app.as_mut().map(ManagedProcess::status),
            target: self.target.clone(),
            isolation: self.isolation.report.clone(),
            sessions: self.sessions.clone(),
            created_at: self.created_at.clone(),
            expires_at: self.expires.as_ref().map(|(_, at)| at.clone()),
            warnings: self.warnings.clone(),
        }
    }

    fn record(&self, role: &str, pid: u32) {
        if let Some(owned) = &self.owned
            && let Err(error) =
                owned.add_sandbox(self.id.as_str(), role, pid, cfg!(unix), Vec::new())
        {
            tracing::warn!(%error, sandbox = %self.id, "cannot record a sandbox process");
        }
    }

    fn forget(&self, role: &str) {
        if let Some(owned) = &self.owned
            && let Err(error) = owned.remove_sandbox(self.id.as_str(), Some(role))
        {
            tracing::warn!(%error, sandbox = %self.id, "cannot update the owned process record");
        }
    }

    async fn start(
        &mut self,
        ports: &PortAllocator,
        store: &CacheStore,
        clean_cache: &[String],
        custom_policy: Option<&[u8]>,
    ) -> Result<()> {
        let profile = self.profile.clone();
        let shared = self.ctx.clone();
        let vars_json: serde_json::Map<String, Value> = profile
            .vars
            .keys()
            .filter_map(|k| {
                shared
                    .get(&format!("vars.{k}"))
                    .map(|v| (k.clone(), json!(v)))
            })
            .collect();
        for (name, path) in [
            ("sandbox.id", self.id.to_string()),
            ("sandbox.run_dir", self.layout.run_dir.display().to_string()),
            ("sandbox.home", self.layout.home.display().to_string()),
            ("sandbox.tmp_dir", self.layout.tmp_dir.display().to_string()),
            (
                "sandbox.config_dir",
                self.layout.config_dir.display().to_string(),
            ),
            ("sandbox.log_dir", self.layout.log_dir.display().to_string()),
        ] {
            self.ctx.set(name, path);
        }
        for (name, spec) in &profile.ports {
            let lease = ports.reserve(spec.host()).map_err(|e| {
                failed(
                    format!("ports.{name}: {e}"),
                    json!({"reason": "port_unavailable", "step": format!("ports.{name}")}),
                )
            })?;
            self.ctx
                .set(format!("ports.{name}"), lease.port().to_string());
            self.ports.insert(name.clone(), lease);
        }
        let writable = profile
            .isolation
            .writable_paths
            .iter()
            .map(|path| {
                let path = PathBuf::from(self.ctx.render(path)?);
                if path.is_absolute() && !path.components().any(|c| c == Component::ParentDir) {
                    Ok(path)
                } else {
                    Err(Error::invalid_args(format!(
                        "isolation.writable_paths {} must be an absolute path without ..",
                        path.display()
                    ))
                    .with_details(json!({"reason": "bad_writable_path", "path": path})))
                }
            })
            .collect::<Result<Vec<_>>>()?;
        let mut spec = profile.isolation.clone();
        if let Some(policy) = custom_policy {
            let copy = self.layout.policy_dir.join("custom.sb");
            std::fs::write(&copy, policy).map_err(|e| {
                failed(
                    format!("cannot write {}: {e}", copy.display()),
                    json!({"reason": "sandbox_unavailable"}),
                )
            })?;
            spec.sandbox_template = Some(copy.display().to_string());
        }
        let mounts = profile
            .caches
            .iter()
            .map(|(id, spec)| {
                let dir = match &spec.mount_into {
                    Some(mount) => self
                        .layout
                        .inside(&self.ctx.render(mount)?, &format!("caches.{id}.mount_into"))?,
                    None => self.layout.caches_dir.join(id),
                };
                Ok((id.clone(), dir))
            })
            .collect::<Result<BTreeMap<_, _>>>()?;
        let read_only: Vec<PathBuf> = profile
            .caches
            .iter()
            .filter(|(_, spec)| spec.mount_mode == MountMode::Hardlink)
            .map(|(id, _)| mounts[id].clone())
            .collect();
        self.isolation = isolation::plan(
            isolation::driver(),
            &self.layout,
            &spec,
            &writable,
            &read_only,
        )?;
        self.warnings.extend(self.isolation.warnings.clone());

        for (id, spec) in &profile.caches {
            let rebuild = clean_cache.iter().any(|c| c == "all" || c == id);
            let mut warnings = Vec::new();
            let base = self.base.clone();
            let entry = store
                .ensure(
                    &self.profile_name,
                    id,
                    spec,
                    || CacheStore::fingerprint(spec, &shared, &vars_json),
                    rebuild,
                    |staging, work| cache_line(&base, &shared, spec, staging, work, &mut warnings),
                )
                .await?;
            self.warnings.extend(warnings);
            let dir = mounts[id].clone();
            let used = cache::materialize(&entry.dir, &dir, spec.mount_mode).map_err(|e| {
                failed(
                    format!("cache {id}: cannot put a copy at {}: {e}", dir.display()),
                    json!({"reason": "mount_failed", "step": format!("cache:{id}")}),
                )
            })?;
            if used == MountMode::SymlinkRo {
                self.cache_leases.push(entry.lease);
            }
            if used != spec.mount_mode {
                self.warnings.push(
                    Warning::new(
                        WarningCode::UnsupportedIsolation,
                        format!(
                            "cache {id}: mount_mode {} fell back to {}",
                            spec.mount_mode.as_str(),
                            used.as_str()
                        ),
                    )
                    .with_details(
                        json!({"setting": "mount_mode", "cache": id, "used": used.as_str()}),
                    ),
                );
            }
            self.ctx
                .set(format!("caches.{id}.dir"), dir.display().to_string());
            self.caches.push(CacheReport {
                id: id.clone(),
                fingerprint: entry.fingerprint.clone(),
                status: if entry.prepared { "prepared" } else { "hit" }.into(),
                mount_mode: spec.mount_mode.as_str().into(),
                actual_mount_mode: Some(used.as_str().into()),
                dir,
                source: entry.dir,
            });
        }

        for (id, step) in &profile.setup {
            let line = self.base.line(
                &self.ctx,
                &step.command,
                step.cwd.as_deref(),
                &step.env,
                step.apply_isolation.then_some(&self.isolation),
            )?;
            let log = self.layout.log_dir.join(format!("setup-{id}.log"));
            let limit = Duration::from_secs(step.timeout_secs.unwrap_or(SETUP_TIMEOUT_SECS));
            let role = format!("setup:{id}");
            let finished = run_once(&line, &log, limit, &role, |pid| self.record(&role, pid)).await;
            self.forget(&role);
            finished?;
        }

        for id in profile.service_order().map_err(Error::invalid_args)? {
            let spec = &profile.services[&id];
            let isolation = spec.apply_isolation.then_some(&self.isolation);
            let line = self.base.line(
                &self.ctx,
                &spec.command,
                spec.cwd.as_deref(),
                &spec.env,
                isolation,
            )?;
            if let Some(file) = &spec.env_file {
                let path = self
                    .layout
                    .inside(&self.ctx.render(file)?, &format!("services.{id}.env_file"))?;
                let text: String = self
                    .ctx
                    .render_map(&spec.env)?
                    .iter()
                    .map(|(name, value)| format!("{name}={value}\n"))
                    .collect();
                self.layout.write_inside(&path, &text).map_err(|e| {
                    failed(
                        format!("services.{id}: cannot write {}: {e}", path.display()),
                        json!({"reason": "env_file_failed", "step": format!("service:{id}")}),
                    )
                })?;
            }
            let probe = spec
                .ready
                .as_ref()
                .map(|ready| {
                    Probe::render(ready, &self.ctx, |argv| {
                        self.base
                            .line(&self.ctx, argv, None, &BTreeMap::new(), isolation)
                    })
                })
                .transpose()?;
            let (timeout, interval) = spec
                .ready
                .as_ref()
                .map_or((30_000, 250), |r| (r.timeout_ms, r.interval_ms));
            let log = self.layout.log_dir.join(format!("service-{id}.log"));
            let mut process =
                ManagedProcess::spawn(&id, "service", &line, &log, &spec.graceful_shutdown)?;
            self.record(&process.owned_role(), process.pid);
            let ready = process
                .wait_ready(
                    probe.as_ref(),
                    Duration::from_millis(timeout),
                    Duration::from_millis(interval),
                )
                .await;
            self.services.push(process);
            ready?;
        }

        if let Some(app) = &profile.app {
            if app.launch_mode == LaunchMode::Managed {
                let isolation = app.apply_isolation.then_some(&self.isolation);
                let line = self.base.line(
                    &self.ctx,
                    &app.command,
                    app.cwd.as_deref(),
                    &app.env,
                    isolation,
                )?;
                let probe = app
                    .ready
                    .as_ref()
                    .map(|ready| {
                        Probe::render(ready, &self.ctx, |argv| {
                            self.base
                                .line(&self.ctx, argv, None, &BTreeMap::new(), isolation)
                        })
                    })
                    .transpose()?;
                let (timeout, interval) =
                    app.ready
                        .as_ref()
                        .map_or((APP_START, Duration::from_millis(50)), |r| {
                            (
                                Duration::from_millis(r.timeout_ms),
                                Duration::from_millis(r.interval_ms),
                            )
                        });
                let log = self.layout.log_dir.join("app.log");
                let mut process =
                    ManagedProcess::spawn("app", "app", &line, &log, &app.graceful_shutdown)?;
                self.record(&process.owned_role(), process.pid);
                let started = process.wait_ready(probe.as_ref(), timeout, interval).await;
                self.ctx.set(APP_PID_VARIABLE, process.pid.to_string());
                self.app = Some(process);
                started?;
            }
            self.target = match (&app.target_template, &self.app) {
                (Some(template), _) => {
                    let escaped = self.ctx.escaped(|value| {
                        let quoted = serde_json::to_string(value).expect("strings serialize");
                        quoted[1..quoted.len() - 1].to_owned()
                    });
                    let text = escaped.render(template)?;
                    serde_json::from_str(&text).map_err(|e| {
                        Error::invalid_args(format!(
                            "[app] target_template is not JSON once rendered: {e}"
                        ))
                        .with_details(json!({"reason": "bad_target_template", "rendered": text}))
                    })?
                }
                (None, Some(process)) => json!({"pid": process.pid}),
                (None, None) => Value::Null,
            };
        }
        Ok(())
    }

    fn keep_on_down(&mut self, keep_logs: bool) -> Keep {
        let degraded = self.state() == SandboxState::Degraded;
        match self.profile.teardown.on_cleanup {
            OnCleanup::KeepOnFailure if degraded => Keep::All,
            OnCleanup::KeepLogs => Keep::Logs,
            _ if keep_logs => Keep::Logs,
            _ => Keep::Nothing,
        }
    }

    /// Stops the app, then the services in reverse start order, removes
    /// credentials and the directory (or keeps what `keep` says), and
    /// forgets the owned entries.
    async fn teardown(&mut self, keep: Keep) -> SandboxDownEntry {
        let mut stopped = Vec::new();
        let mut problems = Vec::new();
        if let Some(app) = self.app.as_mut() {
            app.stop().await;
            stopped.push(app.owned_role());
        }
        for service in self.services.iter_mut().rev() {
            service.stop().await;
            stopped.push(service.owned_role());
        }
        problems.extend(isolation::driver().cleanup(&self.isolation.artifacts));
        let run_dir = &self.layout.run_dir;
        let kept = match keep {
            Keep::All => Some(run_dir.clone()),
            Keep::Logs => {
                for entry in std::fs::read_dir(run_dir).into_iter().flatten().flatten() {
                    if entry.file_name() == "logs" {
                        continue;
                    }
                    let path = entry.path();
                    let removed = if entry.file_type().is_ok_and(|t| t.is_dir()) {
                        cache::remove_tree(&path)
                    } else {
                        std::fs::remove_file(&path)
                    };
                    if let Err(error) = removed {
                        problems.push(format!("cannot remove {}: {error}", path.display()));
                    }
                }
                Some(run_dir.clone())
            }
            Keep::Nothing => {
                if let Err(error) = cache::remove_tree(run_dir)
                    && error.kind() != io::ErrorKind::NotFound
                {
                    problems.push(format!("cannot remove {}: {error}", run_dir.display()));
                }
                None
            }
        };
        if let Some(owned) = &self.owned
            && let Err(error) = owned.remove_sandbox(self.id.as_str(), None)
        {
            problems.push(format!("cannot update the owned process record: {error}"));
        }
        self.ports.clear();
        self.cache_leases.clear();
        SandboxDownEntry {
            id: self.id.clone(),
            profile: self.profile_name.clone(),
            stopped,
            kept,
            problems,
        }
    }
}

/// The sandboxes of one daemon.
pub struct SandboxTable {
    home: Home,
    /// The variable names the daemon got when it started.
    allowed_env: EnvAllowlist,
    ports: PortAllocator,
    store: CacheStore,
    owned: Option<Arc<OwnedLedger>>,
    open: Mutex<HashMap<SandboxId, Arc<AsyncMutex<SandboxInstance>>>>,
    /// Ids whose `up` is still running: their directory is not "kept".
    starting: Mutex<HashSet<SandboxId>>,
}

impl SandboxTable {
    pub fn new(home: Home, allowed_env: EnvAllowlist) -> Self {
        SandboxTable {
            store: CacheStore::new(home.cache_dir()),
            home,
            allowed_env,
            ports: PortAllocator::new(),
            owned: None,
            open: Mutex::new(HashMap::new()),
            starting: Mutex::new(HashSet::new()),
        }
    }

    pub fn with_owned(mut self, ledger: Arc<OwnedLedger>) -> Self {
        self.owned = Some(ledger);
        self
    }

    pub fn len(&self) -> usize {
        self.open.lock().expect("sandbox table lock").len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn get(&self, id: &SandboxId) -> Result<Arc<AsyncMutex<SandboxInstance>>> {
        self.open
            .lock()
            .expect("sandbox table lock")
            .get(id)
            .cloned()
            .ok_or_else(|| not_found(id, self.kept_dir(id)))
    }

    fn kept_dir(&self, id: &SandboxId) -> Option<PathBuf> {
        Some(self.home.sandboxes_dir().join(id.as_str())).filter(|dir| dir.is_dir())
    }

    fn handles(&self) -> Vec<Arc<AsyncMutex<SandboxInstance>>> {
        self.open
            .lock()
            .expect("sandbox table lock")
            .values()
            .cloned()
            .collect()
    }

    pub async fn up(&self, params: SandboxUpParams) -> Result<SandboxSummary> {
        let (profile, _) = load_profile(&self.home, &params.profile)?;
        if !profile.supports_current_platform() {
            return Err(Error::new(
                ErrorCode::Unsupported,
                format!(
                    "profile {} supports {:?}, not {}",
                    params.profile,
                    profile.platforms,
                    std::env::consts::OS
                ),
            )
            .with_details(json!({"reason": "unsupported_platform", "profile": params.profile})));
        }
        let workspace = std::fs::canonicalize(&params.workspace)
            .ok()
            .filter(|dir| dir.is_dir())
            .ok_or_else(|| {
                Error::invalid_args(format!(
                    "workspace {} is not a directory",
                    params.workspace.display()
                ))
            })?;
        let vars = merged_vars(&profile, &params.vars)?;
        if let Some(unknown) = params
            .clean_cache
            .iter()
            .find(|id| *id != "all" && !profile.caches.contains_key(*id))
        {
            return Err(Error::invalid_args(format!(
                "--clean-cache {unknown}: the profile has no cache {unknown:?}"
            ))
            .with_details(json!({"reason": "unknown_cache", "cache": unknown})));
        }
        let mut warnings = Vec::new();
        self.check_template(&params, &workspace, &mut warnings)?;
        warnings.extend(self.check_inherit_env(&params.profile, &profile));
        let custom_policy = match (
            &profile.isolation.network,
            &profile.isolation.sandbox_template,
        ) {
            (NetworkMode::Custom, Some(file)) => Some(
                self.home
                    .read_trusted_sandbox_template(file)?
                    .ok_or_else(|| {
                        Error::new(
                            ErrorCode::UntrustedProfile,
                            format!(
                                "sandbox_template {file} is not in {}",
                                self.home.profiles_dir().display()
                            ),
                        )
                        .with_details(json!({"reason": "sandbox_template_missing", "file": file}))
                    })?,
            ),
            _ => None,
        };

        self.home.ensure_dirs().map_err(|e| {
            failed(
                format!("cannot create {}: {e}", self.home.root().display()),
                json!({"reason": "home"}),
            )
        })?;
        let id = SandboxId::generate();
        let layout = SandboxLayout::new(&self.home.sandboxes_dir(), &id);
        layout.create().map_err(|e| {
            failed(
                format!("cannot create {}: {e}", layout.run_dir.display()),
                json!({"reason": "home"}),
            )
        })?;
        if let Some(owned) = &self.owned
            && let Err(error) = owned.add_sandbox(
                id.as_str(),
                "sandbox_dir",
                0,
                false,
                vec![layout.run_dir.clone()],
            )
        {
            tracing::warn!(%error, sandbox = %id, "cannot record the sandbox directory");
        }
        let expires = (params.ownership == SandboxOwnership::Explicit
            && profile.teardown.ttl_secs > 0)
            .then(|| {
                let ttl = profile.teardown.ttl_secs;
                let at = jiff::Timestamp::now() + jiff::SignedDuration::from_secs(ttl as i64);
                (Instant::now() + Duration::from_secs(ttl), at.to_string())
            });
        let mut instance = SandboxInstance {
            id: id.clone(),
            profile_name: params.profile.clone(),
            label: params.label.clone(),
            ownership: params.ownership,
            ctx: base_context(&params.profile, &workspace, &vars),
            base: CommandBase {
                inherit_env: profile.isolation.inherit_env.clone(),
                allow_path_lookup: profile.allow_path_lookup,
            },
            workspace,
            layout,
            ports: BTreeMap::new(),
            caches: Vec::new(),
            services: Vec::new(),
            app: None,
            target: Value::Null,
            isolation: IsolationPlan::default(),
            sessions: Vec::new(),
            leases: 0,
            cache_leases: Vec::new(),
            created_at: now(),
            expires,
            warnings,
            owned: self.owned.clone(),
            profile,
        };
        self.starting
            .lock()
            .expect("starting lock")
            .insert(id.clone());
        let started = instance
            .start(
                &self.ports,
                &self.store,
                &params.clean_cache,
                custom_policy.as_deref(),
            )
            .await;
        self.starting.lock().expect("starting lock").remove(&id);
        if let Err(error) = started {
            let keep = if params.keep_on_failure
                || instance.profile.teardown.on_cleanup == OnCleanup::KeepOnFailure
            {
                Keep::All
            } else {
                Keep::Nothing
            };
            let entry = instance.teardown(keep).await;
            return Err(with_details(
                error,
                json!({
                    "sandbox": id,
                    "profile": params.profile,
                    "rolled_back": entry.stopped,
                    "kept": entry.kept,
                    "cleanup_problems": entry.problems,
                }),
            ));
        }
        let summary = instance.summary();
        self.open
            .lock()
            .expect("sandbox table lock")
            .insert(id, Arc::new(AsyncMutex::new(instance)));
        Ok(summary)
    }

    /// Compares the project template with what was approved: a drifted
    /// template is a warning, or an error with `strict_template`.
    fn check_template(
        &self,
        params: &SandboxUpParams,
        workspace: &Path,
        warnings: &mut Vec<Warning>,
    ) -> Result<()> {
        let ledger = self.home.read_trust_ledger()?;
        let template = template_path(workspace, &params.profile);
        let bytes = match std::fs::read(&template) {
            Ok(bytes) => Some(bytes),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(Error::invalid_args(format!(
                    "cannot read {}: {error}",
                    template.display()
                )));
            }
        };
        let TrustStatus::Drifted {
            template,
            template_sha256,
            approved_sha256,
        } = ledger.status(&params.profile, &template, bytes.as_deref())
        else {
            return Ok(());
        };
        let strict = params.strict_template
            || match self.home.read_user_config()? {
                Some(text) => {
                    UserConfig::parse(&text, &self.home.user_config_path())?
                        .profile_trust
                        .strict_template
                }
                None => false,
            };
        let details = json!({
            "profile": params.profile,
            "template": template,
            "template_sha256": template_sha256,
            "approved_sha256": approved_sha256,
        });
        let message = format!(
            "{} changed since profile {} was trusted; the trusted copy is used (review with `qracer profile diff {}`)",
            template.display(),
            params.profile,
            params.profile
        );
        if strict {
            return Err(
                Error::new(ErrorCode::ProfileTemplateDrifted, message).with_details(details)
            );
        }
        warnings
            .push(Warning::new(WarningCode::ProfileTemplateDrifted, message).with_details(details));
        Ok(())
    }

    /// Names of the profile's `inherit_env` the daemon did not get when it
    /// started (a profile trusted while it runs): a warning naming them.
    fn check_inherit_env(&self, name: &str, profile: &ProfileConfig) -> Option<Warning> {
        let missing: Vec<&str> = profile
            .isolation
            .inherit_env
            .iter()
            .map(String::as_str)
            .filter(|var| {
                !self.allowed_env.allows(OsStr::new(var)) && std::env::var_os(var).is_none()
            })
            .collect();
        if missing.is_empty() {
            return None;
        }
        Some(
            Warning::new(
                WarningCode::InheritEnvUnavailable,
                format!(
                    "profile {name} inherits {} that the daemon did not get when it started; its programs run without them",
                    missing.join(", ")
                ),
            )
            .with_hint(
                "run `qracer daemon stop`, then the command again: the next daemon starts with the names of every trusted profile",
            )
            .with_details(json!({"profile": name, "names": missing})),
        )
    }

    pub async fn down(&self, params: SandboxDownParams) -> Result<SandboxDownReply> {
        let ids: Vec<SandboxId> = match (&params.sandbox, params.all) {
            (Some(id), false) => vec![id.clone()],
            (None, true) => self
                .open
                .lock()
                .expect("sandbox table lock")
                .keys()
                .cloned()
                .collect(),
            _ => {
                return Err(Error::invalid_args(
                    "sandbox down needs exactly one of a sandbox id or --all",
                ));
            }
        };
        if let [id] = ids.as_slice()
            && !params.all
        {
            self.get(id)?;
        }
        let mut sandboxes = Vec::new();
        for id in ids {
            if let Some(entry) = self.down_one(&id, params.keep_logs).await {
                sandboxes.push(entry);
            }
        }
        Ok(SandboxDownReply { sandboxes })
    }

    /// Stops and forgets sandbox `id`; `None` if it is not open (any more).
    pub async fn down_one(&self, id: &SandboxId, keep_logs: bool) -> Option<SandboxDownEntry> {
        let handle = self.open.lock().expect("sandbox table lock").remove(id)?;
        let mut instance = handle.lock().await;
        let keep = instance.keep_on_down(keep_logs);
        Some(instance.teardown(keep).await)
    }

    /// Daemon shutdown: every sandbox, one failure not stopping the others.
    pub async fn down_all(&self) -> Vec<SandboxDownEntry> {
        let ids: Vec<SandboxId> = self
            .open
            .lock()
            .expect("sandbox table lock")
            .keys()
            .cloned()
            .collect();
        let mut entries = Vec::new();
        for id in ids {
            entries.extend(self.down_one(&id, false).await);
        }
        entries
    }

    /// Stops explicit sandboxes past their `ttl_secs` that no session or
    /// prepare uses. Each is checked and taken out of the table under its
    /// lock, so a prepare that leased it first keeps it.
    pub async fn expire(&self) -> Vec<SandboxDownEntry> {
        let mut entries = Vec::new();
        for handle in self.handles() {
            let Ok(mut instance) = handle.try_lock() else {
                continue;
            };
            if !instance.expired() || !self.take_out(&instance.id, &handle) {
                continue;
            }
            tracing::info!(sandbox = %instance.id, "sandbox ttl expired");
            let keep = instance.keep_on_down(false);
            entries.push(instance.teardown(keep).await);
        }
        entries
    }

    /// Removes `handle` from the table if it is still the open sandbox `id`.
    fn take_out(&self, id: &SandboxId, handle: &Arc<AsyncMutex<SandboxInstance>>) -> bool {
        let mut open = self.open.lock().expect("sandbox table lock");
        if open.get(id).is_some_and(|open| Arc::ptr_eq(open, handle)) {
            open.remove(id);
            true
        } else {
            false
        }
    }

    fn is_open(&self, id: &SandboxId, handle: &Arc<AsyncMutex<SandboxInstance>>) -> bool {
        self.open
            .lock()
            .expect("sandbox table lock")
            .get(id)
            .is_some_and(|open| Arc::ptr_eq(open, handle))
    }

    /// What a session of `adapter` opened on sandbox `id` uses, with a lease
    /// that keeps the sandbox from expiring until [`Self::bind`] or
    /// [`Self::release_lease`]. A sandbox owned by a session serves only the
    /// prepare that started it.
    pub async fn prepare_view(
        &self,
        id: &SandboxId,
        adapter: &str,
        started_for_it: bool,
    ) -> Result<PrepareView> {
        let handle = self.get(id)?;
        let mut instance = handle.lock().await;
        if !self.is_open(id, &handle) {
            return Err(not_found(id, self.kept_dir(id)));
        }
        if instance.profile.adapter != adapter {
            return Err(Error::invalid_args(format!(
                "sandbox {id} is for adapter {}, not {adapter}",
                instance.profile.adapter
            ))
            .with_details(json!({"reason": "adapter_mismatch", "sandbox": id, "adapter": instance.profile.adapter})));
        }
        if instance.ownership == SandboxOwnership::Session && !started_for_it {
            return Err(Error::invalid_args(format!(
                "sandbox {id} belongs to session {}; start a shared one with `qracer sandbox up`",
                instance
                    .sessions
                    .first()
                    .map_or("-".into(), |s| s.to_string())
            ))
            .with_details(json!({"reason": "sandbox_owned_by_session", "sandbox": id})));
        }
        let view = PrepareView {
            target: instance.target.clone(),
            checks: instance.preflight_checks()?,
            wait_for_app_secs: instance
                .profile
                .app
                .as_ref()
                .and_then(|app| app.wait_for_app_secs),
            record: json!({
                "id": id,
                "profile": instance.profile_name,
                "ownership": instance.ownership,
            }),
        };
        instance.leases += 1;
        Ok(view)
    }

    /// Ends the lease of a prepare that opened no session.
    pub async fn release_lease(&self, id: &SandboxId) {
        if let Ok(handle) = self.get(id) {
            let mut instance = handle.lock().await;
            instance.leases = instance.leases.saturating_sub(1);
        }
    }

    /// Turns a lease into `session` using sandbox `id`; `None` if the
    /// sandbox is gone (stopped by `sandbox down` meanwhile).
    pub async fn bind(&self, id: &SandboxId, session: &SessionId) -> Option<SandboxSummary> {
        let handle = self.get(id).ok()?;
        let mut instance = handle.lock().await;
        if !self.is_open(id, &handle) {
            return None;
        }
        instance.leases = instance.leases.saturating_sub(1);
        if !instance.sessions.contains(session) {
            instance.sessions.push(session.clone());
        }
        Some(instance.summary())
    }

    /// Forgets `session` everywhere and tears down the sandbox it owned.
    pub async fn release_session(&self, session: &SessionId) -> Option<SandboxDownEntry> {
        let mut owned = None;
        for handle in self.handles() {
            let mut instance = handle.lock().await;
            let before = instance.sessions.len();
            instance.sessions.retain(|s| s != session);
            if instance.sessions.len() != before
                && instance.ownership == SandboxOwnership::Session
                && instance.sessions.is_empty()
            {
                owned = Some(instance.id.clone());
            }
        }
        match owned {
            Some(id) => self.down_one(&id, false).await,
            None => None,
        }
    }

    pub async fn status(&self, id: &SandboxId) -> Result<SandboxSummary> {
        let handle = self.get(id)?;
        let mut instance = handle.lock().await;
        Ok(instance.summary())
    }

    pub async fn summaries(&self) -> Vec<SandboxSummary> {
        let mut list = Vec::new();
        for handle in self.handles() {
            list.push(handle.lock().await.summary());
        }
        list.sort_by(|a, b| {
            a.created_at
                .cmp(&b.created_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        list
    }

    pub async fn list(&self, params: SandboxListParams) -> Result<SandboxListReply> {
        let sandboxes = self.summaries().await;
        let mut kept = Vec::new();
        if params.all {
            let active: HashSet<String> = {
                let open = self.open.lock().expect("sandbox table lock");
                let starting = self.starting.lock().expect("starting lock");
                open.keys()
                    .chain(starting.iter())
                    .map(|id| id.to_string())
                    .collect()
            };
            for entry in std::fs::read_dir(self.home.sandboxes_dir())
                .into_iter()
                .flatten()
                .flatten()
            {
                let name = entry.file_name().to_string_lossy().into_owned();
                if active.contains(&name)
                    || SandboxId::parse(&name).is_err()
                    || !entry.path().is_dir()
                {
                    continue;
                }
                let modified = entry
                    .metadata()
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| jiff::Timestamp::try_from(t).ok())
                    .map(|t| t.to_string());
                kept.push(KeptSandbox {
                    id: name,
                    path: entry.path(),
                    modified,
                });
            }
            kept.sort_by(|a, b| a.id.cmp(&b.id));
        }
        Ok(SandboxListReply { sandboxes, kept })
    }

    pub async fn logs(&self, params: SandboxLogsParams) -> Result<SandboxLogsReply> {
        let log_dir = match self.get(&params.sandbox) {
            Ok(handle) => handle.lock().await.layout.log_dir.clone(),
            Err(error) => match self.kept_dir(&params.sandbox) {
                Some(dir) if dir.join("logs").is_dir() => dir.join("logs"),
                _ => return Err(error),
            },
        };
        let lines = params.tail.unwrap_or(LOG_LINES).clamp(1, 10_000);
        let mut names: Vec<String> = std::fs::read_dir(&log_dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".log"))
            .collect();
        names.sort();
        if let Some(wanted) = &params.service {
            names.retain(|name| {
                let stem = name.trim_end_matches(".log");
                stem == wanted || stem == format!("service-{wanted}")
            });
            if names.is_empty() {
                return Err(Error::invalid_args(format!(
                    "sandbox {} has no log for {wanted:?}",
                    params.sandbox
                ))
                .with_details(json!({"reason": "no_log", "service": wanted})));
            }
        }
        let logs = names
            .into_iter()
            .map(|name| {
                let path = log_dir.join(&name);
                let (text, truncated) = tail_lines(&path, lines);
                LogExcerpt {
                    name: name.trim_end_matches(".log").to_owned(),
                    path,
                    text,
                    truncated,
                }
            })
            .collect();
        Ok(SandboxLogsReply {
            sandbox: params.sandbox,
            logs,
        })
    }
}

/// The last `lines` lines of `path`, and whether there was more.
fn tail_lines(path: &Path, lines: usize) -> (String, bool) {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut file) = service::open_log(path, false) else {
        return (String::new(), false);
    };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let start = len.saturating_sub(LOG_READ_BYTES);
    let mut bytes = Vec::new();
    if file.seek(SeekFrom::Start(start)).is_err() || file.read_to_end(&mut bytes).is_err() {
        return (String::new(), false);
    }
    let text = String::from_utf8_lossy(&bytes);
    let all: Vec<&str> = text.lines().collect();
    let skip = all.len().saturating_sub(lines);
    let truncated = skip > 0 || start > 0;
    (all[skip..].join("\n"), truncated)
}

#[cfg(all(test, unix))]
mod tests;
