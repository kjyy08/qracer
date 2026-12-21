//! `act --op key` values: a key name or one character, optionally with
//! modifiers (`Cmd+N`, `Shift+Tab`, `Return`).

use qracer_core::{Error, Result};

/// CGEventFlags bits.
pub mod flag {
    pub const SHIFT: u64 = 0x0002_0000;
    pub const CONTROL: u64 = 0x0004_0000;
    pub const OPTION: u64 = 0x0008_0000;
    pub const COMMAND: u64 = 0x0010_0000;
    pub const CONTROL_RIGHT_DEVICE: u64 = 0x2000;
}

#[derive(Debug, Clone, Copy)]
pub struct Modifier {
    pub code: u16,
    pub general: u64,
    pub side: u64,
}

pub const MODIFIERS: [Modifier; 8] = [
    Modifier {
        code: 56,
        general: flag::SHIFT,
        side: 0x2,
    },
    Modifier {
        code: 60,
        general: flag::SHIFT,
        side: 0x4,
    },
    Modifier {
        code: 59,
        general: flag::CONTROL,
        side: 0x1,
    },
    Modifier {
        code: 62,
        general: flag::CONTROL,
        side: flag::CONTROL_RIGHT_DEVICE,
    },
    Modifier {
        code: 58,
        general: flag::OPTION,
        side: 0x20,
    },
    Modifier {
        code: 61,
        general: flag::OPTION,
        side: 0x40,
    },
    Modifier {
        code: 55,
        general: flag::COMMAND,
        side: 0x8,
    },
    Modifier {
        code: 54,
        general: flag::COMMAND,
        side: 0x10,
    },
];

pub fn modifier(value: &str) -> Option<u64> {
    let (general, side) = match value.to_ascii_lowercase().as_str() {
        "cmd" | "command" | "meta" => (flag::COMMAND, 0),
        "shift" => (flag::SHIFT, 0),
        "alt" | "option" | "opt" => (flag::OPTION, 0),
        "ctrl" | "control" => (flag::CONTROL, 0),
        "shiftleft" | "leftshift" => (flag::SHIFT, 0x2),
        "shiftright" | "rightshift" => (flag::SHIFT, 0x4),
        "ctrlleft" | "controlleft" | "leftctrl" => (flag::CONTROL, 0x1),
        "ctrlright" | "controlright" | "rightctrl" => (flag::CONTROL, flag::CONTROL_RIGHT_DEVICE),
        "optionleft" | "altleft" => (flag::OPTION, 0x20),
        "optionright" | "altright" => (flag::OPTION, 0x40),
        "cmdleft" | "commandleft" | "metaleft" => (flag::COMMAND, 0x8),
        "cmdright" | "commandright" | "metaright" => (flag::COMMAND, 0x10),
        _ => return None,
    };
    Some(general | side)
}

pub fn sided_flags(mut flags: u64) -> u64 {
    for pair in MODIFIERS.chunks_exact(2) {
        if flags & pair[0].general != 0 && flags & (pair[0].side | pair[1].side) == 0 {
            flags |= pair[0].side;
        }
    }
    flags
}

/// What to post: a virtual key code, or a character typed as Unicode text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyStroke {
    Code(u16),
    Char(char),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chord {
    pub key: KeyStroke,
    pub flags: u64,
}

/// macOS virtual key codes (HIToolbox Events.h) for named keys.
fn named(name: &str) -> Option<u16> {
    Some(match name.to_ascii_lowercase().as_str() {
        "return" | "enter" => 36,
        "tab" => 48,
        "space" => 49,
        "delete" | "backspace" => 51,
        "escape" | "esc" => 53,
        "forwarddelete" => 117,
        "home" => 115,
        "end" => 119,
        "pageup" => 116,
        "pagedown" => 121,
        "left" | "arrowleft" => 123,
        "right" | "arrowright" => 124,
        "down" | "arrowdown" => 125,
        "up" | "arrowup" => 126,
        _ => return None,
    })
}

const ANSI: &str = "asdfhgzxcv\u{0}bqweryt123465=97-80]ou[ip\u{0}lj'k;\\,/nm.";
const SHIFTED: [(char, char); 21] = [
    ('!', '1'),
    ('@', '2'),
    ('#', '3'),
    ('$', '4'),
    ('%', '5'),
    ('^', '6'),
    ('&', '7'),
    ('*', '8'),
    ('(', '9'),
    (')', '0'),
    ('_', '-'),
    ('+', '='),
    ('{', '['),
    ('}', ']'),
    ('|', '\\'),
    (':', ';'),
    ('"', '\''),
    ('<', ','),
    ('>', '.'),
    ('?', '/'),
    ('~', '`'),
];

pub fn ansi(c: char) -> Option<(u16, u64)> {
    match c {
        ' ' => return Some((49, 0)),
        '\n' | '\r' => return Some((36, 0)),
        '\t' => return Some((48, 0)),
        '`' => return Some((50, 0)),
        _ => {}
    }
    let (base, flags) = if c.is_ascii_uppercase() {
        (c.to_ascii_lowercase(), flag::SHIFT)
    } else if let Some(&(_, base)) = SHIFTED.iter().find(|(s, _)| *s == c) {
        (base, flag::SHIFT)
    } else {
        (c, 0)
    };
    if base == '`' {
        return Some((50, flags));
    }
    ANSI.chars()
        .position(|k| k == base && k != '\u{0}')
        .map(|code| (code as u16, flags))
}

