//! Adapter configuration (`[adapters.<name>] kind = "windows"`) and the
//! `--target` spec. Pure data, parsed the same on every OS.

use std::path::PathBuf;
use std::time::Duration;

use qracer_core::{Error, Result};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WindowsAdapterConfig {
    /// Limit for one act, screenshot or cleanup request on the async side.
    pub timeout_ms: u64,
    /// UI Automation connection timeout: how long a call waits to reach
    /// the target's provider (IUIAutomation2::ConnectionTimeout).
    pub uia_connection_timeout_ms: u64,
    /// UI Automation transaction timeout: how long one call (an Invoke
    /// among them) may block inside the target before UIA gives up
    /// (IUIAutomation2::TransactionTimeout). The thread-side limit.
    pub uia_transaction_timeout_ms: u64,
    /// Time budget of one snapshot walk; past it the snapshot is truncated.
    pub snapshot_timeout_ms: u64,
    /// Nodes kept per snapshot before it is truncated.
    pub max_nodes: u32,
    /// Levels kept below the snapshot root before it is truncated.
    pub max_depth: u32,
    /// Time a launched program gets to show a window.
    pub launch_timeout_ms: u64,
    /// Time a launched program gets to close after WM_CLOSE on cleanup
    /// before it is terminated.
    pub quit_timeout_ms: u64,
}

impl Default for WindowsAdapterConfig {
    fn default() -> Self {
        WindowsAdapterConfig {
            timeout_ms: 15_000,
            uia_connection_timeout_ms: 2_000,
            uia_transaction_timeout_ms: 5_000,
            snapshot_timeout_ms: 10_000,
            max_nodes: 5_000,
            max_depth: 64,
            launch_timeout_ms: 20_000,
            quit_timeout_ms: 5_000,
        }
    }
}

/// Extra time the async side gives a job beyond the limits inside it.
pub const SLACK: Duration = Duration::from_secs(2);

impl WindowsAdapterConfig {
    pub fn from_value(value: Value) -> Result<Self> {
        let value = if value.is_null() { json!({}) } else { value };
        let config: WindowsAdapterConfig = serde_json::from_value(value)
            .map_err(|e| Error::invalid_args(format!("invalid windows adapter config: {e}")))?;
        for (name, number) in [
            ("timeout_ms", config.timeout_ms),
            (
                "uia_connection_timeout_ms",
                config.uia_connection_timeout_ms,
            ),
            (
                "uia_transaction_timeout_ms",
                config.uia_transaction_timeout_ms,
            ),
            ("snapshot_timeout_ms", config.snapshot_timeout_ms),
            ("launch_timeout_ms", config.launch_timeout_ms),
            ("quit_timeout_ms", config.quit_timeout_ms),
            ("max_nodes", u64::from(config.max_nodes)),
            ("max_depth", u64::from(config.max_depth)),
        ] {
            if number == 0 {
                return Err(Error::invalid_args(format!(
                    "windows adapter config: {name} must be greater than 0"
                )));
            }
        }
        if config.uia_transaction_timeout_ms >= config.timeout_ms {
            return Err(Error::invalid_args(
                "windows adapter config: uia_transaction_timeout_ms must be less than timeout_ms, \
                 so a blocked call ends inside the UIA thread before the request gives up",
            ));
        }
        Ok(config)
    }

    pub fn timeout(&self) -> Duration {
        Duration::from_millis(self.timeout_ms)
    }
    pub fn connection_timeout(&self) -> Duration {
        Duration::from_millis(self.uia_connection_timeout_ms)
    }
    pub fn transaction_timeout(&self) -> Duration {
        Duration::from_millis(self.uia_transaction_timeout_ms)
    }
    pub fn snapshot_timeout(&self) -> Duration {
        Duration::from_millis(self.snapshot_timeout_ms)
    }
    /// How long the async side waits for a snapshot: the walk's time
    /// budget, plus one UIA call started just before the budget ran out
    /// (bounded by the transaction timeout), plus [`SLACK`]. A walk that
    /// runs out of time is `truncated`, never a blocked thread.
    pub fn snapshot_wait(&self) -> Duration {
        self.snapshot_timeout() + self.transaction_timeout() + SLACK
    }
    pub fn launch_timeout(&self) -> Duration {
        Duration::from_millis(self.launch_timeout_ms)
    }
    pub fn quit_timeout(&self) -> Duration {
        Duration::from_millis(self.quit_timeout_ms)
    }
}

/// Which process a session is about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProcessSelector {
    Pid(u32),
    /// An absolute path to an `.exe`: a running process with that image,
    /// or a new one with `launch=true`.
    Exe(PathBuf),
    /// No process given: the one owning the selected window.
    OfWindow,
}

