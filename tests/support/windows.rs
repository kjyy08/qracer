//! Shared helpers of the Windows live tests (the adapter crate's and the
//! CLI's). Live tests run only with QRACER_WINDOWS_TESTS=1; otherwise they
//! print a SKIPPED line and pass.
//!
//! UI Automation needs an interactive desktop: run the tests from a
//! signed-in, unlocked session at the console or over Remote Desktop, not
//! from an SSH session, a service, a scheduled task without a desktop, or
//! a locked screen.
//!
//! The tests launch and close their own program: a small Win32 window
//! built as a cargo example (tests/fixtures/windows/fixture-app.rs). It is
//! shown without activation behind every other window. No other program is
//! touched, and the tests never send global input or switch the
//! foreground; they check that the foreground window's process did not
//! change.

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE, WAIT_TIMEOUT};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetGuiResources, GetProcessHandleCount, OpenProcess, PROCESS_NAME_WIN32,
    PROCESS_QUERY_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    PROCESS_TERMINATE, PROCESS_VM_READ, QueryFullProcessImageNameW, TerminateProcess,
    WaitForSingleObject,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetWindowThreadProcessId, SW_SHOWMINNOACTIVE, ShowWindow,
};

pub const ENABLE_ENV: &str = "QRACER_WINDOWS_TESTS";
pub const SOAK_ENV: &str = "QRACER_WINDOWS_SOAK";

/// Live tests in one process run one at a time.
pub static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub fn enabled(test: &str) -> bool {
    if std::env::var(ENABLE_ENV).as_deref() == Ok("1") {
        return true;
    }
    eprintln!(
        "SKIPPED {test}: Windows live tests are off; set {ENABLE_ENV}=1 to run them. They launch \
         a small test window behind your windows and need an interactive desktop: a signed-in, \
         unlocked session at the console or over Remote Desktop (not SSH, a service or a locked \
         screen), since UI Automation cannot reach windows otherwise"
    );
    false
}

pub fn soak_enabled(test: &str) -> bool {
    if std::env::var(SOAK_ENV).as_deref() == Ok("1") {
        return true;
    }
    eprintln!("SKIPPED {test}: set {SOAK_ENV}=1 as well (a heavy run of a few minutes)");
    false
}

/// The fixture program: the cargo example `example` of the running test's
/// package (built by `cargo test` next to the test binary).
pub fn fixture_exe(example: &str) -> PathBuf {
    let exe = std::env::current_exe().expect("test binary path");
    // target\<profile>\deps\<test>.exe → target\<profile>
    let profile = exe
        .parent()
        .and_then(Path::parent)
        .expect("test binary in target/<profile>/deps");
    let binary = profile.join("examples").join(format!("{example}.exe"));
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
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/windows/fixture-app.rs");
    let modified = |path: &Path| std::fs::metadata(path).and_then(|m| m.modified()).ok();
    if let (Some(source), Some(built)) = (modified(&source), modified(&binary)) {
        assert!(
            built >= source,
            "fixture binary {} is older than its source; {hint}",
            binary.display()
        );
    }
    std::fs::canonicalize(&binary)
        .map(|p| strip_verbatim(&p))
        .unwrap_or(binary)
}

/// `\\?\C:\x` → `C:\x` (canonicalize adds the prefix; images are reported
/// without it).
fn strip_verbatim(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    PathBuf::from(text.strip_prefix(r"\\?\").unwrap_or(&text).to_owned())
}

struct Owned(HANDLE);

impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: a handle this value owns.
        unsafe { CloseHandle(self.0) };
    }
}

fn open(pid: u32, access: u32) -> Option<Owned> {
    // SAFETY: plain call; a null result means failure.
    let handle = unsafe { OpenProcess(access, 0, pid) };
    (!handle.is_null()).then_some(Owned(handle))
}

fn image_of(pid: u32) -> Option<String> {
    let process = open(pid, PROCESS_QUERY_LIMITED_INFORMATION)?;
    let mut buffer = vec![0u16; 32_768];
    let mut len = buffer.len() as u32;
    // SAFETY: the buffer and its length match.
    let ok = unsafe {
        QueryFullProcessImageNameW(process.0, PROCESS_NAME_WIN32, buffer.as_mut_ptr(), &mut len)
    };
    (ok != 0).then(|| String::from_utf16_lossy(&buffer[..len as usize]))
}

/// Every process: (pid, thread count, exe file name).
fn processes() -> Vec<(u32, u32, String)> {
    let mut out = Vec::new();
    // SAFETY: a ToolHelp snapshot, walked and closed here.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return out;
        }
        let snapshot = Owned(snapshot);
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
        let mut more = Process32FirstW(snapshot.0, &mut entry) != 0;
        while more {
            let len = entry.szExeFile.iter().position(|c| *c == 0).unwrap_or(0);
            out.push((
                entry.th32ProcessID,
                entry.cntThreads,
                String::from_utf16_lossy(&entry.szExeFile[..len]),
            ));
            more = Process32NextW(snapshot.0, &mut entry) != 0;
        }
    }
    out
}

