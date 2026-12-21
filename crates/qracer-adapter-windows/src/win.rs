//! Win32 calls of the adapter that do not involve COM: the windows of a
//! process, the foreground, processes (open, creation time, image path,
//! integrity level, launch, close), the input desktop, posted keyboard
//! messages and `SendInput` clicks. Everything here runs on the session's
//! UIA thread, which is per-monitor DPI aware, so every coordinate is in
//! physical screen pixels like UIA's.

use std::ffi::c_void;
use std::path::Path;
use std::time::{Duration, Instant};

use qracer_core::{Error, Result};
use serde_json::json;
use windows::Win32::Foundation::{
    CloseHandle, FILETIME, HANDLE, HWND, LPARAM, POINT, RECT, STILL_ACTIVE, WAIT_OBJECT_0, WPARAM,
};
use windows::Win32::Graphics::Dwm::{
    DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute,
};
use windows::Win32::Security::{
    GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TOKEN_MANDATORY_LABEL,
    TOKEN_QUERY, TokenIntegrityLevel,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS, GetUserObjectInformationW,
    OpenInputDesktop, UOI_NAME,
};
use windows::Win32::System::Threading::{
    CreateProcessW, GetCurrentProcess, GetExitCodeProcess, GetProcessTimes, OpenProcess,
    OpenProcessToken, PROCESS_ACCESS_RIGHTS, PROCESS_CREATION_FLAGS, PROCESS_INFORMATION,
    PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    STARTF_USESHOWWINDOW, STARTUPINFOW, TerminateProcess, WaitForSingleObject,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetLastInputInfo, INPUT, INPUT_0, INPUT_MOUSE, LASTINPUTINFO, MOUSEEVENTF_ABSOLUTE,
    MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MOVE,
    MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL,
    MOUSEINPUT, SendInput,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GA_ROOT, GetAncestor, GetClassNameW, GetCursorPos, GetForegroundWindow,
    GetSystemMetrics, GetWindowRect, GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindow,
    IsWindowVisible, PostMessageW, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_REMOTESESSION,
    SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SPI_GETFOREGROUNDLOCKTIMEOUT, SW_SHOWNOACTIVATE,
    SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SetCursorPos, SetForegroundWindow, SystemParametersInfoW,
    WM_CHAR, WM_CLOSE, WM_KEYDOWN, WM_KEYUP, WindowFromPoint,
};
use windows::core::{BOOL, PCWSTR, PWSTR};

use crate::identity::ProcessStamp;
use crate::keys::{self, KeyStroke};
use crate::policy::{self, InputDesktop, MouseButton, MouseStep};

