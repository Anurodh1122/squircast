//! The list of shortcuts and options, opened from the three dots in the title bar.
use crate::settings::OPTIONS;
use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::Graphics::Gdi::ClientToScreen;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};
use windows::core::{PCSTR, PCWSTR, w};

/// (what it does, how, virtual key pressed with Ctrl when the line is clicked). An empty
/// line is a separator; a line with no key is only information.
pub const SHORTCUTS: [(&str, &str, Option<u16>); 15] = [
    ("Home", "Ctrl+1", Some(0x31)),
    ("App Switcher", "Ctrl+2", Some(0x32)),
    ("Search (Spotlight)", "Ctrl+3", Some(0x33)),
    ("Control Center", "Ctrl+4", Some(0x34)),
    ("Paste PC clipboard", "Ctrl+V", Some(0x56)),
    ("Screenshot", "Ctrl+S", Some(0x53)),
    ("Mute on this PC", "Ctrl+M", Some(0x4D)),
    ("", "", None),
    ("Bigger", "Ctrl +", Some(0xBB)),
    ("Smaller", "Ctrl -", Some(0xBD)),
    ("Actual size", "Ctrl+0", Some(0x30)),
    ("", "", None),
    ("Scroll, change page", "Two fingers", None),
    ("Zoom in the phone", "Pinch or Ctrl+wheel", None),
    ("Send a file", "Drop it on the phone", None),
];

/// Menu ids of the ticked lines.
const OPTION_ID: usize = 100;

#[derive(Debug, PartialEq)]
pub enum Pick {
    Key(u16),
    /// Index into `OPTIONS`.
    Option(usize),
}

fn pick(id: usize) -> Option<Pick> {
    match id.checked_sub(OPTION_ID) {
        Some(i) => (i < OPTIONS.len()).then_some(Pick::Option(i)),
        None => SHORTCUTS.get(id.checked_sub(1)?)?.2.map(Pick::Key),
    }
}

/// Shows the menu at a window position; returns the clicked line.
pub fn show(hwnd: HWND, x: f32, y: f32, on: [bool; 4], status: &str) -> Option<Pick> {
    unsafe {
        let menu = CreatePopupMenu().ok()?;
        let line: Vec<u16> = status.encode_utf16().chain([0]).collect();
        let _ = AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, PCWSTR(line.as_ptr()));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        for (n, (what, how, key)) in SHORTCUTS.iter().enumerate() {
            if what.is_empty() {
                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
                continue;
            }
            let text: Vec<u16> = format!("{what}\t{how}").encode_utf16().chain([0]).collect();
            let flags = if key.is_some() { MF_STRING } else { MF_STRING | MF_GRAYED };
            let _ = AppendMenuW(menu, flags, n + 1, PCWSTR(text.as_ptr()));
        }
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        for (i, what) in OPTIONS.iter().enumerate() {
            let text: Vec<u16> = what.encode_utf16().chain([0]).collect();
            let flags = if on[i] { MF_STRING | MF_CHECKED } else { MF_STRING };
            let _ = AppendMenuW(menu, flags, OPTION_ID + i, PCWSTR(text.as_ptr()));
        }
        let mut at = POINT { x: x as i32, y: y as i32 };
        let _ = ClientToScreen(hwnd, &mut at);
        let _ = SetForegroundWindow(hwnd);
        let picked = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTALIGN, at.x, at.y, None, hwnd, None);
        let _ = DestroyMenu(menu);
        pick(picked.0 as usize)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn menu_ids_map_to_keys_and_options() {
        use super::{Pick, pick};
        assert_eq!((pick(0), pick(1), pick(8), pick(99)), (None, Some(Pick::Key(0x31)), None, None));
        assert_eq!((pick(100), pick(103), pick(104)), (Some(Pick::Option(0)), Some(Pick::Option(3)), None));
    }

    #[test]
    fn every_clickable_line_has_its_keys_written_next_to_it() {
        for (what, how, key) in super::SHORTCUTS {
            if key.is_some() {
                assert!(!what.is_empty() && how.starts_with("Ctrl"), "{what} {how}");
            }
        }
    }
}

/// Dark popup menus (this list and the tray's), to match the title bar. Windows has no
/// documented call for it: uxtheme's ordinal 135 (SetPreferredAppMode) is the usual way.
/// If it is ever missing, the menus simply stay light.
pub fn use_dark_menus() {
    const FORCE_DARK: i32 = 2;
    unsafe {
        let Ok(lib) = LoadLibraryExW(w!("uxtheme.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) else { return };
        if let Some(f) = GetProcAddress(lib, PCSTR(135 as *const u8)) {
            let set: unsafe extern "system" fn(i32) -> i32 = std::mem::transmute(f);
            set(FORCE_DARK);
        }
    }
}
