//! Adapter configuration (`[adapters.<name>] kind = "macos"`) and the
//! `--target` spec.

use std::path::PathBuf;
use std::time::Duration;

use qracer_core::adapter::InputMode;
use qracer_core::{Error, Result};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MacosAdapterConfig {
    /// Limit for one act, screenshot or cleanup request.
    pub timeout_ms: u64,
    /// AX messaging timeout: how long one AX call waits for the target app.
    pub ax_timeout_ms: u64,
    /// Time budget of one snapshot walk; past it the snapshot is truncated.
    pub snapshot_timeout_ms: u64,
    /// Nodes kept per snapshot before it is truncated.
    pub max_nodes: u32,
    /// Levels kept below the snapshot root before it is truncated.
    pub max_depth: u32,
    /// Time a launched app gets to appear.
    pub launch_timeout_ms: u64,
    /// Time a launched app gets to quit on cleanup before it is force-quit.
    pub quit_timeout_ms: u64,
    /// Launch with `open -j` (hidden). Hidden apps cannot be captured.
    pub hidden: bool,
    /// Arguments passed to a launched app (`open --args ...`).
    pub args: Vec<String>,
    pub cursor_overlay: bool,
    pub cursor_overlay_in_recordings: bool,
    pub annotate_shots: bool,
    /// Optional cap in ms for virtual cursor travel (0 disables travel delay
    /// while still sending the final `mouseMoved` event; `None` keeps the
    /// default 90–280 ms distance-scaled easing). Maximum 1000 ms.
    pub cursor_travel_ms: Option<u64>,
    /// Optional override in ms for the post-action focus/Z-order guard settle
    /// wait (`None` uses the adaptive policy: 50 ms semantic, 75 ms steady
    /// background Flutter, 150 ms other targeted input). Maximum 1000 ms.
    pub focus_settle_ms: Option<u64>,
    /// How element actions are sent when `act` does not say: `human`
    /// (pointer and keys, as a person would) or `semantic` (accessibility
    /// actions).
    pub input: InputMode,
}

impl Default for MacosAdapterConfig {
    fn default() -> Self {
        MacosAdapterConfig {
            timeout_ms: 15_000,
            ax_timeout_ms: 2_000,
            snapshot_timeout_ms: 10_000,
            max_nodes: 5_000,
            max_depth: 64,
            launch_timeout_ms: 20_000,
            quit_timeout_ms: 5_000,
            hidden: false,
            args: Vec::new(),
            cursor_overlay: true,
            cursor_overlay_in_recordings: false,
            annotate_shots: true,
            cursor_travel_ms: None,
            focus_settle_ms: None,
            input: InputMode::Human,
        }
    }
}

impl MacosAdapterConfig {
    pub fn from_value(value: Value) -> Result<Self> {
        let value = if value.is_null() { json!({}) } else { value };
        let config: MacosAdapterConfig = serde_json::from_value(value)
            .map_err(|e| Error::invalid_args(format!("invalid macos adapter config: {e}")))?;
        for (name, number) in [
            ("timeout_ms", config.timeout_ms),
            ("ax_timeout_ms", config.ax_timeout_ms),
            ("snapshot_timeout_ms", config.snapshot_timeout_ms),
            ("launch_timeout_ms", config.launch_timeout_ms),
            ("quit_timeout_ms", config.quit_timeout_ms),
            ("max_nodes", u64::from(config.max_nodes)),
            ("max_depth", u64::from(config.max_depth)),
        ] {
            if number == 0 {
                return Err(Error::invalid_args(format!(
                    "macos adapter config: {name} must be greater than 0"
                )));
            }
        }
        if let Some(ms) = config.cursor_travel_ms
            && ms > crate::pointer_plan::MAX_CURSOR_TRAVEL_MS
        {
            return Err(Error::invalid_args(format!(
                "macos adapter config: cursor_travel_ms must be at most {}",
                crate::pointer_plan::MAX_CURSOR_TRAVEL_MS
            )));
        }
        if let Some(ms) = config.focus_settle_ms
            && ms > crate::policy::MAX_FOCUS_SETTLE_MS
        {
            return Err(Error::invalid_args(format!(
                "macos adapter config: focus_settle_ms must be at most {}",
                crate::policy::MAX_FOCUS_SETTLE_MS
            )));
        }
        Ok(config)
    }

