//! Everything around the window: one instance only, the tray icon and Start with Windows.
use crate::settings::OPTIONS;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::*;
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};
use windows::Win32::System::Registry::*;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

pub const WINDOW_CLASS: PCWSTR = w!("SquircastWindow");
/// To the main window: a `CMD_*` in wParam. Sent by the tray and by a second start.
pub const WM_SHELL: u32 = WM_APP + 2;
pub const CMD_SHOW: usize = 1;
pub const CMD_QUIT: usize = 3;
/// Turn off, or on again.
pub const CMD_POWER: usize = 5;
const CMD_AUTOSTART: usize = 4;
/// Plus an index into `OPTIONS`.
pub const CMD_OPTION: usize = 10;

pub type Flags = Arc<[AtomicBool; OPTIONS.len()]>;

const WM_TRAY: u32 = WM_APP;
const RUN_KEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const RUN_VALUE: PCWSTR = w!("SquirCast");
/// The names of the value, the instance and the window before the app was renamed.
const OLD_RUN_VALUE: PCWSTR = w!("iPhone Mirroring");
const OLD_INSTANCE: PCWSTR = w!("Local\\iphone-mirror");
const OLD_WINDOW_CLASS: PCWSTR = w!("iPhoneMirrorWindow");
/// Starts hidden in the tray and turned off.
const TRAY_ARG: &str = "--tray";
/// Icon resources of the exe: on (also the window's) and off.
const ICON_ON: u16 = 1;
const ICON_OFF: u16 = 2;
/// To the tray window: the app was turned off or on.
const WM_REFRESH: u32 = WM_APP + 1;
const ICON_TIMER: usize = 1;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

/// Takes the name; false while another process (or an elevated one) has it.
fn claim(name: PCWSTR) -> bool {
    unsafe {
        match CreateMutexW(None, false, name) {
            // Not closed: the system frees it with the process.
            Ok(_) if GetLastError() != ERROR_ALREADY_EXISTS => true,
            Ok(h) => {
                let _ = CloseHandle(h);
                false
            }
            Err(e) => e.code() != ERROR_ACCESS_DENIED.to_hresult(),
        }
    }
}

pub fn starts_off(args: impl IntoIterator<Item = std::ffi::OsString>) -> bool {
    args.into_iter().any(|a| a == TRAY_ARG)
}

