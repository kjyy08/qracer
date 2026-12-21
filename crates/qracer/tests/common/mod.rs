//! Helpers for CLI tests that start a daemon: every test gets its own
//! QRACER_HOME, and the daemon is stopped (or killed) when the helper drops.

#![allow(dead_code)]

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command as StdCommand, Output, Stdio};
use std::time::{Duration, Instant};

use assert_cmd::Command;
use serde_json::Value;
use sha2::{Digest, Sha256};

/// Longest run of one CLI command in a test. Far above any command's
/// normal time; it only turns a hang into a failure with the daemon's log.
pub const COMMAND_TIMEOUT: Duration = Duration::from_secs(120);
/// Longest wait for `daemon stop` when a test home is dropped (the client
/// itself waits up to 40 s for the daemon to exit).
const STOP_COMMAND_TIMEOUT: Duration = Duration::from_secs(60);

pub struct TestHome {
    dir: tempfile::TempDir,
    idle_secs: u64,
    /// `QRACER_HOME` as given to the CLI, relative to the working directory
    /// `dir`; `None` means `dir` itself, absolute.
    relative_home: Option<String>,
    /// Extra environment of every command (and so of the daemon it starts).
    env: Vec<(String, String)>,
}

impl TestHome {
    pub fn new() -> Self {
        TestHome::with_idle(60)
    }

    /// The home is a temp directory made private to the user, as qracer
    /// makes the homes it creates (see `qracer_daemon::private`), so it is
    /// trusted wherever the temp folder is (an elevated administrator's,
    /// one with inheritable ACEs of other programs).
    pub fn with_idle(idle_secs: u64) -> Self {
        let dir = tempfile::Builder::new()
            .prefix("qh")
            .tempdir()
            .expect("temp dir");
        qracer_daemon::private::restrict(dir.path()).expect("private temp home");
        TestHome {
            dir,
            idle_secs,
            relative_home: None,
            env: Vec::new(),
        }
    }

    /// Adds `name=value` to the environment of every command.
    pub fn with_env(mut self, name: &str, value: &str) -> Self {
        self.env.push((name.to_owned(), value.to_owned()));
        self
    }

    /// `logs/daemon.log` (the daemon's stdout and stderr).
    pub fn daemon_log(&self) -> String {
        std::fs::read_to_string(self.home().join("logs/daemon.log")).unwrap_or_default()
    }

    /// Commands run in the temp dir with `QRACER_HOME=<relative>`.
    pub fn relative(relative: &str) -> Self {
        let mut home = TestHome::new();
        home.relative_home = Some(relative.to_owned());
        home
    }

    /// The working directory of every command.
    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    /// Where the state lives (`QRACER_HOME` resolved against [`Self::path`]).
    pub fn home(&self) -> PathBuf {
        match &self.relative_home {
            Some(relative) => self.path().join(relative),
            None => self.path().to_path_buf(),
        }
    }

    pub fn std_command(&self) -> StdCommand {
        let mut command = StdCommand::new(env!("CARGO_BIN_EXE_qracer"));
        let home_env = match &self.relative_home {
            Some(relative) => PathBuf::from(relative),
            None => self.path().to_path_buf(),
        };
        command
            .env("QRACER_HOME", home_env)
            .env("QRACER_DAEMON_IDLE_SECS", self.idle_secs.to_string())
            .envs(self.env.iter().map(|(k, v)| (k, v)))
            .current_dir(self.path());
        command
    }

    pub fn cmd(&self) -> Command {
        Command::from_std(self.std_command())
    }