    pub fn timeout(&self) -> Duration {
        Duration::from_millis(self.timeout_ms)
    }
    pub fn ax_timeout(&self) -> Duration {
        Duration::from_millis(self.ax_timeout_ms)
    }
    pub fn snapshot_timeout(&self) -> Duration {
        Duration::from_millis(self.snapshot_timeout_ms)
    }
    pub fn launch_timeout(&self) -> Duration {
        Duration::from_millis(self.launch_timeout_ms)
    }
    pub fn quit_timeout(&self) -> Duration {
        Duration::from_millis(self.quit_timeout_ms)
    }
}

/// Which app a session is about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppSelector {
    BundleId(String),
    Pid(i32),
    /// An `.app` bundle path; always launched.
    Path(PathBuf),
}

/// Which window of the app snapshots and screenshots look at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowSelector {
    /// 1-based position in the app's AXWindows.
    Index(u32),
    Title(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub app: AppSelector,
    /// Start a new instance (`open -g [-j] -n`) instead of attaching.
    pub launch: bool,
    pub window: Option<WindowSelector>,
    pub capture_endpoint: Option<String>,
    pub capture_endpoint_file: Option<PathBuf>,
    pub capture_target: Option<String>,
}

const TARGET_HELP: &str = "--target takes bundle_id=<id>, pid=<n> or app=<path.app>, \
    optionally with launch=true, window=<title or 1-based index>, capture_endpoint=<loopback URL>, \
    capture_endpoint_file=<absolute path> and capture_target=<renderer ID>, as comma-separated \
    key=value pairs or a JSON object";

