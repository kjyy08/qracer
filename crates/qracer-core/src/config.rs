//! Configuration files.
//!
//! - Project: `<project>/qracer/qracer.toml`. It is checked into the project
//!   and may come from anyone, so it only picks an adapter by name
//!   (`default_adapter`); `[adapters.*]` tables there are refused with
//!   `untrusted_adapter_config`.
//!   It names a profile the same way (`default_profile`); `[profiles.*]` and
//!   `[services.*]` tables there are refused with `untrusted_profile`.
//! - User: `$QRACER_HOME/config.toml`. It registers adapters, including what
//!   an external adapter executes. Only this file is trusted with that; the
//!   daemon crate checks its owner and permissions before reading it.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::json;
use toml::Spanned;

use crate::protocol::{AdapterSpec, Error, ErrorCode, MAX_WITHIN_MS, Result, Warning, WarningCode};

pub const CONFIG_FILE: &str = "qracer.toml";
/// The user configuration file inside `QRACER_HOME`.
pub const USER_CONFIG_FILE: &str = "config.toml";

/// Supported `schema_version` values of map and config files.
pub const SUPPORTED_SCHEMA_VERSIONS: std::ops::RangeInclusive<u32> = 1..=1;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectConfig {
    pub schema_version: u32,
    /// Adapter used by scenes and `prepare` when none is named.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_adapter: Option<String>,
    /// Profile `qracer prepare` uses when neither `--adapter`, `--profile`
    /// nor `--sandbox` is given: a trusted `$QRACER_HOME/profiles/<name>.toml`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_profile: Option<String>,
    /// Evidence root; relative paths are resolved against the map root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_dir: Option<PathBuf>,
    /// Not allowed in a project file. Parsed only so that it can be refused
    /// with [`project_adapters_error`] at its line instead of as an unknown key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adapters: Option<Spanned<toml::Value>>,
    /// Not allowed in a project file, like `adapters`: refused with
    /// [`project_profiles_error`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profiles: Option<Spanned<toml::Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub services: Option<Spanned<toml::Value>>,
    /// Defaults for `qracer prepare`, applied only where the user config
    /// allows them (`[project_prepare] allow`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prepare: Option<ProjectPrepare>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maintenance: Option<crate::map::maintenance::State>,
}

impl ProjectConfig {
    pub fn parse(text: &str) -> std::result::Result<ProjectConfig, toml::de::Error> {
        toml::from_str(text)
    }

    pub fn load(root: &Path) -> Result<Option<ProjectConfig>> {
        crate::map::transaction::readable(root).map_err(|e| {
            Error::invalid_args(e).with_details(json!({"reason": "map_transaction_pending"}))
        })?;
        let path = root.join(CONFIG_FILE);
        if !path.is_file() {
            return Ok(None);
        }
        let text = std::fs::read_to_string(&path)
            .map_err(|e| Error::invalid_args(format!("cannot read {}: {e}", path.display())))?;
        let config = ProjectConfig::parse(&text).map_err(|e| {
            let table = toml::from_str::<toml::Table>(&text).ok();
            let has = |key: &str| table.as_ref().is_some_and(|t| t.contains_key(key));
            if has("adapters") {
                let mut error = project_adapters_error(&path);
                error.details["validation_code"] = json!("untrusted_adapter_config");
                error
            } else if let Some(key) = ["profiles", "services"].into_iter().find(|key| has(key)) {
                project_profiles_error(&path, key, None)
            } else {
                Error::invalid_args(format!(
                    "{} is not a valid project file: {e}",
                    path.display()
                ))
            }
        })?;
        if config.adapters.is_some() {
            let line = config.adapters.as_ref().map(|adapters| {
                text[..adapters.span().start]
                    .bytes()
                    .filter(|byte| *byte == b'\n')
                    .count()
                    + 1
            });
            let mut error = project_adapters_error(&path);
            error.details["validation_code"] = json!("untrusted_adapter_config");
            error.details["line"] = json!(line);
            return Err(error);
        }
        for (key, table) in [
            ("profiles", &config.profiles),
            ("services", &config.services),
        ] {
            if let Some(table) = table {
                let line = text[..table.span().start]
                    .bytes()
                    .filter(|byte| *byte == b'\n')
                    .count()
                    + 1;
                return Err(project_profiles_error(&path, key, Some(line)));
            }
        }
        if !SUPPORTED_SCHEMA_VERSIONS.contains(&config.schema_version) {
            return Err(Error::invalid_args(format!(
                "{}: schema_version {} is not supported",
                path.display(),
                config.schema_version
            ))
            .with_details(json!({"reason": "unsupported_schema_version"})));
        }
        if let Some(profile) = &config.default_profile
            && !crate::map::is_valid_id(profile)
        {
            return Err(Error::invalid_args(format!(
                "{}: default_profile {profile:?} must match [a-z0-9][a-z0-9.-]*",
                path.display()
            ))
            .with_details(json!({"reason": "invalid_field"})));
        }
        if let Some(problem) = config
            .prepare
            .iter()
            .flat_map(|prepare| prepare.problems())
            .next()
        {
            return Err(
                Error::invalid_args(problem).with_details(json!({"reason": "invalid_field"}))
            );
        }
        if let Some(state) = &config.maintenance {
            state.validate().map_err(Error::invalid_args)?;
        }
        Ok(Some(config))
    }

