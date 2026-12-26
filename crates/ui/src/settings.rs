//! What is remembered between runs: `%LOCALAPPDATA%\squircast\settings`, `key=value` lines.
//! MIRROR_SETTINGS=<file> uses another file (tests, the demo).
use std::path::PathBuf;

/// Indices into `Settings::options`, the ticked lines of both menus.
pub const DIM: usize = 0;
pub const LOCK_ON_EXIT: usize = 1;
pub const ON_TOP: usize = 2;
pub const SILENT: usize = 3;
/// `WDA_EXCLUDEFROMCAPTURE`: Windows gives no guarantee, so the line says "hide", not "protect".
pub const HIDE_FROM_CAPTURE: usize = 4;
/// A key combination taken from every other program, so it is off until chosen.
pub const GLOBAL_HOTKEY: usize = 5;
pub const OPTIONS: [&str; 6] = [
    "Dim iPhone while mirroring",
    "Lock iPhone when closing",
    "Always on top",
    "Silence iPhone while mirroring",
    "Hide from screen sharing",
    "Global shortcut to show or hide (Ctrl+Alt+Shift+H)",
];
const KEYS: [&str; OPTIONS.len()] = ["dim", "lock_on_exit", "on_top", "silent", "hide_from_capture", "global_hotkey"];

#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    /// Screen position of the phone's centre.
    pub center: Option<(i32, i32)>,
    pub zoom: i32,
    pub options: [bool; OPTIONS.len()],
}

impl Default for Settings {
    fn default() -> Self {
        Settings { center: None, zoom: 0, options: [false, false, false, true, false, false] }
    }
}

impl Settings {
    /// Unknown or broken lines are ignored: a damaged file must not stop the app.
    pub fn parse(text: &str) -> Self {
        let mut s = Settings::default();
        let (mut x, mut y) = (None, None);
        for (k, v) in text.lines().filter_map(|l| l.split_once('=')) {
            let v = v.trim();
            match k.trim() {
                "x" => x = v.parse().ok(),
                "y" => y = v.parse().ok(),
                "zoom" => s.zoom = v.parse().unwrap_or(0),
                k => {
                    if let Some(i) = KEYS.iter().position(|&n| n == k) {
                        s.options[i] = v == "1";
                    }
                }
            }
        }
        s.center = x.zip(y);
        s
    }

    pub fn format(&self) -> String {
        let pos = self.center.map(|(x, y)| format!("x={x}\ny={y}\n")).unwrap_or_default();
        let options: String = KEYS.iter().zip(self.options).map(|(k, v)| format!("{k}={}\n", v as u8)).collect();
        format!("{pos}zoom={}\n{options}", self.zoom)
    }

    fn path() -> Option<PathBuf> {
        if let Some(p) = std::env::var_os("MIRROR_SETTINGS") {
            return Some(p.into());
        }
        Some(PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("squircast").join("settings"))
    }

    pub fn load() -> Self {
        Self::path().and_then(|p| std::fs::read_to_string(p).ok()).map(|t| Self::parse(&t)).unwrap_or_default()
    }

    /// Losing the settings is harmless, so errors are dropped.
    pub fn save(&self) {
        let Some(p) = Self::path() else { return };
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(p, self.format());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_silence_is_on_by_default_and_old_lines_are_ignored() {
        assert_eq!(Settings::parse("zoom=1").options, [false, false, false, true, false, false]);
        assert_eq!(Settings::parse("notifications=1\nlock_on_exit=1").options, [false, true, false, true, false, false]);
    }

    #[test]
    fn settings_round_trip_and_survive_damage() {
        let s = Settings { center: Some((-900, 512)), zoom: -3, options: [true, false, true, false, true, true] };
        assert_eq!(Settings::parse(&s.format()), s);
        assert_eq!(Settings::parse(""), Settings::default());
        assert_eq!(Settings::parse("x=5\nzoom=abc\nnonsense"), Settings::default());
    }
}
