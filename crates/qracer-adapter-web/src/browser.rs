//! Getting a browser: launching our own Chrome or connecting to a running one,
//! and giving everything back on cleanup.
//!
//! `launch` starts Chrome itself (not through chromiumoxide's launcher) in its
//! own process group with a temporary profile and `--remote-debugging-port=0`,
//! reads the port from `DevToolsActivePort` in the profile, and connects over
//! the WebSocket. Cleanup asks Chrome to close, then ends the whole process
//! group and deletes the profile.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chromiumoxide::handler::HandlerConfig;
use chromiumoxide::{Browser, Handler};
use futures_util::StreamExt;
use qracer_core::{Error, Result};
use qracer_process::ProcessTree;
use serde_json::json;
use tempfile::TempDir;
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};
use tokio::task::JoinHandle;

use crate::cdp;
use crate::config::WebAdapterConfig;

/// Bytes of Chrome's stderr kept for error messages.
const STDERR_TAIL: usize = 16 * 1024;
/// Time Chrome gets to exit after `Browser.close`.
const CLOSE_GRACE: Duration = Duration::from_secs(5);

/// A Chrome this adapter started. Dropping it without [`Launched::shutdown`]
/// (a failed prepare, a session dropped by a daemon that is going away) kills
/// the whole process group through [`ProcessTree`]'s `Drop`.
pub struct Launched {
    pub child: Child,
    pub tree: ProcessTree,
    pub profile: Option<TempDir>,
    pub pid: Option<u32>,
    stderr: Arc<Mutex<Vec<u8>>>,
}

impl Launched {
    pub fn stderr_tail(&self) -> String {
        let bytes = self.stderr.lock().expect("stderr lock");
        String::from_utf8_lossy(&bytes).into_owned()
    }

    pub fn profile_dir(&self) -> Option<PathBuf> {
        self.profile.as_ref().map(|p| p.path().to_path_buf())
    }

