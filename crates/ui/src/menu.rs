//! The list of shortcuts and options, opened from the three dots in the title bar.
use crate::settings::OPTIONS;
use std::sync::mpsc;
use windows::Win32::Foundation::{HWND, LPARAM, POINT, WPARAM};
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

/// To the main window when the menu has closed: the clicked line's id in wParam, 0 for none.
pub const WM_MENU: u32 = WM_APP + 3;

/// Menu ids of the ticked lines.
const OPTION_ID: usize = 100;

#[derive(Debug, PartialEq)]
pub enum Pick {
    Key(u16),
    /// Index into `OPTIONS`.
    Option(usize),
}

pub fn pick(id: usize) -> Option<Pick> {
    match id.checked_sub(OPTION_ID) {
        Some(i) => (i < OPTIONS.len()).then_some(Pick::Option(i)),
        None => SHORTCUTS.get(id.checked_sub(1)?)?.2.map(Pick::Key),
    }
}

/// A menu that is open. `WM_MENU` tells when it is not any more.
pub struct Open(isize);

impl Open {
    /// Closes it without a choice.
    pub fn cancel(&self) {
        let _ = unsafe { PostMessageW(Some(HWND(self.0 as *mut _)), WM_CANCELMODE, WPARAM(0), LPARAM(0)) };
    }
}

/// Shows the menu at a window position, on its own thread like the tray's, so that the picture
/// goes on. The answer comes as `WM_MENU`.
pub fn show(main: HWND, x: f32, y: f32, on: [bool; OPTIONS.len()], status: String) -> Option<Open> {
    let mut at = POINT { x: x as i32, y: y as i32 };
    let _ = unsafe { ClientToScreen(main, &mut at) };
    open(main, move |hwnd| track(hwnd, at, on, &status))
}

/// Runs `track` on a new thread with a window of that thread: a menu needs one to belong to.
fn open(main: HWND, track: impl FnOnce(HWND) -> usize + Send + 'static) -> Option<Open> {
    let main = main.0 as isize;
    let (ready, wait) = mpsc::channel();
    std::thread::spawn(move || unsafe {
        // Not owned by the main window: that would tie the two threads' input together.
        let Ok(hwnd) = CreateWindowExW(Default::default(), w!("STATIC"), None, WS_POPUP, 0, 0, 0, 0, None, None, None, None) else { return };
        let _ = ready.send(hwnd.0 as isize);
        let id = track(hwnd);
        let main = HWND(main as *mut _);
        // The keyboard goes back to the phone, unless another program was clicked.
        if GetForegroundWindow() == hwnd && IsWindowVisible(main).as_bool() {
            let _ = SetForegroundWindow(main);
        }
        let _ = DestroyWindow(hwnd);
        let _ = PostMessageW(Some(main), WM_MENU, WPARAM(id), LPARAM(0));
    });
    wait.recv().ok().map(Open)
}

/// The menu itself; returns the id of the clicked line.
fn track(hwnd: HWND, at: POINT, on: [bool; OPTIONS.len()], status: &str) -> usize {
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return 0 };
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
        // Without this the menu does not close when clicking elsewhere.
        let _ = SetForegroundWindow(hwnd);
        let picked = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTALIGN, at.x, at.y, None, hwnd, None);
        let _ = DestroyMenu(menu);
        picked.0 as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// With a stand-in for the menu: a real one would open on the desktop.
    #[test]
    fn an_open_menu_does_not_hold_up_the_window_and_can_be_cancelled() {
        let main = unsafe { CreateWindowExW(Default::default(), w!("STATIC"), None, WS_POPUP, 0, 0, 0, 0, None, None, None, None) }.unwrap();
        let answer = || {
            let mut msg = MSG::default();
            unsafe { PeekMessageW(&mut msg, Some(main), WM_MENU, WM_MENU, PM_REMOVE) }.as_bool().then_some(msg.wParam.0)
        };
        let (end, ended) = mpsc::channel();
        let menu = open(main, move |_| {
            let mut msg = MSG::default();
            while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 && msg.message != WM_CANCELMODE {}
            let _ = end.send(());
            7
        })
        .unwrap();
        assert!(ended.try_recv().is_err() && answer().is_none(), "still open, and this thread goes on");
        menu.cancel();
        ended.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
        let since = std::time::Instant::now();
        let got = loop {
            if let Some(id) = answer() {
                break Some(id);
            }
            if since.elapsed().as_secs() >= 10 {
                break None;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        };
        assert_eq!(got, Some(7));
        unsafe { DestroyWindow(main) }.unwrap();
    }

    #[test]
    fn menu_ids_map_to_keys_and_options() {
        assert_eq!((pick(0), pick(1), pick(8), pick(99)), (None, Some(Pick::Key(0x31)), None, None));
        assert_eq!((pick(100), pick(104), pick(105), pick(106)), (Some(Pick::Option(0)), Some(Pick::Option(4)), Some(Pick::Option(5)), None));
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