    pub fn evidence_root(&self, root: &Path) -> Option<PathBuf> {
        self.evidence_dir.as_ref().map(|dir| root.join(dir))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WaitForApp {
    ms: u64,
}

impl Serialize for WaitForApp {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_f64(self.seconds())
    }
}

impl WaitForApp {
    pub const MAX_SECONDS: u64 = MAX_WITHIN_MS / 1000;

    pub fn from_millis(ms: u64) -> Result<WaitForApp> {
        if ms > MAX_WITHIN_MS {
            return Err(Error::invalid_args(format!(
                "wait_for_app {} s is longer than the limit of {} s",
                ms as f64 / 1000.0,
                Self::MAX_SECONDS
            )));
        }
        Ok(WaitForApp { ms })
    }

    pub fn from_seconds(seconds: f64) -> Result<WaitForApp> {
        if !seconds.is_finite() || seconds < 0.0 {
            return Err(Error::invalid_args(format!(
                "wait_for_app {seconds} must be a number of seconds, 0 or more"
            )));
        }
        if seconds > MAX_WITHIN_MS as f64 / 1000.0 {
            return Err(Error::invalid_args(
                "wait_for_app exceeds the maximum duration",
            ));
        }
        let ms = (seconds * 1000.0).round();
        if ms > MAX_WITHIN_MS as f64 {
            return Err(Error::invalid_args(format!(
                "wait_for_app {seconds} s is longer than the limit of {} s",
                Self::MAX_SECONDS
            )));
        }
        Ok(WaitForApp { ms: ms as u64 })
    }

    pub fn millis(self) -> u64 {
        self.ms
    }

    pub fn seconds(self) -> f64 {
        self.ms as f64 / 1000.0
    }

    pub fn duration(self) -> Duration {
        Duration::from_millis(self.ms)
    }

    pub fn is_zero(self) -> bool {
        self.ms == 0
    }
}

/// Keys of `[prepare]` a user can allow with `[project_prepare] allow`.
pub const PROJECT_PREPARE_KEYS: [&str; 1] = ["wait_for_app"];

/// `[prepare]` of a project file.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectPrepare {
    /// Whole seconds, 0 to [`WaitForApp::MAX_SECONDS`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_for_app: Option<u64>,
}

impl ProjectPrepare {
    /// Problems with the values, one message each.
    pub fn problems(&self) -> Vec<String> {
        let mut problems = Vec::new();
        if let Some(Err(error)) = self
            .wait_for_app
            .map(|s| WaitForApp::from_seconds(s as f64))
        {
            problems.push(format!("[prepare] {}", error.message));
        }
        problems
    }
}

/// `[project_prepare]` of the user config: which `[prepare]` keys of project
/// files this user lets through. Absent, every project `[prepare]` is ignored.
#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectPreparePolicy {
    #[serde(default)]
    pub allow: Vec<String>,
    /// Lower cap on a project's `wait_for_app`, in whole seconds.
    #[serde(default)]
    pub max_wait_for_app: Option<u64>,
}

impl ProjectPreparePolicy {
    pub fn allows(&self, key: &str) -> bool {
        self.allow.iter().any(|k| k == key)
    }
}

