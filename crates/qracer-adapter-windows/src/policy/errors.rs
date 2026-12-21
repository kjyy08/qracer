use super::*;

/// The qracer error for a failed UIA call `what` (e.g. `Invoke on e4`).
pub fn uia_failure(code: i32, what: &str) -> Error {
    use hresult::*;
    let details =
        |reason: &str| json!({"reason": reason, "hresult": format!("0x{:08X}", code as u32)});
    match code {
        UIA_E_ELEMENTNOTAVAILABLE
        | RPC_E_DISCONNECTED
        | RPC_S_SERVER_UNAVAILABLE
        | CO_E_OBJNOTCONNECTED => Error::new(
            ErrorCode::StaleRef,
            format!("{what}: the element no longer exists; take a new snapshot"),
        )
        .with_details(details("element_gone")),
        UIA_E_TIMEOUT => Error::new(
            ErrorCode::Timeout,
            format!("{what}: the program did not answer within the UI Automation timeout"),
        )
        .with_details(details("app_not_responding")),
        E_ACCESSDENIED => Error::new(
            ErrorCode::PermissionDenied,
            format!("{what}: access denied (a higher integrity level or another user)"),
        )
        .with_details(details("access_denied")),
        UIA_E_ELEMENTNOTENABLED => {
            Error::adapter_failed(format!("{what}: the element is disabled"))
                .with_details(details("element_disabled"))
        }
        UIA_E_NOTSUPPORTED | E_NOTIMPL => {
            Error::adapter_failed(format!("{what}: the element does not support this"))
                .with_details(details("not_supported_by_element"))
        }
        UIA_E_INVALIDOPERATION | E_INVALIDARG => {
            Error::adapter_failed(format!("{what}: the program rejected the operation"))
                .with_details(details("value_rejected"))
        }
        UIA_E_NOCLICKABLEPOINT => {
            Error::adapter_failed(format!("{what}: the element has no clickable point"))
                .with_details(details("no_clickable_point"))
        }
        _ => Error::adapter_failed(format!("{what}: UI Automation error 0x{:08X}", code as u32))
            .with_details(details("uia_failure")),
    }
}

/// The element lacks the pattern an action needs. Never followed by a
/// fallback to input.
pub fn pattern_missing(op: ActionOp, pattern: &str, element: u32) -> Error {
    Error::adapter_failed(format!(
        "{} on e{element}: the element does not support the {pattern} pattern",
        op.as_str()
    ))
    .with_details(json!({"reason": "not_supported_by_element", "pattern": pattern}))
}

/// Whether `error` only says the element lacks a pattern, so set-value may
/// try another one. Any other failure (a stale element, a program that
/// does not answer) is the answer as it is.
pub fn is_pattern_missing(error: &Error) -> bool {
    error.details["reason"] == "not_supported_by_element"
}

pub(super) fn click_refused(reason: &str, message: String) -> Error {
    Error::adapter_failed(format!("click refused: {message}; nothing was clicked"))
        .with_details(json!({"reason": reason, "clicked": false}))
}
