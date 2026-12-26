//! The window: message handling, animation and the link between phone events and drawing.
use crate::hooks::{self, Step};
use crate::keymap::{self, Mods};
use crate::layout::{ASPECT, ZOOM_MAX, ZOOM_MIN, zoom_width_dip, Layout, Size, point};
use crate::render::{BarButton, Card, Renderer, Scene, button_rects, row_rects};
use crate::scroll::{PAD_ASPECT, Pad, Pinch, Scroll};
use crate::settings::{self, Settings};
use crate::shell::{self, Tray, WM_SHELL};
use crate::menu::{self, Pick};
use crate::clip;
use crate::setup::{self, Pc, Row};
use crate::touchpad::{self, PadFrame};
use anyhow::{Context, Result};
use mirror_core::{Button, Input, LinkEvent, LinkState, Need, Phase, Point};
use mirror_video::{Codec, Decoder};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Instant;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::UI::Shell::{FOLDERID_Pictures, KF_FLAG_DEFAULT, SHGetKnownFolderPath};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::DwmFlush;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
use windows::Win32::System::DataExchange::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::*;
use windows::Win32::System::Ole::CF_UNICODETEXT;
use windows::Win32::System::RemoteDesktop::{NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification, WTSUnRegisterSessionNotification};
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::{DragAcceptFiles, DragFinish, DragQueryFileW, HDROP, ShellExecuteW};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::PCWSTR;

const WM_LINK: u32 = WM_APP + 1;
/// Ctrl+Alt+Shift+H, from any program. The text of the option names it too.
const HOTKEY_ID: i32 = 1;
const HOTKEY_MODS: HOT_KEY_MODIFIERS = HOT_KEY_MODIFIERS(MOD_CONTROL.0 | MOD_ALT.0 | MOD_SHIFT.0 | MOD_NOREPEAT.0);
/// Finger travel for one wheel notch, in dips.
const NOTCH_DIP: f32 = 70.0;
/// How long a right click holds the finger down: iOS opens its menus at about half a second.
const LONG_PRESS: std::time::Duration = std::time::Duration::from_millis(550);
/// Windows turns a touchpad swipe into wheel steps too, with its own glide: ignored this long.
const PAD_WHEEL_BLOCK: f32 = 1.5;
/// How long a toast stays, and the fade at its end, seconds.
const TOAST: f32 = 2.0;
const TOAST_FADE: f32 = 0.3;

/// More pictures waiting than this (half a second) are not caught up on.
const BACKLOG: usize = 30;
/// How often the PC is looked at again while the setup list is up.
const SETUP_AGAIN: std::time::Duration = std::time::Duration::from_secs(3);
/// How long until a missing video decoder is looked for again.
const DECODER_AGAIN: std::time::Duration = std::time::Duration::from_secs(5);
/// A graphics driver update takes some seconds.
const GIVE_UP: std::time::Duration = std::time::Duration::from_secs(30);

fn toast_alpha(age: f32) -> f32 {
    ((TOAST - age) / TOAST_FADE).clamp(0.0, 1.0)
}

/// Both contacts of a pad report in one message parameter.
fn pack(points: [(f32, f32); 2]) -> isize {
    let q = |v: f32| (v.clamp(0.0, 1.0) * 65535.0).round() as u64;
    (q(points[0].0) | q(points[0].1) << 16 | q(points[1].0) << 32 | q(points[1].1) << 48) as isize
}

fn unpack(v: isize) -> [(f32, f32); 2] {
    let f = |shift: u32| ((v as u64 >> shift) & 0xFFFF) as f32 / 65535.0;
    [(f(0), f(16)), (f(32), f(48))]
}

/// What Windows says about the whole PC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum System {
    Sleep,
    Wake,
    /// Signing out, shutting down or restarting.
    End,
    /// Turned off and on again from the tray, or by locking and unlocking the PC.
    Off,
    On,
}

/// Window messages are queued here and handled outside the window procedure, so no
/// call made while handling one can re-enter the app state.
struct Msg {
    msg: u32,
    wp: usize,
    lp: isize,
    /// As they were when the message came: by the time it is handled they may be up again.
    mods: Mods,
}

thread_local! {
    static QUEUE: RefCell<VecDeque<Msg>> = const { RefCell::new(VecDeque::new()) };
    /// Called straight from the window procedure: Windows goes on as soon as that returns.
    static SYSTEM: RefCell<Option<Box<dyn Fn(System)>>> = const { RefCell::new(None) };
}

fn push(msg: u32, wp: usize, lp: isize) {
    QUEUE.with(|q| q.borrow_mut().push_back(Msg { msg, wp, lp, mods: mods_now() }));
}

/// The modifiers as of the message that is being dispatched.
fn mods_now() -> Mods {
    Mods { ctrl: key_down(VK_CONTROL), shift: key_down(VK_SHIFT), alt: key_down(VK_MENU) }
}