/// True for the first instance, which then holds the name until it exits. Otherwise the running
/// window is brought forward (unless this start is `quiet`, in the tray) and the caller should exit.
pub fn single_instance(quiet: bool) -> bool {
    unsafe {
        // The first one may still be starting (its window appears) or closing (the name gets free).
        for _ in 0..60 {
            if claim(w!("Local\\squircast")) {
                return true;
            }
            if let Ok(hwnd) = FindWindowW(WINDOW_CLASS, PCWSTR::null()) {
                let mut pid = 0;
                GetWindowThreadProcessId(hwnd, Some(&mut pid));
                let _ = AllowSetForegroundWindow(pid);
                if !quiet {
                    let _ = PostMessageW(Some(hwnd), WM_SHELL, WPARAM(CMD_SHOW), LPARAM(0));
                }
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        false
    }
}

/// The app under its earlier name would share the phone with this one, and its data folder cannot be
/// moved while it runs. It is asked to quit, which gives the phone its brightness and sound back.
/// False if it is still there after a while.
pub fn end_earlier_version() -> bool {
    end_other(OLD_INSTANCE, OLD_WINDOW_CLASS, Duration::from_secs(12))
}

/// Takes the name of another program, so that it cannot be started again meanwhile either.
fn end_other(name: PCWSTR, class: PCWSTR, longest: Duration) -> bool {
    let began = Instant::now();
    let mut asked: Option<Instant> = None;
    while !claim(name) {
        if began.elapsed() > longest {
            return false;
        }
        // Again now and then: its window may not exist yet.
        if asked.is_none_or(|t| t.elapsed() > Duration::from_secs(3)) {
            if let Ok(hwnd) = unsafe { FindWindowW(class, PCWSTR::null()) } {
                asked = Some(Instant::now());
                let _ = unsafe { PostMessageW(Some(hwnd), WM_SHELL, WPARAM(CMD_QUIT), LPARAM(0)) };
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    true
}

/// False on the "N" editions of Windows until the Media Feature Pack is installed: the video
/// decoder is part of it. The exe loads it only when first used, so this can be said in words.
pub fn media_foundation() -> bool {
    unsafe { LoadLibraryExW(w!("mfplat.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }.is_ok()
}

/// The app cannot go on: say so instead of just disappearing.
pub fn fatal(why: &str) {
    let text = wide(why);
    unsafe { MessageBoxW(None, PCWSTR(text.as_ptr()), w!("SquirCast"), MB_OK | MB_ICONERROR | MB_SETFOREGROUND) };
}

/// A yes or no question outside the mirror window.
pub fn confirm(question: &str) -> bool {
    let text = wide(question);
    unsafe { MessageBoxW(None, PCWSTR(text.as_ptr()), w!("SquirCast"), MB_YESNO | MB_ICONQUESTION | MB_SETFOREGROUND) == IDYES }
}

/// Opens a file in the program Windows has set for it.
pub fn open_file(path: &std::path::Path) {
    let path = wide(&path.to_string_lossy());
    unsafe { ShellExecuteW(None, w!("open"), PCWSTR(path.as_ptr()), None, None, SW_SHOWNORMAL) };
}

fn run_command(exe: &str) -> String {
    format!("\"{exe}\" {TRAY_ARG}")
}

fn has_value(key: PCWSTR, value: PCWSTR) -> bool {
    unsafe { RegGetValueW(HKEY_CURRENT_USER, key, value, RRF_RT_REG_SZ, None, None, None) == ERROR_SUCCESS }
}

fn autostart() -> bool {
    has_value(RUN_KEY, RUN_VALUE)
}

fn write_autostart(key: PCWSTR, exe: Option<&str>) {
    unsafe {
        let _ = RegDeleteKeyValueW(HKEY_CURRENT_USER, key, OLD_RUN_VALUE);
        match exe {
            None => {
                let _ = RegDeleteKeyValueW(HKEY_CURRENT_USER, key, RUN_VALUE);
            }
            Some(exe) => {
                let v = wide(&run_command(exe));
                let _ = RegSetKeyValueW(HKEY_CURRENT_USER, key, RUN_VALUE, REG_SZ.0, Some(v.as_ptr().cast()), (v.len() * 2) as u32);
            }
        }
    }
}

fn set_autostart(on: bool) {
    if !on {
        write_autostart(RUN_KEY, None);
    } else if let Ok(exe) = std::env::current_exe() {
        write_autostart(RUN_KEY, Some(&exe.to_string_lossy()));
    }
}

/// Start with Windows ticked under the earlier name stays ticked, now for this exe.
fn migrate_autostart() {
    if has_value(RUN_KEY, OLD_RUN_VALUE) {
        set_autostart(true);
    }
}

/// The icon resources of the exe (see the app's build.rs).
fn icon_id(on: bool) -> u16 {
    if on { ICON_ON } else { ICON_OFF }
}

/// The coloured icon (on) or the grey one (off) at a size. A program without them (the demo,
/// the tests) gets Windows' plain one.
pub fn icon(instance: HINSTANCE, size: i32, on: bool) -> windows::core::Result<HICON> {
    let name = PCWSTR(icon_id(on) as usize as *const u16);
    unsafe {
        match LoadImageW(Some(instance), name, IMAGE_ICON, size, size, LR_DEFAULTCOLOR) {
            Ok(h) => Ok(HICON(h.0)),
            Err(_) => LoadIconW(None, IDI_APPLICATION),
        }
    }
}

struct State {
    main: isize,
    options: Flags,
    off: Arc<AtomicBool>,
    /// On and off.
    icons: [HICON; 2],
    taskbar_created: u32,
}

thread_local! {
    static STATE: std::cell::OnceCell<State> = const { std::cell::OnceCell::new() };
}

fn tooltip(off: bool) -> &'static str {
    if off { "SquirCast (off)" } else { "SquirCast" }
}

fn power_label(off: bool) -> &'static str {
    if off { "Turn on" } else { "Turn off" }
}

fn icon_data(hwnd: HWND, s: &State) -> NOTIFYICONDATAW {
    let off = s.off.load(Ordering::Relaxed);
    let mut d = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
        uCallbackMessage: WM_TRAY,
        hIcon: s.icons[off as usize],
        ..Default::default()
    };
    for (to, from) in d.szTip.iter_mut().zip(tooltip(off).encode_utf16()) {
        *to = from;
    }
    d
}

/// Changes the icon, or adds it if it is not there. False while Explorer does not take it.
fn put(notify: impl Fn(NOTIFY_ICON_MESSAGE) -> bool) -> bool {
    notify(NIM_MODIFY) || notify(NIM_ADD)
}

/// At sign-in Explorer may be too busy to answer: tried again until the icon is there, or an app
/// started in the tray could not be reached.
fn place(hwnd: HWND, s: &State) {
    let d = icon_data(hwnd, s);
    unsafe {
        if put(|m| Shell_NotifyIconW(m, &d).as_bool()) {
            let _ = KillTimer(Some(hwnd), ICON_TIMER);
        } else {
            SetTimer(Some(hwnd), ICON_TIMER, 2000, None);
        }
    }
}

fn post(main: isize, cmd: usize) {
    let _ = unsafe { PostMessageW(Some(HWND(main as *mut _)), WM_SHELL, WPARAM(cmd), LPARAM(0)) };
}

unsafe fn menu(hwnd: HWND, s: &State) {
    unsafe {
        let Ok(m) = CreatePopupMenu() else { return };
        let check = |on| if on { MF_STRING | MF_CHECKED } else { MF_STRING };
        let auto = autostart();
        let power = wide(power_label(s.off.load(Ordering::Relaxed)));
        let _ = AppendMenuW(m, MF_STRING, CMD_POWER, PCWSTR(power.as_ptr()));
        let _ = AppendMenuW(m, check(auto), CMD_AUTOSTART, w!("Start with Windows"));
        let _ = AppendMenuW(m, MF_SEPARATOR, 0, PCWSTR::null());
        for (i, what) in OPTIONS.iter().enumerate() {
            let text = wide(what);
            let _ = AppendMenuW(m, check(s.options[i].load(Ordering::Relaxed)), CMD_OPTION + i, PCWSTR(text.as_ptr()));
        }
        let _ = AppendMenuW(m, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(m, MF_STRING, CMD_QUIT, w!("Quit"));
        let mut p = POINT::default();
        let _ = GetCursorPos(&mut p);
        // Without this the menu does not close when clicking elsewhere.
        let _ = SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenu(m, TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON, p.x, p.y, None, hwnd, None).0 as usize;
        let _ = DestroyMenu(m);
        match cmd {
            CMD_AUTOSTART => set_autostart(!auto),
            0 => {}
            _ => post(s.main, cmd),
        }
    }
}

extern "system" fn tray_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    STATE.with(|cell| unsafe {
        if let Some(s) = cell.get() {
            if msg == WM_TRAY {
                match lp.0 as u32 {
                    WM_LBUTTONUP => post(s.main, CMD_SHOW),
                    WM_RBUTTONUP => menu(hwnd, s),
                    _ => {}
                }
                return LRESULT(0);
            }
            // Explorer restarted: the icon is gone.
            if msg == s.taskbar_created {
                place(hwnd, s);
            }
            if msg == WM_REFRESH || msg == WM_TIMER {
                place(hwnd, s);
                return LRESULT(0);
            }
            if msg == WM_DESTROY {
                let _ = Shell_NotifyIconW(NIM_DELETE, &icon_data(hwnd, s));
                PostQuitMessage(0);
                return LRESULT(0);
            }
        }
        DefWindowProcW(hwnd, msg, wp, lp)
    })
}

/// The tray icon, on its own thread so that an open menu does not freeze the picture.
/// Dropping it removes the icon.
pub struct Tray {
    hwnd: Arc<AtomicIsize>,
    thread: Option<std::thread::JoinHandle<()>>,
}

pub fn tray(main: HWND, options: Flags, off: Arc<AtomicBool>) -> Tray {
    migrate_autostart();
    let main = main.0 as isize;
    let hwnd = Arc::new(AtomicIsize::new(0));
    let slot = hwnd.clone();
    let (ready, wait) = mpsc::channel();
    let thread = std::thread::spawn(move || unsafe {
        let made = (|| -> windows::core::Result<HWND> {
            let instance = GetModuleHandleW(None)?;
            let class = w!("SquircastTray");
            let wc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(tray_proc),
                hInstance: instance.into(),
                lpszClassName: class,
                ..Default::default()
            };
            RegisterClassExW(&wc);
            let hwnd = CreateWindowExW(Default::default(), class, class, WS_POPUP, 0, 0, 0, 0, None, None, Some(instance.into()), None)?;
            let size = GetSystemMetrics(SM_CXSMICON);
            let icons = [icon(instance.into(), size, true)?, icon(instance.into(), size, false)?];
            let state = State { main, options, off, icons, taskbar_created: RegisterWindowMessageW(w!("TaskbarCreated")) };
            STATE.with(|c| {
                let s = c.get_or_init(|| state);
                place(hwnd, s);
            });
            Ok(hwnd)
        })();
        let Ok(hwnd) = made else {
            let _ = ready.send(());
            return;
        };
        slot.store(hwnd.0 as isize, Ordering::Relaxed);
        let _ = ready.send(());
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            DispatchMessageW(&msg);
        }
    });
    let _ = wait.recv();
    Tray { hwnd, thread: Some(thread) }
}

impl Tray {
    /// False if the icon could not be made: the window must then not be hidden.
    pub fn exists(&self) -> bool {
        self.hwnd.load(Ordering::Relaxed) != 0
    }

    /// The app was turned off or on: change the icon.
    pub fn refresh(&self) {
        let hwnd = self.hwnd.load(Ordering::Relaxed);
        if hwnd != 0 {
            let _ = unsafe { PostMessageW(Some(HWND(hwnd as *mut _)), WM_REFRESH, WPARAM(0), LPARAM(0)) };
        }
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        let hwnd = self.hwnd.load(Ordering::Relaxed);
        if hwnd == 0 {
            return;
        }
        // An open menu would keep the thread busy: cancel it, then close.
        unsafe {
            let hwnd = HWND(hwnd as *mut _);
            let _ = PostMessageW(Some(hwnd), WM_CANCELMODE, WPARAM(0), LPARAM(0));
            let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_start_while_the_first_one_closes_takes_over() {
        let name = w!("Local\\squircast-test");
        let first = unsafe { CreateMutexW(None, false, name) }.unwrap();
        assert!(!claim(name));
        assert!(!claim(name));
        unsafe { CloseHandle(first) }.unwrap();
        assert!(claim(name));
    }

    #[test]
    fn the_earlier_app_is_asked_to_quit_and_waited_for() {
        const NAME: PCWSTR = w!("Local\\squircast-test-earlier");
        const CLASS: PCWSTR = w!("SquircastTestEarlier");
        let (ready, wait) = mpsc::channel();
        let earlier = std::thread::spawn(move || unsafe {
            extern "system" fn plain(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
                unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
            }
            let held = CreateMutexW(None, false, NAME).unwrap();
            RegisterClassExW(&WNDCLASSEXW { cbSize: size_of::<WNDCLASSEXW>() as u32, lpfnWndProc: Some(plain), lpszClassName: CLASS, ..Default::default() });
            let hwnd = CreateWindowExW(Default::default(), CLASS, CLASS, WS_POPUP, 0, 0, 0, 0, None, None, None, None).unwrap();
            ready.send(()).unwrap();
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).0 > 0 && (msg.message, msg.wParam.0) != (WM_SHELL, CMD_QUIT) {
                DispatchMessageW(&msg);
            }
            // Giving the phone its brightness back takes a moment.
            std::thread::sleep(Duration::from_millis(300));
            DestroyWindow(hwnd).unwrap();
            CloseHandle(held).unwrap();
        });
        wait.recv().unwrap();
        assert!(end_other(NAME, CLASS, Duration::from_secs(10)));
        earlier.join().unwrap();

        let stuck = w!("Local\\squircast-test-stuck");
        let held = unsafe { CreateMutexW(None, false, stuck) }.unwrap();
        assert!(!end_other(stuck, w!("SquircastTestNone"), Duration::from_millis(150)), "not waited for without end");
        unsafe { CloseHandle(held) }.unwrap();
    }

    #[test]
    fn an_icon_that_explorer_did_not_take_is_added_later() {
        let there = std::cell::Cell::new(false);
        let busy = std::cell::Cell::new(true);
        let explorer = |m: NOTIFY_ICON_MESSAGE| {
            if m == NIM_ADD && !busy.get() {
                there.set(true);
            }
            there.get()
        };
        assert!(!put(explorer), "tried again by the timer");
        busy.set(false);
        assert!(put(explorer) && there.get());
        assert!(put(explorer), "there already: only changed");
    }

    #[test]
    fn only_the_tray_argument_starts_turned_off() {
        let of = |a: &[&str]| starts_off(a.iter().map(Into::into));
        assert!(of(&["squircast.exe", "--tray"]));
        assert!(!of(&["squircast.exe"]));
        assert_eq!((tooltip(false), tooltip(true)), ("SquirCast", "SquirCast (off)"));
        assert_eq!((power_label(false), power_label(true)), ("Turn off", "Turn on"));
    }

    #[test]
    fn start_with_windows_replaces_the_old_value() {
        // A key of our own: the real Run key is not touched.
        let key = wide(&format!("Software\\squircast-test-{}", std::process::id()));
        let key = PCWSTR(key.as_ptr());
        let old = wide("x");
        unsafe { RegSetKeyValueW(HKEY_CURRENT_USER, key, OLD_RUN_VALUE, REG_SZ.0, Some(old.as_ptr().cast()), 4) }.ok().unwrap();
        write_autostart(key, Some("m.exe"));
        assert!(has_value(key, RUN_VALUE) && !has_value(key, OLD_RUN_VALUE));
        write_autostart(key, None);
        assert!(!has_value(key, RUN_VALUE));
        unsafe { RegDeleteKeyW(HKEY_CURRENT_USER, key) }.ok().unwrap();
    }

    #[test]
    fn the_tray_shows_the_icon_of_the_current_state() {
        assert_eq!((icon_id(true), icon_id(false)), (1, 2));
        let [on, grey] = [1, 2].map(|n| HICON(n as *mut _));
        let off = Arc::new(AtomicBool::new(false));
        let s = State { main: 0, options: Arc::default(), off: off.clone(), icons: [on, grey], taskbar_created: 0 };
        // Also what is added again after Explorer restarts.
        assert_eq!(icon_data(HWND::default(), &s).hIcon, on);
        off.store(true, Ordering::Relaxed);
        assert_eq!(icon_data(HWND::default(), &s).hIcon, grey);
    }

    #[test]
    fn run_command_is_quoted_and_starts_in_the_tray() {
        assert_eq!(run_command(r"C:\Program Files\m.exe"), "\"C:\\Program Files\\m.exe\" --tray");
    }
}
