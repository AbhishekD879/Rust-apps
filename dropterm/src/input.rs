//! Translate egui keyboard events into the byte sequences a VT/xterm terminal expects.

use eframe::egui::{Key, Modifiers};

/// xterm modifier parameter: 1 + shift(1) + alt(2) + ctrl(4).
fn mod_param(m: &Modifiers) -> u8 {
    1 + (m.shift as u8) + ((m.alt as u8) << 1) + ((m.ctrl as u8) << 2)
}

fn has_mods(m: &Modifiers) -> bool {
    m.shift || m.alt || m.ctrl
}

/// Cursor-style keys: arrows, Home, End and F1-F4 (`CSI 1;m X` when modified).
fn csi_letter(letter: char, m: &Modifiers, app_cursor: bool) -> Vec<u8> {
    if has_mods(m) {
        format!("\x1b[1;{}{letter}", mod_param(m)).into_bytes()
    } else if app_cursor {
        format!("\x1bO{letter}").into_bytes()
    } else {
        format!("\x1b[{letter}").into_bytes()
    }
}

/// Tilde-style keys: Insert, Delete, PageUp/Down, F5-F12 (`CSI n;m ~` when modified).
fn csi_tilde(n: u8, m: &Modifiers) -> Vec<u8> {
    if has_mods(m) {
        format!("\x1b[{n};{}~", mod_param(m)).into_bytes()
    } else {
        format!("\x1b[{n}~").into_bytes()
    }
}

fn ss3_fkey(letter: char, m: &Modifiers) -> Vec<u8> {
    if has_mods(m) {
        format!("\x1b[1;{}{letter}", mod_param(m)).into_bytes()
    } else {
        format!("\x1bO{letter}").into_bytes()
    }
}

fn letter_of(key: Key) -> Option<u8> {
    use Key::*;
    Some(match key {
        A => b'a', B => b'b', C => b'c', D => b'd', E => b'e', F => b'f', G => b'g',
        H => b'h', I => b'i', J => b'j', K => b'k', L => b'l', M => b'm', N => b'n',
        O => b'o', P => b'p', Q => b'q', R => b'r', S => b's', T => b't', U => b'u',
        V => b'v', W => b'w', X => b'x', Y => b'y', Z => b'z',
        _ => return None,
    })
}

/// Bytes for a key press that is *not* plain printable text (that arrives as `Event::Text`).
/// Returns `None` if the key should be ignored here.
pub fn key_to_bytes(key: Key, m: &Modifiers, app_cursor: bool) -> Option<Vec<u8>> {
    let esc_prefix = |mut v: Vec<u8>| {
        if m.alt {
            v.insert(0, 0x1b);
        }
        v
    };

    let bytes = match key {
        Key::Enter => esc_prefix(vec![b'\r']),
        Key::Tab if m.shift => b"\x1b[Z".to_vec(),
        Key::Tab => esc_prefix(vec![b'\t']),
        Key::Backspace if m.ctrl => esc_prefix(vec![0x08]),
        Key::Backspace => esc_prefix(vec![0x7f]),
        Key::Escape => vec![0x1b],

        Key::ArrowUp => csi_letter('A', m, app_cursor),
        Key::ArrowDown => csi_letter('B', m, app_cursor),
        Key::ArrowRight => csi_letter('C', m, app_cursor),
        Key::ArrowLeft => csi_letter('D', m, app_cursor),
        Key::Home => csi_letter('H', m, app_cursor),
        Key::End => csi_letter('F', m, app_cursor),

        Key::Insert => csi_tilde(2, m),
        Key::Delete => csi_tilde(3, m),
        Key::PageUp => csi_tilde(5, m),
        Key::PageDown => csi_tilde(6, m),

        Key::F1 => ss3_fkey('P', m),
        Key::F2 => ss3_fkey('Q', m),
        Key::F3 => ss3_fkey('R', m),
        Key::F4 => ss3_fkey('S', m),
        Key::F5 => csi_tilde(15, m),
        Key::F6 => csi_tilde(17, m),
        Key::F7 => csi_tilde(18, m),
        Key::F8 => csi_tilde(19, m),
        Key::F9 => csi_tilde(20, m),
        Key::F10 => csi_tilde(21, m),
        Key::F11 => csi_tilde(23, m),
        Key::F12 => csi_tilde(24, m),

        // Ctrl + key → C0 control characters.
        _ if m.ctrl => {
            let c = if let Some(l) = letter_of(key) {
                l - b'a' + 1
            } else {
                match key {
                    Key::Space | Key::Num2 => 0x00,
                    Key::OpenBracket | Key::Num3 => 0x1b,
                    Key::Backslash | Key::Num4 => 0x1c,
                    Key::CloseBracket | Key::Num5 => 0x1d,
                    Key::Num6 => 0x1e,
                    Key::Minus | Key::Slash | Key::Num7 => 0x1f,
                    Key::Num8 => 0x7f,
                    _ => return None,
                }
            };
            esc_prefix(vec![c])
        }
        _ => return None,
    };
    Some(bytes)
}
