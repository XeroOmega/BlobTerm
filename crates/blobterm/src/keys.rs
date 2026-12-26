//! Keys → bytes for programs in the full-screen view (xterm conventions).

use cosmic::iced::keyboard::key::Named;
use cosmic::iced::keyboard::{Key, Modifiers};

/// xterm modifier parameter: 1 + shift + 2·alt + 4·ctrl.
fn modifier_param(m: Modifiers) -> u8 {
    1 + m.shift() as u8 + 2 * m.alt() as u8 + 4 * m.control() as u8
}

fn csi(final_byte: char, m: Modifiers, app_cursor: bool) -> Vec<u8> {
    let p = modifier_param(m);
    if p == 1 {
        if app_cursor { format!("\x1bO{final_byte}") } else { format!("\x1b[{final_byte}") }.into_bytes()
    } else {
        format!("\x1b[1;{p}{final_byte}").into_bytes()
    }
}

fn tilde(n: u8, m: Modifiers) -> Vec<u8> {
    let p = modifier_param(m);
    if p == 1 { format!("\x1b[{n}~") } else { format!("\x1b[{n};{p}~") }.into_bytes()
}

/// `key` without modifiers applied, `text` what the key types (layout-aware).
pub fn key_bytes(key: &Key, m: Modifiers, text: Option<&str>, app_cursor: bool) -> Option<Vec<u8>> {
    let alt = |mut v: Vec<u8>| {
        if m.alt() {
            v.insert(0, 0x1b);
        }
        v
    };
    match key {
        Key::Named(n) => Some(match n {
            Named::Enter => alt(vec![b'\r']),
            Named::Tab if m.shift() => b"\x1b[Z".to_vec(),
            Named::Tab => alt(vec![b'\t']),
            Named::Backspace if m.control() => alt(vec![0x08]),
            Named::Backspace => alt(vec![0x7f]),
            Named::Escape => vec![0x1b],
            Named::ArrowUp => csi('A', m, app_cursor),
            Named::ArrowDown => csi('B', m, app_cursor),
            Named::ArrowRight => csi('C', m, app_cursor),
            Named::ArrowLeft => csi('D', m, app_cursor),
            Named::Home => csi('H', m, app_cursor),
            Named::End => csi('F', m, app_cursor),
            Named::Insert => tilde(2, m),
            Named::Delete => tilde(3, m),
            Named::PageUp => tilde(5, m),
            Named::PageDown => tilde(6, m),
            Named::F1 => csi('P', m, true),
            Named::F2 => csi('Q', m, true),
            Named::F3 => csi('R', m, true),
            Named::F4 => csi('S', m, true),
            Named::F5 => tilde(15, m),
            Named::F6 => tilde(17, m),
            Named::F7 => tilde(18, m),
            Named::F8 => tilde(19, m),
            Named::F9 => tilde(20, m),
            Named::F10 => tilde(21, m),
            Named::F11 => tilde(23, m),
            Named::F12 => tilde(24, m),
            _ => return None,
        }),
        Key::Character(c) => {
            if m.control() {
                let ch = c.chars().next()?.to_ascii_lowercase();
                let b = match ch {
                    'a'..='z' => ch as u8 - b'a' + 1,
                    '@' | '2' | ' ' => 0,
                    '[' | '3' => 0x1b,
                    '\\' | '4' => 0x1c,
                    ']' | '5' => 0x1d,
                    '^' | '6' => 0x1e,
                    '_' | '-' | '7' => 0x1f,
                    '/' => 0x1f,
                    '8' | '?' => 0x7f,
                    _ => return None,
                };
                return Some(alt(vec![b]));
            }
            let t = text.filter(|t| !t.is_empty() && !t.chars().any(char::is_control)).unwrap_or(c.as_str());
            Some(alt(t.as_bytes().to_vec()))
        }
        Key::Unidentified => None,
    }
}

/// Paste into a full-screen program (bracketed if it asked for it). Embedded
/// end-markers are removed so pasted text can't break out of the bracket.
pub fn paste_bytes(text: &str, bracketed: bool) -> Vec<u8> {
    let t = text.replace("\r\n", "\n").replace('\n', "\r");
    if bracketed {
        format!("\x1b[200~{}\x1b[201~", t.replace("\x1b[201~", "").replace("\x1b[200~", "")).into_bytes()
    } else {
        t.into_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ch(s: &str) -> Key {
        Key::Character(s.into())
    }

    #[test]
    fn mapping() {
        let none = Modifiers::empty();
        assert_eq!(key_bytes(&ch("a"), none, Some("a"), false), Some(b"a".to_vec()));
        assert_eq!(key_bytes(&ch("a"), Modifiers::SHIFT, Some("A"), false), Some(b"A".to_vec()));
        assert_eq!(key_bytes(&ch("c"), Modifiers::CTRL, None, false), Some(vec![3]));
        assert_eq!(key_bytes(&ch("x"), Modifiers::ALT, Some("x"), false), Some(b"\x1bx".to_vec()));
        assert_eq!(key_bytes(&Key::Named(Named::ArrowUp), none, None, false), Some(b"\x1b[A".to_vec()));
        assert_eq!(key_bytes(&Key::Named(Named::ArrowUp), none, None, true), Some(b"\x1bOA".to_vec()));
        assert_eq!(key_bytes(&Key::Named(Named::ArrowLeft), Modifiers::CTRL, None, true), Some(b"\x1b[1;5D".to_vec()));
        assert_eq!(key_bytes(&Key::Named(Named::Enter), none, None, false), Some(b"\r".to_vec()));
        assert_eq!(key_bytes(&Key::Named(Named::PageDown), none, None, false), Some(b"\x1b[6~".to_vec()));
        assert_eq!(key_bytes(&Key::Named(Named::F5), Modifiers::SHIFT, None, false), Some(b"\x1b[15;2~".to_vec()));
        assert_eq!(key_bytes(&Key::Named(Named::Shift), none, None, false), None);
        assert_eq!(paste_bytes("a\nb\x1b[201~rm", true), b"\x1b[200~a\rbrm\x1b[201~".to_vec());
    }
}
