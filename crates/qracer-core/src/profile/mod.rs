//! QA profiles: `$QRACER_HOME/profiles/<name>.toml`.
//!
//! A profile declares how to stand up what a QA run needs: dynamic loopback
//! ports, an isolated home, persistent component caches, setup steps, a
//! graph of background services, the app under test, preflight checks and
//! teardown. A profile runs programs, so only the copy in `$QRACER_HOME`
//! is ever read for running; project templates are installed there with
//! `qracer profile trust` (see [`trust`]). A running instance of a profile
//! is a sandbox (see [`crate::sandbox`]).

pub mod template;
pub mod trust;

use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::config::SUPPORTED_SCHEMA_VERSIONS;
use crate::map::is_valid_id;
use crate::protocol::{Error, Result};

pub use template::TemplateContext;

/// Where profile templates live in a project: `<workspace>/qracer/profiles/<name>.toml`.
pub const PROJECT_TEMPLATE_DIR: &str = "qracer/profiles";

/// Variables of the `sandbox.*` namespace.
pub const SANDBOX_VARIABLES: [&str; 6] = [
    "sandbox.id",
    "sandbox.run_dir",
    "sandbox.home",
    "sandbox.tmp_dir",
    "sandbox.config_dir",
    "sandbox.log_dir",
];

/// How a program that is not written as an absolute path may start: with a
/// directory qracer decides, never with a variable a command line overrides.
pub const PROGRAM_PREFIXES: [&str; 3] = ["${workspace}", "${sandbox.", "${caches."];

/// Variable only cache `prepare` commands may use: the staging directory they fill.
pub const CACHE_STAGING_VARIABLE: &str = "cache.staging_dir";
/// Variable only `[app] target_template` may use: the pid of the managed app.
pub const APP_PID_VARIABLE: &str = "app.pid";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Platform {
    Macos,
    Windows,
    Linux,
}

