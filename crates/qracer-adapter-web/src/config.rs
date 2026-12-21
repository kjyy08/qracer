//! `[adapters.<name>]` with `kind = "web"` and the `--target` spec.

use std::path::PathBuf;
use std::time::Duration;

use qracer_core::adapter::InputMode;
use qracer_core::{Error, Result};
use serde::Deserialize;
use serde_json::{Value, json};

/// How the adapter gets a browser.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// qracer starts its own Chrome with a temporary profile.
    #[default]
    Launch,
    /// qracer attaches to a running browser over its CDP endpoint and opens
    /// one tab in the background.
    Connect,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct WebAdapterConfig {
    pub mode: Mode,
    /// Browser executable for `launch`; standard locations are searched when unset.
    pub browser_path: Option<PathBuf>,
    /// `launch` only: run without a window (default true).
    pub headless: bool,
    /// Extra command-line arguments for `launch`.
    pub args: Vec<String>,
    /// Window size for `launch`, CSS pixels.
    pub window_width: u32,
    pub window_height: u32,
    /// `connect` only: `http://host:port` (DevTools HTTP endpoint) or a `ws://` URL.
    pub cdp_url: Option<String>,
    /// Limit for each operation (snapshot, act, screenshot, navigation).
    pub timeout_ms: u64,
    /// Limit for starting the browser and opening the page.
    pub launch_timeout_ms: u64,
    /// Nodes a snapshot keeps at most, before `--max-nodes`.
    pub max_nodes: u32,
    /// Console messages, page errors and log entries kept between two steps.
    pub max_log_entries: usize,
    /// Characters kept of one log entry.
    pub max_log_chars: usize,
    /// How element actions are sent when `act` does not say: `human`
    /// (pointer and key events to the tab) or `semantic` (DOM calls).
    pub input: InputMode,
}

impl Default for WebAdapterConfig {
    fn default() -> Self {
        WebAdapterConfig {
            mode: Mode::Launch,
            browser_path: None,
            headless: true,
            args: Vec::new(),
            window_width: 1280,
            window_height: 800,
            cdp_url: None,
            timeout_ms: 30_000,
            launch_timeout_ms: 30_000,
            max_nodes: 10_000,
            max_log_entries: 100,
            max_log_chars: 2_000,
            input: InputMode::Human,
        }
    }
}

impl WebAdapterConfig {
    pub fn from_value(value: Value) -> Result<Self> {
        let value = if value.is_null() {
            Value::Object(Default::default())
        } else {
            value
        };
        let config: WebAdapterConfig = serde_json::from_value(value)
            .map_err(|e| Error::invalid_args(format!("invalid web adapter config: {e}")))?;
        match config.mode {
            Mode::Connect if config.cdp_url.is_none() => {
                return Err(Error::invalid_args(
                    "web adapter mode \"connect\" needs cdp_url (for example http://127.0.0.1:9222)",
                ));
            }
            Mode::Launch if config.cdp_url.is_some() => {
                return Err(Error::invalid_args(
                    "cdp_url is only used with mode = \"connect\"",
                ));
            }
            _ => {}
        }
        if let Some(path) = &config.browser_path
            && !path.is_absolute()
        {
            return Err(Error::invalid_args(format!(
                "browser_path {} must be absolute",
                path.display()
            )));
        }
        if config.timeout_ms == 0 || config.launch_timeout_ms == 0 || config.max_nodes == 0 {
            return Err(Error::invalid_args(
                "timeout_ms, launch_timeout_ms and max_nodes must be greater than 0",
            ));
        }
        Ok(config)
    }

    pub fn timeout(&self) -> Duration {
        Duration::from_millis(self.timeout_ms)
    }

