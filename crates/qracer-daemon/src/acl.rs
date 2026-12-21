//! Judging the owner and DACL of a file on Windows, kept free of Windows
//! calls so it is tested on every OS. `win.rs` reads the values.
//!
//! The Unix rule is "owned by you and writable only by you". The Windows
//! counterpart: the owner SID is the current user, and no ACE that applies
//! to the object itself lets anyone else write, except SYSTEM and the
//! Administrators group (they can take any file anyway) and OWNER RIGHTS
//! (which means the owner, checked above). A missing (null) DACL grants
//! everyone full access.

/// One ACE as read from a DACL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ace {
    /// `true` for an access-allowed ACE; other types never grant access.
    pub allow: bool,
    /// The ACE only flows to children (`INHERIT_ONLY_ACE`).
    pub inherit_only: bool,
    pub mask: u32,
    /// The trustee as an SDDL SID string (`S-1-5-...`).
    pub sid: String,
}

/// How `win.rs` reads an ACE of a given `AceType` from a DACL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AceKind {
    /// Access allowed with the trustee SID right after the mask:
    /// ACCESS_ALLOWED (0) and ACCESS_ALLOWED_CALLBACK (9).
    AllowWithSid,
    /// Access denied in any form (1, 6, 10, 12): it grants nothing.
    Deny,
    /// Any other type: the object and compound allow ACEs (4, 5, 11), whose
    /// trustee is not parsed here, and types this code does not know. Read
    /// as granting its mask to an unknown trustee, so the check fails
    /// closed instead of skipping a grant it cannot read.
    Unreadable,
}

pub fn ace_kind(ace_type: u8) -> AceKind {
    match ace_type {
        0 | 9 => AceKind::AllowWithSid,
        1 | 6 | 10 | 12 => AceKind::Deny,
        _ => AceKind::Unreadable,
    }
}

/// The ACE for an allow ACE whose trustee is not read. Its mask is the one
/// right after the header for the known allow types; for an unknown type
/// every right is assumed.
pub fn unreadable(ace_type: u8, inherit_only: bool, mask_after_header: u32) -> Ace {
    let known = matches!(ace_type, 4 | 5 | 11);
    Ace {
        allow: true,
        inherit_only,
        mask: if known { mask_after_header } else { u32::MAX },
        sid: format!("an ACE of type {ace_type} whose trustee qracer does not read"),
    }
}

/// Rights that let a trustee change the file's content, replace it, or
/// change who may: write and append data (add file and subdirectory on a
/// directory), delete child, DELETE, WRITE_DAC, WRITE_OWNER, GENERIC_ALL
/// and GENERIC_WRITE.
pub const WRITE_RIGHTS: u32 = 0x0000_0002
    | 0x0000_0004
    | 0x0000_0040
    | 0x0001_0000
    | 0x0004_0000
    | 0x0008_0000
    | 0x1000_0000
    | 0x4000_0000;

/// Trustees that may write besides the user: SYSTEM, Administrators and
/// OWNER RIGHTS.
const TRUSTED_WRITERS: [&str; 3] = ["S-1-5-18", "S-1-5-32-544", "S-1-3-4"];

/// Readable names of common SIDs for messages.
fn sid_name(sid: &str) -> &str {
    match sid {
        "S-1-1-0" => "Everyone",
        "S-1-5-11" => "Authenticated Users",
        "S-1-5-32-545" => "Users",
        "S-1-5-4" => "INTERACTIVE",
        "S-1-5-32-546" => "Guests",
        "S-1-5-7" => "ANONYMOUS LOGON",
        "S-1-2-0" => "LOCAL",
        other => other,
    }
}

