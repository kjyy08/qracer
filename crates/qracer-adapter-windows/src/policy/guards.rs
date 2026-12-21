use super::*;

pub const USER_IDLE_MIN_MS: u32 = 500;
pub fn user_active(idle_ms: Option<u32>) -> Result<(), Error> {
    match idle_ms {
        Some(idle) if idle < USER_IDLE_MIN_MS => Err(click_refused(
            "user_active",
            format!(
                "the owner used the mouse or keyboard {idle} ms ago (qracer waits for \
                 {USER_IDLE_MIN_MS} ms of no input before it moves the shared cursor)"
            ),
        )
        .with_details(json!({
            "reason": "user_active",
            "clicked": false,
            "input_idle_ms": idle,
        }))),
        _ => Ok(()),
    }
}

pub fn ready_to_send(
    window: u64,
    foreground: Option<u64>,
    roots: &[Option<u64>],
    idle_ms: Option<u32>,
) -> Result<(), Error> {
    for root in roots {
        click_allowed(window, foreground, *root)?;
    }
    user_active(idle_ms)
}

pub fn pointer_guard(
    cursor_before: Option<(i32, i32)>,
    cursor_after: Option<(i32, i32)>,
    foreground_before: Option<u64>,
    foreground_after: Option<u64>,
    idle_ms: Option<u32>,
) -> Value {
    json!({
        "cursor": {"before": cursor_before, "after": cursor_after},
        "cursor_restored": cursor_before.is_some() && cursor_before == cursor_after,
        "foreground_window": {
            "before": foreground_before.map(|w| format!("0x{w:X}")),
            "after": foreground_after.map(|w| format!("0x{w:X}")),
        },
        "foreground_restored": foreground_before.is_some() && foreground_before == foreground_after,
        "input_idle_ms_before": idle_ms,
    })
}

/// Mandatory integrity levels (the RID of the token's label SID).
pub mod integrity {
    pub const UNTRUSTED: u32 = 0x0000;
    pub const LOW: u32 = 0x1000;
    pub const MEDIUM: u32 = 0x2000;
    pub const MEDIUM_PLUS: u32 = 0x2100;
    pub const HIGH: u32 = 0x3000;
    pub const SYSTEM: u32 = 0x4000;

    pub fn name(level: u32) -> &'static str {
        match level {
            l if l >= SYSTEM => "system",
            l if l >= HIGH => "high (administrator)",
            l if l >= MEDIUM_PLUS => "medium-plus",
            l if l >= MEDIUM => "medium",
            l if l >= LOW => "low",
            _ => "untrusted",
        }
    }
}

/// UIPI: a process cannot read the UI of, or send input to, a process of
/// a higher integrity level (an app run as administrator from a normal
/// session). `None` for the target: its level could not be read, which
/// itself means it is protected from us.
pub fn check_integrity(ours: u32, target: Option<u32>, pid: u32) -> Result<(), Error> {
    match target {
        Some(level) if level <= ours => Ok(()),
        Some(level) => Err(Error::new(
            ErrorCode::PermissionDenied,
            format!(
                "pid {pid} runs at the {} integrity level, above qracer's {}: Windows does not \
                 let a process read or operate the UI of a higher one. Run the target \
                 without elevation, or run qracer elevated as well (stop the daemon first)",
                integrity::name(level),
                integrity::name(ours)
            ),
        )
        .with_details(json!({
            "reason": "higher_integrity",
            "target_integrity": format!("0x{level:04x}"),
            "own_integrity": format!("0x{ours:04x}"),
        }))),
        None => Err(Error::new(
            ErrorCode::PermissionDenied,
            format!(
                "cannot read the integrity level of pid {pid}: it is protected or runs as \
                 another user, so its UI cannot be read"
            ),
        )
        .with_details(json!({"reason": "process_not_accessible"}))),
    }
}

/// What the input desktop is when the adapter starts a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputDesktop {
    /// The normal interactive desktop (`Default`).
    Default,
    /// Another desktop is the input desktop: the secure desktop of a UAC
    /// prompt or the lock screen (`Winlogon`), or a screen saver.
    Other,
    /// No input desktop can be opened: a locked or disconnected session,
    /// or a process without an interactive window station (a service).
    Unavailable,
}

/// UIA, screenshots and input all need the interactive default desktop.
pub fn check_desktop(desktop: InputDesktop, name: Option<&str>) -> Result<(), Error> {
    match desktop {
        InputDesktop::Default => Ok(()),
        InputDesktop::Other => Err(Error::new(
            ErrorCode::PermissionDenied,
            format!(
                "the input desktop is {:?}, not the normal desktop: a UAC prompt, the lock \
                 screen or a screen saver is showing. Try again once it is gone",
                name.unwrap_or("unknown")
            ),
        )
        .with_details(json!({"reason": "secure_desktop", "desktop": name}))),
        InputDesktop::Unavailable => Err(Error::new(
            ErrorCode::PermissionDenied,
            "no interactive desktop: the session is locked or disconnected, or qracer runs \
             without one (a service or SSH session). UI Automation needs an unlocked, \
             interactive desktop session",
        )
        .with_details(json!({"reason": "no_interactive_desktop"}))),
    }
}