/// Which top-level window snapshots and screenshots look at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowSelector {
    /// Exact title of a visible top-level window.
    Title(String),
    /// A window handle, written `0x…` in hex.
    Handle(u64),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub process: ProcessSelector,
    /// Start a new process from `exe` instead of attaching.
    pub launch: bool,
    /// Arguments of a launched process (JSON form only).
    pub args: Vec<String>,
    pub window: Option<WindowSelector>,
}

const TARGET_HELP: &str = "--target takes pid=<n>, exe=<absolute path to an .exe> (with \
    launch=true to start it) or window=<title or 0x handle>, combined as comma-separated \
    key=value pairs or as a JSON object; launch arguments go in a JSON array \"args\"";

/// `C:\...`, `C:/...` or a UNC path `\\server\share\...`. Checked as text
/// so that targets parse the same on every OS.
pub fn is_windows_absolute(path: &str) -> bool {
    let bytes = path.as_bytes();
    let drive = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/');
    let unc = path.len() > 2 && (path.starts_with(r"\\") || path.starts_with("//"));
    drive || unc
}

fn parse_bool(key: &str, value: &str) -> Result<bool> {
    match value {
        "true" | "yes" | "1" => Ok(true),
        "false" | "no" | "0" => Ok(false),
        _ => Err(Error::invalid_args(format!(
            "{key}={value:?} must be true or false"
        ))),
    }
}

