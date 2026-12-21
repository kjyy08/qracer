//! A small Win32 program for the Windows adapter's live tests, built as a
//! cargo example (see tests/support/windows.rs). It uses only the classic
//! USER controls and one common control (a trackbar), so UI Automation reaches it through the built-in Win32
//! proxies. Its window is shown without activation and put behind every
//! other window; it never takes the foreground itself.
//!
//! Controls: a static "Items: N" and a button "Add item" that counts into
//! it, a static "Title" followed by an edit, a checkbox "Done", a combo box
//! "Color" (Red, Green, Blue), a trackbar "Level" (0 to 10, at 5), a list
//! box "Size" (Small, Medium, Large; Small selected) whose items stay in the
//! UIA tree (a collapsed combo box's list is a hidden window, so its items
//! are not there until it opens), and a button "Remove me" that removes
//! itself when pressed.
//!
//! The edit "Title" also drives the program, so the tests need no button
//! press (a classic Win32 button activates its window when UIA presses it,
//! so `press` needs `--allow-foreground`, which the tests never pass):
//! when its text becomes exactly `remove`, the button "Remove me" is
//! removed; when it becomes exactly `hang`, the UI thread blocks for
//! `--hang-ms` (default 15000) inside the edit's change notification, so
//! the tests can check how a hung program is handled.
//!
//! Arguments: `--title <text>` (default "qracer fixture"), `--hang-ms <n>`,
//! `--exit-after-secs <n>` (default 600: the program closes itself after
//! that long, so a test run that is killed leaves nothing behind for long).
//! It closes on WM_CLOSE and never writes files.
//!
//! It is a GUI program (windows subsystem): as a console program it got a
//! console window of its own when the daemon (which has no console) started
//! it, and that window took the foreground and was picked as its window.

#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
mod app {
    use std::ptr::null_mut;
    use std::sync::atomic::{AtomicPtr, AtomicU32, Ordering};

    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::Graphics::Gdi::{COLOR_WINDOW, HBRUSH};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::System::Threading::Sleep;
    use windows_sys::Win32::UI::Controls::{
        ICC_BAR_CLASSES, INITCOMMONCONTROLSEX, InitCommonControlsEx, TBM_SETPOS, TBM_SETRANGE,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        BN_CLICKED, BS_AUTOCHECKBOX, BS_PUSHBUTTON, CB_ADDSTRING, CB_SETCURSEL, CBS_DROPDOWNLIST,
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, EN_CHANGE,
        ES_AUTOHSCROLL, GetDlgItem, GetMessageW, GetWindowTextW, HMENU, HWND_BOTTOM, IDC_ARROW,
        KillTimer, LB_ADDSTRING, LB_SETCURSEL, LBS_NOTIFY, LoadCursorW, MSG, PostMessageW,
        PostQuitMessage, RegisterClassW, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
        SendMessageW, SetTimer, SetWindowPos, SetWindowTextW, ShowWindow, TranslateMessage, WM_APP,
        WM_CLOSE, WM_COMMAND, WM_DESTROY, WM_TIMER, WNDCLASSW, WS_BORDER, WS_CAPTION, WS_CHILD,
        WS_EX_CLIENTEDGE, WS_OVERLAPPED, WS_SYSMENU, WS_TABSTOP, WS_VISIBLE, WS_VSCROLL,
    };

    const ID_ITEMS: usize = 100;
    const ID_ADD: usize = 101;
    const ID_TITLE: usize = 102;
    const ID_DONE: usize = 103;
    const ID_COLOR: usize = 104;
    const ID_REMOVE: usize = 105;
    const ID_LEVEL: usize = 107;
    const ID_SIZE: usize = 108;
    const EXIT_TIMER: usize = 1;