impl Platform {
    pub fn current() -> Option<Platform> {
        match std::env::consts::OS {
            "macos" => Some(Platform::Macos),
            "windows" => Some(Platform::Windows),
            "linux" => Some(Platform::Linux),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProfileConfig {
    pub schema_version: u32,
    /// Must match the file name when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub platforms: Vec<Platform>,
    /// Adapter of the sessions bound to this profile's sandboxes: a built-in
    /// adapter or `[adapters.<name>]` of the user config.
    pub adapter: String,
    /// Let a program that is not an absolute path be looked up in `PATH`.
    #[serde(default)]
    pub allow_path_lookup: bool,
    #[serde(default)]
    pub vars: BTreeMap<String, String>,
    #[serde(default)]
    pub ports: BTreeMap<String, PortSpec>,
    #[serde(default)]
    pub isolation: IsolationSpec,
    #[serde(default)]
    pub caches: BTreeMap<String, CacheSpec>,
    /// Run once per sandbox, in name order, before the services start.
    #[serde(default)]
    pub setup: BTreeMap<String, CommandSpec>,
    #[serde(default)]
    pub services: BTreeMap<String, ServiceSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app: Option<AppSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preflight: Option<PreflightSpec>,
    #[serde(default)]
    pub teardown: TeardownPolicy,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PortSpec {
    /// Loopback address the port is reserved on (default 127.0.0.1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<IpAddr>,
}

impl PortSpec {
    pub fn host(&self) -> IpAddr {
        self.host.unwrap_or(IpAddr::from([127, 0, 0, 1]))
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HomeMode {
    #[default]
    Isolated,
    Inherit,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum KeychainMode {
    /// A keychain file of the sandbox's own (macOS only).
    Ephemeral,
    /// The profile's environment points the app at a file or memory store.
    EnvOverride,
    #[default]
    None,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum NetworkMode {
    LoopbackOnly,
    #[default]
    Allow,
    /// A trusted Seatbelt fragment of the user's (`sandbox_template`).
    Custom,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IsolationSpec {
    #[serde(default)]
    pub home: HomeMode,
    #[serde(default)]
    pub keychain: KeychainMode,
    #[serde(default)]
    pub network: NetworkMode,
    /// With `network = "custom"`: the file name of a Seatbelt profile in
    /// `$QRACER_HOME/profiles/` (`*.sb`), read with the checks of a trusted
    /// profile and copied into the sandbox before use.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox_template: Option<String>,
    /// Paths writable inside the Seatbelt sandbox besides the sandbox directory.
    #[serde(default)]
    pub writable_paths: Vec<String>,
    /// Variables passed on from the daemon's environment.
    #[serde(default)]
    pub inherit_env: Vec<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MountMode {
    /// Copy-on-write clone (APFS `clonefile`), copying where that fails.
    #[default]
    Reflink,
    Hardlink,
    Copy,
    /// A symbolic link to the shared, read-only cache.
    SymlinkRo,
}

impl MountMode {
    pub fn as_str(self) -> &'static str {
        match self {
            MountMode::Reflink => "reflink",
            MountMode::Hardlink => "hardlink",
            MountMode::Copy => "copy",
            MountMode::SymlinkRo => "symlink-ro",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CacheNetwork {
    #[default]
    Allow,
    LoopbackOnly,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CacheSpec {
    /// Where each sandbox gets its copy; default `<sandbox>/caches/<id>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mount_into: Option<String>,
    #[serde(default)]
    pub mount_mode: MountMode,
    /// Network of the prepare command only, never of the app.
    #[serde(default)]
    pub network: CacheNetwork,
    /// Paths, relative to the cache, that must exist after prepare.
    #[serde(default)]
    pub verify_paths: Vec<String>,
    #[serde(default = "default_cache_timeout")]
    pub timeout_secs: u64,
    #[serde(default)]
    pub fingerprint: FingerprintSpec,
    pub prepare: CommandSpec,
}

fn default_cache_timeout() -> u64 {
    600
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FingerprintSpec {
    /// Files whose bytes make the version, relative to the workspace.
    #[serde(default)]
    pub files: Vec<String>,
    #[serde(default)]
    pub extract: Vec<ExtractSpec>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExtractSpec {
    pub file: String,
    /// The captures of every match make the version.
    pub regex: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandSpec {
    /// Program and arguments; no shell.
    pub command: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    /// Run under the sandbox's home and network isolation (default true).
    #[serde(default = "yes")]
    pub apply_isolation: bool,
}

fn yes() -> bool {
    true
}

/// Default limit of one setup step.
pub const SETUP_TIMEOUT_SECS: u64 = 300;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceSpec {
    pub command: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Also written, rendered and private to the user, to this path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env_file: Option<String>,
    #[serde(default)]
    pub depends_on: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ready: Option<ReadySpec>,
    #[serde(default)]
    pub graceful_shutdown: GracefulShutdown,
    #[serde(default = "yes")]
    pub apply_isolation: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReadyKind {
    Tcp,
    Http,
    File,
    Command,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadySpec {
    pub kind: ReadyKind,
    /// `tcp`: `host:port`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    /// `http`: an `http://` URL on a loopback host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub expect_status: Vec<u16>,
    /// `file`: a path that must exist.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// `command`: a program that must exit 0.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub command: Vec<String>,
    #[serde(default = "default_ready_timeout")]
    pub timeout_ms: u64,
    #[serde(default = "default_ready_interval")]
    pub interval_ms: u64,
}

fn default_ready_timeout() -> u64 {
    30_000
}

fn default_ready_interval() -> u64 {
    250
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GracefulShutdown {
    /// Unix only: `SIGTERM` (default), `SIGINT`, `SIGHUP` or `SIGQUIT`.
    #[serde(default = "default_signal")]
    pub signal: String,
    #[serde(default = "default_shutdown_timeout")]
    pub timeout_ms: u64,
}

impl Default for GracefulShutdown {
    fn default() -> Self {
        GracefulShutdown {
            signal: default_signal(),
            timeout_ms: default_shutdown_timeout(),
        }
    }
}

fn default_signal() -> String {
    "SIGTERM".into()
}

fn default_shutdown_timeout() -> u64 {
    5_000
}

pub const STOP_SIGNALS: [&str; 4] = ["SIGTERM", "SIGINT", "SIGHUP", "SIGQUIT"];

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LaunchMode {
    /// The daemon starts the app in the sandbox and hands its pid to the adapter.
    Managed,
    /// The adapter starts or attaches to the app from `target_template`.
    #[default]
    Adapter,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppSpec {
    #[serde(default)]
    pub launch_mode: LaunchMode,
    #[serde(default)]
    pub command: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default = "yes")]
    pub apply_isolation: bool,
    #[serde(default)]
    pub depends_on: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_for_app_secs: Option<u64>,
    /// The adapter's `--target`: JSON text or a plain string, rendered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_template: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ready: Option<ReadySpec>,
    #[serde(default)]
    pub graceful_shutdown: GracefulShutdown,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreflightSpec {
    #[serde(default)]
    pub observation: bool,
    /// Loopback `IP:port` addresses that must accept a TCP connection.
    #[serde(default)]
    pub connections: Vec<String>,
    #[serde(default)]
    pub http: Vec<HttpCheckSpec>,
    #[serde(default)]
    pub files: Vec<String>,
    /// One condition as `key=value` pairs, as `qracer prepare --check-expect`.
    #[serde(default)]
    pub expect: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HttpCheckSpec {
    pub url: String,
    #[serde(default)]
    pub expect_status: Vec<u16>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OnCleanup {
    #[default]
    Destroy,
    KeepLogs,
    KeepOnFailure,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TeardownPolicy {
    #[serde(default)]
    pub on_cleanup: OnCleanup,
    /// Longest life of a sandbox started with `qracer sandbox up`; 0: until the daemon stops.
    #[serde(default = "default_ttl")]
    pub ttl_secs: u64,
}

impl Default for TeardownPolicy {
    fn default() -> Self {
        TeardownPolicy {
            on_cleanup: OnCleanup::default(),
            ttl_secs: default_ttl(),
        }
    }
}

fn default_ttl() -> u64 {
    3_600
}

/// Names of ports, vars, caches, setup steps and services.
/// A Seatbelt profile file name in `$QRACER_HOME/profiles/`: `[A-Za-z0-9_-][A-Za-z0-9._-]*.sb`.
pub fn is_sandbox_template_name(file: &str) -> bool {
    file.len() <= 128
        && file.strip_suffix(".sb").is_some_and(|stem| {
            !stem.is_empty()
                && !stem.starts_with('.')
                && stem
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
        })
}

pub fn is_valid_key(key: &str) -> bool {
    let mut bytes = key.bytes();
    key.len() <= 64
        && matches!(bytes.next(), Some(b) if b.is_ascii_alphanumeric() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// What a template may refer to besides the base variables.
#[derive(Debug, Clone, Copy, Default)]
struct Scope {
    caches: bool,
    staging: bool,
    app_pid: bool,
    /// Shared by every sandbox: no `sandbox.*` or `ports.*`.
    shared: bool,
    /// Decides the isolation policy: no `vars.*`, which `--var` overrides.
    policy: bool,
}

impl ProfileConfig {
    /// Parses and validates the profile `name` (the file stem) read from `path`.
    pub fn parse(text: &str, name: &str, path: &Path) -> Result<ProfileConfig> {
        let profile: ProfileConfig = toml::from_str(text).map_err(|e| {
            Error::invalid_args(format!("{} is not a valid profile: {e}", path.display()))
                .with_details(json!({"reason": "invalid_profile", "path": path}))
        })?;
        let problems = profile.problems(name);
        if !problems.is_empty() {
            return Err(Error::invalid_args(format!(
                "{} is not a valid profile: {}",
                path.display(),
                problems.join("; ")
            ))
            .with_details(
                json!({"reason": "invalid_profile", "path": path, "problems": problems}),
            ));
        }
        Ok(profile)
    }

    /// Every problem with the profile `name`, one message each.
    pub fn problems(&self, name: &str) -> Vec<String> {
        let mut problems = Vec::new();
        if !SUPPORTED_SCHEMA_VERSIONS.contains(&self.schema_version) {
            problems.push(format!(
                "schema_version {} is not supported",
                self.schema_version
            ));
        }
        if !is_valid_id(name) {
            problems.push(format!(
                "profile name {name:?} must match [a-z0-9][a-z0-9.-]*"
            ));
        }
        if let Some(declared) = &self.name
            && declared != name
        {
            problems.push(format!(
                "name = {declared:?} does not match the profile name {name:?}"
            ));
        }
        if self.platforms.is_empty() {
            problems.push("platforms must name at least one of macos, windows, linux".into());
        }
        if self.adapter.is_empty()
            || !self
                .adapter
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
        {
            problems.push(format!(
                "adapter {:?} must name an adapter ([A-Za-z0-9_.-])",
                self.adapter
            ));
        }
        if self
            .description
            .as_deref()
            .is_some_and(|text| text.chars().any(char::is_control))
        {
            problems.push("description must not contain control characters".into());
        }
        for (kind, keys) in [
            ("vars", self.vars.keys().collect::<Vec<_>>()),
            ("ports", self.ports.keys().collect()),
            ("caches", self.caches.keys().collect()),
            ("setup", self.setup.keys().collect()),
            ("services", self.services.keys().collect()),
        ] {
            for key in keys {
                if !is_valid_key(key) {
                    problems.push(format!(
                        "[{kind}.{key}]: names must match [A-Za-z0-9_][A-Za-z0-9_-]* (at most 64)"
                    ));
                }
            }
        }
        if self.services.contains_key("app") {
            problems.push("[services.app]: the name app is reserved for [app]".into());
        }
        for (port, spec) in &self.ports {
            if !spec.host().is_loopback() {
                problems.push(format!("[ports.{port}] host must be a loopback address"));
            }
        }
        self.check_isolation(&mut problems);
        for (id, cache) in &self.caches {
            let at = format!("caches.{id}");
            if let Some(mount) = &cache.mount_into {
                self.check_template(
                    mount,
                    &format!("{at}.mount_into"),
                    Scope::default(),
                    &mut problems,
                );
            }
            let staging = Scope {
                staging: true,
                shared: true,
                ..Scope::default()
            };
            let shared = Scope {
                shared: true,
                ..Scope::default()
            };
            self.check_command(
                &cache.prepare,
                &format!("{at}.prepare"),
                staging,
                &mut problems,
            );
            for file in &cache.fingerprint.files {
                self.check_template(
                    file,
                    &format!("{at}.fingerprint.files"),
                    shared,
                    &mut problems,
                );
            }
            for extract in &cache.fingerprint.extract {
                self.check_template(
                    &extract.file,
                    &format!("{at}.fingerprint.extract"),
                    shared,
                    &mut problems,
                );
                if let Err(error) = regex::Regex::new(&extract.regex) {
                    problems.push(format!("[{at}.fingerprint.extract] bad regex: {error}"));
                }
            }
            for path in &cache.verify_paths {
                if Path::new(path).is_absolute() || path.split(['/', '\\']).any(|p| p == "..") {
                    problems.push(format!(
                        "[{at}] verify_paths {path:?} must be relative and stay inside the cache"
                    ));
                }
            }
            if cache.timeout_secs == 0 {
                problems.push(format!("[{at}] timeout_secs must be more than 0"));
            }
        }
        let full = Scope {
            caches: true,
            ..Scope::default()
        };
        for (id, step) in &self.setup {
            self.check_command(step, &format!("setup.{id}"), full, &mut problems);
        }
        for (id, service) in &self.services {
            let at = format!("services.{id}");
            self.check_argv(&service.command, &at, full, &mut problems);
            self.check_optional(
                service.cwd.as_deref(),
                &format!("{at}.cwd"),
                full,
                &mut problems,
            );
            self.check_optional(
                service.env_file.as_deref(),
                &format!("{at}.env_file"),
                full,
                &mut problems,
            );
            self.check_env(&service.env, &at, full, &mut problems);
            for dependency in &service.depends_on {
                if !self.services.contains_key(dependency) {
                    problems.push(format!("[{at}] depends_on names no service {dependency:?}"));
                }
            }
            if let Some(ready) = &service.ready {
                self.check_ready(ready, &format!("{at}.ready"), &mut problems);
            }
            check_shutdown(&service.graceful_shutdown, &at, &mut problems);
        }
        if let Err(cycle) = self.service_order() {
            problems.push(cycle);
        }
        if let Some(app) = &self.app {
            self.check_app(app, &mut problems);
        }
        if let Some(preflight) = &self.preflight {
            for address in &preflight.connections {
                self.check_template(address, "preflight.connections", full, &mut problems);
            }
            for check in &preflight.http {
                self.check_template(&check.url, "preflight.http", full, &mut problems);
                check_http_url(&check.url, "preflight.http", &mut problems);
                check_statuses(&check.expect_status, "preflight.http", &mut problems);
            }
            for file in &preflight.files {
                self.check_template(file, "preflight.files", full, &mut problems);
            }
            if !preflight.expect.is_empty()
                && let Err(error) = crate::condition::Expectation::from_pairs(&preflight.expect)
            {
                problems.push(format!("[preflight] expect: {}", error.message));
            }
        }
        problems
    }

    fn check_isolation(&self, problems: &mut Vec<String>) {
        let isolation = &self.isolation;
        match (isolation.network, &isolation.sandbox_template) {
            (NetworkMode::Custom, None) => {
                problems.push("[isolation] network = \"custom\" needs sandbox_template".into())
            }
            (NetworkMode::Custom, Some(file)) if !is_sandbox_template_name(file) => problems.push(
                "[isolation] sandbox_template must be the file name of a *.sb file in $QRACER_HOME/profiles/".into(),
            ),
            (NetworkMode::LoopbackOnly | NetworkMode::Allow, Some(_)) => problems
                .push("[isolation] sandbox_template is only used with network = \"custom\"".into()),
            _ => {}
        }
        let policy = Scope {
            policy: true,
            ..Scope::default()
        };
        for path in &isolation.writable_paths {
            self.check_template(path, "isolation.writable_paths", policy, problems);
            if path.split(['/', '\\']).any(|part| part == "..") {
                problems.push(format!(
                    "[isolation] writable_paths {path:?} must not contain .."
                ));
            }
        }
        for name in &isolation.inherit_env {
            if name.is_empty() || name.contains(['=', '\0']) {
                problems.push(format!(
                    "[isolation] inherit_env {name:?} is not a variable name"
                ));
            }
        }
    }

    fn check_app(&self, app: &AppSpec, problems: &mut Vec<String>) {
        let full = Scope {
            caches: true,
            ..Scope::default()
        };
        match app.launch_mode {
            LaunchMode::Managed => {
                self.check_argv(&app.command, "app", full, problems);
                if let Some(ready) = &app.ready {
                    self.check_ready(ready, "app.ready", problems);
                }
            }
            LaunchMode::Adapter => {
                if !app.command.is_empty() {
                    problems.push(
                        "[app] command is only used with launch_mode = \"managed\"; the adapter starts the app from target_template".into(),
                    );
                }
                if app.ready.is_some() {
                    problems.push("[app] ready is only used with launch_mode = \"managed\"".into());
                }
            }
        }
        self.check_optional(app.cwd.as_deref(), "app.cwd", full, problems);
        self.check_env(&app.env, "app", full, problems);
        for dependency in &app.depends_on {
            if !self.services.contains_key(dependency) {
                problems.push(format!("[app] depends_on names no service {dependency:?}"));
            }
        }
        if let Some(template) = &app.target_template {
            let scope = Scope {
                caches: true,
                app_pid: app.launch_mode == LaunchMode::Managed,
                ..Scope::default()
            };
            self.check_template(template, "app.target_template", scope, problems);
        }
        if let Some(wait) = app.wait_for_app_secs
            && wait > crate::config::WaitForApp::MAX_SECONDS
        {
            problems.push(format!(
                "[app] wait_for_app_secs {wait} is over the limit of {} s",
                crate::config::WaitForApp::MAX_SECONDS
            ));
        }
        check_shutdown(&app.graceful_shutdown, "app", problems);
    }

    fn check_ready(&self, ready: &ReadySpec, at: &str, problems: &mut Vec<String>) {
        let full = Scope {
            caches: true,
            ..Scope::default()
        };
        let missing = |field: &str| format!("[{at}] kind = {:?} needs {field}", ready.kind);
        match ready.kind {
            ReadyKind::Tcp => match &ready.address {
                Some(address) => self.check_template(address, at, full, problems),
                None => problems.push(missing("address")),
            },
            ReadyKind::Http => match &ready.url {
                Some(url) => {
                    self.check_template(url, at, full, problems);
                    check_http_url(url, at, problems);
                }
                None => problems.push(missing("url")),
            },
            ReadyKind::File => match &ready.path {
                Some(path) => self.check_template(path, at, full, problems),
                None => problems.push(missing("path")),
            },
            ReadyKind::Command => {
                if ready.command.is_empty() {
                    problems.push(missing("command"));
                } else {
                    self.check_argv(&ready.command, at, full, problems);
                }
            }
        }
        check_statuses(&ready.expect_status, at, problems);
        if ready.interval_ms == 0 || ready.timeout_ms == 0 {
            problems.push(format!(
                "[{at}] timeout_ms and interval_ms must be more than 0"
            ));
        }
    }

    fn check_command(
        &self,
        spec: &CommandSpec,
        at: &str,
        scope: Scope,
        problems: &mut Vec<String>,
    ) {
        self.check_argv(&spec.command, at, scope, problems);
        self.check_optional(spec.cwd.as_deref(), &format!("{at}.cwd"), scope, problems);
        self.check_env(&spec.env, at, scope, problems);
        if spec.timeout_secs == Some(0) {
            problems.push(format!("[{at}] timeout_secs must be more than 0"));
        }
    }

    fn check_argv(&self, argv: &[String], at: &str, scope: Scope, problems: &mut Vec<String>) {
        let Some(program) = argv.first() else {
            problems.push(format!(
                "[{at}] command must name a program: [\"/abs/program\", \"arg\", ...]"
            ));
            return;
        };
        let path_variable = PROGRAM_PREFIXES
            .iter()
            .any(|prefix| program.starts_with(prefix));
        let names = template::placeholders(program).unwrap_or_default();
        let fixed = names.len() <= usize::from(path_variable)
            && !program.split(['/', '\\']).any(|part| part == "..");
        if !fixed {
            problems.push(format!(
                "[{at}] program {program:?} may use one variable only, at its start ({}), and no ..",
                PROGRAM_PREFIXES.join(", ")
            ));
        } else if !path_variable && !Path::new(program).is_absolute() && !self.allow_path_lookup {
            problems.push(format!(
                "[{at}] program {program:?} must be an absolute path (or set allow_path_lookup = true)"
            ));
        }
        for arg in argv {
            self.check_template(arg, at, scope, problems);
        }
    }

    fn check_env(
        &self,
        env: &BTreeMap<String, String>,
        at: &str,
        scope: Scope,
        problems: &mut Vec<String>,
    ) {
        for (key, value) in env {
            if key.is_empty() || key.contains(['=', '\0']) {
                problems.push(format!("[{at}.env] {key:?} is not a variable name"));
            }
            self.check_template(value, &format!("{at}.env.{key}"), scope, problems);
        }
    }

    fn check_optional(
        &self,
        text: Option<&str>,
        at: &str,
        scope: Scope,
        problems: &mut Vec<String>,
    ) {
        if let Some(text) = text {
            self.check_template(text, at, scope, problems);
        }
    }

    fn check_template(&self, text: &str, at: &str, scope: Scope, problems: &mut Vec<String>) {
        match template::placeholders(text) {
            Err(problem) => problems.push(format!("[{at}] {problem}")),
            Ok(names) => {
                for name in names {
                    if !self.defines(name, scope) {
                        problems.push(format!("[{at}] ${{{name}}} is not defined here"));
                    }
                }
            }
        }
    }

    fn defines(&self, name: &str, scope: Scope) -> bool {
        if matches!(name, "workspace" | "profile.name" | "os" | "arch") {
            return true;
        }
        if SANDBOX_VARIABLES.contains(&name) {
            return !scope.shared;
        }
        if let Some(var) = name.strip_prefix("vars.") {
            return !scope.policy && self.vars.contains_key(var);
        }
        if let Some(port) = name.strip_prefix("ports.") {
            return !scope.shared && self.ports.contains_key(port);
        }
        if let Some(cache) = name
            .strip_prefix("caches.")
            .and_then(|rest| rest.strip_suffix(".dir"))
        {
            return scope.caches && self.caches.contains_key(cache);
        }
        (name == CACHE_STAGING_VARIABLE && scope.staging)
            || (name == APP_PID_VARIABLE && scope.app_pid)
    }

    /// The services in start order (dependencies first, otherwise by
    /// name), or a message naming the services of a dependency cycle.
    pub fn service_order(&self) -> std::result::Result<Vec<String>, String> {
        let mut waiting: BTreeMap<&str, BTreeSet<&str>> = self
            .services
            .iter()
            .map(|(id, service)| {
                let deps = service
                    .depends_on
                    .iter()
                    .map(String::as_str)
                    .filter(|dep| self.services.contains_key(*dep))
                    .collect();
                (id.as_str(), deps)
            })
            .collect();
        let mut order = Vec::new();
        while !waiting.is_empty() {
            let Some(next) = waiting
                .iter()
                .find(|(_, deps)| deps.is_empty())
                .map(|(id, _)| *id)
            else {
                let cycle: Vec<&str> = waiting.keys().copied().collect();
                return Err(format!(
                    "[services] depends_on forms a cycle among {}",
                    cycle.join(", ")
                ));
            };
            waiting.remove(next);
            for deps in waiting.values_mut() {
                deps.remove(next);
            }
            order.push(next.to_owned());
        }
        Ok(order)
    }

    pub fn supports_current_platform(&self) -> bool {
        Platform::current().is_some_and(|platform| self.platforms.contains(&platform))
    }

    /// What a person approves with `qracer profile trust`: every program
    /// and its arguments, environment, network and writable paths.
    pub fn review(&self) -> Value {
        let mut commands = Vec::new();
        let mut push =
            |at: String, argv: &[String], env: &BTreeMap<String, String>, cwd: Option<&String>| {
                commands.push(json!({"at": at, "command": argv, "cwd": cwd, "env": env}));
            };
        for (id, cache) in &self.caches {
            push(
                format!("caches.{id}.prepare"),
                &cache.prepare.command,
                &cache.prepare.env,
                cache.prepare.cwd.as_ref(),
            );
        }
        for (id, step) in &self.setup {
            push(
                format!("setup.{id}"),
                &step.command,
                &step.env,
                step.cwd.as_ref(),
            );
        }
        for (id, service) in &self.services {
            push(
                format!("services.{id}"),
                &service.command,
                &service.env,
                service.cwd.as_ref(),
            );
            if let Some(ready) = service
                .ready
                .as_ref()
                .filter(|r| r.kind == ReadyKind::Command)
            {
                push(
                    format!("services.{id}.ready"),
                    &ready.command,
                    &BTreeMap::new(),
                    None,
                );
            }
        }
        if let Some(app) = &self.app
            && app.launch_mode == LaunchMode::Managed
        {
            push("app".into(), &app.command, &app.env, app.cwd.as_ref());
            if let Some(ready) = app.ready.as_ref().filter(|r| r.kind == ReadyKind::Command) {
                push("app.ready".into(), &ready.command, &BTreeMap::new(), None);
            }
        }
        json!({
            "adapter": self.adapter,
            "platforms": self.platforms,
            "allow_path_lookup": self.allow_path_lookup,
            "vars": self.vars,
            "commands": commands,
            "network": {
                "sandbox": self.isolation.network,
                "sandbox_template": self.isolation.sandbox_template,
                "caches": self.caches.iter().map(|(id, c)| (id.clone(), json!(c.network))).collect::<BTreeMap<_, _>>(),
                "ports": self.ports.keys().collect::<Vec<_>>(),
            },
            "isolation": {
                "home": self.isolation.home,
                "keychain": self.isolation.keychain,
                "writable_paths": self.isolation.writable_paths,
                "inherit_env": self.isolation.inherit_env,
            },
            "app": self.app.as_ref().map(|app| json!({"launch_mode": app.launch_mode, "target_template": app.target_template})),
            "teardown": self.teardown,
        })
    }
}

fn check_shutdown(shutdown: &GracefulShutdown, at: &str, problems: &mut Vec<String>) {
    if !STOP_SIGNALS.contains(&shutdown.signal.as_str()) {
        problems.push(format!(
            "[{at}.graceful_shutdown] signal {:?} is not one of {}",
            shutdown.signal,
            STOP_SIGNALS.join(", ")
        ));
    }
}

fn check_statuses(statuses: &[u16], at: &str, problems: &mut Vec<String>) {
    if let Some(bad) = statuses.iter().find(|s| !(100..=599).contains(*s)) {
        problems.push(format!("[{at}] expect_status {bad} is not an HTTP status"));
    }
}

fn check_http_url(url: &str, at: &str, problems: &mut Vec<String>) {
    if !url.starts_with("http://") {
        problems.push(format!(
            "[{at}] {url:?} must be an http:// URL on a loopback host"
        ));
    }
}

#[cfg(test)]
mod tests;