/// A kernel handle closed on drop.
pub struct Handle(pub HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: the handle is owned by this value and closed once.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

// SAFETY: a process handle may be used and closed from any thread.
unsafe impl Send for Handle {}
// SAFETY: the kernel calls made through a shared reference (waiting,
// querying, terminating) are thread safe.
unsafe impl Sync for Handle {}

pub fn hwnd_value(hwnd: HWND) -> u64 {
    hwnd.0 as usize as u64
}

pub fn hwnd_from(value: u64) -> HWND {
    HWND(value as usize as *mut c_void)
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

/// A visible top-level window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Window {
    pub hwnd: u64,
    pub pid: u32,
    pub title: String,
}

unsafe extern "system" fn collect(hwnd: HWND, lparam: LPARAM) -> BOOL {
    // SAFETY: `lparam` is the &mut Vec<HWND> handed to EnumWindows below,
    // alive for the whole enumeration.
    let list = unsafe { &mut *(lparam.0 as *mut Vec<HWND>) };
    list.push(hwnd);
    BOOL(1)
}

pub fn window_pid(hwnd: HWND) -> Option<u32> {
    let mut pid = 0u32;
    // SAFETY: a window handle (possibly stale: then 0 is returned) and an
    // out pointer.
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    (pid != 0).then_some(pid)
}

pub fn window_title(hwnd: HWND) -> String {
    let mut buffer = [0u16; 512];
    // SAFETY: a window handle and a buffer of the given length.
    let len = unsafe { GetWindowTextW(hwnd, &mut buffer) };
    String::from_utf16_lossy(&buffer[..len.max(0) as usize])
}

/// The window class name (`ConsoleWindowClass`, `#32770`, ...).
pub fn class_name(hwnd: u64) -> String {
    let mut buffer = [0u16; 256];
    // SAFETY: a window handle and a buffer of the given length.
    let len = unsafe { GetClassNameW(hwnd_from(hwnd), &mut buffer) };
    String::from_utf16_lossy(&buffer[..len.max(0) as usize])
}

pub fn is_visible(hwnd: u64) -> bool {
    // SAFETY: plain query.
    unsafe { IsWindowVisible(hwnd_from(hwnd)) }.as_bool()
}

/// `{pid, image}` of a process, for diagnostics (`image`: the file name).
pub fn describe_pid(pid: Option<u32>) -> serde_json::Value {
    let image = pid.and_then(image_path).map(|path| {
        path.rsplit(['\\', '/'])
            .next()
            .unwrap_or_default()
            .to_owned()
    });
    json!({"pid": pid, "image": image})
}

/// Milliseconds since the last keyboard or mouse input in this session.
pub fn input_idle_ms() -> Option<u32> {
    let mut info = LASTINPUTINFO {
        cbSize: size_of::<LASTINPUTINFO>() as u32,
        dwTime: 0,
    };
    // SAFETY: a LASTINPUTINFO with its size set.
    if !unsafe { GetLastInputInfo(&mut info) }.as_bool() {
        return None;
    }
    // SAFETY: plain query.
    let now = unsafe { windows::Win32::System::SystemInformation::GetTickCount() };
    Some(now.wrapping_sub(info.dwTime))
}

/// How long after the last input Windows lets any process take the
/// foreground (`ForegroundLockTimeout`), in milliseconds.
pub fn foreground_lock_timeout_ms() -> Option<u32> {
    let mut value = 0u32;
    // SAFETY: SPI_GETFOREGROUNDLOCKTIMEOUT writes one u32.
    unsafe {
        SystemParametersInfoW(
            SPI_GETFOREGROUNDLOCKTIMEOUT,
            0,
            Some((&raw mut value).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    }
    .ok()?;
    Some(value)
}

/// Hidden by DWM: a window of another virtual desktop, or a suspended
/// Store app.
fn cloaked(hwnd: HWND) -> bool {
    let mut value = 0u32;
    // SAFETY: a window handle and a u32 buffer of the given size.
    let read = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&raw mut value).cast(),
            size_of::<u32>() as u32,
        )
    };
    read.is_ok() && value != 0
}

/// Visible, uncloaked top-level windows with an area (of `pid` if given),
/// front to back. A window without area is skipped: the pseudo console
/// window a console program gets (0x0 at 0,0) is one, and it is nothing to
/// read or capture.
pub fn top_windows(pid: Option<u32>) -> Vec<Window> {
    let mut all: Vec<HWND> = Vec::new();
    // SAFETY: the callback only pushes into `all`, which outlives the call.
    let _ = unsafe { EnumWindows(Some(collect), LPARAM((&raw mut all) as isize)) };
    all.into_iter()
        // SAFETY: plain queries on window handles.
        .filter(|hwnd| unsafe { IsWindowVisible(*hwnd) }.as_bool() && !cloaked(*hwnd))
        .filter(|hwnd| {
            window_rect(hwnd_value(*hwnd))
                .is_some_and(|r| crate::policy::has_area((r.left, r.top, r.right, r.bottom)))
        })
        .filter_map(|hwnd| {
            let owner = window_pid(hwnd)?;
            (pid.is_none() || pid == Some(owner)).then(|| Window {
                hwnd: hwnd_value(hwnd),
                pid: owner,
                title: window_title(hwnd),
            })
        })
        .collect()
}

/// How many visible, uncloaked, non-minimized top-level windows of other
/// processes lie above `hwnd` in z-order and overlap `frame`. A screen crop
/// of `frame` would show their content.
pub fn others_above(hwnd: u64, frame: &RECT) -> usize {
    // Whatever cannot be read counts as covering the window: a screen crop
    // must never show another program.
    let mut all: Vec<HWND> = Vec::new();
    // SAFETY: the callback only pushes into `all`, which outlives the call.
    if unsafe { EnumWindows(Some(collect), LPARAM((&raw mut all) as isize)) }.is_err() {
        return all.len().max(1);
    }
    let Some(position) = all.iter().position(|w| hwnd_value(*w) == hwnd) else {
        // Not a top-level window any more: treat everything as above it.
        return all.len().max(1);
    };
    let Some(owner) = window_pid(hwnd_from(hwnd)) else {
        return position.max(1);
    };
    let target = (frame.left, frame.top, frame.right, frame.bottom);
    all[..position]
        .iter()
        .filter(|w| {
            // SAFETY: plain queries on window handles.
            unsafe { IsWindowVisible(**w) }.as_bool()
                && !unsafe { IsIconic(**w) }.as_bool()
                && !cloaked(**w)
        })
        .filter(|w| window_pid(**w) != Some(owner))
        .filter(|w| {
            frame_rect(hwnd_value(**w)).is_none_or(|r| {
                crate::policy::rects_overlap(target, (r.left, r.top, r.right, r.bottom))
            })
        })
        .count()
}