/// Why a file is not trusted: `(reason, problem)` as in the Unix check.
pub type Refusal = (&'static str, String);

/// Checks `owner` and `dacl` (`None`: null DACL) against the current user.
pub fn judge(owner: &str, user: &str, dacl: Option<&[Ace]>) -> Result<(), Refusal> {
    if owner != user {
        return Err((
            "not_owner",
            format!("belongs to {}, not to you ({user})", sid_name(owner)),
        ));
    }
    let Some(dacl) = dacl else {
        return Err((
            "writable_by_others",
            "has no DACL, so everyone may write it".to_owned(),
        ));
    };
    let writers: Vec<&str> = dacl
        .iter()
        .filter(|ace| ace.allow && !ace.inherit_only && ace.mask & WRITE_RIGHTS != 0)
        .map(|ace| ace.sid.as_str())
        .filter(|sid| *sid != user && !TRUSTED_WRITERS.contains(sid))
        .collect();
    if let Some(first) = writers.first() {
        return Err((
            "writable_by_others",
            format!(
                "is writable by {} (remove that ACE, for example with icacls <path> \
                 /inheritance:r /grant:r \"%USERNAME%:F\")",
                sid_name(first)
            ),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const USER: &str = "S-1-5-21-1-2-3-1001";

    fn allow(sid: &str, mask: u32) -> Ace {
        Ace {
            allow: true,
            inherit_only: false,
            mask,
            sid: sid.to_owned(),
        }
    }

    #[test]
    fn a_profile_like_dacl_is_trusted() {
        // %LOCALAPPDATA%: the user, SYSTEM and Administrators, full control.
        let dacl = [
            allow(USER, 0x001F_01FF),
            allow("S-1-5-18", 0x001F_01FF),
            allow("S-1-5-32-544", 0x001F_01FF),
        ];
        judge(USER, USER, Some(&dacl)).unwrap();
        // Others may read and execute.
        let dacl = [allow(USER, 0x001F_01FF), allow("S-1-5-32-545", 0x0012_00A9)];
        judge(USER, USER, Some(&dacl)).unwrap();
    }

    #[test]
    fn another_owner_is_refused() {
        let (reason, problem) = judge("S-1-5-32-544", USER, Some(&[])).unwrap_err();
        assert_eq!(reason, "not_owner");
        assert!(problem.contains(USER), "{problem}");
    }

    #[test]
    fn write_by_anyone_else_is_refused() {
        for (sid, mask) in [
            ("S-1-1-0", 0x0000_0002),             // Everyone: write data
            ("S-1-5-11", 0x0013_01BF),            // Authenticated Users: modify
            ("S-1-5-32-545", 0x1000_0000),        // Users: GENERIC_ALL
            ("S-1-5-21-1-2-3-1002", 0x0004_0000), // another user: WRITE_DAC
        ] {
            let dacl = [allow(USER, 0x001F_01FF), allow(sid, mask)];
            let (reason, _) = judge(USER, USER, Some(&dacl)).unwrap_err();
            assert_eq!(reason, "writable_by_others", "{sid}");
        }
        let (reason, _) = judge(USER, USER, None).unwrap_err();
        assert_eq!(reason, "writable_by_others", "null DACL");
    }

    #[test]
    fn allow_aces_that_are_not_read_fail_closed() {
        assert_eq!(ace_kind(0), AceKind::AllowWithSid);
        assert_eq!(ace_kind(9), AceKind::AllowWithSid);
        for denied in [1, 6, 10, 12] {
            assert_eq!(ace_kind(denied), AceKind::Deny, "{denied}");
        }
        // Object and compound allow ACEs, and a type nobody knows yet.
        for (ace_type, mask) in [
            (5, 0x0000_0002),
            (11, 0x0004_0000),
            (4, 0x1000_0000),
            (200, 0),
        ] {
            assert_eq!(ace_kind(ace_type), AceKind::Unreadable, "{ace_type}");
            let dacl = [allow(USER, 0x001F_01FF), unreadable(ace_type, false, mask)];
            let (reason, problem) = judge(USER, USER, Some(&dacl)).unwrap_err();
            assert_eq!(reason, "writable_by_others", "{ace_type}");
            assert!(problem.contains(&format!("type {ace_type}")), "{problem}");
        }
        // Read-only or inherit-only grants of those types still pass.
        let read_only = unreadable(5, false, 0x0012_00A9);
        let inherited = unreadable(5, true, 0x1000_0000);
        judge(
            USER,
            USER,
            Some(&[allow(USER, 0x001F_01FF), read_only, inherited]),
        )
        .unwrap();
    }

    #[test]
    fn deny_and_inherit_only_aces_grant_nothing() {
        let mut inherit_only = allow("S-1-1-0", 0x1000_0000);
        inherit_only.inherit_only = true;
        let mut deny = allow("S-1-1-0", 0x1000_0000);
        deny.allow = false;
        judge(
            USER,
            USER,
            Some(&[allow(USER, 0x001F_01FF), inherit_only, deny]),
        )
        .unwrap();
    }
}