/// Where a `prepare` setting came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SettingSource {
    Cli,
    Project,
}

/// What `qracer prepare` was given, before the project defaults are applied.
#[derive(Debug, Clone, Copy, Default)]
pub struct PrepareInputs<'a> {
    pub cli_wait_for_app: Option<WaitForApp>,
    pub no_project_prepare: bool,
    pub project: Option<&'a ProjectPrepare>,
    pub policy: Option<&'a ProjectPreparePolicy>,
}

/// The settings `prepare` uses, with their sources and the project
/// settings that were not applied (as warnings).
#[derive(Debug, Clone, PartialEq, Default, Serialize)]
pub struct PrepareDefaults {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wait_for_app: Option<(WaitForApp, SettingSource)>,
    #[serde(skip)]
    pub warnings: Vec<Warning>,
}

impl PrepareDefaults {
    /// Values and their sources for the prepare result and evidence.
    pub fn to_value(&self) -> serde_json::Value {
        let mut value = json!({});
        if let Some((wait, source)) = &self.wait_for_app {
            value["wait_for_app"] = json!({"value": wait.seconds(), "source": source});
        }
        value
    }
}

fn ignored(key: &str, reason: &str, message: String) -> Warning {
    Warning::new(WarningCode::ProjectPrepareIgnored, message)
        .with_reason(reason)
        .with_details(json!({"key": key}))
}

/// Use the command-line wait first, then the project wait if allowed.
pub fn resolve_prepare_defaults(inputs: PrepareInputs<'_>) -> Result<PrepareDefaults> {
    let mut defaults = PrepareDefaults::default();
    if let Some(wait) = inputs.cli_wait_for_app {
        defaults.wait_for_app = Some((wait, SettingSource::Cli));
    }
    let Some(project) = inputs.project.filter(|_| !inputs.no_project_prepare) else {
        return Ok(defaults);
    };
    let problems = project.problems();
    if !problems.is_empty() {
        return Err(Error::invalid_args(problems.join("; ")));
    }
    let allowed = |key: &str| inputs.policy.is_some_and(|p| p.allows(key));
    let not_allowed = |key: &str| {
        ignored(
            key,
            "not_allowed",
            format!(
                "[prepare] {key} of the project file is ignored: allow it with [project_prepare] allow = [\"{key}\"] in $QRACER_HOME/{USER_CONFIG_FILE}"
            ),
        )
    };
    if let Some(wait) = project.wait_for_app
        && defaults.wait_for_app.is_none()
    {
        let cap = inputs
            .policy
            .and_then(|p| p.max_wait_for_app)
            .unwrap_or(WaitForApp::MAX_SECONDS);
        if !allowed("wait_for_app") {
            defaults.warnings.push(not_allowed("wait_for_app"));
        } else if wait > cap {
            defaults.warnings.push(ignored(
                "wait_for_app",
                "over_user_limit",
                format!(
                    "[prepare] wait_for_app = {wait} is over max_wait_for_app = {cap} of the user config"
                ),
            ));
        } else {
            defaults.wait_for_app = Some((
                WaitForApp::from_seconds(wait as f64)?,
                SettingSource::Project,
            ));
        }
    }
    Ok(defaults)
}

/// Message for `[adapters.*]` found in the project file `file`.
pub fn project_adapters_message(file: &str) -> String {
    format!(
        "{file} must not register adapters ([adapters.*]): a project file may come from anyone, \
         and adapter settings decide what qracer executes. Move the [adapters.<name>] tables to \
         $QRACER_HOME/{USER_CONFIG_FILE} and pick the adapter by name with default_adapter or --adapter"
    )
}

/// `untrusted_adapter_config` for `[adapters.*]` in the project file at `path`.
pub fn project_adapters_error(path: &Path) -> Error {
    Error::new(
        ErrorCode::UntrustedAdapterConfig,
        project_adapters_message(&path.display().to_string()),
    )
    .with_details(json!({"path": path, "reason": "project_file"}))
}