pub fn is_window(hwnd: u64) -> bool {
    // SAFETY: plain query; any value is accepted.
    unsafe { IsWindow(Some(hwnd_from(hwnd))) }.as_bool()
}

pub fn is_minimized(hwnd: u64) -> bool {
    // SAFETY: plain query.
    unsafe { IsIconic(hwnd_from(hwnd)) }.as_bool()
}

/// The visible frame of a window: DWM's extended frame bounds (without the
/// invisible resize borders), else the window rectangle.
pub fn frame_rect(hwnd: u64) -> Option<RECT> {
    let hwnd = hwnd_from(hwnd);
    let mut rect = RECT::default();
    // SAFETY: a window handle and a RECT buffer of the given size.
    let dwm = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&raw mut rect).cast(),
            size_of::<RECT>() as u32,
        )
    };
    // DWM can answer with an empty rectangle (seen for a window just shown,
    // on a remote session); the window rectangle is then the better answer.
    if dwm.is_ok() && rect.right > rect.left && rect.bottom > rect.top {
        return Some(rect);
    }
    // SAFETY: as above.
    unsafe { GetWindowRect(hwnd, &mut rect) }.ok()?;
    Some(rect)
}

/// Whether this session is a remote desktop session.
pub fn remote_session() -> bool {
    // SAFETY: plain query.
    unsafe { GetSystemMetrics(SM_REMOTESESSION) != 0 }
}

/// The full window rectangle (what PrintWindow renders).
pub fn window_rect(hwnd: u64) -> Option<RECT> {
    let mut rect = RECT::default();
    // SAFETY: a window handle and a RECT buffer.
    unsafe { GetWindowRect(hwnd_from(hwnd), &mut rect) }.ok()?;
    Some(rect)
}

pub fn dpi(hwnd: u64) -> u32 {
    // SAFETY: plain query; 0 for an invalid window.
    unsafe { windows::Win32::UI::HiDpi::GetDpiForWindow(hwnd_from(hwnd)) }
}

pub fn foreground_window() -> Option<u64> {
    // SAFETY: plain query.
    let hwnd = unsafe { GetForegroundWindow() };
    (!hwnd.0.is_null()).then(|| hwnd_value(hwnd))
}

pub fn foreground_pid() -> Option<u32> {
    foreground_window().and_then(|hwnd| window_pid(hwnd_from(hwnd)))
}

/// The top-level window at a screen point.
pub fn root_at(x: i32, y: i32) -> Option<u64> {
    // SAFETY: plain queries.
    let hwnd = unsafe { WindowFromPoint(POINT { x, y }) };
    if hwnd.0.is_null() {
        return None;
    }
    // SAFETY: as above.
    let root = unsafe { GetAncestor(hwnd, GA_ROOT) };
    (!root.0.is_null()).then(|| hwnd_value(root))
}

pub fn root_of(hwnd: u64) -> u64 {
    // SAFETY: plain query.
    let root = unsafe { GetAncestor(hwnd_from(hwnd), GA_ROOT) };
    if root.0.is_null() {
        hwnd
    } else {
        hwnd_value(root)
    }
}

/// `SetForegroundWindow`; Windows refuses it to a process that is not in
/// the foreground itself, so the result is checked by the caller.
pub fn set_foreground(hwnd: u64) -> bool {
    // SAFETY: plain call on a window handle.
    unsafe { SetForegroundWindow(hwnd_from(hwnd)) }.as_bool()
}

// --- processes -----------------------------------------------------------

pub fn open(pid: u32, access: PROCESS_ACCESS_RIGHTS) -> Option<Handle> {
    // SAFETY: plain OpenProcess; the handle is owned by `Handle`.
    unsafe { OpenProcess(access, false, pid) }.ok().map(Handle)
}