fn system(s: System) {
    SYSTEM.with(|f| {
        if let Some(f) = &*f.borrow() {
            f(s);
        }
    });
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONDOWN | WM_MOUSEMOVE | WM_MOUSELEAVE | WM_MOUSEWHEEL | WM_MOUSEHWHEEL
            | WM_KEYDOWN | WM_KEYUP | WM_CHAR | WM_KILLFOCUS | WM_CAPTURECHANGED | WM_LINK | WM_DISPLAYCHANGE | WM_CLOSE | WM_DROPFILES | WM_SHELL | WM_HOTKEY | WM_WTSSESSION_CHANGE | menu::WM_MENU => {
                push(msg, wp.0, lp.0);
                LRESULT(0)
            }
            WM_INPUT => {
                for f in touchpad::read(lp) {
                    push(WM_INPUT, f.fingers as usize, pack(f.points));
                }
                DefWindowProcW(hwnd, msg, wp, lp)
            }
            WM_DPICHANGED => {
                // lp points at a RECT that dies with this call: pass its position by value.
                let r = *(lp.0 as *const RECT);
                push(msg, wp.0, ((r.left as u16 as u32) | ((r.top as u16 as u32) << 16)) as i32 as isize);
                LRESULT(0)
            }
            // Alt combinations arrive as system keys. Alt+F4 still closes.
            WM_SYSKEYDOWN if wp.0 != VK_F4.0 as usize => {
                push(WM_KEYDOWN, wp.0, lp.0);
                LRESULT(0)
            }
            WM_SYSKEYUP => {
                push(WM_KEYUP, wp.0, lp.0);
                LRESULT(0)
            }
            WM_SYSCHAR => LRESULT(0),
            WM_ERASEBKGND => LRESULT(1),
            WM_POWERBROADCAST => {
                match wp.0 as u32 {
                    PBT_APMSUSPEND => system(System::Sleep),
                    PBT_APMRESUMEAUTOMATIC => system(System::Wake),
                    _ => {}
                }
                LRESULT(1)
            }
            WM_ENDSESSION => {
                // Windows may end the process right after this.
                if wp.0 != 0 {
                    system(System::End);
                    push(WM_SHELL, shell::CMD_QUIT, 0);
                }
                LRESULT(0)
            }
            WM_PAINT => {
                let _ = ValidateRect(Some(hwnd), None);
                LRESULT(0)
            }
            WM_DESTROY => {
                let _ = UnregisterHotKey(Some(hwnd), HOTKEY_ID);
                let _ = WTSUnRegisterSessionNotification(hwnd);
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}

struct Spring {
    x: f32,
    v: f32,
    target: f32,
}

impl Spring {
    fn at(x: f32) -> Self {
        Spring { x, v: 0.0, target: x }
    }
    fn moving(&self) -> bool {
        self.x != self.target
    }
    /// Slightly under-damped, like the Mac's window animations.
    fn step(&mut self, dt: f32, settle: f32) {
        let mut left = dt;
        while left > 0.0 {
            let h = left.min(0.004);
            self.v += ((self.target - self.x) * 260.0 - self.v * 27.0) * h;
            self.x += self.v * h;
            left -= h;
        }
        if (self.target - self.x).abs() < settle && self.v.abs() < settle * 10.0 {
            self.x = self.target;
            self.v = 0.0;
        }
    }
}

struct App {
    hwnd: HWND,
    render: Renderer,
    input: Box<dyn Fn(Input) + Send>,
    events: mpsc::Receiver<LinkEvent>,
    decoder: Option<Decoder>,
    /// When the PC last could not decode the video at all.
    no_decoder: Option<Instant>,
    /// The graphics device is gone, and since when drawing has failed.
    broken: bool,
    failing: Option<Instant>,
    /// The phone's screen in pixels, if it said so, and the shape of the picture shown.
    screen: Option<(u32, u32)>,
    aspect: f32,
    last_keyframe_request: Option<Instant>,
    /// Pictures were dropped: the ones up to the next key frame are of no use.
    wait_key: bool,
    state: LinkState,
    name: String,
    /// What the connection last stopped at, and how the stream's phone is reached.
    need: Option<Need>,
    wifi: bool,
    codec: Codec,
    /// No iPhone was ever connected to this PC.
    new: bool,
    pc: Pc,
    looked: Instant,
    setup: Option<Vec<Row>>,
    test_picture: bool,

    zoom: i32,
    dpi: f32,
    width: Spring,
    /// Degrees, unwrapped so the animation takes the short way round.
    angle: Spring,
    /// The phone's own reported rotation, before the user's extra turn below.
    phone_angle: u16,
    /// A software-only extra turn on top of the phone's rotation (Ctrl+R): 0, 90, 180 or 270.
    extra_angle: u16,
    /// Screen position of the phone's centre.
    center: (f32, f32),

    bar_alpha: f32,
    bar_wanted: bool,
    hover: Option<BarButton>,
    pressed: Option<BarButton>,
    leave_at: Option<Instant>,
    tracking: bool,
    /// Cursor position and phone centre when a title bar drag began.
    drag: Option<((i32, i32), (f32, f32))>,
    touch: Option<Point>,
    /// A right click's held finger and when it went down.
    long_press: Option<(Point, Instant)>,
    scroll: Scroll,
    pinch: Pinch,
    pad: Pad,
    last_pad: Option<Instant>,
    pointer: (f32, f32),
    /// Forwarded keys that are down: (virtual key, usage, modifiers).
    held: Vec<(u16, u16, Vec<u16>)>,
    surrogate: u16,
    spin: f32,

    dirty: bool,
    /// Shape the window region was last built for.
    region: Option<(i32, i32, i32, bool)>,
    region_set: bool,
    last_tick: Instant,
    trace: Option<std::fs::File>,
    script: VecDeque<Step>,
    script_start: Instant,

    settings: Settings,
    /// Shared with the tray menu's tick.
    /// The ticked menu lines, shared likewise.
    options: shell::Flags,
    tray: Option<Tray>,
    /// The three dots' menu, while it is open.
    menu: Option<menu::Open>,
    hidden: bool,
    /// Turned off: hidden, and no phone is looked for. Shared with the tray.
    off: Arc<AtomicBool>,
    toast: Option<(String, Instant)>,
    /// The phone's sound is not played here (Ctrl+M); not remembered between runs.
    muted: Arc<AtomicBool>,
    /// The last picture from the phone (hash) and the clipboard's sequence number after it.
    picture: Option<(u64, u32)>,
    /// The clipboard's text; the tests do not read the real one.
    clipboard: fn(HWND) -> Option<String>,
}

fn lo_hi(lp: isize) -> (i32, i32) {
    (lp as i16 as i32, (lp >> 16) as i16 as i32)
}

fn key_down(vk: VIRTUAL_KEY) -> bool {
    unsafe { GetKeyState(vk.0 as i32) < 0 }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

fn clipboard_get(hwnd: HWND) -> Option<String> {
    unsafe {
        clip::open(hwnd).ok()?;
        let text = GetClipboardData(CF_UNICODETEXT.0 as u32).ok().and_then(|h| {
            let g = HGLOBAL(h.0);
            let p = GlobalLock(g) as *const u16;
            if p.is_null() {
                return None;
            }
            let s = std::slice::from_raw_parts(p, GlobalSize(g) / 2);
            let len = s.iter().position(|&c| c == 0).unwrap_or(s.len());
            let out = String::from_utf16_lossy(&s[..len]);
            let _ = GlobalUnlock(g);
            Some(out)
        });
        let _ = CloseClipboard();
        text
    }
}

fn clipboard_set(hwnd: HWND, text: &str) {
    let text = wide(text);
    unsafe {
        if clip::open(hwnd).is_err() {
            return;
        }
        let _ = EmptyClipboard();
        if let Ok(g) = GlobalAlloc(GMEM_MOVEABLE, text.len() * 2) {
            let p = GlobalLock(g) as *mut u16;
            if !p.is_null() {
                std::ptr::copy_nonoverlapping(text.as_ptr(), p, text.len());
                let _ = GlobalUnlock(g);
                // On success the system owns the memory.
                if SetClipboardData(CF_UNICODETEXT.0 as u32, Some(HANDLE(g.0))).is_err() {
                    let _ = GlobalFree(Some(g));
                }
            }
        }
        let _ = CloseClipboard();
    }
}

fn work_area(hwnd: HWND) -> RECT {
    unsafe {
        let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        let _ = GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mut mi);
        mi.rcWork
    }
}

fn cursor() -> (i32, i32) {
    let mut p = POINT::default();
    let _ = unsafe { GetCursorPos(&mut p) };
    (p.x, p.y)
}

impl App {
    fn new(
        hwnd: HWND,
        render: Renderer,
        input: Box<dyn Fn(Input) + Send>,
        events: mpsc::Receiver<LinkEvent>,
        settings: Settings,
        muted: Arc<AtomicBool>,
    ) -> Self {
        App {
            hwnd,
            render,
            input,
            events,
            decoder: None,
            no_decoder: None,
            broken: false,
            failing: None,
            screen: None,
            aspect: ASPECT,
            last_keyframe_request: None,
            wait_key: false,
            state: LinkState::Searching,
            name: String::new(),
            need: None,
            wifi: false,
            codec: Codec::Hevc,
            // Not looked at here: `run` does, so that tests start with a PC that lacks nothing.
            new: false,
            pc: Pc { apple: true, decoder: None },
            looked: Instant::now(),
            setup: None,
            test_picture: std::env::var_os("MIRROR_TEST_PICTURE").is_some(),
            zoom: 0,
            dpi: 1.0,
            width: Spring::at(1.0),
            angle: Spring::at(0.0),
            phone_angle: 0,
            extra_angle: 0,
            center: (0.0, 0.0),
            bar_alpha: 0.0,
            bar_wanted: false,
            hover: None,
            pressed: None,
            leave_at: None,
            tracking: false,
            drag: None,
            touch: None,
            long_press: None,
            scroll: Scroll::default(),
            pinch: Pinch::default(),
            pad: Pad::default(),
            last_pad: None,
            pointer: (0.0, 0.0),
            held: Vec::new(),
            surrogate: 0,
            spin: 0.0,
            dirty: true,
            region: None,
            region_set: false,
            last_tick: Instant::now(),
            trace: std::env::var_os("MIRROR_TRACE").and_then(|p| std::fs::File::create(p).ok()),
            script: hooks::parse_script(&std::env::var("MIRROR_SCRIPT").unwrap_or_default()).into(),
            script_start: Instant::now(),
            options: Arc::new(settings.options.map(AtomicBool::new)),
            settings,
            tray: None,
            menu: None,
            hidden: false,
            off: Arc::default(),
            muted,
            toast: None,
            picture: None,
            clipboard: clipboard_get,
        }
    }

    fn log(&mut self, line: std::fmt::Arguments) {
        if let Some(f) = &mut self.trace {
            use std::io::Write;
            let _ = writeln!(f, "{:6} {line}", self.script_start.elapsed().as_millis());
        }
    }

    fn send(&mut self, i: Input) {
        match &i {
            Input::PasteImage(png) => self.log(format_args!("PasteImage({} bytes)", png.len())),
            _ => self.log(format_args!("{i:?}")),
        }
        (self.input)(i);
    }

    fn send_all(&mut self, v: Vec<Input>) {
        for i in v {
            self.send(i);
        }
    }

    fn fit(&self, zoom: i32, deg: f32) -> f32 {
        let r = work_area(self.hwnd);
        Layout::fit_width(self.aspect, zoom_width_dip(zoom), self.dpi, deg.to_radians(), (r.right - r.left) as f32, (r.bottom - r.top) as f32)
    }

    fn animating_window(&self) -> bool {
        self.width.moving() || self.angle.moving()
    }

    /// The layout used for the window. The window keeps one size, big enough for every zoom step
    /// and rotation, so zooming only redraws: resizing the window itself stutters.
    fn view(&self) -> Layout {
        let l = Layout::shaped(self.aspect, self.width.x, self.dpi, self.angle.x.to_radians());
        let at = |deg: f32| Layout::shaped(self.aspect, self.fit(ZOOM_MAX, deg) * 1.05, self.dpi, deg.to_radians());
        let (up, side) = (at(0.0), at(90.0));
        l.on_canvas(up.win_w.max(side.win_w), up.win_h.max(side.win_h))
    }

    fn set_zoom(&mut self, zoom: i32) {
        let mut zoom = zoom.clamp(ZOOM_MIN, ZOOM_MAX);
        // Steps that the screen is too small to show would do nothing: do not count them.
        while zoom > ZOOM_MIN && (self.fit(zoom, self.angle.target) - self.fit(zoom - 1, self.angle.target)).abs() < 3.0 {
            zoom -= 1;
        }
        self.zoom = zoom;
        self.width.target = self.fit(zoom, self.angle.target);
        self.dirty = true;
        self.remember();
    }

    fn remember(&mut self) {
        let center = Some((self.center.0.round() as i32, self.center.1.round() as i32));
        let options = std::array::from_fn(|i| self.option(i));
        let s = Settings { center, zoom: self.zoom, options };
        if s != self.settings {
            s.save();
            self.settings = s;
        }
    }

    fn option(&self, i: usize) -> bool {
        self.options[i].load(Ordering::Relaxed)
    }

    /// A ticked menu line was clicked.
    fn toggle(&mut self, i: usize) {
        let on = !self.option(i);
        self.options[i].store(on, Ordering::Relaxed);
        if i == settings::ON_TOP {
            self.apply_on_top();
        }
        if i == settings::HIDE_FROM_CAPTURE {
            self.apply_hide_from_capture();
        }
        if i == settings::GLOBAL_HOTKEY {
            self.apply_global_hotkey();
        }
        if let Some(input) = option_input(i, on) {
            self.send(input);
        }
        self.remember();
    }

    fn apply_on_top(&self) {
        let band = if self.option(settings::ON_TOP) { HWND_TOPMOST } else { HWND_NOTOPMOST };
        let _ = unsafe { SetWindowPos(self.hwnd, Some(band), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE) };
    }

    /// Windows gives no guarantee here, so the menu calls this "hide", not "protect". Off by
    /// default: others showing the phone on purpose (screen share, recording) must opt in to lose it.
    fn apply_hide_from_capture(&self) {
        let affinity = if self.option(settings::HIDE_FROM_CAPTURE) { WDA_EXCLUDEFROMCAPTURE } else { WDA_NONE };
        let _ = unsafe { SetWindowDisplayAffinity(self.hwnd, affinity) };
        unsafe { let _ = DwmFlush(); }
    }

    fn apply_global_hotkey(&mut self) {
        if !self.option(settings::GLOBAL_HOTKEY) {
            let _ = unsafe { UnregisterHotKey(Some(self.hwnd), HOTKEY_ID) };
        } else if let Err(e) = unsafe { RegisterHotKey(Some(self.hwnd), HOTKEY_ID, HOTKEY_MODS, VK_H.0 as u32) } {
            self.log(format_args!("global shortcut: {e}"));
            self.notice("Another program uses Ctrl+Alt+Shift+H".into());
        }
    }

    /// Ctrl+S: the phone's screen, saved in Pictures and put on the clipboard.
    fn screenshot_to_pictures(&mut self) {
        if !self.showing_picture() {
            return;
        }
        let angle = self.view().angle;
        let saved = self.render.screen_shot(angle).and_then(|(w, h, p)| {
            let png = clip::png(w, h, &p)?;
            let folder = pictures_folder()?.join("SquirCast");
            std::fs::create_dir_all(&folder)?;
            std::fs::write(folder.join(shot_name()), &png)?;
            Ok(clip::set_image(self.hwnd, &png).is_ok())
        });
        match saved {
            Ok(copied) => self.notice(if copied { "Screenshot saved and copied" } else { "Screenshot saved" }.into()),
            Err(e) => {
                self.log(format_args!("screenshot: {e:#}"));
                self.notice("Screenshot failed".into());
            }
        }
    }

    /// The close button, Alt+F4 or the taskbar.
    fn close(&mut self) {
        self.close_to(self.tray.as_ref().is_some_and(Tray::exists));
    }

    /// Closing turns the app off. Without a tray icon there would be no way back: it quits.
    fn close_to(&mut self, tray: bool) {
        if tray {
            self.turn_off();
        } else {
            self.lift_all();
            self.quit();
        }
    }

    fn quit(&mut self) {
        self.remember();
        self.cancel_menu();
        // Nothing may be drawn into a window that is gone.
        self.hidden = true;
        let _ = unsafe { DestroyWindow(self.hwnd) };
    }

    /// The phone's screen may have been unplugged: come back to one that is there.
    fn back_on_screen(&mut self) {
        let at = POINT { x: self.center.0 as i32, y: self.center.1 as i32 };
        if unsafe { MonitorFromPoint(at, MONITOR_DEFAULTTONULL) }.is_invalid() {
            let r = unsafe {
                let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
                let _ = GetMonitorInfoW(MonitorFromPoint(at, MONITOR_DEFAULTTONEAREST), &mut mi);
                mi.rcWork
            };
            self.center = ((r.left + r.right) as f32 / 2.0, (r.top + r.bottom) as f32 / 2.0);
            self.dirty = true;
        }
    }

    /// Turn off from the tray: the session ends as on closing, the window goes, the icon stays.
    fn turn_off(&mut self) {
        // Before the session ends, so that nothing stays held down on the phone.
        self.lift_all();
        self.cancel_menu();
        self.remember();
        self.off.store(true, Ordering::Relaxed);
        self.hidden = true;
        self.toast = None;
        let _ = unsafe { ShowWindow(self.hwnd, SW_HIDE) };
        system(System::Off);
        if let Some(t) = &self.tray {
            t.refresh();
        }
    }

    /// Showing the window turns the app on again.
    fn show(&mut self) {
        if self.off.swap(false, Ordering::Relaxed) {
            system(System::On);
            if let Some(t) = &self.tray {
                t.refresh();
            }
        }
        self.hidden = false;
        self.back_on_screen();
        (self.dirty, self.region_set) = (true, false);
        unsafe {
            let _ = ShowWindow(self.hwnd, if IsIconic(self.hwnd).as_bool() { SW_RESTORE } else { SW_SHOW });
            let _ = SetForegroundWindow(self.hwnd);
        }
    }

    /// The global shortcut. A minimized window counts as hidden.
    fn show_or_hide(&mut self) {
        if self.hidden || unsafe { IsIconic(self.hwnd) }.as_bool() {
            self.show();
        } else {
            self.turn_off();
        }
    }

    fn notice(&mut self, text: String) {
        self.log(format_args!("notice {text}"));
        self.toast = Some((text, Instant::now()));
        self.dirty = true;
    }

    fn drop_files(&mut self, files: Vec<PathBuf>) {
        for path in files {
            if self.state != LinkState::Streaming {
                self.notice("Connect your iPhone to send files".into());
            } else if path.is_file() {
                self.send(Input::SendFile(path));
            } else {
                self.notice("Only files can be sent".into());
            }
        }
    }

    fn set_rotation(&mut self, deg: u16) {
        self.log(format_args!("rotation {deg}"));
        self.phone_angle = deg;
        self.turn_to((deg + self.extra_angle) % 360);
    }

    /// Ctrl+R: an extra 90-degree turn of the picture only, on top of whatever the phone
    /// itself reports. Does not tell the phone anything; a letterboxed video is the use case.
    fn cycle_rotation(&mut self) {
        self.extra_angle = (self.extra_angle + 90) % 360;
        self.notice(format!("Picture rotated {}\u{b0}", self.extra_angle));
        self.turn_to((self.phone_angle + self.extra_angle) % 360);
    }

    fn turn_to(&mut self, deg: u16) {
        let turn = (deg as f32 - self.angle.target + 180.0).rem_euclid(360.0) - 180.0;
        if turn != 0.0 {
            self.lift_all();
            self.angle.target += turn;
            self.width.target = self.fit(self.zoom, self.angle.target);
            self.dirty = true;
        }
    }

    /// Never leave a finger or key down.
    fn lift_all(&mut self) {
        let mut out = Vec::new();
        self.pad.cancel(&mut out);
        if let Some(at) = self.touch.take() {
            out.push(Input::Touch { phase: Phase::Up, at, second: None });
        }
        self.scroll.cancel(&mut out);
        self.pinch.cancel(&mut out);
        if let Some((at, _)) = self.long_press.take() {
            out.push(Input::Touch { phase: Phase::Up, at, second: None });
        }
        for (_, usage, mods) in std::mem::take(&mut self.held) {
            out.push(Input::Key { usage, down: false });
            out.extend(mods.into_iter().rev().map(|usage| Input::Key { usage, down: false }));
        }
        self.drag = None;
        self.pressed = None;
        self.send_all(out);
    }

    fn mouse_down(&mut self, x: f32, y: f32) {
        // One finger at a time.
        if self.long_press.is_some() {
            return;
        }
        let l = self.view();
        self.pointer = (x, y);
        if self.bar_alpha > 0.0 && l.bar.contains(x, y) {
            unsafe { SetCapture(self.hwnd) };
            self.pressed = button_rects(&l).iter().find(|(_, r)| r.contains(x, y)).map(|b| b.0);
            if self.pressed.is_none() {
                self.drag = Some((cursor(), self.center));
            }
        } else if self.setup.is_some() {
            self.open_setup(x, y);
        } else if l.on_screen(x, y) && self.showing_picture() {
            let mut out = Vec::new();
            self.pad.cancel(&mut out);
            self.scroll.cancel(&mut out);
            self.pinch.cancel(&mut out);
            let (nx, ny) = l.to_native(x, y);
            let at = point(nx, ny);
            out.push(Input::Touch { phase: Phase::Down, at, second: None });
            self.touch = Some(at);
            unsafe { SetCapture(self.hwnd) };
            self.send_all(out);
        }
    }

    fn mouse_move(&mut self, x: f32, y: f32) {
        let l = self.view();
        self.pointer = (x, y);
        if let Some((from, center)) = self.drag {
            let p = cursor();
            self.center = (center.0 + (p.0 - from.0) as f32, center.1 + (p.1 - from.1) as f32);
            self.dirty = true;
            return;
        }
        if self.touch.is_some() {
            let (nx, ny) = l.to_native(x, y);
            let at = point(nx, ny);
            if self.touch != Some(at) {
                self.touch = Some(at);
                self.send(Input::Touch { phase: Phase::Move, at, second: None });
            }
            return;
        }
        if !self.tracking {
            let mut t = TRACKMOUSEEVENT { cbSize: size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: self.hwnd, dwHoverTime: 0 };
            self.tracking = unsafe { TrackMouseEvent(&mut t) }.is_ok();
        }
        self.leave_at = None;
        // Near the top: above the phone or on its upper edge.
        let top = l.bar.y + l.bar.h + l.margin + l.screen_h.min(l.screen_w) * 0.06;
        let wanted = y < top;
        let hover = button_rects(&l).iter().find(|(_, r)| wanted && r.contains(x, y)).map(|b| b.0);
        if wanted != self.bar_wanted || hover != self.hover {
            self.bar_wanted = wanted;
            self.hover = hover;
            self.dirty = true;
        }
    }

    fn mouse_leave(&mut self) {
        self.leave_at = Some(Instant::now());
        // Two fingers on the pad now belong to the window under the pointer, not to the phone.
        self.pointer = (-1.0, -1.0);
    }

    fn mouse_up(&mut self, x: f32, y: f32) {
        if let Some(at) = self.touch.take() {
            let (nx, ny) = self.view().to_native(x, y);
            let end = point(nx, ny);
            if end != at {
                self.send(Input::Touch { phase: Phase::Move, at: end, second: None });
            }
            self.send(Input::Touch { phase: Phase::Up, at: end, second: None });
        }
        if self.drag.take().is_some() {
            self.remember();
        }
        if let Some(b) = self.pressed.take() {
            if button_rects(&self.view()).iter().any(|(k, r)| *k == b && r.contains(x, y)) {
                match b {
                    BarButton::Close => unsafe {
                        let _ = PostMessageW(Some(self.hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
                    },
                    BarButton::Minimise => unsafe {
                        let _ = ShowWindow(self.hwnd, SW_MINIMIZE);
                    },
                    BarButton::Help => self.menu(),
                }
            }
        }
        let _ = unsafe { ReleaseCapture() };
    }

    fn cancel_menu(&self) {
        if let Some(m) = &self.menu {
            m.cancel();
        }
    }

    fn menu(&mut self) {
        let _ = unsafe { ReleaseCapture() };
        // One at a time.
        if self.menu.is_some() {
            return;
        }
        let bar = self.view().bar;
        let on = std::array::from_fn(|i| self.option(i));
        self.menu = menu::show(self.hwnd, bar.x + bar.w, bar.y + bar.h, on, self.status());
    }

    /// The menu has closed.
    fn picked(&mut self, id: usize) {
        self.menu = None;
        match menu::pick(id) {
            Some(Pick::Key(vk)) => self.key(vk, true, Mods { ctrl: true, shift: false, alt: false }),
            Some(Pick::Option(i)) => self.toggle(i),
            None => {}
        }
    }

    fn pad_frame(&mut self, f: PadFrame) {
        if f.fingers >= 2 {
            self.last_pad = Some(Instant::now());
        }
        if self.touch.is_some() || self.long_press.is_some() || !self.showing_picture() {
            return;
        }
        let l = self.view();
        let (x, y) = self.pointer;
        // The pad is read without the focus too: only swipes over this window are for the phone.
        let (px, py) = cursor();
        let over = unsafe { WindowFromPoint(POINT { x: px, y: py }) } == self.hwnd;
        let at = (over && l.on_screen(x, y)).then(|| l.to_native(x, y));
        let mut out = Vec::new();
        if f.fingers >= 2 {
            self.scroll.cancel(&mut out);
            self.pinch.cancel(&mut out);
        }
        // Native coordinates are portrait: turn the pad with the phone.
        let turned = l.unrotate(f.centre.0, f.centre.1);
        let points = f.points.map(|p| l.unrotate(p.0 * PAD_ASPECT, p.1));
        self.pad.frame(at, PadFrame { centre: turned, points, ..f }, &mut out);
        self.send_all(out);
    }

    /// `notches`: wheel delta / 120. Positive is up (or right when horizontal).
    fn wheel(&mut self, notches: f32, horizontal: bool, ctrl: bool) {
        let l = self.view();
        let (x, y) = self.pointer;
        if self.touch.is_some() || self.long_press.is_some() || !l.on_screen(x, y) || !self.showing_picture() {
            return;
        }
        let at = l.to_native(x, y);
        let mut out = Vec::new();
        let pad_busy = self.pad.active() || self.last_pad.is_some_and(|t| t.elapsed().as_secs_f32() < PAD_WHEEL_BLOCK);
        // That includes Ctrl+wheel: it is Windows' own reading of a pinch the pad already drives.
        if pad_busy {
            return;
        }
        if ctrl {
            self.scroll.cancel(&mut out);
            self.pinch.wheel(at, notches, &mut out);
        } else {
            self.pinch.cancel(&mut out);
            let px = notches * NOTCH_DIP * self.dpi;
            // The finger drags the content: wheel up pulls it down.
            let (dx, dy) = if horizontal { (-px, 0.0) } else { (0.0, px) };
            let (nx, ny) = l.unrotate(dx, dy);
            self.scroll.wheel(at, (nx / l.screen_w, ny / l.screen_h), &mut out);
        }
        self.send_all(out);
    }

    fn key(&mut self, vk: u16, down: bool, mods: Mods) {
        if !down {
            if let Some(i) = self.held.iter().position(|h| h.0 == vk) {
                let (_, usage, mods) = self.held.remove(i);
                self.send(Input::Key { usage, down: false });
                for usage in mods.into_iter().rev() {
                    self.send(Input::Key { usage, down: false });
                }
            }
            return;
        }
        // Ctrl+Alt is AltGr on many layouts: it types text, so it is not a shortcut.
        let ctrl = mods.ctrl && !mods.alt;
        if ctrl {
            match number_row(vk) {
                0x31 => return self.send(Input::Button(Button::Home)),
                0x32 => return self.send(Input::AppSwitcher),
                0x33 => return self.send(Input::Spotlight),
                0x34 => return self.send(Input::ControlCentre),
                0x30 | 0x60 => return self.set_zoom(0),
                0xBB | 0x6B => return self.set_zoom(self.zoom + 1),
                0xBD | 0x6D => return self.set_zoom(self.zoom - 1),
                0x4D => {
                    let was = self.muted.fetch_xor(true, Ordering::Relaxed);
                    return self.notice(if !was { "Sound off" } else { "Sound on" }.into());
                }
                0x53 => return self.screenshot_to_pictures(),
                0x52 => return self.cycle_rotation(),
                0x56 => {
                    if let Some(t) = (self.clipboard)(self.hwnd).filter(|t| !t.is_empty()) {
                        self.send(Input::Paste(t));
                    } else if let Some(png) = clip::get_image(self.hwnd) {
                        self.send(Input::PasteImage(png));
                    }
                    return;
                }
                _ => {}
            }
        }
        let shortcut = ctrl || (mods.alt && !mods.ctrl);
        let usage = keymap::special(vk).or_else(|| shortcut.then(|| keymap::shortcut_key(vk)).flatten());
        let Some(usage) = usage else { return };
        // Auto-repeat: the key is already down on the phone, which repeats by itself.
        if self.held.iter().any(|h| h.0 == vk) {
            return;
        }
        let mods = keymap::phone_mods(mods, usage);
        for &usage in &mods {
            self.send(Input::Key { usage, down: true });
        }
        self.send(Input::Key { usage, down: true });
        self.held.push((vk, usage, mods));
    }

    /// A right click on the phone's picture is a long press there; on the frame it opens the menu.
    fn right_down(&mut self, x: f32, y: f32) {
        let l = self.view();
        if self.touch.is_some() || self.long_press.is_some() {
            return;
        }
        if !l.on_screen(x, y) {
            return self.menu();
        }
        if self.showing_picture() {
            let (nx, ny) = l.to_native(x, y);
            let at = point(nx, ny);
            let mut out = Vec::new();
            self.pad.cancel(&mut out);
            self.scroll.cancel(&mut out);
            self.pinch.cancel(&mut out);
            out.push(Input::Touch { phase: Phase::Down, at, second: None });
            self.send_all(out);
            self.long_press = Some((at, Instant::now()));
        }
    }

    /// The picture has another shape than the window: a different iPhone or iPad.
    fn follow_shape(&mut self) {
        let Some(aspect) = self.render.aspect().filter(|a| (a - self.aspect).abs() > 0.005) else { return };
        self.log(format_args!("screen shape {aspect:.3}"));
        self.aspect = aspect;
        self.width = Spring::at(self.fit(self.zoom, self.angle.target));
        (self.dirty, self.region_set) = (true, false);
    }

    /// Lifts the finger of a right click once it has been held long enough for iOS.
    fn end_long_press(&mut self) {
        if self.long_press.is_some_and(|(_, since)| since.elapsed() >= LONG_PRESS) {
            if let Some((at, _)) = self.long_press.take() {
                self.send(Input::Touch { phase: Phase::Up, at, second: None });
            }
        }
    }

    /// One UTF-16 unit from WM_CHAR.
    fn character(&mut self, unit: u16) {
        if (0xD800..0xDC00).contains(&unit) {
            self.surrogate = unit;
            return;
        }
        let high = std::mem::take(&mut self.surrogate);
        let units = if (0xDC00..0xE000).contains(&unit) { vec![high, unit] } else { vec![unit] };
        if let Some(Ok(c)) = char::decode_utf16(units).next() {
            self.send_all(keymap::typed(c));
        }
    }

    /// Looks at what the PC has. A decoder is made to see that one can be.
    fn look_at_pc(&mut self) {
        self.looked = Instant::now();
        // H.264 will do where HEVC cannot be decoded; the message is about HEVC, the better one.
        let decoder = Decoder::new(&self.render.device, Codec::Hevc).err().filter(|_| Decoder::new(&self.render.device, Codec::H264).is_err());
        let decoder = decoder.map(|e| decoder_text(&format!("{e:#}")));
        self.pc = Pc { apple: setup::apple_service(), decoder };
        self.list();
    }

    fn list(&mut self) {
        let list = (self.state != LinkState::Streaming).then(|| setup::rows(self.pc, self.need, self.new)).flatten();
        if list != self.setup {
            self.setup = list;
            self.dirty = true;
        }
    }

    /// The first line of the menu: what is in use.
    fn status(&self) -> String {
        match self.state {
            LinkState::Streaming => {
                let via = if self.wifi { "Wi-Fi" } else { "USB" };
                let codec = if self.codec == Codec::H264 { "H.264" } else { "HEVC" };
                format!("{via} \u{00B7} {codec}")
            }
            _ => "Not connected".into(),
        }
    }

    /// A click on a line of the setup list that can be opened.
    fn open_setup(&mut self, x: f32, y: f32) {
        let Some(rows) = &self.setup else { return };
        let hit = row_rects(&self.view(), rows).iter().position(|r| r.contains(x, y));
        if let Some(link) = hit.and_then(|i| rows[i].open) {
            let link = wide(link);
            unsafe { ShellExecuteW(None, windows::core::w!("open"), PCWSTR(link.as_ptr()), None, None, SW_SHOWNORMAL) };
        }
    }

    fn showing_picture(&self) -> bool {
        self.state == LinkState::Streaming && self.render.has_picture()
    }

    fn set_state(&mut self, s: LinkState) {
        self.log(format_args!("state {s:?}"));
        if s != LinkState::Streaming {
            self.lift_all();
            self.render.clear_picture();
            self.decoder = None;
        } else if self.test_picture {
            if let Err(e) = self.render.set_test_picture() {
                self.log(format_args!("test picture: {e:#}"));
            }
        }
        match s {
            LinkState::Streaming => (self.need, self.new) = (None, false),
            // A phone answers: the connecting card says more than the list.
            LinkState::Connecting => self.need = Some(Need::Other),
            _ => {}
        }
        self.state = s;
        self.list();
        self.dirty = true;
    }

    fn request_key_frame(&mut self) {
        if self.last_keyframe_request.is_none_or(|t| t.elapsed().as_millis() > 500) {
            self.last_keyframe_request = Some(Instant::now());
            self.send(Input::KeyFrame);
        }
    }

    /// What has come from the phone. After a stall the pictures before the last key frame are left
    /// out: decoding them all would show the past in a burst.
    fn incoming(&mut self) -> Vec<LinkEvent> {
        let mut batch: Vec<LinkEvent> = self.events.try_iter().collect();
        let waiting = batch.iter().filter(|e| matches!(e, LinkEvent::Video { .. })).count();
        let late = waiting > BACKLOG;
        let mut from = 0;
        if late {
            self.wait_key = true;
            from = batch.iter().rposition(|e| matches!(e, LinkEvent::Video { keyframe: true, .. })).unwrap_or(batch.len());
            self.log(format_args!("{waiting} pictures waiting, going on from {from}"));
        }
        let mut at = 0;
        batch.retain(|e| {
            at += 1;
            let LinkEvent::Video { keyframe, .. } = e else { return true };
            if *keyframe && at > from {
                self.wait_key = false;
            }
            !self.wait_key
        });
        // Asked again while none comes.
        if late || (self.wait_key && waiting > 0) {
            self.request_key_frame();
        }
        batch
    }

    fn link_events(&mut self) {
        for e in self.incoming() {
            match e {
                LinkEvent::State(s) => {
                    self.no_decoder = None;
                    self.set_state(s);
                }
                LinkEvent::Need(n) => {
                    self.need = Some(n);
                    self.list();
                }
                LinkEvent::Via { wifi, h264 } => {
                    let codec = if h264 { Codec::H264 } else { Codec::Hevc };
                    (self.wifi, self.codec) = (wifi, codec);
                }
                LinkEvent::DeviceName(n) => {
                    let title = wide(&format!("{n} - SquirCast {}", env!("CARGO_PKG_VERSION")));
                    let _ = unsafe { SetWindowTextW(self.hwnd, PCWSTR(title.as_ptr())) };
                    self.name = n;
                    self.dirty = true;
                }
                LinkEvent::Notice(t) => self.notice(t),
                LinkEvent::Video { data, pts_us, .. } => self.video(&data, pts_us),
                // Played straight from the forwarding thread.
                LinkEvent::Audio(_) => {}
                LinkEvent::Screen { width, height } => self.screen = Some((width, height)),
                LinkEvent::ClipboardImage(image) => self.phone_picture(&image),
                LinkEvent::Rotation(d) => self.set_rotation(d),
                LinkEvent::Clipboard(t) => {
                    if !clipboard_get(self.hwnd).is_some_and(|now| clip::same_text(&now, &t)) {
                        clipboard_set(self.hwnd, &t);
                    }
                }
            }
        }
    }

    fn phone_picture(&mut self, image: &[u8]) {
        use std::hash::{DefaultHasher, Hash, Hasher};
        let mut hash = DefaultHasher::new();
        image.hash(&mut hash);
        let hash = hash.finish();
        // Still there: writing it again would set off clipboard sync tools (see `same_text`).
        if self.picture == Some((hash, unsafe { GetClipboardSequenceNumber() })) {
            return;
        }
        match clip::set_image(self.hwnd, image) {
            Ok(()) => {
                self.picture = Some((hash, unsafe { GetClipboardSequenceNumber() }));
                self.notice("Picture copied".into());
            }
            Err(e) => self.log(format_args!("clipboard picture: {e:#}")),
        }
    }

    fn video(&mut self, data: &[u8], pts: u64) {
        if self.decoder.is_none() {
            // Not for every frame: a PC that cannot decode now will not a moment later.
            if self.no_decoder.is_some_and(|t| t.elapsed() < DECODER_AGAIN) {
                return;
            }
            match Decoder::new(&self.render.device, self.codec) {
                Ok(d) => {
                    self.decoder = Some(d);
                    if self.no_decoder.take().is_some() {
                        self.set_state(LinkState::Streaming);
                        self.send(Input::KeyFrame);
                    }
                }
                Err(e) => {
                    self.no_decoder = Some(Instant::now());
                    let e = format!("{e:#}");
                    eprintln!("ui: video decoder: {e}");
                    let failed = LinkState::Failed(decoder_text(&e).into());
                    if self.state != failed {
                        self.set_state(failed);
                    }
                    return;
                }
            }
        }
        let Some(decoder) = &mut self.decoder else { return };
        let result = decoder.decode(data, pts).and_then(|f| match f {
            Some(f) => self.render.set_frame(&f, self.screen).map(|()| true),
            None => Ok(false),
        });
        match result {
            Ok(true) => {
                self.dirty = true;
                self.follow_shape();
            }
            Ok(false) => {}
            Err(_) if self.render.lost() => self.broken = true,
            Err(e) => {
                // The same decoder carries on once a key frame arrives.
                self.log(format_args!("decode: {e:#}"));
                self.request_key_frame();
            }
        }
    }

    fn handle(&mut self, m: Msg) {
        let (x, y) = lo_hi(m.lp);
        let (x, y) = (x as f32, y as f32);
        match m.msg {
            WM_LBUTTONDOWN => self.mouse_down(x, y),
            WM_LBUTTONUP => self.mouse_up(x, y),
            WM_RBUTTONDOWN => self.right_down(x, y),
            WM_MOUSEMOVE => self.mouse_move(x, y),
            WM_MOUSELEAVE => {
                self.tracking = false;
                self.mouse_leave();
            }
            WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
                // Wheel positions are in screen coordinates.
                let mut p = POINT { x: x as i32, y: y as i32 };
                let _ = unsafe { ScreenToClient(self.hwnd, &mut p) };
                self.pointer = (p.x as f32, p.y as f32);
                let notches = (m.wp >> 16) as u16 as i16 as f32 / 120.0;
                // The MK_CONTROL flag also covers the touchpad's pinch gesture, which holds no real key.
                self.wheel(notches, m.msg == WM_MOUSEHWHEEL, m.wp & 0x8 != 0);
            }
            WM_INPUT => {
                let f = touchpad::frame_of(&unpack(m.lp));
                self.pad_frame(PadFrame { fingers: m.wp as u32, ..f });
            }
            WM_CLOSE => self.close(),
            WM_HOTKEY => self.show_or_hide(),
            WM_SHELL => match m.wp {
                shell::CMD_SHOW => self.show(),
                shell::CMD_POWER => {
                    if self.off.load(Ordering::Relaxed) {
                        self.show();
                    } else {
                        self.turn_off();
                    }
                }
                shell::CMD_QUIT => {
                    self.lift_all();
                    self.quit();
                }
                cmd => {
                    if let Some(i) = cmd.checked_sub(shell::CMD_OPTION).filter(|&i| i < settings::OPTIONS.len()) {
                        self.toggle(i);
                    }
                }
            },
            WM_WTSSESSION_CHANGE => match m.wp as u32 {
                WTS_SESSION_LOCK if !self.off.load(Ordering::Relaxed) => {
                    eprintln!("ui: PC locked, ending the session");
                    self.lift_all();
                    system(System::Off);
                }
                WTS_SESSION_UNLOCK if !self.off.load(Ordering::Relaxed) => {
                    eprintln!("ui: PC unlocked, connecting again");
                    system(System::On);
                }
                wp => {
                    eprintln!("ui: session change {wp} ignored (off={})", self.off.load(Ordering::Relaxed));
                }
            },
            WM_DROPFILES => {
                let drop = HDROP(m.wp as *mut _);
                let mut files = Vec::new();
                unsafe {
                    for i in 0..DragQueryFileW(drop, u32::MAX, None) {
                        let mut buf = vec![0u16; DragQueryFileW(drop, i, None) as usize + 1];
                        let n = DragQueryFileW(drop, i, Some(&mut buf)) as usize;
                        files.push(PathBuf::from(<std::ffi::OsString as std::os::windows::ffi::OsStringExt>::from_wide(&buf[..n])));
                    }
                    DragFinish(drop);
                    // A drop leaves Explorer in front: bring the phone up again. Passing
                    // through "topmost" raises it even when Windows refuses the focus.
                    let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
                    let _ = SetWindowPos(self.hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, flags);
                    if !self.option(settings::ON_TOP) {
                        let _ = SetWindowPos(self.hwnd, Some(HWND_NOTOPMOST), 0, 0, 0, 0, flags);
                    }
                    let _ = SetForegroundWindow(self.hwnd);
                }
                self.drop_files(files);
            }
            WM_KEYDOWN => self.key(m.wp as u16, true, m.mods),
            WM_KEYUP => self.key(m.wp as u16, false, m.mods),
            WM_CHAR => self.character(m.wp as u16),
            WM_KILLFOCUS => self.lift_all(),
            WM_CAPTURECHANGED => {
                // An earlier click's release may be told only after the next click took the mouse again.
                if unsafe { GetCapture() } != self.hwnd && (self.touch.is_some() || self.drag.is_some()) {
                    self.lift_all();
                }
            }
            WM_DPICHANGED => {
                self.dpi = unsafe { GetDpiForWindow(self.hwnd) } as f32 / 96.0;
                self.width = Spring::at(self.fit(self.zoom, self.angle.target));
                if self.drag.is_none() {
                    let l = self.view();
                    self.center = (x + l.cx, y + l.cy);
                }
                self.dirty = true;
            }
            WM_DISPLAYCHANGE => {
                self.back_on_screen();
                self.set_zoom(self.zoom);
            }
            WM_LINK => self.link_events(),
            menu::WM_MENU => self.picked(m.wp),
            _ => {}
        }
    }

    fn script(&mut self) {
        while self.script.front().is_some_and(|s| s.ms <= self.script_start.elapsed().as_millis() as u64) {
            let Some(step) = self.script.pop_front() else { break };
            self.log(format_args!("script {} {}:{}", step.ms, step.action, step.arg));
            let mut flags = step.arg.split('+');
            let head = flags.next().unwrap_or("");
            let flags: Vec<&str> = flags.collect();
            let num = head.parse::<f32>().unwrap_or(0.0);
            let (x, y) = head.split_once(',').map(|(a, b)| (a.parse().unwrap_or(0.0), b.parse().unwrap_or(0.0))).unwrap_or((0.0, 0.0));
            match step.action.as_str() {
                "down" => self.mouse_down(x, y),
                "move" => self.mouse_move(x, y),
                "up" => self.mouse_up(x, y),
                "leave" => self.mouse_leave(),
                "wheel" => self.wheel(num, false, false),
                "hwheel" => self.wheel(num, true, false),
                "pinch" => self.wheel(num, false, true),
                "key" => {
                    let mods = Mods { ctrl: flags.contains(&"ctrl"), shift: flags.contains(&"shift"), alt: flags.contains(&"alt") };
                    self.key(num as u16, true, mods);
                    self.key(num as u16, false, mods);
                }
                "char" => {
                    for u in step.arg.encode_utf16() {
                        self.character(u);
                    }
                }
                "blur" => self.lift_all(),
                "notice" => self.notice(step.arg.clone()),
                "drop" => self.drop_files(vec![PathBuf::from(&step.arg)]),
                "close" => self.close(),
                "shot" => {
                    let l = self.view();
                    let mut scene = scene(&self.state, &self.name, self.render.has_picture(), l, self.bar_alpha, self.hover, self.spin);
                    if let Some(card) = &mut scene.card {
                        card.rows = self.setup.as_deref();
                    }
                    scene.toast = self.toast.as_ref().map(|(t, since)| (t.as_str(), toast_alpha(since.elapsed().as_secs_f32())));
                    let r = self.render.capture(&scene).and_then(|(w, h, p)| Ok(hooks::write_png(step.arg.as_ref(), w, h, &p)?));
                    if let Err(e) = r {
                        self.log(format_args!("shot: {e:#}"));
                    }
                }
                "quit" => self.quit(),
                other => self.log(format_args!("unknown script action {other}")),
            }
        }
    }

    fn bar_goal(&self) -> f32 {
        // The title bar does not go while its menu is open.
        let held = self.menu.is_some() && self.bar_alpha > 0.0;
        if self.bar_wanted || self.drag.is_some() || held { 1.0 } else { 0.0 }
    }

    fn tick(&mut self) {
        let dt = self.last_tick.elapsed().as_secs_f32().min(0.05);
        self.last_tick = Instant::now();
        self.end_long_press();
        let mut out = Vec::new();
        if self.scroll.active() {
            self.scroll.tick(dt.max(0.001), &mut out);
        }
        if self.pad.active() {
            self.pad.tick(dt, &mut out);
        }
        if self.pinch.active() {
            self.pinch.tick(dt, &mut out);
        }
        self.send_all(out);
        if self.animating_window() {
            // After a long idle wait dt is clamped, so a new animation starts gently.
            self.width.step(dt, 0.3);
            self.angle.step(dt, 0.15);
            self.dirty = true;
        }
        if self.leave_at.is_some_and(|t| t.elapsed().as_millis() > 500) {
            self.leave_at = None;
            self.bar_wanted = false;
            self.hover = None;
        }
        let goal = self.bar_goal();
        if self.bar_alpha != goal {
            let step = dt / 0.16;
            self.bar_alpha = if goal > self.bar_alpha { (self.bar_alpha + step).min(goal) } else { (self.bar_alpha - step).max(goal) };
            self.dirty = true;
        }
        if let Some((_, since)) = &self.toast {
            let age = since.elapsed().as_secs_f32();
            if age >= TOAST {
                self.toast = None;
                self.dirty = true;
            } else if age > TOAST - TOAST_FADE {
                self.dirty = true;
            }
        }
        if self.setup.is_some() && !self.hidden && self.looked.elapsed() >= SETUP_AGAIN {
            self.look_at_pc();
        }
        if self.spinning() {
            let spin = (self.spin + dt).fract();
            // Redraw the spinner 20 times a second, not every frame.
            if (spin * 20.0) as u32 != (self.spin * 20.0) as u32 {
                self.dirty = true;
            }
            self.spin = spin;
        }
    }

    fn spinning(&self) -> bool {
        !matches!(self.state, LinkState::Failed(_)) && !self.showing_picture() && !self.hidden && !unsafe { IsIconic(self.hwnd) }.as_bool()
    }

    /// Milliseconds until the next tick is needed; None waits for a message.
    fn wait(&self) -> Option<u32> {
        if self.scroll.active() || self.pinch.active() || self.pad.active() || self.animating_window() || self.bar_alpha != self.bar_goal() {
            return Some(8);
        }
        let script = self.script.front().map(|s| s.ms.saturating_sub(self.script_start.elapsed().as_millis() as u64).max(1) as u32);
        // Asleep until the toast starts to fade, then every frame.
        let toast = self.toast.as_ref().map(|(_, since)| (((TOAST - TOAST_FADE - since.elapsed().as_secs_f32()) * 1000.0) as u32).max(16));
        let setup = self.setup.as_ref().map(|_| SETUP_AGAIN.as_millis() as u32);
        [toast, setup, self.leave_at.map(|_| 100), self.long_press.map(|_| 16), script, self.spinning().then_some(50)].into_iter().flatten().min()
    }

    /// Drawing failed. After a graphics driver reset or update everything is made again; the error
    /// comes back only if that does not help for a while.
    fn recover(&mut self, why: anyhow::Error) -> Result<()> {
        eprintln!("ui: drawing failed: {why:#}");
        if self.failing.get_or_insert_with(Instant::now).elapsed() > GIVE_UP {
            return Err(why);
        }
        self.decoder = None;
        self.render.detach();
        let l = self.view();
        let hwnd = self.hwnd;
        let made = Renderer::new().and_then(|mut r| r.attach(hwnd, l.win_w, l.win_h).map(|()| r));
        self.dirty = true;
        match made {
            Ok(r) => {
                self.render = r;
                // Nothing is drawn while hidden, which would say that it worked.
                if self.hidden || unsafe { IsIconic(self.hwnd) }.as_bool() {
                    self.failing = None;
                }
                if self.test_picture && self.state == LinkState::Streaming {
                    let _ = self.render.set_test_picture();
                }
                self.send(Input::KeyFrame);
            }
            Err(e) => {
                eprintln!("ui: no graphics device yet: {e:#}");
                self.broken = true;
                // The driver may still be starting.
                std::thread::sleep(std::time::Duration::from_millis(250));
            }
        }
        Ok(())
    }

    fn draw(&mut self) -> Result<()> {
        if std::mem::take(&mut self.broken) {
            anyhow::bail!("the graphics device is gone");
        }
        if !self.dirty || self.hidden || unsafe { IsIconic(self.hwnd) }.as_bool() {
            return Ok(());
        }
        self.dirty = false;
        let l = self.view();
        let animating = self.animating_window();
        // Keep the title bar reachable.
        if self.drag.is_none() && !animating {
            let top = work_area(self.hwnd).top as f32;
            let bar_top = self.center.1 - l.cy + l.bar.y;
            if bar_top < top {
                self.center.1 += top - bar_top;
            }
        }
        let pos = ((self.center.0 - l.cx).round() as i32, (self.center.1 - l.cy).round() as i32);
        let mut scene = scene(&self.state, &self.name, self.render.has_picture(), l, self.bar_alpha, self.hover, self.spin);
        if let Some(card) = &mut scene.card {
            card.rows = self.setup.as_deref();
        }
        scene.toast = self.toast.as_ref().map(|(t, since)| (t.as_str(), toast_alpha(since.elapsed().as_secs_f32())));
        self.render.present(&scene)?;
        self.failing = None;
        unsafe {
            let mut r = RECT::default();
            GetWindowRect(self.hwnd, &mut r)?;
            if (r.left, r.top, r.right - r.left, r.bottom - r.top) != (pos.0, pos.1, l.win_w, l.win_h) {
                SetWindowPos(self.hwnd, None, pos.0, pos.1, l.win_w, l.win_h, SWP_NOZORDER | SWP_NOACTIVATE)?;
            }
        }
        self.set_region(&l, animating);
        Ok(())
    }

    /// The window region is what makes clicks pass through the empty parts. Its edge lies
    /// where the shadow has already faded out, so it does not show.
    fn set_region(&mut self, l: &Layout, animating: bool) {
        let bar = self.bar_alpha > 0.0;
        let key = (!animating).then_some((l.win_w, l.win_h, l.angle.to_degrees().round() as i32, bar));
        if self.region_set && key == self.region {
            return;
        }
        (self.region, self.region_set) = (key, true);
        unsafe {
            if animating {
                SetWindowRgn(self.hwnd, None, false);
                return;
            }
            let pts: Vec<POINT> = l.outline().into_iter().map(|(x, y)| POINT { x, y }).collect();
            let rgn = CreatePolygonRgn(&pts, WINDING);
            if bar {
                let b = l.bar;
                let strip = CreateRectRgn(b.x as i32, b.y as i32, (b.x + b.w).ceil() as i32, (b.y + b.h + l.margin).ceil() as i32);
                CombineRgn(Some(rgn), Some(rgn), Some(strip), RGN_OR);
                let _ = DeleteObject(strip.into());
            }
            // The system owns the region from here on.
            SetWindowRgn(self.hwnd, Some(rgn), false);
        }
    }
}

fn card_for<'a>(state: &'a LinkState, name: &'a str, spin: f32) -> Card<'a> {
    let spinner = Some(spin);
    let card = match state {
        LinkState::Searching => Card { title: "Searching for iPhone", detail: "Connect it with a cable or join the same Wi-Fi network.", spinner, rows: None },
        LinkState::Connecting => Card { title: "Connecting", detail: if name.is_empty() { "Keep your iPhone unlocked." } else { name }, spinner, rows: None },
        LinkState::Streaming => Card { title: "Waiting for picture", detail: "Keep your iPhone unlocked.", spinner, rows: None },
        LinkState::Failed(why) => Card { title: "Unable to mirror", detail: why, spinner: None, rows: None },
    };
    card
}

fn scene<'a>(state: &'a LinkState, name: &'a str, has_picture: bool, layout: Layout, bar_alpha: f32, hover: Option<BarButton>, spin: f32) -> Scene<'a> {
    let card = (*state != LinkState::Streaming || !has_picture).then(|| card_for(state, name, spin));
    Scene { layout, bar_alpha, hover, card, toast: None }
}

/// What to do about a decoder that cannot be made.
fn decoder_text(error: &str) -> &'static str {
    if error.contains("no Hevc decoder") {
        "Windows cannot decode the iPhone's video yet. Install \"HEVC Video Extensions\" from the Microsoft Store."
    } else if error.contains("cannot decode Hevc") || error.contains("no video interface") {
        "This PC's graphics card cannot decode the iPhone's video (HEVC)."
    } else {
        "The video decoder did not start. Update the graphics driver and start this app again."
    }
}

fn pictures_folder() -> Result<PathBuf> {
    unsafe {
        let p = SHGetKnownFolderPath(&FOLDERID_Pictures, KF_FLAG_DEFAULT, None)?;
        let path = p.to_string();
        CoTaskMemFree(Some(p.0 as _));
        Ok(PathBuf::from(path?))
    }
}

/// The link keeps the last phone's id here (see mirror-link's wifi.rs).
fn phone_known() -> bool {
    std::env::var_os("LOCALAPPDATA").is_some_and(|b| std::path::Path::new(&b).join("squircast").join("phone").exists())
}

/// Local date and time, to the millisecond so that two shots never share a name.
fn shot_name() -> String {
    let t = unsafe { GetLocalTime() };
    format!("SquirCast {}-{:02}-{:02} {:02}.{:02}.{:02}.{:03}.png", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond, t.wMilliseconds)
}

/// What the phone is told about a ticked line.
fn option_input(i: usize, on: bool) -> Option<Input> {
    match i {
        settings::DIM => Some(Input::SetDim(on)),
        settings::LOCK_ON_EXIT => Some(Input::SetLockOnExit(on)),
        settings::SILENT => Some(Input::SetSilent(on)),
        _ => None,
    }
}

/// MIRROR_SHOT: one frame, offscreen, no window.
fn screenshot(path: &str) -> Result<()> {
    let var = |k: &str| std::env::var(k).unwrap_or_default();
    menu::use_dark_menus();
    let mut render = Renderer::new()?;
    let state = match var("MIRROR_SHOT_STATE").as_str() {
        "searching" => LinkState::Searching,
        "connecting" => LinkState::Connecting,
        "failed" => LinkState::Failed("Unlock your iPhone, then try again.".into()),
        _ => LinkState::Streaming,
    };
    if state == LinkState::Streaming {
        render.set_test_picture()?;
    }
    let size = match var("MIRROR_SHOT_SIZE").as_str() {
        "smaller" => Size::Smaller,
        "larger" => Size::Larger,
        _ => Size::Actual,
    };
    let dpi = var("MIRROR_SHOT_DPI").parse().unwrap_or(1.0);
    let angle = var("MIRROR_SHOT_ROT").parse::<f32>().unwrap_or(0.0).to_radians();
    let layout = Layout::shaped(ASPECT, Layout::fit_width(ASPECT, size.screen_width_dip(), dpi, angle, 4000.0, 3000.0), dpi, angle);
    let bar = if var("MIRROR_SHOT_BAR") == "1" { 1.0 } else { 0.0 };
    let has = render.has_picture();
    let toast = var("MIRROR_SHOT_TOAST");
    let mut scene = scene(&state, "iPhone", has, layout, bar, None, 0.3);
    // MIRROR_SHOT_SETUP=1: the list as a new user with Developer Mode off and no decoder sees it.
    let pc = Pc { apple: true, decoder: Some("Install \"HEVC Video Extensions\" from the Microsoft Store.") };
    let rows = setup::rows(pc, Some(Need::DeveloperMode), true).filter(|_| var("MIRROR_SHOT_SETUP") == "1");
    if let Some(card) = &mut scene.card {
        card.rows = rows.as_deref();
    }
    scene.toast = (!toast.is_empty()).then_some((toast.as_str(), 1.0));
    let (w, h, pixels) = render.capture(&scene)?;
    hooks::write_png(path.as_ref(), w, h, &pixels)?;
    Ok(())
}

/// Runs the phone-shaped window until it is closed. `on_audio` receives sound units, on a thread of
/// its own. `on_system` must not return before the phone is ready for the PC to go.
pub fn run(
    events: mpsc::Receiver<LinkEvent>,
    input: Box<dyn Fn(Input) + Send>,
    mut on_audio: Box<dyn FnMut(&[u8]) + Send>,
    on_system: Box<dyn Fn(System)>,
    start_off: bool,
) -> Result<()> {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    if let Ok(path) = std::env::var("MIRROR_SHOT") {
        return screenshot(&path);
    }

    menu::use_dark_menus();
    // For the picture clipboard (WIC). Failing only means COM is already set up.
    let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    let mut render = Renderer::new()?;
    let instance = unsafe { GetModuleHandleW(None)? };
    let hwnd = unsafe {
        let class = shell::WINDOW_CLASS;
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            hInstance: instance.into(),
            hIcon: shell::icon(instance.into(), GetSystemMetrics(SM_CXICON), true).unwrap_or_default(),
            hIconSm: shell::icon(instance.into(), GetSystemMetrics(SM_CXSMICON), true).unwrap_or_default(),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            lpszClassName: class,
            ..Default::default()
        };
        RegisterClassExW(&wc);
        let title = wide(&format!("SquirCast {}", env!("CARGO_PKG_VERSION")));
        CreateWindowExW(
            WS_EX_NOREDIRECTIONBITMAP | WS_EX_APPWINDOW,
            class,
            PCWSTR(title.as_ptr()),
            WS_POPUP | WS_MINIMIZEBOX | WS_SYSMENU,
            0,
            0,
            100,
            100,
            None,
            None,
            Some(instance.into()),
            None,
        )
        .context("window")?
    };
    if let Err(e) = unsafe { WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION) } {
        eprintln!("ui: locking the PC will not end the session: {e}");
    }

    let pos = std::env::var("MIRROR_POS").ok().and_then(|s| {
        let (a, b) = s.split_once(',')?;
        Some((a.parse::<i32>().ok()?, b.parse::<i32>().ok()?))
    });
    let settings = Settings::load();
    // A remembered place on a screen that is gone is forgotten.
    let saved = settings.center.filter(|&(x, y)| pos.is_none() && !unsafe { MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONULL) }.is_invalid());
    if let Some((x, y)) = pos.or(saved.map(|(x, y)| (x - 50, y - 50))) {
        unsafe { SetWindowPos(hwnd, None, x, y, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE)? };
    }
    // That move is our own: its DPI message must not move the phone again.
    QUEUE.with(|q| q.borrow_mut().retain(|m| m.msg != WM_DPICHANGED));
    let dpi = unsafe { GetDpiForWindow(hwnd) } as f32 / 96.0;
    let wa = work_area(hwnd);
    let width = Layout::fit_width(ASPECT, Size::Actual.screen_width_dip(), dpi, 0.0, (wa.right - wa.left) as f32, (wa.bottom - wa.top) as f32);
    let first = Layout::shaped(ASPECT, width, dpi, 0.0);
    let center = match pos {
        Some((x, y)) => (x as f32 + first.cx, y as f32 + first.cy),
        None => match saved {
            Some((x, y)) => (x as f32, y as f32),
            None => ((wa.left + wa.right) as f32 / 2.0, (wa.top + wa.bottom - first.win_h) as f32 / 2.0 + first.cy),
        },
    };
    render.attach(hwnd, first.win_w, first.win_h)?;
    if let Err(e) = touchpad::register(hwnd) {
        eprintln!("ui: no raw touchpad input, using wheel steps: {e}");
    }

    // Forward events to the window thread and wake it.
    let (tx, rx) = mpsc::channel();
    let target = Arc::new(AtomicIsize::new(hwnd.0 as isize));
    let wake = target.clone();
    let muted = Arc::new(AtomicBool::new(false));
    let quiet = muted.clone();
    std::thread::spawn(move || {
        while let Ok(e) = events.recv() {
            // Not through the window's thread: drawing or the clipboard would hold it up.
            if let LinkEvent::Audio(a) = &e {
                if !quiet.load(Ordering::Relaxed) {
                    on_audio(a);
                }
                continue;
            }
            let hwnd = HWND(wake.load(Ordering::Relaxed) as *mut _);
            if tx.send(e).is_err() || hwnd.0.is_null() {
                break;
            }
            let _ = unsafe { PostMessageW(Some(hwnd), WM_LINK, WPARAM(0), LPARAM(0)) };
        }
    });

    SYSTEM.with(|f| *f.borrow_mut() = Some(on_system));
    let mut app = App::new(hwnd, render, input, rx, settings.clone(), muted);
    (app.dpi, app.width, app.center) = (dpi, Spring::at(width), center);
    // The screen may cap the size: start on the step really shown, without animating to it.
    app.set_zoom(settings.zoom);
    app.width = Spring::at(app.width.target);
    app.off.store(start_off, Ordering::Relaxed);
    app.tray = Some(shell::tray(hwnd, app.options.clone(), app.off.clone()));
    app.hidden = start_off;
    app.apply_on_top();
    app.apply_hide_from_capture();
    app.apply_global_hotkey();
    // The phone is told what was saved.
    for (i, on) in settings.options.into_iter().enumerate() {
        if let Some(input) = option_input(i, on) {
            app.send(input);
        }
    }
    unsafe { DragAcceptFiles(hwnd, true) };
    if let Err(e) = app.draw() {
        app.recover(e)?;
    }
    if !start_off {
        unsafe {
            let _ = ShowWindow(hwnd, if pos.is_some() { SW_SHOWNOACTIVATE } else { SW_SHOW });
        }
    } else if !app.tray.as_ref().is_some_and(Tray::exists) {
        // Without an icon there would be no way back.
        app.show();
    }
    app.new = !phone_known();
    app.look_at_pc();
    app.script_start = Instant::now();

    let result = loop_until_quit(&mut app);
    app.lift_all();
    app.remember();
    app.tray = None;
    target.store(0, Ordering::Relaxed);
    SYSTEM.with(|f| f.borrow_mut().take());
    result
}

