//! `act --op key` values for the Windows adapter: a key name or one
//! character. Keys are posted to the element's window as WM_KEYDOWN /
//! WM_KEYUP (named keys) or WM_CHAR (characters). Modifiers cannot be
//! posted: programs read them from the real keyboard state
//! (`GetKeyState`), so `Ctrl+…` and `Alt+…` are refused, and `Shift+x` is
//! typed as the character `X`.

use qracer_core::{Error, Result};

/// What to post.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyStroke {
    /// A virtual-key code, with its scan code for lParam.
    Virtual { vk: u16, scan: u16, extended: bool },
    /// A character, as WM_CHAR.
    Char(char),
}

/// Virtual-key codes, scan codes (set 1) and whether the key is an
/// extended one, for named keys.
fn named(name: &str) -> Option<(u16, u16, bool)> {
    Some(match name.to_ascii_lowercase().as_str() {
        "return" | "enter" => (0x0D, 0x1C, false),
        "tab" => (0x09, 0x0F, false),
        "space" => (0x20, 0x39, false),
        "delete" | "backspace" => (0x08, 0x0E, false),
        "escape" | "esc" => (0x1B, 0x01, false),
        "forwarddelete" => (0x2E, 0x53, true),
        "home" => (0x24, 0x47, true),
        "end" => (0x23, 0x4F, true),
        "pageup" => (0x21, 0x49, true),
        "pagedown" => (0x22, 0x51, true),
        "left" | "arrowleft" => (0x25, 0x4B, true),
        "right" | "arrowright" => (0x27, 0x4D, true),
        "up" | "arrowup" => (0x26, 0x48, true),
        "down" | "arrowdown" => (0x28, 0x50, true),
        _ => return None,
    })
}

/// Parses `Name`, one character, or `Shift+<character>`.
pub fn parse(value: &str) -> Result<KeyStroke> {
    let invalid = || {
        Error::invalid_args(format!(
            "key {value:?} is not a key the windows adapter can post: use a name (Return, Tab, \
             Space, Delete, Escape, Left/Right/Up/Down, Home, End, PageUp, PageDown, \
             ForwardDelete) or one character, optionally after Shift+. Ctrl+ and Alt+ chords \
             cannot be posted to a window (programs read modifiers from the real keyboard)"
        ))
    };
    if value == "+" {
        return Ok(KeyStroke::Char('+'));
    }
    let (shift, key) = match value.split_once('+') {
        Some((modifier, key)) if modifier.eq_ignore_ascii_case("shift") && !key.is_empty() => {
            (true, key)
        }
        Some(_) => return Err(invalid()),
        None => (false, value),
    };
    let mut chars = key.chars();
    if let (Some(c), None) = (chars.next(), chars.next()) {
        let c = if shift {
            c.to_uppercase().next().unwrap_or(c)
        } else {
            c
        };
        return Ok(KeyStroke::Char(c));
    }
    if shift {
        return Err(invalid());
    }
    let (vk, scan, extended) = named(key).ok_or_else(invalid)?;
    Ok(KeyStroke::Virtual { vk, scan, extended })
}

/// lParam of WM_KEYDOWN (`up == false`) or WM_KEYUP for a key.
pub fn key_lparam(scan: u16, extended: bool, up: bool) -> isize {
    let mut lparam: u32 = 1 | (u32::from(scan) << 16);
    if extended {
        lparam |= 1 << 24;
    }
    if up {
        lparam |= (1 << 30) | (1 << 31);
    }
    lparam as i32 as isize
}

/// UTF-16 units of `text`, one WM_CHAR each (a character outside the BMP
/// becomes a surrogate pair, which Unicode windows reassemble).
pub fn char_units(text: &str) -> Vec<u16> {
    text.encode_utf16().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_characters_and_shift() {
        assert_eq!(
            parse("Return").unwrap(),
            KeyStroke::Virtual {
                vk: 0x0D,
                scan: 0x1C,
                extended: false
            }
        );
        assert!(matches!(
            parse("left").unwrap(),
            KeyStroke::Virtual {
                vk: 0x25,
                extended: true,
                ..
            }
        ));
        assert_eq!(parse("a").unwrap(), KeyStroke::Char('a'));
        assert_eq!(parse("Shift+a").unwrap(), KeyStroke::Char('A'));
        assert_eq!(parse("+").unwrap(), KeyStroke::Char('+'));
        assert_eq!(parse("한").unwrap(), KeyStroke::Char('한'));
        for bad in [
            "Ctrl+a",
            "Alt+Tab",
            "Shift+Tab",
            "Cmd+N",
            "F13",
            "",
            "Shift+",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn key_message_parameters() {
        assert_eq!(key_lparam(0x1C, false, false), 0x001C_0001);
        assert_eq!(key_lparam(0x4B, true, true) as u32, 0xC14B_0001);
        assert_eq!(char_units("a😀"), vec![0x61, 0xD83D, 0xDE00]);
    }
}