    /// Ends the process group and removes the profile. Returns what was
    /// released. `after_close`: `Browser.close` was sent, so Chrome gets
    /// [`CLOSE_GRACE`] to exit on its own before the group is signalled;
    /// otherwise the group is ended at once.
    pub async fn shutdown(&mut self, after_close: bool) -> Vec<String> {
        let mut released = Vec::new();
        if after_close {
            let deadline = Instant::now() + CLOSE_GRACE;
            while Instant::now() < deadline {
                if matches!(self.child.try_wait(), Ok(Some(_))) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
        self.tree.terminate(&mut self.child).await;
        if let Some(pid) = self.pid {
            released.push(format!("browser process group {pid}"));
        }
        if let Some(profile) = self.profile.take() {
            let path = profile.path().display().to_string();
            match remove_profile(profile).await {
                Ok(()) => released.push(format!("profile {path}")),
                Err(error) => released.push(format!("profile {path} (not removed: {error})")),
            }
        }
        released
    }
}

async fn remove_profile(profile: TempDir) -> std::io::Result<()> {
    let path = profile.keep();
    // Helper processes may still be flushing files for a moment.
    let mut last = Ok(());
    for _ in 0..10 {
        last = tokio::fs::remove_dir_all(&path).await;
        match &last {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
    last
}

/// Standard install locations, most specific first.
fn candidates() -> Vec<PathBuf> {
    let mut list: Vec<PathBuf> = Vec::new();
    #[cfg(target_os = "macos")]
    {
        let apps = [
            "Google Chrome.app/Contents/MacOS/Google Chrome",
            "Chromium.app/Contents/MacOS/Chromium",
            "Google Chrome Canary.app/Contents/MacOS/Google Chrome Canary",
            "Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
        ];
        for app in apps {
            list.push(Path::new("/Applications").join(app));
            if let Some(home) = std::env::var_os("HOME") {
                list.push(Path::new(&home).join("Applications").join(app));
            }
        }
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let names = [
            "google-chrome",
            "google-chrome-stable",
            "chromium",
            "chromium-browser",
            "microsoft-edge",
        ];
        if let Some(path) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&path) {
                for name in names {
                    list.push(dir.join(name));
                }
            }
        }
    }
    #[cfg(windows)]
    {
        let suffixes = [
            r"Google\Chrome\Application\chrome.exe",
            r"Chromium\Application\chrome.exe",
            r"Microsoft\Edge\Application\msedge.exe",
        ];
        for var in ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"] {
            if let Some(base) = std::env::var_os(var) {
                for suffix in suffixes {
                    list.push(Path::new(&base).join(suffix));
                }
            }
        }
    }
    list
}

/// The browser executable: `browser_path`, else the first standard location that exists.
pub fn find_browser(config: &WebAdapterConfig) -> Result<PathBuf> {
    if let Some(path) = &config.browser_path {
        if path.is_file() {
            return Ok(path.clone());
        }
        return Err(Error::adapter_failed(format!(
            "browser_path {} does not exist",
            path.display()
        ))
        .with_details(json!({"reason": "browser_not_found"})));
    }
    let searched = candidates();
    searched.iter().find(|p| p.is_file()).cloned().ok_or_else(|| {
        Error::adapter_failed(
            "no Chrome or Chromium found in the standard locations; pass --browser-path or set browser_path",
        )
        .with_details(json!({
            "reason": "browser_not_found",
            "searched": searched.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
        }))
    })
}

fn chrome_args(config: &WebAdapterConfig, profile: &Path) -> Vec<String> {
    let mut args = vec![
        "--remote-debugging-port=0".to_owned(),
        format!("--user-data-dir={}", profile.display()),
        "--no-first-run".to_owned(),
        "--no-default-browser-check".to_owned(),
        "--disable-background-networking".to_owned(),
        "--disable-component-update".to_owned(),
        "--disable-default-apps".to_owned(),
        "--disable-sync".to_owned(),
        "--disable-extensions".to_owned(),
        "--metrics-recording-only".to_owned(),
        "--password-store=basic".to_owned(),
        "--use-mock-keychain".to_owned(),
        format!(
            "--window-size={},{}",
            config.window_width, config.window_height
        ),
    ];
    if config.headless {
        args.push("--headless=new".to_owned());
    }
    args.extend(config.args.iter().cloned());
    args.push("about:blank".to_owned());
    args
}

/// Starts Chrome and returns it with its DevTools WebSocket URL.
/// The browser's WebSocket URL from the `DevToolsActivePort` file: a port
/// on the first line and an absolute path on the second. `None` while the
/// file is incomplete or not in that form.
fn devtools_url(text: &str) -> Option<String> {
    let mut lines = text.lines();
    let port = lines.next()?.trim().parse::<u16>().ok()?;
    let path = lines.next()?.trim();
    if port == 0 || !path.starts_with('/') {
        return None;
    }
    Some(format!("ws://127.0.0.1:{port}{path}"))
}

pub async fn launch(config: &WebAdapterConfig) -> Result<(Launched, String)> {
    let program = find_browser(config)?;
    let profile = tempfile::Builder::new()
        .prefix("qracer-chrome-")
        .tempdir()
        .map_err(|e| Error::adapter_failed(format!("cannot create a temporary profile: {e}")))?;
    let mut command = Command::new(&program);
    command
        .args(chrome_args(config, profile.path()))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    ProcessTree::configure(&mut command);
    let mut child = command.spawn().map_err(|e| {
        Error::adapter_failed(format!("cannot start {}: {e}", program.display()))
            .with_details(json!({"reason": "browser_start_failed"}))
    })?;
    let tree = ProcessTree::adopt(&mut child).map_err(|e| {
        Error::adapter_failed(format!(
            "cannot contain {} in a process group or job: {e}",
            program.display()
        ))
        .with_details(json!({"reason": "browser_start_failed"}))
    })?;
    let stderr = Arc::new(Mutex::new(Vec::new()));
    if let Some(mut pipe) = child.stderr.take() {
        let sink = Arc::clone(&stderr);
        tokio::spawn(async move {
            let mut buffer = [0u8; 4096];
            while let Ok(read) = pipe.read(&mut buffer).await {
                if read == 0 {
                    break;
                }
                let mut tail = sink.lock().expect("stderr lock");
                tail.extend_from_slice(&buffer[..read]);
                let excess = tail.len().saturating_sub(STDERR_TAIL);
                tail.drain(..excess);
            }
        });
    }
    let pid = child.id();
    let mut launched = Launched {
        child,
        tree,
        profile: Some(profile),
        pid,
        stderr,
    };
    let port_file = launched
        .profile_dir()
        .expect("profile exists")
        .join("DevToolsActivePort");
    let deadline = Instant::now() + config.launch_timeout();
    loop {
        if let Ok(text) = tokio::fs::read_to_string(&port_file).await
            && let Some(url) = devtools_url(&text)
        {
            return Ok((launched, url));
        }
        if let Ok(Some(status)) = launched.child.try_wait() {
            let tail = launched.stderr_tail();
            launched.shutdown(false).await;
            return Err(Error::adapter_failed(format!(
                "{} exited during startup ({status})",
                program.display()
            ))
            .with_details(json!({"reason": "browser_start_failed", "stderr": tail})));
        }
        if Instant::now() >= deadline {
            let tail = launched.stderr_tail();
            launched.shutdown(false).await;
            return Err(
                cdp::timeout("starting the browser", config.launch_timeout())
                    .with_details(json!({"stderr": tail})),
            );
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// chromiumoxide settings. `ignore_https_errors` must stay false: its
/// default (true) sends `Security.setIgnoreCertificateErrors` to every page
/// target, which in connect mode would turn off certificate checks in all of
/// the user's tabs.
fn handler_config(config: &WebAdapterConfig) -> HandlerConfig {
    HandlerConfig {
        ignore_https_errors: false,
        request_timeout: config.timeout(),
        viewport: None,
        ..HandlerConfig::default()
    }
}

/// Connects to a DevTools endpoint and keeps the chromiumoxide handler
/// running in its own task for the life of the session.
pub async fn connect(url: &str, config: &WebAdapterConfig) -> Result<(Browser, JoinHandle<()>)> {
    let connecting = Browser::connect_with_config(url.to_owned(), handler_config(config));
    let (browser, handler) = match tokio::time::timeout(config.launch_timeout(), connecting).await {
        Err(_) => {
            return Err(cdp::timeout(
                &format!("connecting to {url}"),
                config.launch_timeout(),
            ));
        }
        Ok(Err(error)) => {
            return Err(Error::adapter_failed(format!(
                "cannot connect to the browser at {url}: {error}"
            ))
            .with_details(json!({"reason": "connect_failed"})));
        }
        Ok(Ok(pair)) => pair,
    };
    Ok((browser, tokio::spawn(drive(handler))))
}

/// Runs the handler until the connection ends. With
/// `ignore_invalid_messages` (the default) every error it yields is a
/// connection error, after which it would keep yielding errors.
async fn drive(mut handler: Handler) {
    while let Some(event) = handler.next().await {
        if let Err(error) = event {
            tracing::debug!(%error, "browser connection ended");
            break;
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn devtools_port_file_needs_a_port_and_an_absolute_path() {
        assert_eq!(
            devtools_url("9222\n/devtools/browser/abc\n").as_deref(),
            Some("ws://127.0.0.1:9222/devtools/browser/abc")
        );
        for bad in [
            "",
            "9222",
            "9222\n",
            "0\n/devtools/browser/abc",
            "x\n/devtools/browser/abc",
            "9222\ndevtools/browser/abc",
            "9222\n@evil.example/x",
        ] {
            assert_eq!(devtools_url(bad), None, "{bad:?}");
        }
    }

    /// A stand-in for a launched browser: a process that never exits on its own.
    fn sleeper() -> Launched {
        let profile = tempfile::Builder::new()
            .prefix("qracer-chrome-test-")
            .tempdir()
            .unwrap();
        std::fs::write(profile.path().join("Local State"), "{}").unwrap();
        let mut command = Command::new("/bin/sleep");
        command.arg("30").kill_on_drop(true);
        ProcessTree::configure(&mut command);
        let mut child = command.spawn().unwrap();
        let tree = ProcessTree::adopt(&mut child).unwrap();
        let pid = child.id();
        Launched {
            child,
            tree,
            profile: Some(profile),
            pid,
            stderr: Arc::new(Mutex::new(Vec::new())),
        }
    }

    #[test]
    fn certificate_errors_are_never_ignored() {
        let config = WebAdapterConfig::default();
        assert!(!handler_config(&config).ignore_https_errors);
    }

    #[tokio::test]
    async fn shutdown_without_close_ends_the_group_at_once_and_removes_the_profile() {
        let mut launched = sleeper();
        let profile = launched.profile_dir().unwrap();
        let started = Instant::now();
        let released = launched.shutdown(false).await;
        assert!(
            started.elapsed() < CLOSE_GRACE / 2,
            "waited {:?} although Browser.close was never sent",
            started.elapsed()
        );
        assert!(!profile.exists(), "{released:?}");
        assert!(matches!(launched.child.try_wait(), Ok(Some(_))));
        assert!(
            released.iter().any(|r| r.starts_with("profile ")),
            "{released:?}"
        );
    }

    #[tokio::test]
    async fn shutdown_after_close_gives_the_browser_its_grace_period() {
        let mut launched = sleeper();
        let started = Instant::now();
        launched.shutdown(true).await;
        assert!(started.elapsed() >= CLOSE_GRACE, "{:?}", started.elapsed());
        assert!(matches!(launched.child.try_wait(), Ok(Some(_))));
    }
}