fn loop_until_quit(app: &mut App) -> Result<()> {
    let mut msg = MSG::default();
    loop {
        unsafe {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_QUIT {
                    return Ok(());
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        while let Some(m) = QUEUE.with(|q| q.borrow_mut().pop_front()) {
            app.handle(m);
        }
        app.script();
        app.tick();
        if let Err(e) = app.draw() {
            app.recover(e)?;
            continue;
        }
        // Handling may have queued more messages (capture changes).
        if QUEUE.with(|q| !q.borrow().is_empty()) {
            continue;
        }
        unsafe { MsgWaitForMultipleObjectsEx(None, app.wait().unwrap_or(u32::MAX), QS_ALLINPUT, MWMO_INPUTAVAILABLE) };
    }
}

/// With Ctrl held, the number pad's 1 to 4 mean the same as the number row's.
fn number_row(vk: u16) -> u16 {
    if (0x61..=0x64).contains(&vk) { vk - 0x30 } else { vk }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn number_pad_shortcuts_match_the_number_row() {
        assert_eq!([0x61, 0x64, 0x31, 0x60].map(number_row), [0x31, 0x34, 0x31, 0x60]);
    }

    /// The app without a window, showing the test picture; what it sends comes out of the receiver.
    fn app(hwnd: HWND) -> (App, mpsc::Receiver<Input>) {
        // Nothing here may touch the remembered window.
        let file = std::env::temp_dir().join(format!("iphone-mirror-test-{}", std::process::id()));
        unsafe { std::env::set_var("MIRROR_SETTINGS", file) };
        let (tx, sent) = mpsc::channel();
        let input = Box::new(move |i| { let _ = tx.send(i); });
        let mut a = App::new(hwnd, Renderer::new().unwrap(), input, mpsc::channel().1, Settings::default(), Arc::default());
        a.test_picture = true;
        a.width = Spring::at(a.fit(0, 0.0));
        a.set_state(LinkState::Streaming);
        (a, sent)
    }

    fn phases(sent: &mpsc::Receiver<Input>) -> Vec<Phase> {
        sent.try_iter().filter_map(|i| if let Input::Touch { phase, .. } = i { Some(phase) } else { None }).collect()
    }

    #[test]
    fn ctrl_r_turns_the_picture_without_telling_the_phone() {
        let (mut a, _sent) = app(HWND::default());
        a.set_rotation(0);
        assert_eq!(a.angle.target, 0.0);
        a.key(0x52, true, Mods { ctrl: true, ..Mods::default() });
        assert_eq!(a.angle.target, 90.0, "one press turns the picture 90 degrees");
        // The phone reporting its own (unchanged) rotation does not undo the extra turn.
        a.set_rotation(0);
        assert_eq!(a.angle.target, 90.0, "the extra turn stays on top of whatever the phone reports");
        a.key(0x52, true, Mods { ctrl: true, ..Mods::default() });
        a.key(0x52, true, Mods { ctrl: true, ..Mods::default() });
        a.key(0x52, true, Mods { ctrl: true, ..Mods::default() });
        assert_eq!(a.angle.target, 360.0, "four presses are back where it started");
    }

    #[test]
    fn a_right_click_never_puts_a_second_finger_down() {
        let (mut a, sent) = app(HWND::default());
        let l = a.view();
        a.pointer = (l.cx, l.cy);
        a.wheel(1.0, false, false);
        a.right_down(l.cx, l.cy);
        assert_eq!(phases(&sent), [Phase::Down, Phase::Up, Phase::Down], "a scroll that still glides is lifted first");
        a.right_down(l.cx, l.cy);
        a.wheel(1.0, false, false);
        assert_eq!(phases(&sent), [], "held: a double click or the wheel adds nothing");
        std::thread::sleep(LONG_PRESS);
        a.end_long_press();
        assert_eq!(phases(&sent), [Phase::Up]);
    }

    /// Handles what is queued, as the main loop does.
    fn handle_queued(a: &mut App) {
        while let Some(m) = QUEUE.with(|q| q.borrow_mut().pop_front()) {
            a.handle(m);
        }
    }

    #[test]
    fn a_shortcut_counts_with_the_modifiers_it_was_pressed_with() {
        let (mut a, sent) = app(HWND::default());
        a.clipboard = |_| Some("text".into());
        // This thread's own key state; nothing is typed on the desktop.
        let ctrl = |down: bool| {
            let mut keys = [0u8; 256];
            keys[VK_CONTROL.0 as usize] = if down { 0x80 } else { 0 };
            unsafe { SetKeyboardState(&keys) }.unwrap();
        };
        let v = |msg| wndproc(HWND::default(), msg, WPARAM(0x56), LPARAM(0));
        ctrl(true);
        v(WM_KEYDOWN);
        ctrl(false);
        v(WM_KEYUP);
        handle_queued(&mut a);
        assert_eq!(sent.try_iter().collect::<Vec<_>>(), [Input::Paste("text".into())]);
        v(WM_KEYDOWN);
        ctrl(true);
        handle_queued(&mut a);
        assert_eq!(sent.try_iter().count(), 0, "Ctrl pressed only after the V");
        ctrl(false);
    }

    #[test]
    fn a_second_click_in_the_same_pass_keeps_its_finger_down() {
        let class = windows::core::w!("SquircastTestClicks");
        let hwnd = unsafe {
            RegisterClassExW(&WNDCLASSEXW { cbSize: size_of::<WNDCLASSEXW>() as u32, lpfnWndProc: Some(wndproc), lpszClassName: class, ..Default::default() });
            CreateWindowExW(Default::default(), class, None, WS_POPUP, 0, 0, 100, 100, None, None, None, None)
        }
        .unwrap();
        let (mut a, sent) = app(hwnd);
        QUEUE.with(|q| q.borrow_mut().clear());
        let l = a.view();
        let mouse = |msg, dx: i32| wndproc(hwnd, msg, WPARAM(0), LPARAM(((l.cy as isize) << 16) | (l.cx as i32 + dx) as isize));
        mouse(WM_LBUTTONDOWN, 0);
        mouse(WM_LBUTTONUP, 0);
        mouse(WM_LBUTTONDOWN, 0);
        handle_queued(&mut a);
        assert_eq!(phases(&sent), [Phase::Down, Phase::Up, Phase::Down], "the first click's release is not the second's");
        mouse(WM_MOUSEMOVE, 20);
        mouse(WM_LBUTTONUP, 20);
        handle_queued(&mut a);
        assert_eq!(phases(&sent), [Phase::Move, Phase::Up], "the drag goes on to its own release");
        for _ in 0..2 {
            mouse(WM_LBUTTONDOWN, 0);
            mouse(WM_LBUTTONUP, 0);
        }
        handle_queued(&mut a);
        assert_eq!(phases(&sent), [Phase::Down, Phase::Up, Phase::Down, Phase::Up]);
        // The mouse is really taken away.
        mouse(WM_LBUTTONDOWN, 0);
        handle_queued(&mut a);
        unsafe { ReleaseCapture() }.unwrap();
        handle_queued(&mut a);
        assert_eq!(phases(&sent), [Phase::Down, Phase::Up]);
        unsafe { DestroyWindow(hwnd) }.unwrap();
    }

    #[test]
    fn after_a_stall_only_the_pictures_from_the_last_key_frame_are_decoded() {
        let (mut a, sent) = app(HWND::default());
        let (tx, rx) = mpsc::channel();
        a.events = rx;
        // Queues pictures `from..to`; what is left of them, and whether a key frame was asked for.
        let mut stall = |from: u64, to: u64, keys: &[u64]| {
            for n in from..to {
                tx.send(LinkEvent::Video { data: vec![0; 8], keyframe: keys.contains(&n), pts_us: n }).unwrap();
            }
            tx.send(LinkEvent::Rotation(0)).unwrap();
            a.last_keyframe_request = None;
            let mut left = a.incoming();
            assert!(matches!(left.pop(), Some(LinkEvent::Rotation(0))), "only pictures are dropped");
            let left: Vec<u64> = left.iter().map(|e| if let LinkEvent::Video { pts_us, .. } = e { *pts_us } else { panic!("{e:?}") }).collect();
            (left, sent.try_iter().any(|i| i == Input::KeyFrame))
        };
        assert_eq!(stall(0, 200, &[0, 90, 180]), ((180..200).collect(), true));
        assert_eq!(stall(200, 230, &[]), ((200..230).collect(), false), "a few are caught up on");
        assert_eq!(stall(300, 500, &[]), (vec![], true));
        assert_eq!(stall(500, 510, &[]), (vec![], true), "useless without the dropped ones; asked again");
        assert_eq!(stall(510, 520, &[515]), ((515..520).collect(), false));
    }

    #[test]
    fn a_line_picked_in_the_menu_is_done_when_the_answer_comes() {
        let (mut a, sent) = app(HWND::default());
        wndproc(HWND::default(), menu::WM_MENU, WPARAM(1), LPARAM(0));
        wndproc(HWND::default(), menu::WM_MENU, WPARAM(0), LPARAM(0));
        handle_queued(&mut a);
        assert_eq!(sent.try_iter().collect::<Vec<_>>(), [Input::Button(Button::Home)]);
        assert!(a.menu.is_none());
    }

    #[test]
    fn a_missing_decoder_says_what_to_install_and_is_not_tried_for_every_frame() {
        assert!(decoder_text("no Hevc decoder").contains("Microsoft Store"));
        let (mut a, _sent) = app(HWND::default());
        a.no_decoder = Some(Instant::now());
        a.video(&[0; 8], 0);
        assert!(a.decoder.is_none());
        a.no_decoder = Instant::now().checked_sub(DECODER_AGAIN);
        a.state = LinkState::Failed("x".into());
        a.video(&[0; 8], 0);
        // On a PC that can decode, it works again by itself.
        if a.decoder.is_some() {
            assert_eq!(a.state, LinkState::Streaming);
        }
    }

    #[test]
    fn drawing_goes_on_with_a_new_graphics_device() {
        let hwnd = unsafe { CreateWindowExW(WS_EX_NOREDIRECTIONBITMAP, windows::core::w!("STATIC"), None, WS_POPUP, 0, 0, 100, 100, None, None, None, None) }.unwrap();
        let (mut a, sent) = app(hwnd);
        let l = a.view();
        a.render.attach(hwnd, l.win_w, l.win_h).unwrap();
        a.draw().unwrap();
        let old = a.render.device.clone();
        a.broken = true;
        let e = a.draw().unwrap_err();
        a.recover(e).unwrap();
        assert!(a.render.device != old && a.showing_picture());
        assert!(sent.try_iter().any(|i| i == Input::KeyFrame));
        a.draw().unwrap();
        assert!(a.failing.is_none());
        // Hidden in the tray for weeks: two resets far apart are not one long failure.
        a.hidden = true;
        a.broken = true;
        let e = a.draw().unwrap_err();
        a.recover(e).unwrap();
        assert!(a.failing.is_none());
        a.hidden = false;
        // For good: the error comes out in the end.
        a.failing = Instant::now().checked_sub(GIVE_UP * 2);
        assert!(a.recover(anyhow::anyhow!("x")).is_err());
        unsafe { DestroyWindow(hwnd) }.unwrap();
    }

    #[test]
    fn sleep_and_shutdown_are_told_before_windows_goes_on() {
        let seen = std::rc::Rc::new(RefCell::new(Vec::new()));
        let log = seen.clone();
        SYSTEM.with(|f| *f.borrow_mut() = Some(Box::new(move |s| log.borrow_mut().push(s))));
        let tell = |msg, wp: u32| wndproc(HWND::default(), msg, WPARAM(wp as usize), LPARAM(0));
        tell(WM_POWERBROADCAST, PBT_APMSUSPEND);
        tell(WM_POWERBROADCAST, PBT_APMRESUMEAUTOMATIC);
        tell(WM_ENDSESSION, 0);
        assert_eq!(*seen.borrow(), [System::Sleep, System::Wake], "a cancelled shutdown changes nothing");
        tell(WM_ENDSESSION, 1);
        assert_eq!(seen.borrow().last(), Some(&System::End));
    }

    #[test]
    fn locking_ends_the_session_lifts_held_input_and_unlocking_starts_it_again() {
        let (mut a, sent) = app(HWND::default());
        let seen = std::rc::Rc::new(RefCell::new(Vec::new()));
        let log = seen.clone();
        SYSTEM.with(|f| *f.borrow_mut() = Some(Box::new(move |s| log.borrow_mut().push(s))));
        let l = a.view();
        a.right_down(l.cx, l.cy);
        let tell = |wp: u32| wndproc(HWND::default(), WM_WTSSESSION_CHANGE, WPARAM(wp as usize), LPARAM(0));
        assert_eq!(tell(WTS_SESSION_LOCK), LRESULT(0));
        handle_queued(&mut a);
        assert_eq!(*seen.borrow(), [System::Off]);
        assert!(sent.try_iter().any(|i| matches!(i, Input::Touch { phase: Phase::Up, .. })), "no finger stays held on the phone");
        assert_eq!(tell(WTS_SESSION_UNLOCK), LRESULT(0));
        handle_queued(&mut a);
        assert_eq!(*seen.borrow(), [System::Off, System::On]);
        tell(WTS_SESSION_LOGON);
        handle_queued(&mut a);
        assert_eq!(seen.borrow().len(), 2, "other session changes do nothing");
    }

    #[test]
    fn unlocking_does_not_turn_on_what_was_turned_off() {
        let (mut a, _sent) = app(HWND::default());
        let seen = std::rc::Rc::new(RefCell::new(Vec::new()));
        let log = seen.clone();
        SYSTEM.with(|f| *f.borrow_mut() = Some(Box::new(move |s| log.borrow_mut().push(s))));
        a.off.store(true, Ordering::Relaxed);
        let tell = |wp: u32| wndproc(HWND::default(), WM_WTSSESSION_CHANGE, WPARAM(wp as usize), LPARAM(0));
        tell(WTS_SESSION_LOCK);
        tell(WTS_SESSION_UNLOCK);
        handle_queued(&mut a);
        assert!(!seen.borrow().contains(&System::On));
        a.off.store(false, Ordering::Relaxed);
        tell(WTS_SESSION_UNLOCK);
        handle_queued(&mut a);
        assert_eq!(seen.borrow().last(), Some(&System::On));
    }

    #[test]
    fn turning_off_lifts_the_finger_and_showing_turns_on_again() {
        let (mut a, sent) = app(HWND::default());
        let told = std::rc::Rc::new(RefCell::new(Vec::new()));
        let log = told.clone();
        SYSTEM.with(|f| *f.borrow_mut() = Some(Box::new(move |s| log.borrow_mut().push(s))));
        let l = a.view();
        a.right_down(l.cx, l.cy);
        let shell_command = |cmd| Msg { msg: WM_SHELL, wp: cmd, lp: 0, mods: Mods::default() };
        a.handle(shell_command(shell::CMD_POWER));
        assert_eq!(phases(&sent), [Phase::Down, Phase::Up]);
        assert!(a.off.load(Ordering::Relaxed) && a.hidden && !a.spinning());
        // The tray icon and a second start both send this.
        a.handle(shell_command(shell::CMD_SHOW));
        assert!(!a.off.load(Ordering::Relaxed) && !a.hidden);
        a.handle(shell_command(shell::CMD_SHOW));
        assert_eq!(*told.borrow(), [System::Off, System::On], "showing while on says nothing");
        SYSTEM.with(|f| f.borrow_mut().take());
    }

    #[test]
    fn closing_turns_off_and_stays_in_the_tray() {
        let (mut a, _) = app(HWND::default());
        let told = std::rc::Rc::new(RefCell::new(Vec::new()));
        let log = told.clone();
        SYSTEM.with(|f| *f.borrow_mut() = Some(Box::new(move |s| log.borrow_mut().push(s))));
        a.close_to(true);
        assert!(a.off.load(Ordering::Relaxed) && a.hidden);
        assert_eq!(*told.borrow(), [System::Off]);
        SYSTEM.with(|f| f.borrow_mut().take());
    }

    #[test]
    fn ticked_lines_tell_the_phone() {
        assert_eq!(option_input(settings::DIM, false), Some(Input::SetDim(false)));
        assert_eq!(option_input(settings::LOCK_ON_EXIT, true), Some(Input::SetLockOnExit(true)));
    }

    #[test]
    fn hide_from_capture_is_a_pc_only_setting_off_by_default_and_toggles() {
        let (mut a, sent) = app(HWND::default());
        assert!(!a.option(settings::HIDE_FROM_CAPTURE), "off by default: others showing the phone on purpose opt in");
        // Not told to the phone: it has nothing to do with this.
        assert_eq!(option_input(settings::HIDE_FROM_CAPTURE, true), None);
        a.toggle(settings::HIDE_FROM_CAPTURE);
        assert!(a.option(settings::HIDE_FROM_CAPTURE));
        assert_eq!(sent.try_iter().count(), 0, "no Input was sent for this one");
        a.toggle(settings::HIDE_FROM_CAPTURE);
        assert!(!a.option(settings::HIDE_FROM_CAPTURE));
    }

    #[test]
    fn global_hotkey_is_a_pc_only_setting_off_by_default_and_is_given_back() {
        // Fails while something else holds the combination, such as a SquirCast in use on this PC.
        let free = || unsafe {
            let ok = RegisterHotKey(None, HOTKEY_ID + 1, HOTKEY_MODS, VK_H.0 as u32).is_ok();
            let _ = UnregisterHotKey(None, HOTKEY_ID + 1);
            ok
        };
        let was_free = free();
        let hwnd = unsafe { CreateWindowExW(Default::default(), windows::core::w!("STATIC"), None, WS_POPUP, 0, 0, 0, 0, None, None, None, None) }.unwrap();
        let (mut a, sent) = app(hwnd);
        assert!(!a.option(settings::GLOBAL_HOTKEY));
        a.apply_global_hotkey();
        assert_eq!(free(), was_free, "off: nothing is taken");
        assert_eq!(option_input(settings::GLOBAL_HOTKEY, true), None);
        a.toggle(settings::GLOBAL_HOTKEY);
        assert!(a.option(settings::GLOBAL_HOTKEY) && !free());
        assert_eq!(a.toast.is_some(), !was_free, "a combination that is taken is told");
        a.toggle(settings::GLOBAL_HOTKEY);
        assert!(!a.option(settings::GLOBAL_HOTKEY));
        assert_eq!(free(), was_free, "given back when turned off");
        a.toggle(settings::GLOBAL_HOTKEY);
        wndproc(hwnd, WM_DESTROY, WPARAM(0), LPARAM(0));
        assert_eq!(free(), was_free, "given back when the window goes");
        assert_eq!(sent.try_iter().count(), 0, "the phone is not told");
        unsafe { DestroyWindow(hwnd) }.unwrap();
    }

    #[test]
    fn the_global_hotkey_hides_and_shows_again() {
        let (mut a, _sent) = app(HWND::default());
        let told = std::rc::Rc::new(RefCell::new(Vec::new()));
        let log = told.clone();
        SYSTEM.with(|f| *f.borrow_mut() = Some(Box::new(move |s| log.borrow_mut().push(s))));
        let mut press = || {
            wndproc(HWND::default(), WM_HOTKEY, WPARAM(HOTKEY_ID as usize), LPARAM(0));
            handle_queued(&mut a);
            (a.hidden, a.off.load(Ordering::Relaxed))
        };
        assert_eq!(press(), (true, true));
        assert_eq!(press(), (false, false));
        assert_eq!(*told.borrow(), [System::Off, System::On]);
        SYSTEM.with(|f| f.borrow_mut().take());
    }

    #[test]
    fn pad_contacts_survive_the_message_and_toasts_fade_out() {
        let p = [(0.0, 1.0), (0.25, 0.75)];
        for (a, b) in unpack(pack(p)).iter().zip(p) {
            assert!((a.0 - b.0).abs() < 1e-4 && (a.1 - b.1).abs() < 1e-4, "{a:?} {b:?}");
        }
        assert_eq!((toast_alpha(0.0), toast_alpha(TOAST), toast_alpha(TOAST + 1.0)), (1.0, 0.0, 0.0));
    }
}