/// Parses `[Modifier+]...Key`.
pub fn parse(value: &str) -> Result<Chord> {
    let invalid = || {
        Error::invalid_args(format!(
            "key {value:?} is not a key: use a name (Return, Tab, Space, Delete, Escape, \
             Left/Right/Up/Down, Home, End, PageUp, PageDown, ForwardDelete) or one \
             character, optionally after Cmd+, Shift+, Option+ or Ctrl+"
        ))
    };
    let parts: Vec<&str> = if value == "+" {
        vec!["+"]
    } else {
        value.split('+').collect()
    };
    let (key, modifiers) = parts.split_last().ok_or_else(invalid)?;
    let mut flags = 0;
    for modifier in modifiers {
        flags |= self::modifier(modifier).ok_or_else(invalid)?;
    }
    let key = if let Some(code) = named(key) {
        KeyStroke::Code(code)
    } else {
        let mut chars = key.chars();
        match (chars.next(), chars.next()) {
            (Some(c), None) => KeyStroke::Char(c),
            _ => return Err(invalid()),
        }
    };
    Ok(Chord { key, flags })
}

/// The keyboard input source the owner has selected now. Key events posted
/// to an app go through it, so with an input method (Korean, Japanese)
/// letters can come out as that script.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct InputSource {
    pub id: String,
    /// `TISTypeKeyboardLayout`, or `TISTypeKeyboardInputMode` for an
    /// input method's mode.
    pub kind: String,
}

impl InputSource {
    pub fn is_input_method(&self) -> bool {
        self.kind != "TISTypeKeyboardLayout"
    }
}

#[cfg(target_os = "macos")]
pub fn input_source() -> Option<InputSource> {
    use objc2_core_foundation::{CFRetained, CFString, CFType};
    use std::ffi::c_void;
    #[link(name = "Carbon", kind = "framework")]
    unsafe extern "C" {
        fn TISCopyCurrentKeyboardInputSource() -> *mut c_void;
        fn TISGetInputSourceProperty(source: *mut c_void, key: *const c_void) -> *const c_void;
        static kTISPropertyInputSourceID: *const c_void;
        static kTISPropertyInputSourceType: *const c_void;
    }
    // SAFETY: the copy is owned and released by `CFRetained`; property
    // values are CFStrings borrowed from it while it lives.
    unsafe {
        let source = std::ptr::NonNull::new(TISCopyCurrentKeyboardInputSource())?;
        let owned: CFRetained<CFType> = CFRetained::from_raw(source.cast());
        let text = |key: *const c_void| -> Option<String> {
            let value = TISGetInputSourceProperty(source.as_ptr(), key);
            (!value.is_null()).then(|| (*value.cast::<CFString>()).to_string())
        };
        let found = InputSource {
            id: text(kTISPropertyInputSourceID)?,
            kind: text(kTISPropertyInputSourceType)?,
        };
        drop(owned);
        Some(found)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_characters_and_modifiers() {
        assert_eq!(
            parse("Return").unwrap(),
            Chord {
                key: KeyStroke::Code(36),
                flags: 0
            }
        );
        assert_eq!(parse("escape").unwrap().key, KeyStroke::Code(53));
        assert_eq!(
            parse("Cmd+Shift+n").unwrap(),
            Chord {
                key: KeyStroke::Char('n'),
                flags: flag::COMMAND | flag::SHIFT
            }
        );
        assert_eq!(parse("+").unwrap().key, KeyStroke::Char('+'));
        assert_eq!(parse("Ctrl+Left").unwrap().flags, flag::CONTROL);
        assert_eq!(parse("é").unwrap().key, KeyStroke::Char('é'));
    }

    #[test]
    fn ascii_characters_have_us_key_codes() {
        assert_eq!(ansi('a'), Some((0, 0)));
        assert_eq!(ansi('A'), Some((0, flag::SHIFT)));
        assert_eq!(ansi('b'), Some((11, 0)));
        assert_eq!(ansi('q'), Some((12, 0)));
        assert_eq!(ansi('1'), Some((18, 0)));
        assert_eq!(ansi('!'), Some((18, flag::SHIFT)));
        assert_eq!(ansi('5'), Some((23, 0)));
        assert_eq!(ansi('0'), Some((29, 0)));
        assert_eq!(ansi('o'), Some((31, 0)));
        assert_eq!(ansi('l'), Some((37, 0)));
        assert_eq!(ansi('\''), Some((39, 0)));
        assert_eq!(ansi('"'), Some((39, flag::SHIFT)));
        assert_eq!(ansi('\\'), Some((42, 0)));
        assert_eq!(ansi('n'), Some((45, 0)));
        assert_eq!(ansi('.'), Some((47, 0)));
        assert_eq!(ansi('?'), Some((44, flag::SHIFT)));
        assert_eq!(ansi(' '), Some((49, 0)));
        assert_eq!(ansi('~'), Some((50, flag::SHIFT)));
        assert_eq!(ansi('\n'), Some((36, 0)));
        assert_eq!(ansi('한'), None);
        assert_eq!(ansi('é'), None);
    }

    #[test]
    fn bad_keys_are_invalid_args() {
        for bad in ["", "Hyper+a", "ab", "Cmd+", "F13"] {
            assert_eq!(
                parse(bad).unwrap_err().code,
                qracer_core::ErrorCode::InvalidArgs,
                "{bad:?}"
            );
        }
    }

    #[test]
    fn explicit_sides_survive_and_unspecified_modifiers_use_the_left_side() {
        assert_eq!(sided_flags(flag::SHIFT), flag::SHIFT | 0x2);
        assert_eq!(
            sided_flags(parse("ShiftRight+Down").unwrap().flags),
            flag::SHIFT | 0x4
        );
        assert_eq!(
            sided_flags(parse("CtrlRight+CmdRight+a").unwrap().flags),
            flag::CONTROL | 0x2000 | flag::COMMAND | 0x10
        );
        assert_eq!(
            sided_flags(parse("ShiftLeft+ShiftRight+a").unwrap().flags),
            flag::SHIFT | 0x6
        );
    }
}