/// Creation time of a process that has not exited.
pub fn created(process: &Handle) -> Option<u64> {
    let mut code = 0u32;
    // SAFETY: a process handle with query access and an out pointer.
    unsafe { GetExitCodeProcess(process.0, &mut code) }.ok()?;
    if code == STILL_ACTIVE.0 as u32 {
        let (mut created, mut exited, mut kernel, mut user) = (
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
        );
        // SAFETY: a process handle with query access and four out pointers.
        unsafe { GetProcessTimes(process.0, &mut created, &mut exited, &mut kernel, &mut user) }
            .ok()?;
        return Some(u64::from(created.dwHighDateTime) << 32 | u64::from(created.dwLowDateTime));
    }
    None
}

pub fn stamp(pid: u32) -> Option<ProcessStamp> {
    let process = open(pid, PROCESS_QUERY_LIMITED_INFORMATION)?;
    created(&process).map(|created| ProcessStamp { pid, created })
}

pub fn current_created(pid: u32) -> Option<u64> {
    stamp(pid).map(|s| s.created)
}

pub fn image_path(pid: u32) -> Option<String> {
    let process = open(pid, PROCESS_QUERY_LIMITED_INFORMATION)?;
    let mut buffer = vec![0u16; 32_768];
    let mut len = buffer.len() as u32;
    // SAFETY: a process handle with query access and a buffer of `len`
    // units; `len` receives the units written.
    unsafe {
        QueryFullProcessImageNameW(
            process.0,
            PROCESS_NAME_WIN32,
            PWSTR(buffer.as_mut_ptr()),
            &mut len,
        )
    }
    .ok()?;
    Some(String::from_utf16_lossy(&buffer[..len as usize]))
}

fn token_integrity(process: HANDLE) -> Option<u32> {
    let mut token = HANDLE::default();
    // SAFETY: a process handle with query access and an out handle, owned
    // by `Handle` below.
    unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) }.ok()?;
    let token = Handle(token);
    let mut needed = 0u32;
    // SAFETY: a size query with no buffer; it fails and sets `needed`.
    let _ = unsafe { GetTokenInformation(token.0, TokenIntegrityLevel, None, 0, &mut needed) };
    if needed == 0 {
        return None;
    }
    // u64 elements keep the TOKEN_MANDATORY_LABEL (pointer first) aligned.
    let mut buffer = vec![0u64; (needed as usize).div_ceil(8)];
    // SAFETY: a token with query access and a buffer of `needed` bytes.
    unsafe {
        GetTokenInformation(
            token.0,
            TokenIntegrityLevel,
            Some(buffer.as_mut_ptr().cast()),
            needed,
            &mut needed,
        )
    }
    .ok()?;
    // SAFETY: the buffer holds a TOKEN_MANDATORY_LABEL whose SID points
    // into the buffer; GetSidSubAuthority* read that SID.
    unsafe {
        let label = &*(buffer.as_ptr() as *const TOKEN_MANDATORY_LABEL);
        let sid = label.Label.Sid;
        let count = *GetSidSubAuthorityCount(sid);
        if count == 0 {
            return None;
        }
        Some(*GetSidSubAuthority(sid, u32::from(count) - 1))
    }
}

/// The mandatory integrity level of `pid`; `None` if it cannot be read.
pub fn integrity(pid: u32) -> Option<u32> {
    let process = open(pid, PROCESS_QUERY_LIMITED_INFORMATION)?;
    token_integrity(process.0)
}

pub fn own_integrity() -> Option<u32> {
    // SAFETY: the pseudo handle of this process needs no closing.
    token_integrity(unsafe { GetCurrentProcess() })
}

/// Pids of running processes whose image is `exe`.
pub fn pids_with_image(exe: &Path) -> Vec<u32> {
    let wanted = exe.to_string_lossy();
    let name = exe
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    // SAFETY: plain snapshot; the handle is owned by `Handle`.
    let Ok(snapshot) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
        return Vec::new();
    };
    let snapshot = Handle(snapshot);
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut pids = Vec::new();
    // SAFETY: a process snapshot and an entry with dwSize set.
    let mut more = unsafe { Process32FirstW(snapshot.0, &mut entry) }.is_ok();
    while more {
        let len = entry
            .szExeFile
            .iter()
            .position(|c| *c == 0)
            .unwrap_or(entry.szExeFile.len());
        let file = String::from_utf16_lossy(&entry.szExeFile[..len]).to_lowercase();
        if file == name
            && image_path(entry.th32ProcessID)
                .is_some_and(|path| crate::identity::same_image(&path, &wanted))
        {
            pids.push(entry.th32ProcessID);
        }
        // SAFETY: as above.
        more = unsafe { Process32NextW(snapshot.0, &mut entry) }.is_ok();
    }
    pids
}