/// `untrusted_profile` for `[profiles.*]` or `[services.*]` (`key`) in the
/// project file at `path`.
pub fn project_profiles_error(path: &Path, key: &str, line: Option<usize>) -> Error {
    Error::new(
        ErrorCode::UntrustedProfile,
        format!(
            "{} must not define [{key}.*]: a project file may come from anyone, and profiles decide \
             what qracer executes. Put the profile in qracer/profiles/<name>.toml, review and install it \
             with `qracer profile trust <path>`, and pick it by name with default_profile or --profile",
            path.display()
        ),
    )
    .with_details(json!({
        "path": path,
        "reason": "project_file",
        "validation_code": "untrusted_profile",
        "table": key,
        "line": line,
    }))
}

/// `[profile_trust]` of the user config.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProfileTrustPolicy {
    /// Let `qracer profile trust` approve without a terminal when given the exact `--sha256`.
    #[serde(default)]
    pub allow_noninteractive_sha256: bool,
    /// Fail instead of warning when a project template drifted from its approved copy.
    #[serde(default)]
    pub strict_template: bool,
}

/// `$QRACER_HOME/config.toml`: the adapters this user registered.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserConfig {
    pub schema_version: u32,
    /// `[adapters.<name>]` tables. Each has a string `kind`; the remaining
    /// keys are interpreted by the adapter of that kind.
    #[serde(default)]
    pub adapters: BTreeMap<String, toml::Table>,
    #[serde(default)]
    pub project_prepare: Option<ProjectPreparePolicy>,
    #[serde(default)]
    pub profile_trust: ProfileTrustPolicy,
    #[serde(default)]
    pub daemon: DaemonPolicy,
}

/// `[daemon]` of the user config.
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DaemonPolicy {
    /// Variables the daemon gets from the environment of the command that
    /// starts it, besides the built-in ones: names, or prefixes ending in `*`.
    #[serde(default)]
    pub inherit_env: Vec<String>,
}

/// Why `pattern` is not a variable name or a prefix ending in `*`.
fn env_pattern_problem(pattern: &str) -> Option<&'static str> {
    let stem = pattern.strip_suffix('*').unwrap_or(pattern);
    if stem.is_empty() {
        Some("is empty or only *")
    } else if stem.contains(['=', '\0']) {
        Some("contains = or NUL")
    } else if stem.contains('*') {
        Some("has * before its end")
    } else {
        None
    }
}

impl UserConfig {
    /// Parses the user configuration read from `path`.
    pub fn parse(text: &str, path: &Path) -> Result<UserConfig> {
        let config: UserConfig = toml::from_str(text).map_err(|e| {
            Error::invalid_args(format!(
                "{} is not a valid user config: {e}",
                path.display()
            ))
        })?;
        if !SUPPORTED_SCHEMA_VERSIONS.contains(&config.schema_version) {
            return Err(Error::invalid_args(format!(
                "{}: schema_version {} is not supported",
                path.display(),
                config.schema_version
            )));
        }
        if let Some(policy) = &config.project_prepare {
            for key in &policy.allow {
                if !PROJECT_PREPARE_KEYS.contains(&key.as_str()) {
                    return Err(Error::invalid_args(format!(
                        "{}: [project_prepare] allow = {key:?} is not one of {}",
                        path.display(),
                        PROJECT_PREPARE_KEYS.join(", ")
                    )));
                }
            }
            if let Some(Err(error)) = policy
                .max_wait_for_app
                .map(|s| WaitForApp::from_seconds(s as f64))
            {
                return Err(Error::invalid_args(format!(
                    "{}: [project_prepare] max_{}",
                    path.display(),
                    error.message
                )));
            }
        }
        for pattern in &config.daemon.inherit_env {
            if let Some(problem) = env_pattern_problem(pattern) {
                return Err(Error::invalid_args(format!(
                    "{}: [daemon] inherit_env {pattern:?} {problem}; give a variable name or a prefix ending in *",
                    path.display()
                )));
            }
        }
        for (name, table) in &config.adapters {
            if !table.get("kind").is_some_and(toml::Value::is_str) {
                return Err(Error::invalid_args(format!(
                    "[adapters.{name}] in {} needs a string `kind`",
                    path.display()
                )));
            }
        }
        Ok(config)
    }

