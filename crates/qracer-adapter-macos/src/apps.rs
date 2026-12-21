//! Finding, launching and quitting target apps.
//!
//! Apps are launched only with `/usr/bin/open -g` (never brought to the
//! foreground), with `-j` when the config asks for a hidden launch, and
//! always as a new instance (`-n`). Only apps launched this way are ever
//! quit; attached apps are left alone.
//!
//! These functions run on the daemon's tokio worker threads, which have no
//! autorelease pool of their own, so every Foundation and AppKit call here
//! runs inside [`pooled`]: objects autoreleased by it are released when it
//! returns instead of piling up for the life of the thread.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use objc2_app_kit::NSRunningApplication;
use objc2_foundation::{NSBundle, NSProcessInfo, NSString};
use qracer_core::{Error, Result};
use serde_json::json;

use crate::config::{AppSelector, MacosAdapterConfig, Target};
use crate::identity::{self, ProcessStamp};
use crate::policy;

/// Read only argv, not environment values, for advertised debug endpoints.
pub fn arguments(pid: i32) -> Vec<String> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let mut length = 0usize;
    // SAFETY: valid MIB and size output; this reads process metadata only.
    if unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            std::ptr::null_mut(),
            &mut length,
            std::ptr::null_mut(),
            0,
        )
    } != 0
        || !(4..=1024 * 1024).contains(&length)
    {
        return vec![];
    }
    let mut bytes = vec![0u8; length];
    // SAFETY: bytes has the exact advertised capacity; sysctl updates length.
    if unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            bytes.as_mut_ptr().cast(),
            &mut length,
            std::ptr::null_mut(),
            0,
        )
    } != 0
    {
        return vec![];
    }
    bytes.truncate(length);
    if bytes.len() < 4 {
        return vec![];
    }
    let count = i32::from_ne_bytes(bytes[..4].try_into().unwrap()).clamp(0, 1024) as usize;
    let Some(executable_end) = bytes[4..].iter().position(|b| *b == 0).map(|i| i + 4) else {
        return vec![];
    };
    let mut at = executable_end + 1;
    while bytes.get(at) == Some(&0) {
        at += 1;
    }
    let mut result = Vec::new();
    for _ in 0..count {
        let Some(end) = bytes
            .get(at..)
            .and_then(|rest| rest.iter().position(|b| *b == 0))
            .map(|i| at + i)
        else {
            break;
        };
        result.push(String::from_utf8_lossy(&bytes[at..end]).into_owned());
        at = end + 1;
    }
    result
}

/// What prepare found or started.
#[derive(Debug, Clone)]
pub struct App {
    pub stamp: ProcessStamp,
    pub bundle_id: Option<String>,
    pub name: Option<String>,
    /// CFBundleShortVersionString of the app's bundle.
    pub version: Option<String>,
    pub launched: bool,
}

/// Runs `work` inside its own autorelease pool. `work` returns plain Rust
/// values, so nothing it got from Objective-C outlives the pool.
pub fn pooled<T>(work: impl FnOnce() -> T) -> T {
    objc2::rc::autoreleasepool(|_| work())
}

/// `unsupported` below the minimum macOS version.
pub fn check_os() -> Result<()> {
    let (major, minor, _) = os_version_parts();
    policy::check_os_version(major, minor)
}

fn os_version_parts() -> (u64, u64, u64) {
    pooled(|| {
        let version = NSProcessInfo::processInfo().operatingSystemVersion();
        (
            version.majorVersion as u64,
            version.minorVersion as u64,
            version.patchVersion as u64,
        )
    })
}

pub fn os_version() -> String {
    let (major, minor, patch) = os_version_parts();
    format!("{major}.{minor}.{patch}")
}

/// Pids of running apps with `bundle_id`.
fn pids_of(bundle_id: &str) -> Vec<i32> {
    pooled(|| {
        let id = NSString::from_str(bundle_id);
        NSRunningApplication::runningApplicationsWithBundleIdentifier(&id)
            .iter()
            .map(|app| app.processIdentifier())
            .filter(|pid| *pid > 0)
            .collect()
    })
}