impl Target {
    /// Parses `exe=C:\Windows\System32\notepad.exe,launch=true` or the same
    /// keys as a JSON object (which may also carry `"args": [...]`).
    pub fn parse(target: &Value) -> Result<Target> {
        let mut args = None;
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
            Value::Object(map) => {
                let mut pairs = Vec::new();
                for (key, value) in map {
                    let text = match value {
                        Value::Array(items) if key == "args" => {
                            let list = items
                                .iter()
                                .map(|item| {
                                    item.as_str().map(str::to_owned).ok_or_else(|| {
                                        Error::invalid_args("every entry of args must be a string")
                                    })
                                })
                                .collect::<Result<Vec<_>>>()?;
                            args = Some(list);
                            continue;
                        }
                        Value::String(s) => s.clone(),
                        Value::Number(n) => n.to_string(),
                        Value::Bool(b) => b.to_string(),
                        other => {
                            return Err(Error::invalid_args(format!(
                                "target key {key} has an unsupported value {other}"
                            )));
                        }
                    };
                    pairs.push((key.clone(), text));
                }
                pairs
            }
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

        let mut process = None;
        let mut launch = None;
        let mut window = None;
        let mut set_process = |selector: ProcessSelector| {
            if process.replace(selector).is_some() {
                return Err(Error::invalid_args(format!(
                    "give only one of pid and exe; {TARGET_HELP}"
                )));
            }
            Ok(())
        };
        for (key, value) in pairs {
            match key.as_str() {
                "pid" => {
                    let pid = value
                        .parse::<u32>()
                        .ok()
                        .filter(|p| *p > 0)
                        .ok_or_else(|| {
                            Error::invalid_args(format!("pid {value:?} is not a positive number"))
                        })?;
                    set_process(ProcessSelector::Pid(pid))?;
                }
                "exe" => {
                    let is_exe = value.to_ascii_lowercase().ends_with(".exe");
                    if !is_windows_absolute(&value) || !is_exe {
                        return Err(Error::invalid_args(format!(
                            "exe={value:?} must be an absolute path to an .exe (C:\\...\\name.exe)"
                        )));
                    }
                    set_process(ProcessSelector::Exe(PathBuf::from(value)))?;
                }
                "launch" => launch = Some(parse_bool("launch", &value)?),
                "window" if !value.is_empty() => {
                    let handle = value
                        .strip_prefix("0x")
                        .or_else(|| value.strip_prefix("0X"))
                        .map(|hex| u64::from_str_radix(hex, 16));
                    window = Some(match handle {
                        Some(Ok(0)) => {
                            return Err(Error::invalid_args("window=0x0 is not a window handle"));
                        }
                        Some(Ok(handle)) => WindowSelector::Handle(handle),
                        Some(Err(_)) => {
                            return Err(Error::invalid_args(format!(
                                "window={value:?} is not a hex window handle"
                            )));
                        }
                        None => WindowSelector::Title(value),
                    });
                }
                _ => {
                    return Err(Error::invalid_args(format!(
                        "unknown or empty target key {key:?}; {TARGET_HELP}"
                    )));
                }
            }
        }
        let process = match (process, &window) {
            (Some(process), _) => process,
            (None, Some(_)) => ProcessSelector::OfWindow,
            (None, None) => {
                return Err(Error::invalid_args(format!(
                    "the target names no process or window; {TARGET_HELP}"
                )));
            }
        };
        let launch = launch.unwrap_or(false);
        if launch && !matches!(process, ProcessSelector::Exe(_)) {
            return Err(Error::invalid_args("launch=true needs exe=<path>"));
        }
        let args = args.unwrap_or_default();
        if !args.is_empty() && !launch {
            return Err(Error::invalid_args(
                "args are passed only to a launched program; add launch=true",
            ));
        }
        if launch && matches!(window, Some(WindowSelector::Handle(_))) {
            return Err(Error::invalid_args(
                "a launched program has no window handle yet; select its window by title",
            ));
        }
        Ok(Target {
            process,
            launch,
            args,
            window,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_snapshot_is_waited_for_past_its_budget_and_one_uia_call() {
        let config = WindowsAdapterConfig::from_value(Value::Null).unwrap();
        // Defaults: 10 s budget, 5 s transaction timeout, 2 s slack.
        assert_eq!(config.snapshot_wait(), Duration::from_secs(17));
        let config = WindowsAdapterConfig::from_value(json!({
            "snapshot_timeout_ms": 30_000,
            "uia_transaction_timeout_ms": 9_000,
            "timeout_ms": 10_000,
        }))
        .unwrap();
        assert!(config.snapshot_wait() > config.snapshot_timeout() + config.transaction_timeout());
    }

    const NOTEPAD: &str = r"C:\Windows\System32\notepad.exe";

    #[test]
    fn targets_parse_from_pairs_and_objects() {
        let target = Target::parse(&json!(format!("exe={NOTEPAD}, launch=true"))).unwrap();
        assert_eq!(target.process, ProcessSelector::Exe(PathBuf::from(NOTEPAD)));
        assert!(target.launch);
        assert!(target.args.is_empty());
        assert_eq!(target.window, None);

        let target = Target::parse(&json!({"pid": 42, "window": "Untitled - Notepad"})).unwrap();
        assert_eq!(target.process, ProcessSelector::Pid(42));
        assert!(!target.launch);
        assert_eq!(
            target.window,
            Some(WindowSelector::Title("Untitled - Notepad".into()))
        );

        let target = Target::parse(&json!("window=0x1A2b")).unwrap();
        assert_eq!(target.process, ProcessSelector::OfWindow);
        assert_eq!(target.window, Some(WindowSelector::Handle(0x1a2b)));

        let target = Target::parse(&json!({
            "exe": "D:/tools/app.EXE",
            "launch": true,
            "args": ["--flag", "a b"],
        }))
        .unwrap();
        assert_eq!(target.args, vec!["--flag", "a b"]);

        let target = Target::parse(&json!(r"exe=\\server\share\app.exe")).unwrap();
        assert!(!target.launch, "exe= alone attaches");
    }

    #[test]
    fn bad_targets_are_invalid_args() {
        for bad in [
            json!(null),
            json!("notepad"),
            json!("pid=0"),
            json!("pid=-3"),
            json!(format!("pid=3,exe={NOTEPAD}")),
            json!("pid=3,launch=true"),
            json!("window=Untitled,launch=true"),
            json!("exe=notepad.exe"),
            json!(r"exe=C:\Windows\notepad"),
            json!("exe=/usr/bin/app.exe"),
            json!(format!("exe={NOTEPAD},launch=maybe")),
            json!(format!("exe={NOTEPAD},colour=red")),
            json!("launch=true"),
            json!("window=0x0"),
            json!("window=0xzz"),
            json!({"exe": NOTEPAD, "args": ["x"]}),
            json!({"exe": NOTEPAD, "launch": true, "args": [1]}),
            json!({"exe": NOTEPAD, "launch": true, "window": "0x10"}),
            json!(["pid=1"]),
        ] {
            let error = Target::parse(&bad).unwrap_err();
            assert_eq!(error.code, qracer_core::ErrorCode::InvalidArgs, "{bad}");
        }
    }

    #[test]
    fn windows_paths_are_recognised_as_text() {
        assert!(is_windows_absolute(r"C:\a.exe"));
        assert!(is_windows_absolute("c:/a.exe"));
        assert!(is_windows_absolute(r"\\host\share\a.exe"));
        assert!(!is_windows_absolute(r"C:a.exe"));
        assert!(!is_windows_absolute(r"a\b.exe"));
        assert!(!is_windows_absolute("/a.exe"));
        assert!(!is_windows_absolute(r"\\"));
    }

    #[test]
    fn config_defaults_and_validation() {
        let config = WindowsAdapterConfig::from_value(json!(null)).unwrap();
        assert_eq!(config, WindowsAdapterConfig::default());
        let config = WindowsAdapterConfig::from_value(json!({"max_nodes": 10})).unwrap();
        assert_eq!(config.max_nodes, 10);
        assert!(WindowsAdapterConfig::from_value(json!({"max_depth": 0})).is_err());
        assert!(WindowsAdapterConfig::from_value(json!({"hidden": true})).is_err());
        // The thread-side limit must end a blocked call before the request does.
        assert!(
            WindowsAdapterConfig::from_value(
                json!({"timeout_ms": 5000, "uia_transaction_timeout_ms": 5000})
            )
            .is_err()
        );
    }
}
