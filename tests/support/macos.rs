//! Shared helpers of the macOS live tests (the adapter crate's and the
//! CLI's). Live tests run only with QRACER_MACOS_TESTS=1; otherwise they
//! print a SKIPPED line and pass.
//!
//! The tests launch and quit their own app: a small AppKit app built as a
//! cargo example and wrapped here into a minimal `.app` bundle. It runs as
//! an agent app (no Dock icon or menu bar), inactive and behind other windows
//! by default. Recording tests explicitly opt into a visible fixture and
//! an owned cover window. Only owned test processes are controlled.

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

pub const ENABLE_ENV: &str = "QRACER_MACOS_TESTS";
pub const BUNDLE_ID: &str = "dev.qracer.test-fixture";
pub const EXECUTABLE: &str = "QracerFixture";

pub fn owned_window_overlap(source_pid: u32, cover_pid: u32) -> serde_json::Value {
    use objc2_core_foundation::{CFDictionary, CFNumber, CFString, CFType, CGRect};
    use objc2_core_graphics::{
        CGRectMakeWithDictionaryRepresentation, CGWindowListCopyWindowInfo, CGWindowListOption,
        kCGNullWindowID, kCGWindowAlpha, kCGWindowBounds, kCGWindowLayer, kCGWindowNumber,
        kCGWindowOwnerPID,
    };
    let list = CGWindowListCopyWindowInfo(CGWindowListOption::OptionOnScreenOnly, kCGNullWindowID)
        .unwrap();
    let list = unsafe { list.cast_unchecked::<CFType>() };
    let mut source = None;
    let mut cover = None;
    for (index, item) in list.iter().enumerate() {
        let Ok(info) = item.downcast::<CFDictionary>() else {
            continue;
        };
        let info = unsafe { info.cast_unchecked::<CFString, CFType>() };
        let number = |key: &CFString| {
            info.get(key)
                .and_then(|v| v.downcast_ref::<CFNumber>().and_then(|n| n.as_i64()))
        };
        let owner = unsafe { number(kCGWindowOwnerPID) };
        if ![Some(i64::from(source_pid)), Some(i64::from(cover_pid))].contains(&owner)
            || unsafe { number(kCGWindowLayer) } != Some(0)
        {
            continue;
        }
        let Some(bounds) =
            (unsafe { info.get(kCGWindowBounds) }).and_then(|v| v.downcast::<CFDictionary>().ok())
        else {
            continue;
        };
        let mut frame = CGRect::ZERO;
        if !unsafe { CGRectMakeWithDictionaryRepresentation(Some(&bounds), &mut frame) } {
            continue;
        }
        let alpha = (unsafe { info.get(kCGWindowAlpha) })
            .and_then(|v| v.downcast_ref::<CFNumber>().and_then(|n| n.as_f64()))
            .unwrap_or(1.0);
        if alpha <= 0.0 || frame.size.width <= 0.0 || frame.size.height <= 0.0 {
            continue;
        }
        let value = (index, unsafe { number(kCGWindowNumber) }.unwrap(), frame);
        let slot = if owner == Some(i64::from(source_pid)) {
            &mut source
        } else {
            &mut cover
        };
        if slot
            .as_ref()
            .is_none_or(|(_, _, previous): &(usize, i64, CGRect)| {
                previous.size.width * previous.size.height < frame.size.width * frame.size.height
            })
        {
            *slot = Some(value);
        }
    }
    let ratio = match (source, cover) {
        (Some((_, _, a)), Some((_, _, b))) => {
            let width = (a.origin.x + a.size.width).min(b.origin.x + b.size.width)
                - a.origin.x.max(b.origin.x);
            let height = (a.origin.y + a.size.height).min(b.origin.y + b.size.height)
                - a.origin.y.max(b.origin.y);
            width.max(0.0) * height.max(0.0) / (a.size.width * a.size.height)
        }
        _ => 0.0,
    };
    let window = |value: Option<(usize, i64, CGRect)>| {
        value.map(|(index, id, frame)| serde_json::json!({"id":id,"front_index":index,"x":frame.origin.x,"y":frame.origin.y,"width":frame.size.width,"height":frame.size.height}))
    };
    serde_json::json!({"source":window(source),"cover":window(cover),"cover_above_source":matches!((source,cover),(Some((a,_,_)),Some((b,_,_))) if b<a),"overlap_ratio":ratio})
}

/// Live tests in one process run one at a time.
pub static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub fn enabled(test: &str) -> bool {
    if std::env::var(ENABLE_ENV).as_deref() == Ok("1") {
        return true;
    }
    eprintln!(
        "SKIPPED {test}: macOS live tests are off; set {ENABLE_ENV}=1 to run them (they launch a \
         small test app in the background and need the Accessibility and Screen Recording \
         permissions for the app that runs the tests)"
    );
    false
}

const INFO_PLIST: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key><string>dev.qracer.test-fixture</string>
  <key>CFBundleExecutable</key><string>QracerFixture</string>
  <key>CFBundleName</key><string>qracer fixture</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>1.0</string>
  <key>CFBundleVersion</key><string>1</string>
  <key>LSMinimumSystemVersion</key><string>14.0</string>
  <key>LSUIElement</key><true/>
  <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