/// Bundle id, display name and version of a running pid, when it is an app.
pub fn describe(pid: i32) -> (Option<String>, Option<String>, Option<String>) {
    let from_running = pooled(|| {
        let app = NSRunningApplication::runningApplicationWithProcessIdentifier(pid)?;
        let version = app
            .bundleURL()
            .and_then(|url| NSBundle::bundleWithURL(&url))
            .and_then(|bundle| {
                bundle.objectForInfoDictionaryKey(&NSString::from_str("CFBundleShortVersionString"))
            })
            .and_then(|value| value.downcast::<NSString>().ok())
            .map(|s| s.to_string());
        Some((
            app.bundleIdentifier().map(|s| s.to_string()),
            app.localizedName().map(|s| s.to_string()),
            version,
        ))
    });
    if let Some(info) = from_running {
        return info;
    }
    let Some(path) = executable_path(pid).and_then(|exe| bundle_from_executable(&exe)) else {
        return (None, None, None);
    };
    pooled(|| {
        let text = NSString::from_str(&path.display().to_string());
        let Some(bundle) = NSBundle::bundleWithPath(&text) else {
            return (None, None, None);
        };
        let string_key = |key: &str| {
            bundle
                .objectForInfoDictionaryKey(&NSString::from_str(key))
                .and_then(|value| value.downcast::<NSString>().ok())
                .map(|s| s.to_string())
        };
        (
            bundle.bundleIdentifier().map(|s| s.to_string()),
            string_key("CFBundleDisplayName").or_else(|| string_key("CFBundleName")),
            string_key("CFBundleShortVersionString"),
        )
    })
}

fn executable_path(pid: i32) -> Option<PathBuf> {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;
    if pid <= 0 {
        return None;
    }
    let mut buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: `buf` is valid for `buf.len()` bytes; `proc_pidpath` writes the
    // process's executable path and returns its byte length or <= 0 on error.
    let len = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
    if len <= 0 {
        return None;
    }
    let len = (len as usize).min(buf.len());
    buf.truncate(len);
    let path = PathBuf::from(OsString::from_vec(buf));
    path.is_absolute().then_some(path)
}

pub(crate) fn bundle_from_executable(exe: &Path) -> Option<PathBuf> {
    use std::ffi::OsStr;
    if !exe.is_absolute() || exe.file_name().is_none() {
        return None;
    }
    let macos = exe.parent()?;
    if macos.file_name() != Some(OsStr::new("MacOS")) {
        return None;
    }
    let contents = macos.parent()?;
    if contents.file_name() != Some(OsStr::new("Contents")) {
        return None;
    }
    let bundle = contents.parent()?;
    (bundle.extension() == Some(OsStr::new("app"))).then(|| bundle.to_path_buf())
}

pub fn bundle_path(pid: i32) -> Option<PathBuf> {
    pooled(|| {
        NSRunningApplication::runningApplicationWithProcessIdentifier(pid)?
            .bundleURL()?
            .path()
            .map(|path| PathBuf::from(path.to_string()))
    })
    .or_else(|| executable_path(pid).and_then(|exe| bundle_from_executable(&exe)))
}

pub(crate) fn bundle_id_of_path(path: &Path) -> Result<String> {
    pooled(|| {
        let text = NSString::from_str(&path.display().to_string());
        NSBundle::bundleWithPath(&text)
            .and_then(|bundle| bundle.bundleIdentifier())
            .map(|id| id.to_string())
    })
    .ok_or_else(|| {
        Error::invalid_args(format!(
            "{} is not an app bundle with a bundle identifier",
            path.display()
        ))
    })
}

/// Attaches to or launches the target app.
pub async fn open(target: &Target, config: &MacosAdapterConfig) -> Result<App> {
    match &target.app {
        AppSelector::Pid(pid) => {
            if target.launch {
                return Err(Error::invalid_args(
                    "launch=true needs bundle_id= or app=, not pid=",
                ));
            }
            attach(*pid)
        }
        AppSelector::BundleId(id) if !target.launch => {
            let pids = pids_of(id);
            match pids.as_slice() {
                [pid] => attach(*pid),
                [] => Err(Error::adapter_failed(format!(
                    "no running app has bundle id {id:?}; add launch=true to start one"
                ))
                .with_details(json!({"reason": "app_not_running", "bundle_id": id}))),
                many => Err(Error::invalid_args(format!(
                    "{} instances of {id:?} are running (pids {many:?}); pick one with pid=",
                    many.len()
                ))),
            }
        }
        AppSelector::BundleId(id) => launch(LaunchWhat::BundleId(id.clone()), config).await,
        AppSelector::Path(path) => launch(LaunchWhat::Path(path.clone()), config).await,
    }
}