    /// Runs `qracer <args>` with stdout and stderr in files, so a process
    /// that inherited them (a daemon) cannot keep the test waiting for the
    /// end of a pipe, and kills it after `limit`. `None` on timeout.
    fn run(&self, args: &[&str], limit: Duration) -> Option<Output> {
        let out = tempfile::tempfile().expect("stdout file");
        let err = tempfile::tempfile().expect("stderr file");
        let mut child = self
            .std_command()
            .args(args)
            .stdin(Stdio::null())
            .stdout(out.try_clone().expect("stdout file"))
            .stderr(err.try_clone().expect("stderr file"))
            .spawn()
            .expect("qracer runs");
        let deadline = Instant::now() + limit;
        let status = loop {
            if let Some(status) = child.try_wait().expect("wait for qracer") {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let read = |mut file: std::fs::File| {
            let mut bytes = Vec::new();
            file.seek(SeekFrom::Start(0)).expect("rewind");
            file.read_to_end(&mut bytes).expect("read output");
            bytes
        };
        Some(Output {
            status,
            stdout: read(out),
            stderr: read(err),
        })
    }

    /// Runs `qracer --json <args>` and returns the exit code and parsed stdout.
    /// A command still running after [`COMMAND_TIMEOUT`] is killed and fails
    /// the test, with the daemon's log.
    pub fn json(&self, args: &[&str]) -> (i32, Value) {
        let mut full = vec!["--json"];
        full.extend_from_slice(args);
        let output = self.run(&full, COMMAND_TIMEOUT).unwrap_or_else(|| {
            panic!(
                "qracer {args:?} did not finish within {}s and was killed; daemon log:\n{}",
                COMMAND_TIMEOUT.as_secs(),
                self.daemon_log()
            )
        });
        let value: Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|e| {
            panic!(
                "stdout of {args:?} is not JSON ({e}): {}\nstderr: {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            )
        });
        (output.status.code().unwrap_or(-1), value)
    }

    /// Like [`Self::json`] but asserts success and returns `data`.
    pub fn ok(&self, args: &[&str]) -> Value {
        let (code, value) = self.json(args);
        assert_eq!(code, 0, "{args:?} failed: {value:#}");
        assert_eq!(value["ok"], true, "{value:#}");
        value["data"].clone()
    }

    /// Asserts failure with `exit` and error `code`; returns the error object.
    pub fn fails(&self, args: &[&str], exit: i32, code: &str) -> Value {
        let (actual, value) = self.json(args);
        assert_eq!(actual, exit, "{args:?}: {value:#}");
        assert_eq!(value["error"]["code"], code, "{args:?}: {value:#}");
        value["error"].clone()
    }

    pub fn daemon_pid(&self) -> Option<u32> {
        std::fs::read_to_string(self.home().join("run/daemon.lock"))
            .ok()?
            .trim()
            .parse()
            .ok()
    }

    /// Kills the daemon (SIGKILL, or TerminateProcess on Windows), so it
    /// cleans nothing up, and waits until it is gone. Returns its pid.
    pub fn kill_daemon(&self) -> u32 {
        let pid = self.daemon_pid().expect("a running daemon");
        kill(pid);
        assert!(
            wait_until(Duration::from_secs(5), || !pid_alive(pid)),
            "daemon {pid} survived being killed"
        );
        pid
    }

    /// The entries of `run/owned.json` (none if the file is missing).
    pub fn owned_entries(&self) -> Vec<Value> {
        let Ok(text) = std::fs::read(self.home().join("run/owned.json")) else {
            return Vec::new();
        };
        let ledger: Value = serde_json::from_slice(&text).expect("owned.json is JSON");
        ledger["entries"].as_array().cloned().unwrap_or_default()
    }

    /// Writes `$QRACER_HOME/config.toml` (mode 0600), creating the home.
    pub fn user_config(&self, text: &str) -> PathBuf {
        let path = self.home().join("config.toml");
        qracer_daemon::private::create_dir_all(&self.home()).unwrap();
        std::fs::write(&path, text).unwrap();
        qracer_daemon::private::restrict(&path).unwrap();
        path
    }

    pub fn prepare_fake(&self, target: &str) -> String {
        let data = self.ok(&["prepare", "--adapter", "fake", "--target", target]);
        data["session"].as_str().expect("session id").to_owned()
    }
}

impl Drop for TestHome {
    /// Stops the daemon this home started; kills it if it is still there 5 s
    /// after `daemon stop` returned or gave up.
    fn drop(&mut self) {
        let pid = self.daemon_pid();
        let _ = self.run(&["daemon", "stop"], STOP_COMMAND_TIMEOUT);
        if let Some(pid) = pid
            && !wait_until(Duration::from_secs(5), || !pid_alive(pid))
        {
            kill(pid);
            if !wait_until(Duration::from_secs(5), || !pid_alive(pid)) {
                eprintln!(
                    "daemon {pid} of {} survived being killed",
                    self.path().display()
                );
            }
        }
        if std::thread::panicking()
            && let Some(root) = std::env::var_os("QRACER_RECORDING_REPORT_DIR")
        {
            let out = PathBuf::from(root).join(format!(
                "failed-{}",
                self.path().file_name().unwrap().to_string_lossy()
            ));
            if let Err(error) = preserve_tree(&self.path().join("evidence"), &out) {
                eprintln!("could not retain failed recording evidence: {error}");
            }
        }
    }
}

fn preserve_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    qracer_daemon::private::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            preserve_tree(&entry.path(), &to.join(entry.file_name()))?;
        } else if entry.file_type()?.is_file() {
            std::fs::copy(entry.path(), to.join(entry.file_name()))?;
        }
    }
    Ok(())
}