    /// The adapter registered as `name`, if any.
    pub fn spec(&self, name: &str) -> Result<Option<AdapterSpec>> {
        let Some(table) = self.adapters.get(name) else {
            return Ok(None);
        };
        let mut config = table.clone();
        let kind = match config.remove("kind") {
            Some(toml::Value::String(kind)) => kind,
            _ => unreachable!("checked by parse"),
        };
        let config = serde_json::to_value(&config).map_err(|e| {
            Error::invalid_args(format!("[adapters.{name}] cannot be converted: {e}"))
        })?;
        Ok(Some(AdapterSpec {
            name: name.to_owned(),
            kind,
            config,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_config_registers_adapters_by_name() {
        let path = Path::new("/home/me/.qracer/config.toml");
        let config = UserConfig::parse(
            "schema_version = 1\n[adapters.ext]\nkind = \"external\"\nprogram = \"/bin/x\"\nargs = [\"-v\"]\n",
            path,
        )
        .unwrap();
        let spec = config.spec("ext").unwrap().unwrap();
        assert_eq!(spec.kind, "external");
        assert_eq!(spec.config, json!({"program": "/bin/x", "args": ["-v"]}));
        assert!(config.spec("other").unwrap().is_none());
    }

    #[test]
    fn user_config_needs_a_kind_and_a_known_schema() {
        let path = Path::new("/c.toml");
        let missing_kind = UserConfig::parse(
            "schema_version = 1\n[adapters.x]\nprogram = \"/bin/x\"\n",
            path,
        )
        .unwrap_err();
        assert!(missing_kind.message.contains("kind"), "{missing_kind}");
        let schema = UserConfig::parse("schema_version = 9\n", path).unwrap_err();
        assert!(schema.message.contains("schema_version 9"), "{schema}");
        let unknown =
            UserConfig::parse("schema_version = 1\ndefault_adapter = \"x\"\n", path).unwrap_err();
        assert_eq!(unknown.code, ErrorCode::InvalidArgs);
    }

    #[test]
    fn daemon_inherit_env_takes_names_and_trailing_star_prefixes() {
        let path = Path::new("/c.toml");
        let config = UserConfig::parse(
            "schema_version = 1\n[daemon]\ninherit_env = [\"SSH_AUTH_SOCK\", \"MY_TOOL_*\"]\n",
            path,
        )
        .unwrap();
        assert_eq!(config.daemon.inherit_env, ["SSH_AUTH_SOCK", "MY_TOOL_*"]);
        let none = UserConfig::parse("schema_version = 1\n", path).unwrap();
        assert!(none.daemon.inherit_env.is_empty());
    }

    #[test]
    fn daemon_inherit_env_refuses_what_is_not_a_name_or_prefix() {
        let path = Path::new("/c.toml");
        for bad in ["", "A=B", "A\\u0000B", "*", "A*B", "**"] {
            let text = format!("schema_version = 1\n[daemon]\ninherit_env = [\"{bad}\"]\n");
            let error = UserConfig::parse(&text, path).unwrap_err();
            assert_eq!(error.code, ErrorCode::InvalidArgs, "{bad:?}");
            assert!(error.message.contains("inherit_env"), "{bad:?}: {error}");
        }
        let unknown =
            UserConfig::parse("schema_version = 1\n[daemon]\nenv = [\"A\"]\n", path).unwrap_err();
        assert_eq!(unknown.code, ErrorCode::InvalidArgs);
    }

    fn policy(allow: &[&str]) -> ProjectPreparePolicy {
        ProjectPreparePolicy {
            allow: allow.iter().map(|k| (*k).to_owned()).collect(),
            max_wait_for_app: None,
        }
    }

    #[test]
    fn project_prepare_is_ignored_unless_the_user_allows_it() {
        let project = ProjectPrepare {
            wait_for_app: Some(5),
        };
        let inputs = PrepareInputs {
            project: Some(&project),
            ..PrepareInputs::default()
        };
        let none = resolve_prepare_defaults(inputs).unwrap();
        assert_eq!(none.wait_for_app, None);
        assert_eq!(none.warnings.len(), 1);
        assert_eq!(none.warnings[0].code, WarningCode::ProjectPrepareIgnored);
        assert_eq!(none.warnings[0].reason, Some(json!("not_allowed")));

        let wait_only = policy(&["wait_for_app"]);
        let some = resolve_prepare_defaults(PrepareInputs {
            policy: Some(&wait_only),
            ..inputs
        })
        .unwrap();
        assert_eq!(
            some.wait_for_app,
            Some((
                WaitForApp::from_seconds(5.0).unwrap(),
                SettingSource::Project
            ))
        );
        assert!(some.warnings.is_empty());
    }

    #[test]
    fn command_line_wait_overrides_project_wait() {
        let project = ProjectPrepare {
            wait_for_app: Some(5),
        };
        let all = policy(&["wait_for_app"]);
        let base = PrepareInputs {
            project: Some(&project),
            policy: Some(&all),
            ..PrepareInputs::default()
        };
        let cli = resolve_prepare_defaults(PrepareInputs {
            cli_wait_for_app: Some(WaitForApp::default()),
            ..base
        })
        .unwrap();
        assert_eq!(
            cli.wait_for_app,
            Some((WaitForApp::default(), SettingSource::Cli))
        );
        assert!(cli.warnings.is_empty());

        let skipped = resolve_prepare_defaults(PrepareInputs {
            no_project_prepare: true,
            ..base
        })
        .unwrap();
        assert_eq!(skipped, PrepareDefaults::default());
    }

    #[test]
    fn project_prepare_values_are_bounded() {
        let all = policy(&["wait_for_app"]);
        {
            let bad = ProjectPrepare {
                wait_for_app: Some(121),
            };
            let error = resolve_prepare_defaults(PrepareInputs {
                project: Some(&bad),
                policy: Some(&all),
                ..PrepareInputs::default()
            })
            .unwrap_err();
            assert_eq!(error.code, ErrorCode::InvalidArgs, "{bad:?}");
        }
        let edge = ProjectPrepare {
            wait_for_app: Some(120),
        };
        let capped = ProjectPreparePolicy {
            max_wait_for_app: Some(10),
            ..all.clone()
        };
        let over = resolve_prepare_defaults(PrepareInputs {
            project: Some(&edge),
            policy: Some(&capped),
            ..PrepareInputs::default()
        })
        .unwrap();
        assert_eq!(over.wait_for_app, None);
        assert_eq!(over.warnings[0].reason, Some(json!("over_user_limit")));
        let ok = resolve_prepare_defaults(PrepareInputs {
            project: Some(&edge),
            policy: Some(&all),
            ..PrepareInputs::default()
        })
        .unwrap();
        assert_eq!(
            ok.wait_for_app,
            Some((
                WaitForApp::from_seconds(120.0).unwrap(),
                SettingSource::Project
            ))
        );
    }

    #[test]
    fn user_policy_names_known_keys_only() {
        let path = Path::new("/c.toml");
        let ok = UserConfig::parse(
            "schema_version = 1\n[project_prepare]\nallow = [\"wait_for_app\"]\nmax_wait_for_app = 30\n",
            path,
        )
        .unwrap();
        assert!(ok.project_prepare.unwrap().allows("wait_for_app"));
        for bad in [
            "schema_version = 1\n[project_prepare]\nallow = [\"adapters\"]\n",
            "schema_version = 1\n[project_prepare]\nallow = [\"wait_for_app\"]\nmax_wait_for_app = 500\n",
            "schema_version = 1\n[project_prepare]\nadapters = [\"x\"]\n",
        ] {
            assert!(UserConfig::parse(bad, path).is_err(), "{bad}");
        }
    }

    #[test]
    fn wait_for_app_is_bounded_in_one_place() {
        assert_eq!(WaitForApp::from_seconds(1.5).unwrap().millis(), 1500);
        assert_eq!(WaitForApp::from_millis(120_000).unwrap().seconds(), 120.0);
        for bad in [-1.0, f64::NAN, 120.5] {
            assert!(WaitForApp::from_seconds(bad).is_err(), "{bad}");
        }
        assert!(WaitForApp::from_millis(120_001).is_err());
    }

    #[test]
    fn invalid_project_fields_do_not_hide_untrusted_adapter_validation() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(CONFIG_FILE),
            "schema_version = 1\nunknown = true\n[adapters.custom]\nkind = \"external\"\n",
        )
        .unwrap();
        let error = ProjectConfig::load(dir.path()).unwrap_err();
        assert_eq!(error.code, ErrorCode::UntrustedAdapterConfig);
        assert_eq!(error.details["validation_code"], "untrusted_adapter_config");
        assert_eq!(error.details["reason"], "project_file");
    }

    #[test]
    fn a_project_file_is_loaded_once_for_every_command() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(ProjectConfig::load(dir.path()).unwrap(), None);
        std::fs::write(
            dir.path().join(CONFIG_FILE),
            "schema_version = 1\ndefault_adapter = \"web\"\nevidence_dir = \"ev\"\n",
        )
        .unwrap();
        let config = ProjectConfig::load(dir.path()).unwrap().unwrap();
        assert_eq!(config.default_adapter.as_deref(), Some("web"));
        assert_eq!(
            config.evidence_root(dir.path()),
            Some(dir.path().join("ev"))
        );
        std::fs::write(
            dir.path().join(CONFIG_FILE),
            "schema_version = 1\n[adapters.x]\nkind = \"external\"\n",
        )
        .unwrap();
        assert_eq!(
            ProjectConfig::load(dir.path()).unwrap_err().code,
            ErrorCode::UntrustedAdapterConfig
        );
        std::fs::write(
            dir.path().join(CONFIG_FILE),
            "schema_version = 1\nnope = 1\n",
        )
        .unwrap();
        assert_eq!(
            ProjectConfig::load(dir.path()).unwrap_err().code,
            ErrorCode::InvalidArgs
        );
    }

    /// Harm if it fails: a cloned repository's qracer.toml declares
    /// services and qracer runs them without anyone approving them.
    #[test]
    fn project_files_name_a_profile_but_never_define_one() {
        let dir = tempfile::tempdir().unwrap();
        let write = |text: &str| std::fs::write(dir.path().join(CONFIG_FILE), text).unwrap();
        write(
            "schema_version = 1
default_profile = \"app-macos\"\n",
        );
        let config = ProjectConfig::load(dir.path()).unwrap().unwrap();
        assert_eq!(config.default_profile.as_deref(), Some("app-macos"));
        for (text, table, line) in [
            (
                "schema_version = 1\n\n[profiles.app]\nadapter = \"web\"\n",
                "profiles",
                3,
            ),
            (
                "schema_version = 1\n[services.api]\ncommand = [\"/bin/x\"]\n",
                "services",
                2,
            ),
            (
                "schema_version = 1\nnope = 1\n[services.api]\ncommand = [\"/bin/x\"]\n",
                "services",
                0,
            ),
        ] {
            write(text);
            let error = ProjectConfig::load(dir.path()).unwrap_err();
            assert_eq!(error.code, ErrorCode::UntrustedProfile, "{text}");
            assert_eq!(error.code.exit_code(), 2);
            assert_eq!(error.details["reason"], "project_file");
            assert_eq!(error.details["validation_code"], "untrusted_profile");
            assert_eq!(error.details["table"], table);
            if line > 0 {
                assert_eq!(error.details["line"], line, "{text}");
            }
        }
        write("schema_version = 1\ndefault_profile = \"../x\"\n");
        assert_eq!(
            ProjectConfig::load(dir.path()).unwrap_err().code,
            ErrorCode::InvalidArgs
        );
    }

    #[test]
    fn user_config_holds_the_profile_trust_policy() {
        let path = Path::new("/c.toml");
        let config = UserConfig::parse(
            "schema_version = 1\n[profile_trust]\nallow_noninteractive_sha256 = true\n",
            path,
        )
        .unwrap();
        assert!(config.profile_trust.allow_noninteractive_sha256);
        assert!(!config.profile_trust.strict_template);
        assert!(
            !UserConfig::parse("schema_version = 1\n", path)
                .unwrap()
                .profile_trust
                .allow_noninteractive_sha256
        );
        assert!(
            UserConfig::parse("schema_version = 1\n[profile_trust]\nallow = true\n", path).is_err()
        );
    }

    #[test]
    fn project_adapters_error_names_the_user_config() {
        let error = project_adapters_error(Path::new("/p/qracer/qracer.toml"));
        assert_eq!(error.code, ErrorCode::UntrustedAdapterConfig);
        assert_eq!(error.code.exit_code(), 2);
        assert!(
            error.message.contains("$QRACER_HOME/config.toml"),
            "{error}"
        );
        assert_eq!(error.details["reason"], "project_file");
    }
}
