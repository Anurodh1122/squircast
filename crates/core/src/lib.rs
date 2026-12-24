//! Types shared between the crates. Owned by the lead: agents do not edit this.

/// Coordinates are 0..=65535 across the phone's native (portrait) screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Point {
    pub x: u16,
    pub y: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Down,
    Move,
    Up,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Button {
    Home,
    Lock,
    VolumeUp,
    VolumeDown,
    Mute,
    Siri,
}

/// Window -> phone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Input {
    /// `second` is the other finger of a pinch.
    Touch { phase: Phase, at: Point, second: Option<Point> },
    Button(Button),
    AppSwitcher,
    ControlCentre,
    NotificationCentre,
    Spotlight,
    /// HID keyboard usage (page 7). Modifiers are sent as their own usages.
    Key { usage: u16, down: bool },
    /// Put text on the phone's clipboard and paste it (umlauts and other non-US characters).
    Paste(String),
    Rotate,
    /// A file dropped on the window: put it on the phone.
    SendFile(std::path::PathBuf),
    /// Keep the phone's brightness at minimum while mirroring.
    SetDim(bool),
    /// Keep the phone's own speaker muted while mirroring; the sound still comes to the PC.
    SetSilent(bool),
    /// Lock the phone when the app closes.
    SetLockOnExit(bool),
    /// Put a picture (PNG) on the phone's clipboard and paste it.
    PasteImage(Vec<u8>),
    /// The decoder lost sync: ask the phone for a key frame.
    KeyFrame,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkState {
    /// No phone found (cable or Wi-Fi).
    Searching,
    Connecting,
    Streaming,
    /// Shown to the user; say what to do ("Unlock your iPhone").
    Failed(String),
}

/// What a connection could not get past, for the setup list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Need {
    /// The Apple device service on the PC.
    Service,
    Phone,
    Trust,
    Ios,
    DeveloperMode,
    /// The developer disk image on the phone.
    Image,
    /// Something the list has no line for: its own message is shown instead.
    Other,
}

/// Phone -> app.
#[derive(Debug, Clone)]
pub enum LinkEvent {
    State(LinkState),
    /// Comes before the state that reports it.
    Need(Need),
    /// How the phone of the stream is reached.
    Via { wifi: bool, h264: bool },
    DeviceName(String),
    /// One HEVC access unit, Annex B, with parameter sets in front of key frames.
    Video { data: Vec<u8>, keyframe: bool, pts_us: u64 },
    /// One raw AAC-ELD access unit, 48 kHz stereo, as received from the phone.
    Audio(Vec<u8>),
    /// Clockwise degrees (0/90/180/270) that turn the picture upright.
    Rotation(u16),
    /// The phone's screen in pixels, upright. The video is slightly larger, padded with black.
    Screen { width: u32, height: u32 },
    /// A short message to show for a few seconds ("Sent photo.jpg").
    Notice(String),
    /// A picture (PNG) was copied on the phone.
    ClipboardImage(Vec<u8>),
    /// The phone's clipboard changed.
    Clipboard(String),
}