impl Target {
    /// Parses `bundle_id=com.apple.TextEdit,launch=true,window=1` or the same
    /// keys as a JSON object.
    pub fn parse(target: &Value) -> Result<Target> {
        let pairs: Vec<(String, String)> = match target {
            Value::String(text) => text
                .split(',')
                .map(str::trim)
                .filter(|part| !part.is_empty())
                .map(|part| match part.split_once('=') {
                    Some((key, value)) => Ok((key.trim().to_owned(), value.trim().to_owned())),
                    None => Err(Error::invalid_args(format!(
                        "{part:?} is not key=value; {TARGET_HELP}"
                    ))),
                })
                .collect::<Result<_>>()?,
            Value::Object(map) => map
                .iter()
                .map(|(key, value)| {
                    let text = match value {
                        Value::String(s) => s.clone(),
                        Value::Number(n) => n.to_string(),
                        Value::Bool(b) => b.to_string(),
                        other => {
                            return Err(Error::invalid_args(format!(
                                "target key {key} has an unsupported value {other}"
                            )));
                        }
                    };
                    Ok((key.clone(), text))
                })
                .collect::<Result<_>>()?,
            Value::Null => {
                return Err(Error::invalid_args(format!(
                    "missing --target; {TARGET_HELP}"
                )));
            }
            other => {
                return Err(Error::invalid_args(format!(
                    "unsupported target {other}; {TARGET_HELP}"
                )));
            }
        };

        let mut app = None;
        let mut launch = None;
        let mut window = None;
        let mut capture_endpoint = None;
        let mut capture_endpoint_file = None;
        let mut capture_target = None;
        let mut set_app = |selector: AppSelector| {
            if app.replace(selector).is_some() {
                return Err(Error::invalid_args(format!(
                    "give only one of bundle_id, pid and app; {TARGET_HELP}"
                )));
            }
            Ok(())
        };
        for (key, value) in pairs {
            match key.as_str() {
                "capture_endpoint" if !value.is_empty() => capture_endpoint = Some(value),
                "capture_endpoint_file" if !value.is_empty() => {
                    let path = PathBuf::from(&value);
                    if !value.starts_with('/')
                        || path
                            .components()
                            .any(|part| part == std::path::Component::ParentDir)
                    {
                        return Err(Error::invalid_args(format!(
                            "capture_endpoint_file={value:?} must be an absolute path without .."
                        )));
                    }
                    capture_endpoint_file = Some(path);
                }
                "capture_target" if !value.is_empty() => capture_target = Some(value),
                "bundle_id" if !value.is_empty() => set_app(AppSelector::BundleId(value))?,
                "pid" => {
                    let pid = value
                        .parse::<i32>()
                        .ok()
                        .filter(|p| *p > 0)
                        .ok_or_else(|| {
                            Error::invalid_args(format!("pid {value:?} is not a positive number"))
                        })?;
                    set_app(AppSelector::Pid(pid))?;
                }
                "app" => {
                    // A macOS path: absolute means it starts with '/', on
                    // whatever OS the target is parsed.
                    let path = PathBuf::from(&value);
                    if !value.starts_with('/') || path.extension().is_none_or(|e| e != "app") {
                        return Err(Error::invalid_args(format!(
                            "app={value:?} must be an absolute path to an .app bundle"
                        )));
                    }
                    set_app(AppSelector::Path(path))?;
                }
                "launch" => {
                    launch = Some(match value.as_str() {
                        "true" | "yes" | "1" => true,
                        "false" | "no" | "0" => false,
                        _ => {
                            return Err(Error::invalid_args(format!(
                                "launch={value:?} must be true or false"
                            )));
                        }
                    })
                }
                "window" if !value.is_empty() => {
                    window = Some(match value.parse::<u32>() {
                        Ok(0) => {
                            return Err(Error::invalid_args(
                                "window index is 1-based; window=0 does not exist",
                            ));
                        }
                        Ok(index) => WindowSelector::Index(index),
                        Err(_) => WindowSelector::Title(value),
                    })
                }
                _ => {
                    return Err(Error::invalid_args(format!(
                        "unknown or empty target key {key:?}; {TARGET_HELP}"
                    )));
                }
            }
        }
        let Some(app) = app else {
            return Err(Error::invalid_args(format!(
                "the target names no app; {TARGET_HELP}"
            )));
        };
        let launch = match (&app, launch) {
            (AppSelector::Pid(_), Some(true)) => {
                return Err(Error::invalid_args(
                    "launch=true needs bundle_id or app, not pid",
                ));
            }
            (AppSelector::Path(_), Some(false)) => {
                return Err(Error::invalid_args(
                    "app=<path> always launches; attach with bundle_id or pid instead",
                ));
            }
            (AppSelector::Path(_), _) => true,
            (_, launch) => launch.unwrap_or(false),
        };
        if capture_endpoint.is_some() && capture_endpoint_file.is_some() {
            return Err(Error::invalid_args(
                "give only one of capture_endpoint and capture_endpoint_file",
            ));
        }
        Ok(Target {
            app,
            launch,
            window,
            capture_endpoint,
            capture_endpoint_file,
            capture_target,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets_parse_from_pairs_and_objects() {
        let target = Target::parse(&json!(
            "bundle_id=com.apple.TextEdit, launch=true, window=2"
        ))
        .unwrap();
        assert_eq!(
            target.app,
            AppSelector::BundleId("com.apple.TextEdit".into())
        );
        assert!(target.launch);
        assert_eq!(target.window, Some(WindowSelector::Index(2)));

        let target = Target::parse(&json!({"pid": 42, "window": "Untitled"})).unwrap();
        assert_eq!(target.app, AppSelector::Pid(42));
        assert!(!target.launch);
        assert_eq!(
            target.window,
            Some(WindowSelector::Title("Untitled".into()))
        );

        let target = Target::parse(&json!("app=/Applications/TextEdit.app")).unwrap();
        assert!(target.launch, "app= always launches");
        assert_eq!(
            target.app,
            AppSelector::Path("/Applications/TextEdit.app".into())
        );
    }

    #[test]
    fn bad_targets_are_invalid_args() {
        for bad in [
            json!(null),
            json!("TextEdit"),
            json!("pid=0"),
            json!("pid=-3"),
            json!("bundle_id=a,pid=3"),
            json!("pid=3,launch=true"),
            json!("app=TextEdit.app"),
            json!(r"app=C:\Apps\TextEdit.app"),
            json!("app=/Applications/TextEdit.app,launch=false"),
            json!("bundle_id=a,window=0"),
            json!("bundle_id=a,launch=maybe"),
            json!("bundle_id=a,colour=red"),
            json!("bundle_id=a,wake=off"),
            json!("launch=true"),
            json!(["bundle_id=a"]),
        ] {
            let error = Target::parse(&bad).unwrap_err();
            assert_eq!(error.code, qracer_core::ErrorCode::InvalidArgs, "{bad}");
        }
    }

    #[test]
    fn config_defaults_and_validation() {
        let config = MacosAdapterConfig::from_value(json!(null)).unwrap();
        assert_eq!(config, MacosAdapterConfig::default());
        assert!(!config.hidden);
        assert!(config.cursor_overlay);
        assert!(!config.cursor_overlay_in_recordings);
        assert_eq!(config.input, InputMode::Human);
        let semantic = MacosAdapterConfig::from_value(json!({"input": "semantic"})).unwrap();
        assert_eq!(semantic.input, InputMode::Semantic);
        assert!(MacosAdapterConfig::from_value(json!({"input": "mouse"})).is_err());
        assert!(MacosAdapterConfig::from_value(json!({"wake": "off"})).is_err());
        let config =
            MacosAdapterConfig::from_value(json!({"hidden": true, "max_nodes": 10})).unwrap();
        assert!(config.hidden);
        assert_eq!(config.max_nodes, 10);
        assert!(MacosAdapterConfig::from_value(json!({"max_depth": 0})).is_err());
        assert!(MacosAdapterConfig::from_value(json!({"program": "/bin/sh"})).is_err());

        assert_eq!(config.cursor_travel_ms, None);
        assert_eq!(config.focus_settle_ms, None);
        let fast = MacosAdapterConfig::from_value(json!({
            "cursor_travel_ms": 0,
            "focus_settle_ms": 40
        }))
        .unwrap();
        assert_eq!(fast.cursor_travel_ms, Some(0));
        assert_eq!(fast.focus_settle_ms, Some(40));
        assert!(MacosAdapterConfig::from_value(json!({"cursor_travel_ms": 1001})).is_err());
        assert!(MacosAdapterConfig::from_value(json!({"focus_settle_ms": 1001})).is_err());
    }

    /// Harm if it fails: profiles cannot pass a dynamic VM Service info file in
    /// `target_template`, or relative/traversal/conflicting endpoint specs slip through.
    #[test]
    fn capture_endpoint_file_is_parsed_and_validated() {
        let target = Target::parse(&json!({
            "pid": 42,
            "capture_endpoint_file": "/tmp/run/vm-service.json"
        }))
        .unwrap();
        assert_eq!(target.app, AppSelector::Pid(42));
        for bad in [
            json!({"pid": 42, "capture_endpoint_file": "relative/vm-service.json"}),
            json!({"pid": 42, "capture_endpoint_file": "/tmp/../etc/passwd"}),
            json!({
                "pid": 42,
                "capture_endpoint": "http://127.0.0.1:9999/",
                "capture_endpoint_file": "/tmp/run/vm-service.json"
            }),
        ] {
            let err = Target::parse(&bad).unwrap_err();
            assert_eq!(err.code, qracer_core::ErrorCode::InvalidArgs, "{bad}");
        }
    }
}