/// Which desktop receives input now.
pub fn input_desktop() -> (InputDesktop, Option<String>) {
    // SAFETY: plain call; the handle is closed below.
    let Ok(desktop) =
        (unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS) })
    else {
        return (InputDesktop::Unavailable, None);
    };
    let mut buffer = [0u16; 256];
    let mut needed = 0u32;
    // SAFETY: a desktop handle and a buffer of the given size in bytes.
    let named = unsafe {
        GetUserObjectInformationW(
            HANDLE(desktop.0),
            UOI_NAME,
            Some(buffer.as_mut_ptr().cast()),
            (buffer.len() * 2) as u32,
            Some(&mut needed),
        )
    };
    // SAFETY: the handle from OpenInputDesktop, closed once.
    unsafe {
        let _ = CloseDesktop(desktop);
    }
    if named.is_err() {
        return (InputDesktop::Other, None);
    }
    let len = buffer.iter().position(|c| *c == 0).unwrap_or(buffer.len());
    let name = String::from_utf16_lossy(&buffer[..len]);
    if name.eq_ignore_ascii_case("Default") {
        (InputDesktop::Default, Some(name))
    } else {
        (InputDesktop::Other, Some(name))
    }
}

/// A process this adapter started.
pub struct Launched {
    pub stamp: ProcessStamp,
    pub process: Handle,
}

/// Starts `exe` with `args` (no shell), its first window shown without
/// activation. It is not put in a job: after a daemon crash the next daemon
/// ends it through `run/owned.json`.
pub fn launch(exe: &Path, args: &[String]) -> Result<Launched> {
    let program = exe.to_string_lossy().into_owned();
    let mut line = wide(&crate::cmdline::command_line(&program, args));
    let application = wide(&program);
    let startup = STARTUPINFOW {
        cb: size_of::<STARTUPINFOW>() as u32,
        dwFlags: STARTF_USESHOWWINDOW,
        wShowWindow: SW_SHOWNOACTIVATE.0 as u16,
        ..Default::default()
    };
    let mut info = PROCESS_INFORMATION::default();
    // SAFETY: NUL-terminated application name and a mutable command line
    // that outlive the call; the returned handles are owned below.
    unsafe {
        CreateProcessW(
            PCWSTR(application.as_ptr()),
            Some(PWSTR(line.as_mut_ptr())),
            None,
            None,
            false,
            PROCESS_CREATION_FLAGS(0),
            None,
            PCWSTR::null(),
            &startup,
            &mut info,
        )
    }
    .map_err(|e| {
        Error::adapter_failed(format!("cannot start {program}: {e}")).with_details(
            json!({"reason": "launch_failed", "hresult": format!("0x{:08X}", e.code().0 as u32)}),
        )
    })?;
    drop(Handle(info.hThread));
    let process = Handle(info.hProcess);
    let created = created(&process).ok_or_else(|| {
        Error::adapter_failed(format!("{program} exited at once"))
            .with_details(json!({"reason": "launcher_exited"}))
    })?;
    Ok(Launched {
        stamp: ProcessStamp {
            pid: info.dwProcessId,
            created,
        },
        process,
    })
}

/// Waits up to `limit` for a process to exit.
pub fn wait_exit(process: &Handle, limit: Duration) -> bool {
    let ms = limit.as_millis().min(u128::from(u32::MAX - 1)) as u32;
    // SAFETY: a process handle with SYNCHRONIZE access.
    let event = unsafe { WaitForSingleObject(process.0, ms) };
    event == WAIT_OBJECT_0
}

/// Asks the windows of `pid` to close (WM_CLOSE); returns how many.
pub fn close_windows(pid: u32) -> usize {
    let windows = top_windows(Some(pid));
    for window in &windows {
        // SAFETY: posting a message to a window handle.
        let _ =
            unsafe { PostMessageW(Some(hwnd_from(window.hwnd)), WM_CLOSE, WPARAM(0), LPARAM(0)) };
    }
    windows.len()
}

pub fn terminate(process: &Handle) -> bool {
    // SAFETY: a process handle with terminate access.
    unsafe { TerminateProcess(process.0, 1) }.is_ok()
}