/// Pids of running copies of the fixture at `exe` (matched by full path).
pub fn fixture_pids(exe: &Path) -> Vec<u32> {
    let name = exe
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let full = exe.to_string_lossy().to_lowercase();
    processes()
        .into_iter()
        .filter(|(_, _, file)| file.to_lowercase() == name)
        .filter(|(pid, _, _)| image_of(*pid).is_some_and(|image| image.to_lowercase() == full))
        .map(|(pid, _, _)| pid)
        .collect()
}

/// Waits until no copy of the fixture runs; returns the pids still left.
pub fn wait_no_fixture(exe: &Path, limit: Duration) -> Vec<u32> {
    let deadline = Instant::now() + limit;
    loop {
        let left = fixture_pids(exe);
        if left.is_empty() || Instant::now() >= deadline {
            return left;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Ends one process (used for the fixture only).
pub fn kill(pid: u32) {
    if let Some(process) = open(pid, PROCESS_TERMINATE) {
        // SAFETY: a handle with terminate access.
        unsafe { TerminateProcess(process.0, 1) };
    }
}

/// Whether `pid` still runs.
pub fn alive(pid: u32) -> bool {
    match open(pid, PROCESS_SYNCHRONIZE) {
        Some(process) => {
            // SAFETY: a handle with synchronize access; a zero wait polls.
            let event = unsafe { WaitForSingleObject(process.0, 0) };
            event == WAIT_TIMEOUT
        }
        None => false,
    }
}

/// Minimizes a window of the fixture without activating anything.
pub fn minimize_without_activation(hwnd: u64) {
    // SAFETY: a window handle of the fixture; SW_SHOWMINNOACTIVE leaves
    // the foreground alone.
    unsafe { ShowWindow(hwnd as usize as _, SW_SHOWMINNOACTIVE) };
}

/// Kills copies of the fixture a failed test left behind (only the
/// fixture, matched by its full executable path).
pub struct KillFixtureOnDrop(pub PathBuf);

impl Drop for KillFixtureOnDrop {
    fn drop(&mut self) {
        for pid in fixture_pids(&self.0) {
            kill(pid);
        }
    }
}

/// The process of the foreground window (no window: `None`).
pub fn foreground_pid() -> Option<u32> {
    // SAFETY: plain calls.
    unsafe {
        let window = GetForegroundWindow();
        if window.is_null() {
            return None;
        }
        let mut pid = 0;
        GetWindowThreadProcessId(window, &mut pid);
        (pid != 0).then_some(pid)
    }
}

/// `pid 7388 (WindowsTerminal.exe)` for messages, or `none`.
pub fn describe(pid: Option<u32>) -> String {
    let Some(pid) = pid else {
        return "none".to_owned();
    };
    let name = processes()
        .into_iter()
        .find(|(p, _, _)| *p == pid)
        .map(|(_, _, file)| file)
        .unwrap_or_else(|| "exited".to_owned());
    format!("pid {pid} ({name})")
}

/// Panics unless the foreground process is still `front`, naming both
/// processes and the `step` after which it changed.
pub fn assert_foreground(front: Option<u32>, step: &str) {
    let now = foreground_pid();
    assert!(
        now == front,
        "the foreground changed {step}: it was {}, it is {}",
        describe(front),
        describe(now)
    );
}

/// Resource counts of one process.
#[derive(Debug, Clone, Copy)]
pub struct Resources {
    pub handles: u32,
    pub gdi: u32,
    pub user: u32,
    pub rss_kib: u64,
    pub threads: u32,
}

const GR_GDIOBJECTS: u32 = 0;
const GR_USEROBJECTS: u32 = 1;

fn resources_of(process: HANDLE, pid: u32) -> Option<Resources> {
    // SAFETY: a process handle with query (and VM read) access.
    unsafe {
        let mut handles = 0;
        if GetProcessHandleCount(process, &mut handles) == 0 {
            return None;
        }
        let mut memory: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
        memory.cb = size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        if K32GetProcessMemoryInfo(process, &mut memory, memory.cb) == 0 {
            return None;
        }
        let threads = processes()
            .into_iter()
            .find(|(p, _, _)| *p == pid)
            .map(|(_, threads, _)| threads)?;
        Some(Resources {
            handles,
            gdi: GetGuiResources(process, GR_GDIOBJECTS),
            user: GetGuiResources(process, GR_USEROBJECTS),
            rss_kib: memory.WorkingSetSize as u64 / 1024,
            threads,
        })
    }
}

/// Handles, GDI and USER objects, working set and threads of `pid`.
pub fn resources(pid: u32) -> Option<Resources> {
    let process = open(pid, PROCESS_QUERY_INFORMATION | PROCESS_VM_READ)?;
    resources_of(process.0, pid)
}

/// The same for the running test process (where an in-process adapter
/// lives).
pub fn own_resources() -> Option<Resources> {
    // SAFETY: the pseudo handle needs no closing.
    resources_of(unsafe { GetCurrentProcess() }, std::process::id())
}
