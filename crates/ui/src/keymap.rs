//! PC keys and typed characters -> HID keyboard usages (page 7).
//! Printable text comes from WM_CHAR (so the PC layout is honoured); other keys and
//! shortcuts come from virtual key codes.
use mirror_core::Input;

pub const SHIFT: u16 = 225;
pub const ALT: u16 = 226;
pub const GUI: u16 = 227;

/// US-layout usage and shift state for a printable ASCII character.
pub fn ascii(c: char) -> Option<(u16, bool)> {
    const PLAIN: &str = "-=[]\\;'`,./";
    const SHIFTED: &str = "_+{}|:\"~<>?";
    const CODES: [u16; 11] = [45, 46, 47, 48, 49, 51, 52, 53, 54, 55, 56];
    const DIGIT_SHIFT: &str = "!@#$%^&*()";
    Some(match c {
        'a'..='z' => (4 + (c as u16 - 'a' as u16), false),
        'A'..='Z' => (4 + (c as u16 - 'A' as u16), true),
        '1'..='9' => (30 + (c as u16 - '1' as u16), false),
        '0' => (39, false),
        ' ' => (44, false),
        _ => {
            if let Some(i) = DIGIT_SHIFT.find(c) {
                (30 + i as u16, true)
            } else if let Some(i) = PLAIN.find(c) {
                (CODES[i], false)
            } else {
                (CODES[SHIFTED.find(c)?], true)
            }
        }
    })
}

fn tap(usage: u16, shift: bool) -> Vec<Input> {
    let key = |usage, down| Input::Key { usage, down };
    let mut v = vec![key(usage, true), key(usage, false)];
    if shift {
        v.insert(0, key(SHIFT, true));
        v.push(key(SHIFT, false));
    }
    v
}

/// A typed character. Control characters are handled as keys, not here.
pub fn typed(c: char) -> Vec<Input> {
    if c.is_control() {
        Vec::new()
    } else if let Some((u, shift)) = ascii(c) {
        tap(u, shift)
    } else {
        vec![Input::Paste(c.to_string())]
    }
}

/// Usage of a key that types no text.
pub fn special(vk: u16) -> Option<u16> {
    Some(match vk {
        0x0D => 40,
        0x1B => 41,
        0x08 => 42,
        0x09 => 43,
        0x2D => 73,
        0x24 => 74,
        0x21 => 75,
        0x2E => 76,
        0x23 => 77,
        0x22 => 78,
        0x27 => 79,
        0x25 => 80,
        0x28 => 81,
        0x26 => 82,
        0x70..=0x7B => 58 + (vk - 0x70),
        _ => return None,
    })
}

/// Usage of a letter, digit, space or punctuation key when it is part of a shortcut.
pub fn shortcut_key(vk: u16) -> Option<u16> {
    Some(match vk {
        0x41..=0x5A => 4 + (vk - 0x41),
        0x31..=0x39 => 30 + (vk - 0x31),
        0x30 => 39,
        0x20 => 44,
        0xBD => 45,
        0xBB => 46,
        0xBC => 54,
        0xBE => 55,
        _ => return None,
    })
}

#[derive(Clone, Copy, Default, Debug)]
pub struct Mods {
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
}

/// The phone modifiers for a forwarded key. PC Ctrl acts as Command, except for
/// word-wise movement and deletion, which iOS does with Option.
pub fn phone_mods(m: Mods, usage: u16) -> Vec<u16> {
    let mut v = Vec::new();
    if m.ctrl {
        v.push(if matches!(usage, 42 | 76 | 79 | 80) { ALT } else { GUI });
    }
    if m.alt {
        v.push(ALT);
    }
    if m.shift {
        v.push(SHIFT);
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii_covers_all_printables() {
        for c in (32u8..127).map(char::from) {
            assert!(ascii(c).is_some(), "{c:?}");
        }
        assert_eq!(ascii('a'), Some((4, false)));
        assert_eq!(ascii('?'), Some((56, true)));
        assert_eq!(ascii(')'), Some((39, true)));
    }

    #[test]
    fn umlauts_are_pasted_and_capitals_hold_shift() {
        assert_eq!(typed('ü'), vec![Input::Paste("ü".into())]);
        let v = typed('A');
        assert_eq!(v.first(), Some(&Input::Key { usage: SHIFT, down: true }));
        assert_eq!(v.last(), Some(&Input::Key { usage: SHIFT, down: false }));
        assert!(typed('\r').is_empty());
    }

    #[test]
    fn ctrl_is_command_but_option_for_words() {
        let m = Mods { ctrl: true, ..Mods::default() };
        assert_eq!(phone_mods(m, 6), vec![GUI]);
        assert_eq!(phone_mods(m, 80), vec![ALT]);
    }
}