    static COUNT: AtomicU32 = AtomicU32::new(0);
    static HANG_MS: AtomicU32 = AtomicU32::new(15_000);
    static ITEMS: AtomicPtr<core::ffi::c_void> = AtomicPtr::new(null_mut());

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(Some(0)).collect()
    }

    /// Creates a child control of `class` with `text` at the given place.
    unsafe fn child(
        parent: HWND,
        class: &str,
        text: &str,
        style: u32,
        ex_style: u32,
        id: usize,
        (x, y, w, h): (i32, i32, i32, i32),
    ) -> HWND {
        let class = wide(class);
        let text = wide(text);
        // SAFETY: a child window of a live parent; the strings outlive the call.
        unsafe {
            CreateWindowExW(
                ex_style,
                class.as_ptr(),
                text.as_ptr(),
                WS_CHILD | WS_VISIBLE | style,
                x,
                y,
                w,
                h,
                parent,
                id as HMENU,
                GetModuleHandleW(null_mut()),
                null_mut(),
            )
        }
    }

    unsafe extern "system" fn window_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        // SAFETY: messages of this program's own window.
        unsafe {
            match msg {
                WM_COMMAND if ((wparam >> 16) & 0xFFFF) as u32 == BN_CLICKED => {
                    match wparam & 0xFFFF {
                        ID_ADD => {
                            let count = COUNT.fetch_add(1, Ordering::SeqCst) + 1;
                            let text = wide(&format!("Items: {count}"));
                            SetWindowTextW(ITEMS.load(Ordering::SeqCst), text.as_ptr());
                        }
                        // Removed after the button's own message returns.
                        ID_REMOVE => {
                            PostMessageW(hwnd, WM_APP, 0, lparam);
                        }
                        _ => {}
                    }
                    0
                }
                // Sent for WM_SETTEXT too (single-line edits), so UIA's
                // set-value reaches it.
                WM_COMMAND
                    if wparam & 0xFFFF == ID_TITLE
                        && ((wparam >> 16) & 0xFFFF) as u32 == EN_CHANGE =>
                {
                    let mut buffer = [0u16; 16];
                    let len = GetWindowTextW(lparam as HWND, buffer.as_mut_ptr(), 16);
                    let text = String::from_utf16_lossy(&buffer[..len.max(0) as usize]);
                    match text.as_str() {
                        "hang" => Sleep(HANG_MS.load(Ordering::SeqCst)),
                        "remove" => {
                            let remove = GetDlgItem(hwnd, ID_REMOVE as i32);
                            if !remove.is_null() {
                                PostMessageW(hwnd, WM_APP, 0, remove as LPARAM);
                            }
                        }
                        _ => {}
                    }
                    0
                }
                WM_APP => {
                    DestroyWindow(lparam as HWND);
                    0
                }
                WM_TIMER if wparam == EXIT_TIMER => {
                    KillTimer(hwnd, EXIT_TIMER);
                    DestroyWindow(hwnd);
                    0
                }
                WM_CLOSE => {
                    DestroyWindow(hwnd);
                    0
                }
                WM_DESTROY => {
                    PostQuitMessage(0);
                    0
                }
                _ => DefWindowProcW(hwnd, msg, wparam, lparam),
            }
        }
    }

    pub fn main() {
        let mut title = "qracer fixture".to_owned();
        let mut exit_after_secs: u32 = 600;
        let mut args = std::env::args().skip(1);
        while let Some(arg) = args.next() {
            let mut value = || args.next().expect("a value after the flag");
            match arg.as_str() {
                "--title" => title = value(),
                "--hang-ms" => {
                    HANG_MS.store(value().parse().expect("--hang-ms <n>"), Ordering::SeqCst)
                }
                "--exit-after-secs" => {
                    exit_after_secs = value().parse().expect("--exit-after-secs <n>")
                }
                other => panic!("unknown argument {other}"),
            }
        }
        let class_name = wide("QracerFixtureWindow");
        let title = wide(&title);
        // SAFETY: plain Win32 window setup on this thread; every string
        // outlives the calls that read it.
        unsafe {
            let instance = GetModuleHandleW(null_mut());
            let class = WNDCLASSW {
                style: 0,
                lpfnWndProc: Some(window_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: instance,
                hIcon: null_mut(),
                hCursor: LoadCursorW(null_mut(), IDC_ARROW),
                hbrBackground: (COLOR_WINDOW + 1) as usize as HBRUSH,
                lpszMenuName: std::ptr::null(),
                lpszClassName: class_name.as_ptr(),
            };
            assert_ne!(RegisterClassW(&class), 0, "RegisterClassW failed");
            let controls = INITCOMMONCONTROLSEX {
                dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
                dwICC: ICC_BAR_CLASSES,
            };
            assert_ne!(
                InitCommonControlsEx(&controls),
                0,
                "InitCommonControlsEx failed"
            );
            let window = CreateWindowExW(
                0,
                class_name.as_ptr(),
                title.as_ptr(),
                WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU,
                40,
                40,
                380,
                420,
                null_mut(),
                null_mut(),
                instance,
                null_mut(),
            );
            assert!(!window.is_null(), "CreateWindowExW failed");

            let items = child(
                window,
                "STATIC",
                "Items: 0",
                0,
                0,
                ID_ITEMS,
                (20, 20, 200, 22),
            );
            ITEMS.store(items, Ordering::SeqCst);
            child(
                window,
                "BUTTON",
                "Add item",
                BS_PUSHBUTTON as u32 | WS_TABSTOP,
                0,
                ID_ADD,
                (230, 16, 120, 28),
            );
            child(window, "STATIC", "Title", 0, 0, 0, (20, 60, 60, 22));
            child(
                window,
                "EDIT",
                "",
                ES_AUTOHSCROLL as u32 | WS_TABSTOP | WS_BORDER,
                WS_EX_CLIENTEDGE,
                ID_TITLE,
                (90, 58, 260, 24),
            );
            child(
                window,
                "BUTTON",
                "Done",
                BS_AUTOCHECKBOX as u32 | WS_TABSTOP,
                0,
                ID_DONE,
                (20, 100, 120, 24),
            );
            child(window, "STATIC", "Color", 0, 0, 0, (160, 102, 60, 22));
            let color = child(
                window,
                "COMBOBOX",
                "",
                CBS_DROPDOWNLIST as u32 | WS_TABSTOP | WS_VSCROLL,
                0,
                ID_COLOR,
                (230, 98, 120, 200),
            );
            for item in ["Red", "Green", "Blue"] {
                let item = wide(item);
                SendMessageW(color, CB_ADDSTRING, 0, item.as_ptr() as LPARAM);
            }
            SendMessageW(color, CB_SETCURSEL, 0, 0);
            child(
                window,
                "BUTTON",
                "Remove me",
                BS_PUSHBUTTON as u32 | WS_TABSTOP,
                0,
                ID_REMOVE,
                (20, 150, 120, 28),
            );

            child(window, "STATIC", "Level", 0, 0, 0, (20, 200, 60, 22));
            let level = child(
                window,
                "msctls_trackbar32",
                "",
                WS_TABSTOP,
                0,
                ID_LEVEL,
                (90, 196, 260, 30),
            );
            SendMessageW(level, TBM_SETRANGE, 1, (10 << 16) as LPARAM);
            SendMessageW(level, TBM_SETPOS, 1, 5);

            child(window, "STATIC", "Size", 0, 0, 0, (20, 244, 60, 22));
            let size = child(
                window,
                "LISTBOX",
                "",
                LBS_NOTIFY as u32 | WS_TABSTOP | WS_BORDER,
                0,
                ID_SIZE,
                (90, 240, 260, 80),
            );
            for item in ["Small", "Medium", "Large"] {
                let item = wide(item);
                SendMessageW(size, LB_ADDSTRING, 0, item.as_ptr() as LPARAM);
            }
            SendMessageW(size, LB_SETCURSEL, 0, 0);

            SetTimer(
                window,
                EXIT_TIMER,
                exit_after_secs.saturating_mul(1000),
                None,
            );
            // Shown without activation and behind every other window.
            ShowWindow(window, SW_SHOWNOACTIVATE);
            SetWindowPos(
                window,
                HWND_BOTTOM,
                0,
                0,
                0,
                0,
                SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
            );

            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
}

#[cfg(windows)]
fn main() {
    app::main();
}

#[cfg(not(windows))]
fn main() {}