/// Polls `condition` every 50 ms until it holds or `timeout` passes.
pub fn wait_until(timeout: Duration, mut condition: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if condition() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(unix)]
pub fn pid_alive(pid: u32) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
}

#[cfg(unix)]
fn kill(pid: u32) {
    // SAFETY: plain kill(2) on a PID this test started.
    unsafe {
        libc::kill(pid as libc::pid_t, libc::SIGKILL);
    }
}

/// Whether `pid` runs (has not exited).
#[cfg(windows)]
pub fn pid_alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };
    // SAFETY: plain OpenProcess; the handle is closed below.
    let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if handle.is_null() {
        return false;
    }
    // SAFETY: a process handle with SYNCHRONIZE access, closed once.
    unsafe {
        let running = WaitForSingleObject(handle, 0) == WAIT_TIMEOUT;
        CloseHandle(handle);
        running
    }
}

#[cfg(windows)]
fn kill(pid: u32) {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_TERMINATE, TerminateProcess};
    // SAFETY: plain calls on a PID this test started; the handle is closed.
    unsafe {
        let handle = OpenProcess(PROCESS_TERMINATE, 0, pid);
        if !handle.is_null() {
            TerminateProcess(handle, 1);
            CloseHandle(handle);
        }
    }
}

/// Recomputes every manifest entry and checks that no file is unlisted.
pub fn assert_manifest_matches(dir: &Path) {
    let manifest: Vec<Value> =
        serde_json::from_slice(&std::fs::read(dir.join("manifest.json")).unwrap()).unwrap();
    let mut listed: Vec<String> = Vec::new();
    for entry in &manifest {
        let rel = entry["path"].as_str().unwrap();
        let bytes = std::fs::read(dir.join(rel)).unwrap();
        assert_eq!(entry["bytes"], bytes.len(), "{rel}");
        let digest = Sha256::digest(&bytes);
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(entry["sha256"], hex, "{rel}");
        listed.push(rel.to_owned());
    }
    let mut on_disk = files_under(dir, dir);
    on_disk.retain(|f| f != "manifest.json");
    on_disk.sort();
    listed.sort();
    assert_eq!(on_disk, listed);
}

fn files_under(root: &Path, dir: &Path) -> Vec<String> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path: PathBuf = entry.unwrap().path();
        if path.is_dir() {
            found.extend(files_under(root, &path));
        } else {
            let rel = path.strip_prefix(root).unwrap();
            found.push(
                rel.components()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join("/"),
            );
        }
    }
    found
}