/// UIA error HRESULTs (UIAutomationCoreApi.h) and common COM ones.
pub mod hresult {
    pub const UIA_E_ELEMENTNOTENABLED: i32 = 0x8004_0200_u32 as i32;
    pub const UIA_E_ELEMENTNOTAVAILABLE: i32 = 0x8004_0201_u32 as i32;
    pub const UIA_E_NOCLICKABLEPOINT: i32 = 0x8004_0202_u32 as i32;
    pub const UIA_E_PROXYASSEMBLYNOTLOADED: i32 = 0x8004_0203_u32 as i32;
    pub const UIA_E_NOTSUPPORTED: i32 = 0x8004_0204_u32 as i32;
    pub const UIA_E_INVALIDOPERATION: i32 = 0x8013_1509_u32 as i32;
    pub const UIA_E_TIMEOUT: i32 = 0x8013_1505_u32 as i32;
    pub const E_ACCESSDENIED: i32 = 0x8007_0005_u32 as i32;
    pub const E_INVALIDARG: i32 = 0x8007_0057_u32 as i32;
    pub const E_NOTIMPL: i32 = 0x8000_4001_u32 as i32;
    pub const RPC_E_DISCONNECTED: i32 = 0x8001_0108_u32 as i32;
    pub const RPC_S_SERVER_UNAVAILABLE: i32 = 0x8007_06BA_u32 as i32;
    pub const CO_E_OBJNOTCONNECTED: i32 = 0x8004_01FD_u32 as i32;
}

/// Checked before the window is brought forward: it is not minimized and
/// the click point lies inside it.
pub fn click_target_visible(minimized: bool, point_in_window: bool) -> Result<(), Error> {
    if minimized {
        return Err(click_refused(
            "window_minimized",
            "the element's window is minimized".to_owned(),
        ));
    }
    if !point_in_window {
        return Err(click_refused(
            "point_outside_window",
            "the element's clickable point is outside its window (scrolled away or off screen)"
                .to_owned(),
        ));
    }
    Ok(())
}

/// Checked right before `SendInput`: the target window is the foreground
/// window and is the top-level window at the click point.
pub fn click_allowed(
    window: u64,
    foreground: Option<u64>,
    root_at_point: Option<u64>,
) -> Result<(), Error> {
    if foreground != Some(window) {
        let now = foreground.map_or_else(|| "none".to_owned(), |w| format!("0x{w:X}"));
        return Err(click_refused(
            "not_foreground",
            format!(
                "window 0x{window:X} is not the foreground window after SetForegroundWindow \
                 (foreground: {now}); Windows may have refused the switch"
            ),
        ));
    }
    match root_at_point {
        Some(top) if top == window => Ok(()),
        Some(top) => Err(click_refused(
            "point_covered",
            format!("window 0x{top:X} is on top at the click point"),
        )),
        None => Err(click_refused(
            "point_outside_window",
            "no window at the click point".to_owned(),
        )),
    }
}

/// `focus_change_observed` from the foreground window's process before and
/// after an action: `None` when either could not be read.
pub fn focus_change(before: Option<u32>, after: Option<u32>) -> Option<bool> {
    Some(before? != after?)
}

/// Whether the foreground moved to the target because of the action.
pub fn foreground_switched(target: u32, before: Option<u32>, after: Option<u32>) -> bool {
    before != Some(target) && after == Some(target)
}

/// Whether the foreground is watched for a while after an action returned:
/// only while the target could still come forward. UIA Invoke is
/// asynchronous (a provider must return before the click is handled), so a
/// classic Win32 button handles the click, and activates its window, after
/// the call has returned.
pub fn settle_needed(target: u32, before: Option<u32>, on_return: Option<u32>) -> bool {
    before != Some(target) && on_return != Some(target)
}

/// Whether `op` on an element activates the element's top-level window, so
/// that Windows may bring it to the front: `press` on a classic Win32 button
/// (window class `Button`, with a window of its own; WPF and other
/// windowless buttons have none). Seen in live runs: the program came to
/// the front after `press` on its push button with nothing in the program
/// asking for it. How is not confirmed; most likely the Win32 proxy's
/// Invoke clicks the button (BM_CLICK) and the button takes the keyboard
/// focus as on a real click, which activates its top-level window.
pub fn activates_window(op: ActionOp, own_window: bool, class_name: Option<&str>) -> bool {
    op == ActionOp::Press && own_window && class_name.is_some_and(is_win32_button)
}

fn is_win32_button(class_name: &str) -> bool {
    class_name.eq_ignore_ascii_case("Button")
}

/// The actions that need the foreground on this element beyond the
/// capability table (shown on the node as `platform.needs_foreground`):
/// `press` where [`activates_window`] holds and the element has the Invoke
/// pattern (a classic push button; a Win32 checkbox, radio button or group
/// box is a `Button` window too, but `press` on it fails for the missing
/// pattern before anything else).
pub fn element_foreground_ops(
    own_window: bool,
    class_name: Option<&str>,
    invoke: bool,
) -> Vec<&'static str> {
    if invoke && activates_window(ActionOp::Press, own_window, class_name) {
        vec![ActionOp::Press.as_str()]
    } else {
        Vec::new()
    }
}

/// `focus_required` for an action that would activate the element's window
/// under the strict policy; nothing has been done yet.
pub fn activation_refused(op: ActionOp, element: u32, class_name: &str, window: u64) -> Error {
    Error::new(
        ErrorCode::FocusRequired,
        format!(
            "{} on e{element} can bring its window to the front (a classic Win32 \
             {class_name} activates its window when pressed); pass --allow-foreground to \
             permit it",
            op.as_str()
        ),
    )
    .with_details(json!({
        "reason": "activates_window",
        "op": op,
        "input_class": InputClass::Semantic,
        "needs_foreground": true,
        "class_name": class_name,
        "window": format!("0x{window:X}"),
    }))
}