fn attach(pid: i32) -> Result<App> {
    let stamp = identity::stamp(pid).ok_or_else(|| {
        Error::adapter_failed(format!("no process with pid {pid}"))
            .with_details(json!({"reason": "app_not_running", "pid": pid}))
    })?;
    let (bundle_id, name, version) = describe(pid);
    Ok(App {
        stamp,
        bundle_id,
        name,
        version,
        launched: false,
    })
}

enum LaunchWhat {
    BundleId(String),
    Path(PathBuf),
}

async fn launch(what: LaunchWhat, config: &MacosAdapterConfig) -> Result<App> {
    let bundle_id = match &what {
        LaunchWhat::BundleId(id) => id.clone(),
        LaunchWhat::Path(path) => bundle_id_of_path(path)?,
    };
    let before = pids_of(&bundle_id);
    let mut command = tokio::process::Command::new("/usr/bin/open");
    // -g: do not bring the app to the foreground; -n: a new instance.
    command.arg("-g").arg("-n");
    if config.hidden {
        command.arg("-j");
    }
    match &what {
        LaunchWhat::BundleId(id) => command.arg("-b").arg(id),
        LaunchWhat::Path(path) => command.arg(path),
    };
    if !config.args.is_empty() {
        command.arg("--args").args(&config.args);
    }
    // A cancelled or timed-out prepare must not leave `open` running.
    command.kill_on_drop(true);
    let output = tokio::time::timeout(config.launch_timeout(), command.output())
        .await
        .map_err(|_| launch_timeout(&bundle_id, config))?
        .map_err(|e| Error::adapter_failed(format!("cannot run /usr/bin/open: {e}")))?;
    if !output.status.success() {
        return Err(Error::adapter_failed(format!(
            "open could not launch {bundle_id:?}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ))
        .with_details(json!({"reason": "launch_failed", "bundle_id": bundle_id})));
    }
    let deadline = Instant::now() + config.launch_timeout();
    loop {
        let mut new: Vec<ProcessStamp> = pids_of(&bundle_id)
            .into_iter()
            .filter(|pid| !before.contains(pid))
            .filter_map(identity::stamp)
            .collect();
        // Should two have appeared, the newest is ours.
        new.sort_by_key(|s| s.started_us);
        if let Some(stamp) = new.pop() {
            let (_, name, version) = describe(stamp.pid);
            return Ok(App {
                stamp,
                bundle_id: Some(bundle_id),
                name,
                version,
                launched: true,
            });
        }
        if Instant::now() >= deadline {
            return Err(launch_timeout(&bundle_id, config));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn launch_timeout(bundle_id: &str, config: &MacosAdapterConfig) -> Error {
    Error::new(
        qracer_core::ErrorCode::Timeout,
        format!(
            "{bundle_id:?} did not start within {} ms",
            config.launch_timeout_ms
        ),
    )
    .with_details(json!({"reason": "launch_timeout", "bundle_id": bundle_id}))
}

/// Whether the recorded process is still the one running under its pid.
pub fn alive(stamp: ProcessStamp) -> bool {
    identity::check(stamp, identity::started_us(stamp.pid)).is_ok()
}

/// Quits an app qracer launched: a normal quit request first, then a force
/// quit, then SIGKILL, each only while the pid still is that process.
/// Returns what was done, for the cleanup report.
pub async fn quit(stamp: ProcessStamp, grace: Duration) -> String {
    let pid = stamp.pid;
    if !alive(stamp) {
        return format!("app pid {pid} (launched by qracer) had already quit");
    }
    let wait = |limit: Duration| async move {
        let deadline = Instant::now() + limit;
        while alive(stamp) && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        !alive(stamp)
    };
    pooled(|| {
        if let Some(app) = NSRunningApplication::runningApplicationWithProcessIdentifier(pid) {
            app.terminate();
        }
    });
    if wait(grace).await {
        return format!("app pid {pid} (launched by qracer) quit");
    }
    // An unsaved document or a modal alert can hold the quit; nothing
    // launched for a test is worth saving. Check again right before: the
    // app may have quit during the wait and its pid been reused.
    if alive(stamp) {
        pooled(|| {
            if let Some(app) = NSRunningApplication::runningApplicationWithProcessIdentifier(pid) {
                app.forceTerminate();
            }
        });
    }
    if wait(Duration::from_secs(2)).await {
        return format!(
            "app pid {pid} (launched by qracer) force-quit after {} ms",
            grace.as_millis()
        );
    }
    if alive(stamp) {
        // SAFETY: plain syscall; the stamp check above makes sure the pid
        // still is the process qracer launched.
        unsafe { libc::kill(pid, libc::SIGKILL) };
    }
    if wait(Duration::from_secs(2)).await {
        format!("app pid {pid} (launched by qracer) killed")
    } else {
        format!("app pid {pid} (launched by qracer) did not exit")
    }
}

/// Pid of the frontmost app: prefers an in-process cross-check between live
/// `AXFocusedApplication` and the frontmost layer-0 window owner from
/// `CGWindowListCopyWindowInfo` (zero subprocess spawns), falling back to
/// `lsappinfo` only when the two disagree or AX focus is unavailable.
pub async fn frontmost_pid() -> Option<i32> {
    let in_process = tokio::task::spawn_blocking(|| {
        let ax_pid = crate::ax::focused_app_pid();
        let top_pid = crate::guard::top_layer0_pid();
        policy::resolve_in_process_frontmost(ax_pid, top_pid)
    })
    .await
    .ok()
    .flatten();
    if in_process.is_some() {
        return in_process;
    }
    frontmost_pid_lsappinfo().await
}

/// Fallback frontmost PID query via `/usr/bin/lsappinfo` when in-process AX
/// and window-list signals are unavailable or disagree.
pub async fn frontmost_pid_lsappinfo() -> Option<i32> {
    let run = |args: Vec<String>| async move {
        let output = tokio::time::timeout(
            Duration::from_secs(2),
            tokio::process::Command::new("/usr/bin/lsappinfo")
                .args(args)
                .kill_on_drop(true)
                .output(),
        )
        .await
        .ok()?
        .ok()?;
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
    };
    let asn = run(vec!["front".to_owned()]).await?;
    if !asn.starts_with("ASN:") {
        return None;
    }
    let info = run(vec!["info".into(), "-only".into(), "pid".into(), asn]).await?;
    identity::lsappinfo_pid(&info)
}

/// Whether this process may use the Accessibility API. Never prompts.
/// (The check reads NSProcessInfo inside, which autoreleases.)
pub fn accessibility_trusted() -> bool {
    // SAFETY: plain query.
    pooled(|| unsafe { objc2_application_services::AXIsProcessTrusted() })
}

/// Whether this process may capture the screen. Never prompts.
pub fn screen_capture_allowed() -> bool {
    pooled(|| objc2_core_graphics::CGPreflightScreenCaptureAccess())
}

/// The executable the permissions are checked for (shown in errors).
pub fn executable() -> PathBuf {
    std::env::current_exe().unwrap_or_else(|_| PathBuf::from("qracer"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROBE: &str = "apps::tests::missing_pool_probe";

    /// Calls the Foundation/AppKit helpers from a fresh thread that has no
    /// autorelease pool, like a tokio worker. Run in a child process by the
    /// test below.
    #[test]
    #[ignore = "run in a child process by calls_without_a_pool_autorelease_nothing"]
    fn missing_pool_probe() {
        std::thread::spawn(|| {
            check_os().unwrap();
            assert!(!os_version().is_empty());
            // The Dock always runs; describing it reads its bundle.
            let dock = pids_of("com.apple.dock");
            assert!(!dock.is_empty(), "no Dock process");
            let (bundle_id, _, _) = describe(dock[0]);
            assert_eq!(bundle_id.as_deref(), Some("com.apple.dock"));
            let finder = bundle_id_of_path(Path::new("/System/Library/CoreServices/Finder.app"));
            assert_eq!(finder.unwrap(), "com.apple.finder");
            // The permission checks run on tokio threads too (describe, prepare, shot).
            let _ = accessibility_trusted();
            let _ = screen_capture_allowed();
        })
        .join()
        .unwrap();
    }

    #[test]
    fn calls_without_a_pool_autorelease_nothing() {
        // With OBJC_DEBUG_MISSING_POOLS the runtime reports every object
        // autoreleased while no pool is in place.
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([PROBE, "--exact", "--ignored", "--nocapture"])
            .env("OBJC_DEBUG_MISSING_POOLS", "YES")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "the probe failed:\n{stdout}\n{stderr}"
        );
        assert!(
            !stderr.contains("MISSING POOLS"),
            "objects were autoreleased with no pool in place:\n{stderr}"
        );
    }

    /// Harm if it fails: a managed Flutter app whose process has not checked in
    /// with LaunchServices yet returns `None` from `bundle_path(pid)`, causing
    /// `toolkit::detect` to misclassify it as `Toolkit::AppKit`.
    #[test]
    fn bundle_path_falls_back_to_proc_pidpath_before_launchservices_checkin() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = std::fs::canonicalize(dir.path())
            .unwrap()
            .join("Sample QA.app");
        let macos = bundle.join("Contents/MacOS");
        let frameworks = bundle.join("Contents/Frameworks/FlutterMacOS.framework");
        std::fs::create_dir_all(&macos).unwrap();
        std::fs::create_dir_all(&frameworks).unwrap();
        let exe = macos.join("Sample QA");
        std::fs::copy("/bin/sleep", &exe).unwrap();
        let mut child = std::process::Command::new(&exe).arg("30").spawn().unwrap();
        let pid = child.id() as i32;
        let found = bundle_path(pid);
        let detected = crate::toolkit::detect(found.as_deref());
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(found.as_deref(), Some(bundle.as_path()));
        assert_eq!(detected.toolkit, crate::toolkit::Toolkit::Flutter);
    }

    /// Harm if it fails: non-bundle executables are misidentified as app bundles,
    /// or nested helper apps resolve to the wrong outer bundle.
    #[test]
    fn bundle_from_executable_extracts_nearest_app_bundle() {
        assert_eq!(
            bundle_from_executable(Path::new(
                "/Applications/Sample QA.app/Contents/MacOS/Sample QA"
            )),
            Some(PathBuf::from("/Applications/Sample QA.app"))
        );
        assert_eq!(
            bundle_from_executable(Path::new(
                "/Applications/Outer.app/Contents/Frameworks/Helper.app/Contents/MacOS/Helper"
            )),
            Some(PathBuf::from(
                "/Applications/Outer.app/Contents/Frameworks/Helper.app"
            ))
        );
        assert_eq!(bundle_from_executable(Path::new("/usr/bin/python3")), None);
        assert_eq!(
            bundle_from_executable(Path::new("/tmp/decoy.app/bin/tool")),
            None
        );
        assert_eq!(
            bundle_from_executable(Path::new("/tmp/Contents/MacOS/tool")),
            None
        );
        // Auxiliary binaries inside Contents/Resources, Contents/Helpers, or
        // Contents/Frameworks must not be misidentified as the outer app bundle.
        assert_eq!(
            bundle_from_executable(Path::new(
                "/Applications/Sample QA.app/Contents/Resources/bin/helper"
            )),
            None
        );
        assert_eq!(
            bundle_from_executable(Path::new(
                "/Applications/Sample QA.app/Contents/Helpers/agent"
            )),
            None
        );
        assert_eq!(
            bundle_from_executable(Path::new(
                "/Applications/Sample QA.app/Contents/Frameworks/Foo.framework/Versions/A/XPCServices/svc"
            )),
            None
        );
        assert_eq!(
            bundle_from_executable(Path::new(
                "/Applications/Sample QA.app/Contents/MacOS/sub/helper"
            )),
            None
        );
    }
}