/// Waits until `pid` shows a visible window, the process exits, or `limit`
/// passes.
pub fn wait_for_window(launched: &Launched, limit: Duration) -> Result<Vec<Window>> {
    let deadline = Instant::now() + limit;
    loop {
        let windows = top_windows(Some(launched.stamp.pid));
        if !windows.is_empty() {
            return Ok(windows);
        }
        if wait_exit(&launched.process, Duration::ZERO) {
            return Err(Error::adapter_failed(format!(
                "the launched process {} exited without showing a window; programs that hand \
                 off to another process (Store apps among them) cannot be launched this way, \
                 attach with pid= or window= instead",
                launched.stamp.pid
            ))
            .with_details(json!({"reason": "launcher_exited"})));
        }
        if Instant::now() >= deadline {
            return Err(Error::new(
                qracer_core::ErrorCode::Timeout,
                format!(
                    "the launched process {} showed no window within {} ms",
                    launched.stamp.pid,
                    limit.as_millis()
                ),
            )
            .with_details(json!({"reason": "no_window"})));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

// --- input ---------------------------------------------------------------

fn post(hwnd: u64, message: u32, wparam: usize, lparam: isize) -> Result<()> {
    // SAFETY: posting a message to a window handle.
    unsafe {
        PostMessageW(
            Some(hwnd_from(hwnd)),
            message,
            WPARAM(wparam),
            LPARAM(lparam),
        )
    }
    .map_err(|e| {
        Error::adapter_failed(format!("cannot post to window 0x{hwnd:X}: {e}"))
            .with_details(json!({"reason": "post_failed"}))
    })
}

/// WM_CHAR for every UTF-16 unit of `text`.
pub fn post_text(hwnd: u64, text: &str) -> Result<usize> {
    let units = keys::char_units(text);
    for unit in &units {
        post(hwnd, WM_CHAR, usize::from(*unit), 1)?;
    }
    Ok(units.len())
}

pub fn post_key(hwnd: u64, key: &KeyStroke) -> Result<()> {
    match key {
        KeyStroke::Char(c) => post_text(hwnd, &c.to_string()).map(|_| ()),
        KeyStroke::Virtual { vk, scan, extended } => {
            post(
                hwnd,
                WM_KEYDOWN,
                usize::from(*vk),
                keys::key_lparam(*scan, *extended, false),
            )?;
            post(
                hwnd,
                WM_KEYUP,
                usize::from(*vk),
                keys::key_lparam(*scan, *extended, true),
            )
        }
    }
}

pub fn cursor_pos() -> Option<(i32, i32)> {
    let mut point = POINT::default();
    unsafe { GetCursorPos(&mut point) }.ok()?;
    Some((point.x, point.y))
}

pub fn set_cursor_pos((x, y): (i32, i32)) -> bool {
    unsafe { SetCursorPos(x, y) }.is_ok()
}

fn virtual_screen() -> (i32, i32, i32, i32) {
    // SAFETY: plain metrics queries.
    unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1),
            GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1),
        )
    }
}

pub fn send_mouse(steps: &[MouseStep]) -> u32 {
    let screen = virtual_screen();
    let mut last = (0, 0);
    let inputs: Vec<INPUT> = steps
        .iter()
        .map(|step| {
            let (flags, data) = match *step {
                MouseStep::Move { x, y } => {
                    last = policy::absolute((x, y), screen);
                    (MOUSEEVENTF_MOVE, 0)
                }
                MouseStep::Down(MouseButton::Left) => (MOUSEEVENTF_LEFTDOWN, 0),
                MouseStep::Up(MouseButton::Left) => (MOUSEEVENTF_LEFTUP, 0),
                MouseStep::Down(MouseButton::Right) => (MOUSEEVENTF_RIGHTDOWN, 0),
                MouseStep::Up(MouseButton::Right) => (MOUSEEVENTF_RIGHTUP, 0),
                MouseStep::Wheel { horizontal, amount } => (
                    if horizontal {
                        MOUSEEVENTF_HWHEEL
                    } else {
                        MOUSEEVENTF_WHEEL
                    },
                    amount as u32,
                ),
            };
            INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: last.0,
                        dy: last.1,
                        mouseData: data,
                        dwFlags: flags | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                        ..Default::default()
                    },
                },
            }
        })
        .collect();
    unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::integrity;

    /// Reads this process's integrity label through an aligned buffer (a
    /// misaligned read panics in debug builds).
    #[test]
    fn own_integrity_level_is_read() {
        let level = own_integrity().expect("integrity level of this process");
        assert!(
            (integrity::LOW..=integrity::SYSTEM).contains(&level),
            "0x{level:X}"
        );
        assert_eq!(integrity(std::process::id()), Some(level));
    }
}