/// Parses `steps.jsonl`.
pub fn steps(dir: &Path) -> Vec<Value> {
    std::fs::read_to_string(dir.join("steps.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

pub fn retain_recording(home: &TestHome, evidence: &Path, name: &str, measurements: &Value) {
    if let Some(root) = std::env::var_os("QRACER_RECORDING_REPORT_DIR") {
        let out = PathBuf::from(root).join(format!(
            "{name}-{}",
            evidence.file_name().unwrap().to_string_lossy()
        ));
        qracer_daemon::private::create_dir_all(&out).unwrap();
        let mut pending = vec![(evidence.to_path_buf(), out.join("evidence"))];
        while let Some((from, to)) = pending.pop() {
            qracer_daemon::private::create_dir_all(&to).unwrap();
            for entry in std::fs::read_dir(from).unwrap() {
                let entry = entry.unwrap();
                if entry.file_type().unwrap().is_dir() {
                    pending.push((entry.path(), to.join(entry.file_name())));
                } else {
                    std::fs::copy(entry.path(), to.join(entry.file_name())).unwrap();
                }
            }
        }
        let export = home.ok(&[
            "record",
            "export",
            "--bundle",
            out.join("evidence").to_str().unwrap(),
            "--out",
            out.join("review").to_str().unwrap(),
        ]);
        std::fs::write(
            out.join("measurements.json"),
            serde_json::to_vec_pretty(measurements).unwrap(),
        )
        .unwrap();
        std::fs::write(
            out.join("export.json"),
            serde_json::to_vec_pretty(&export).unwrap(),
        )
        .unwrap();
        assert_manifest_matches(&out.join("evidence"));
    }
}

pub fn verify_recording_playback(home: &TestHome, evidence: &Path) {
    fn control(node: &Value, name: &str) -> Option<String> {
        if node["role"] == "button" && node["name"] == name {
            return node["ref"].as_str().map(str::to_owned);
        }
        node["children"]
            .as_array()?
            .iter()
            .find_map(|child| control(child, name))
    }
    let review = home.path().join("playback");
    home.ok(&[
        "record",
        "export",
        "--bundle",
        evidence.to_str().unwrap(),
        "--out",
        review.to_str().unwrap(),
    ]);
    let mut args = vec![
        "prepare".to_owned(),
        "--adapter".into(),
        "web".into(),
        "--target".into(),
        format!("file://{}", review.join("review.html").display()),
    ];
    if let Some(browser) = std::env::var_os("QRACER_TEST_BROWSER") {
        args.extend([
            "--browser-path".into(),
            browser.to_string_lossy().into_owned(),
        ]);
    }
    let viewer = home.ok(&args.iter().map(String::as_str).collect::<Vec<_>>());
    let v = viewer["session"].as_str().unwrap();
    home.ok(&[
        "wait",
        "--session",
        v,
        "--expect",
        "name~=영상 준비됨",
        "--within",
        "3000",
    ]);
    let mut results = Vec::new();
    let summary: Value =
        serde_json::from_slice(&std::fs::read(evidence.join("recordings/summary.json")).unwrap())
            .unwrap();
    let seconds = summary["playback_validation"]["duration_ms"]
        .as_f64()
        .unwrap()
        / 1000.0;
    for (button, expect) in [
        ("검토 영상 재생", "재생됨".to_owned()),
        (
            "중간 탐색",
            format!("탐색됨 {}.", (seconds / 2.0).floor() as u64),
        ),
        (
            "끝 탐색",
            format!("탐색됨 {}.", (seconds - 0.2).max(0.0).floor() as u64),
        ),
    ] {
        let snap = home.ok(&["snapshot", "--session", v]);
        let button_ref =
            control(&snap["root"], button).unwrap_or_else(|| panic!("no playback button {button}"));
        let result = home.ok(&[
            "act",
            "--session",
            v,
            "--ref",
            &button_ref,
            "--op",
            "press",
            "--expect",
            &format!("name~={expect}"),
            "--within",
            "3000",
        ]);
        results.push(serde_json::json!({"control":button, "verification":result["verification"]}));
    }
    let shot = home.ok(&["shot", "--session", v]);
    home.ok(&["cleanup", "--session", v]);
    if let Some(root) = std::env::var_os("QRACER_RECORDING_REPORT_DIR") {
        let out = PathBuf::from(root).join(format!(
            "playback-{}",
            evidence.file_name().unwrap().to_string_lossy()
        ));
        qracer_daemon::private::create_dir_all(&out).unwrap();
        let source = PathBuf::from(viewer["evidence_dir"].as_str().unwrap());
        for entry in std::fs::read_dir(source.join("shots")).unwrap() {
            let entry = entry.unwrap();
            if entry.path().extension().is_some_and(|ext| ext == "png") {
                std::fs::copy(entry.path(), out.join(entry.file_name())).unwrap();
            }
        }
        std::fs::copy(source.join("steps.jsonl"), out.join("steps.jsonl")).unwrap();
        std::fs::write(
            out.join("playback.json"),
            serde_json::to_vec_pretty(&serde_json::json!({"results":results, "shot":shot["id"]}))
                .unwrap(),
        )
        .unwrap();
    }
}

pub fn cover_pattern_counts(input: &Path) -> Value {
    let probe = StdCommand::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=width,height",
            "-of",
            "json",
        ])
        .arg(input)
        .output()
        .unwrap();
    assert!(probe.status.success());
    let data: Value = serde_json::from_slice(&probe.stdout).unwrap();
    let bytes = data["streams"][0]["width"].as_u64().unwrap()
        * data["streams"][0]["height"].as_u64().unwrap()
        * 3;
    assert!(bytes > 0 && bytes <= 1280 * 1280 * 3);
    let mut child = StdCommand::new("ffmpeg")
        .args(["-v", "error", "-nostdin", "-threads", "1", "-i"])
        .arg(input)
        .args([
            "-threads", "1", "-pix_fmt", "rgb24", "-f", "rawvideo", "pipe:1",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut reader = child.stdout.take().unwrap();
    let mut frame = vec![0; bytes as usize];
    let (mut frames, mut leak_frames, mut max_green, mut max_magenta) = (0, 0, 0, 0);
    loop {
        match reader.read_exact(&mut frame) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(error) => panic!("cannot decode pattern proof: {error}"),
        }
        let (mut green, mut magenta) = (0, 0);
        for rgb in frame.chunks_exact(3) {
            green += usize::from(rgb[1] > 190 && rgb[0] < 90 && rgb[2] < 90);
            magenta += usize::from(rgb[0] > 190 && rgb[2] > 190 && rgb[1] < 90);
        }
        frames += 1;
        leak_frames += usize::from(green > 64 && magenta > 64);
        max_green = max_green.max(green);
        max_magenta = max_magenta.max(magenta);
    }
    assert!(child.wait().unwrap().success());
    assert!(frames > 0);
    serde_json::json!({"frames":frames, "pattern_frames":leak_frames, "max_green_pixels":max_green, "max_magenta_pixels":max_magenta})
}

#[cfg(unix)]
pub fn recording_resources(home: &TestHome) -> Value {
    let Some(daemon) = home.daemon_pid() else {
        return Value::Null;
    };
    let children = StdCommand::new("pgrep")
        .args(["-P", &daemon.to_string()])
        .output()
        .unwrap();
    let pids = std::iter::once(daemon.to_string())
        .chain(
            String::from_utf8_lossy(&children.stdout)
                .split_whitespace()
                .map(str::to_owned)
                .collect::<Vec<_>>(),
        )
        .collect::<Vec<_>>()
        .join(",");
    let output = StdCommand::new("ps")
        .args(["-p", &pids, "-o", "pid=,pcpu=,rss="])
        .output()
        .unwrap();
    serde_json::json!({"scope":"daemon_and_direct_children", "columns":["pid", "lifetime_cpu_percent", "rss_kib"], "values":String::from_utf8_lossy(&output.stdout)})
}