"#;

/// The fixture `.app` around the cargo example `example` of the running
/// test's package (built by `cargo test` next to the test binary).
pub fn fixture_app(example: &str) -> PathBuf {
    let exe = std::env::current_exe().expect("test binary path");
    // target/<profile>/deps/<test> → target/<profile>
    let profile = exe
        .parent()
        .and_then(Path::parent)
        .expect("test binary in target/<profile>/deps");
    let binary = profile.join("examples").join(example);
    let hint = format!(
        "build it with `cargo build -p <this package> --example {example}` (a plain `cargo test` \
         builds it; `cargo test --test <name>` does not)"
    );
    assert!(
        binary.is_file(),
        "fixture binary {} is missing; {hint}",
        binary.display()
    );
    let source =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/macos/fixture-app.rs");
    let modified = |path: &Path| std::fs::metadata(path).and_then(|m| m.modified()).ok();
    if let (Some(source), Some(built)) = (modified(&source), modified(&binary)) {
        assert!(
            built >= source,
            "fixture binary {} is older than its source; {hint}",
            binary.display()
        );
    }
    let app = profile
        .join("qracer-macos-fixture")
        .join(format!("{example}.app"));
    let contents = app.join("Contents");
    std::fs::create_dir_all(contents.join("MacOS")).unwrap();
    let target = contents.join("MacOS").join(EXECUTABLE);
    let fresh = std::fs::read(&binary).unwrap();
    if std::fs::read(&target).ok().as_deref() != Some(fresh.as_slice()) {
        // Replace, never rewrite in place: a running copy keeps its file.
        let _ = std::fs::remove_file(&target);
        std::fs::write(&target, &fresh).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let plist = contents.join("Info.plist");
    if std::fs::read_to_string(&plist).ok().as_deref() != Some(INFO_PLIST) {
        std::fs::write(&plist, INFO_PLIST).unwrap();
    }
    app
}

/// Pid of the frontmost app, from `lsappinfo` (no permission needed).
pub fn frontmost_pid() -> Option<i32> {
    let front = Command::new("lsappinfo").arg("front").output().ok()?;
    let asn = String::from_utf8_lossy(&front.stdout).trim().to_owned();
    if asn.is_empty() {
        return None;
    }
    let info = Command::new("lsappinfo")
        .args(["info", "-only", "pid", &asn])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&info.stdout);
    // `"pid"=1234`, or `pid = 1234 ...` in a full record; not `ppid=`.
    text.match_indices("pid").find_map(|(at, _)| {
        let before = text[..at].chars().next_back();
        if before.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_') {
            return None;
        }
        let rest = text[at + 3..].trim_start_matches(['"', ' ']);
        let rest = rest.strip_prefix('=')?.trim_start();
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        digits.parse().ok().filter(|pid: &i32| *pid > 0)
    })
}

/// Pids of running copies of the fixture app at `app`.
pub fn fixture_pids(app: &Path) -> Vec<i32> {
    let pattern = app.join("Contents/MacOS").join(EXECUTABLE);
    let out = Command::new("pgrep")
        .arg("-f")
        .arg(pattern.as_os_str())
        .output()
        .expect("pgrep");
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.trim().parse().ok())
        .collect()
}

/// Waits until no copy of the fixture runs; returns the pids still left.
pub fn wait_no_fixture(app: &Path, limit: Duration) -> Vec<i32> {
    let deadline = Instant::now() + limit;
    loop {
        let left = fixture_pids(app);
        if left.is_empty() || Instant::now() >= deadline {
            return left;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Kills copies of the fixture a failed test left behind (only the
/// fixture, matched by its full executable path).
pub struct KillFixtureOnDrop(pub PathBuf);

impl Drop for KillFixtureOnDrop {
    fn drop(&mut self) {
        for pid in fixture_pids(&self.0) {
            let _ = Command::new("kill").arg("-9").arg(pid.to_string()).status();
        }
    }
}

/// Resident memory (KiB), Mach ports and threads of `pid`, from `ps` and
/// `top` (no permission needed).
pub fn resources(pid: i32) -> Option<(u64, u64, u64)> {
    let ps = Command::new("ps")
        .args(["-o", "rss=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    let rss = String::from_utf8_lossy(&ps.stdout).trim().parse().ok()?;
    let top = Command::new("top")
        .args([
            "-l",
            "1",
            "-pid",
            &pid.to_string(),
            "-stats",
            "pid,ports,th",
        ])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&top.stdout);
    let line = text
        .lines()
        .rev()
        .find(|l| l.split_whitespace().next() == Some(pid.to_string().as_str()))?;
    let mut fields = line.split_whitespace().skip(1);
    let number = |s: Option<&str>| -> Option<u64> {
        s?.trim_end_matches(['+', '-', '*'])
            .split('/')
            .next()?
            .parse()
            .ok()
    };
    let ports = number(fields.next())?;
    let threads = number(fields.next())?;
    Some((rss, ports, threads))
}