    pub fn launch_timeout(&self) -> Duration {
        Duration::from_millis(self.launch_timeout_ms)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebTarget {
    Open(String),
    Attach(String),
}

impl WebTarget {
    pub fn url(&self) -> &str {
        match self {
            WebTarget::Open(url) | WebTarget::Attach(url) => url,
        }
    }
}

/// The page to open: `--target URL`, `--target url=URL`,
/// `--target '{"url":"..."}'`, or an existing page of a connected browser:
/// `--target attach=URL` or `--target '{"attach":"..."}'`.
pub fn target_spec(target: &Value) -> Result<WebTarget> {
    let spec = match target {
        Value::String(text) => match text.strip_prefix("attach=") {
            Some(url) => WebTarget::Attach(url.to_owned()),
            None => WebTarget::Open(text.strip_prefix("url=").unwrap_or(text).to_owned()),
        },
        Value::Object(map) => {
            if let Some(key) = map.keys().find(|k| !matches!(k.as_str(), "url" | "attach")) {
                return Err(Error::invalid_args(format!(
                    "unknown key {key:?} in the web target; only \"url\" or \"attach\" is accepted (browser settings belong to the adapter config)"
                )));
            }
            match (map.get("url"), map.get("attach")) {
                (Some(Value::String(url)), None) => WebTarget::Open(url.clone()),
                (None, Some(Value::String(url))) => WebTarget::Attach(url.clone()),
                (Some(_), Some(_)) => {
                    return Err(Error::invalid_args(
                        "the web target takes \"url\" (a new tab) or \"attach\" (an existing page), not both",
                    ));
                }
                _ => {
                    return Err(Error::invalid_args(
                        "the web target needs a string \"url\" or \"attach\"",
                    ));
                }
            }
        }
        Value::Null => {
            return Err(Error::invalid_args(
                "the web adapter needs --target URL (http, https, file or about:blank) or attach=URL",
            ));
        }
        other => {
            return Err(Error::invalid_args(format!(
                "the web target must be a URL, {{\"url\": ...}} or {{\"attach\": ...}}, not {other}"
            )));
        }
    };
    match &spec {
        WebTarget::Open(url) => {
            let allowed = ["http://", "https://", "file://", "about:", "data:"];
            if !allowed.iter().any(|scheme| url.starts_with(scheme)) {
                return Err(Error::invalid_args(format!(
                    "web target {url:?} must start with http://, https://, file://, about: or data:"
                )));
            }
        }
        WebTarget::Attach(url) => {
            if url.trim().is_empty() {
                return Err(Error::invalid_args(
                    "attach needs the URL (or its beginning) of a page of the connected browser",
                ));
            }
        }
    }
    Ok(spec)
}

pub fn apply_cli(
    adapter: &mut qracer_core::protocol::AdapterSpec,
    browser_path: Option<&std::path::Path>,
    connect: Option<&str>,
    headful: bool,
) -> Result<()> {
    if browser_path.is_none() && connect.is_none() && !headful {
        return Ok(());
    }
    if adapter.kind != crate::KIND {
        return Err(Error::invalid_args(format!(
            "--browser-path, --connect and --headful apply to the web adapter only; {:?} is of kind {:?}",
            adapter.name, adapter.kind
        )));
    }
    if !adapter.config.is_object() {
        adapter.config = json!({});
    }
    let config = &mut adapter.config;
    if let Some(path) = browser_path {
        config["browser_path"] =
            json!(std::path::absolute(path).map_err(|e| Error::invalid_args(e.to_string()))?);
        config["mode"] = json!("launch");
        if let Some(map) = config.as_object_mut() {
            map.remove("cdp_url");
        }
    }
    if let Some(url) = connect {
        config["mode"] = json!("connect");
        config["cdp_url"] = json!(url);
        if let Some(map) = config.as_object_mut() {
            map.remove("browser_path");
            map.remove("headless");
        }
    }
    if headful {
        if config["mode"] == "connect" {
            return Err(Error::invalid_args(format!(
                "--headful launches a browser with a window, but adapter {:?} connects to a running browser (mode = \"connect\"); use --browser-path to launch one instead",
                adapter.name
            )));
        }
        config["headless"] = json!(false);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use qracer_core::ErrorCode;
    use serde_json::json;

    #[test]
    fn defaults_and_validation() {
        let config = WebAdapterConfig::from_value(json!({})).unwrap();
        assert_eq!(config.mode, Mode::Launch);
        assert!(config.headless);
        assert_eq!(config.timeout_ms, 30_000);

        let connect = WebAdapterConfig::from_value(
            json!({"mode": "connect", "cdp_url": "http://127.0.0.1:9222"}),
        )
        .unwrap();
        assert_eq!(connect.mode, Mode::Connect);

        for bad in [
            json!({"mode": "connect"}),
            json!({"cdp_url": "http://127.0.0.1:9222"}),
            json!({"browser_path": "chrome"}),
            json!({"timeout_ms": 0}),
            json!({"unknown": 1}),
        ] {
            assert_eq!(
                WebAdapterConfig::from_value(bad.clone()).unwrap_err().code,
                ErrorCode::InvalidArgs,
                "{bad}"
            );
        }
    }

    #[test]
    fn target_forms() {
        let open = |url: &str| WebTarget::Open(url.to_owned());
        let attach = |url: &str| WebTarget::Attach(url.to_owned());
        assert_eq!(target_spec(&json!("http://x/")).unwrap(), open("http://x/"));
        assert_eq!(
            target_spec(&json!("url=http://x/")).unwrap(),
            open("http://x/")
        );
        assert_eq!(
            target_spec(&json!({"url": "about:blank"})).unwrap(),
            open("about:blank")
        );
        assert_eq!(
            target_spec(&json!("attach=file:///app/index.html")).unwrap(),
            attach("file:///app/index.html")
        );
        assert_eq!(
            target_spec(&json!({"attach": "app://main/"})).unwrap(),
            attach("app://main/")
        );
        for bad in [
            json!(null),
            json!("example.com"),
            json!({"url": "http://x/", "headless": false}),
            json!({"url": "http://x/", "attach": "http://x/"}),
            json!({"attach": ""}),
            json!("attach= "),
            json!({"attach": 3}),
            json!(3),
        ] {
            assert!(target_spec(&bad).is_err(), "{bad}");
        }
    }
}
