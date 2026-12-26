//! What we changed on a phone and still have to undo, kept in a small file per phone: after a pulled
//! cable, a crash or a restart of the app the change is still known, and only for that phone.

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

/// One change, on or off. Without a file it is only known while the app runs.
#[derive(Default)]
pub struct Mark {
    file: Option<PathBuf>,
    on: Cell<bool>,
    /// What the file says; differs from `on` after a write that failed.
    saved: Cell<bool>,
    value: Cell<Option<f64>>,
    /// Where an undoing that was cut short had got to. Not kept in the file.
    partway: Cell<Option<f64>>,
}

impl Mark {
    pub fn load(folder: Option<&Path>, what: &str, udid: &str) -> Self {
        // The id becomes part of a file name.
        let safe = !udid.is_empty() && udid.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
        let file = folder.filter(|_| safe).map(|f| f.join(format!("{what}-{udid}")));
        // The file being there is the mark, whatever is in it: it is only made before a change.
        let on = file.as_ref().is_some_and(|f| f.exists());
        let value = file.as_ref().and_then(|f| std::fs::read_to_string(f).ok()?.parse().ok());
        // Damaged: as if it had not been known. "inf" is a number too, and would be pressed for ever.
        let value = value.filter(|v| (0.0..=1.0).contains(v));
        Self { file, on: Cell::new(on), saved: Cell::new(on), value: Cell::new(value), partway: Cell::new(None) }
    }

    /// How it was before the change, if that was known.
    pub fn before(&self) -> Option<f64> {
        self.value.get()
    }

    pub fn partway(&self) -> Option<f64> {
        self.partway.get()
    }

    pub fn undone_to(&self, value: f64) {
        self.partway.set(Some(value));
    }

    /// Marks the change and remembers how it was before. While it is on, the first answer stays.
    pub fn set_from(&self, before: Option<f64>) -> std::io::Result<()> {
        self.partway.set(None);
        if !self.on.get() {
            self.value.set(before);
        }
        self.set(true)
    }

    pub fn get(&self) -> bool {
        self.on.get()
    }

    /// Changes it. An error means that the file still says the opposite; setting it again, also to
    /// the same, tries again.
    pub fn set(&self, on: bool) -> std::io::Result<()> {
        let same = self.on.replace(on) == on;
        if same && (self.file.is_none() || self.saved.get() == on) {
            return Ok(());
        }
        if !on {
            self.value.set(None);
            self.partway.set(None);
        }
        self.save(on)?;
        self.saved.set(on);
        Ok(())
    }

    fn save(&self, on: bool) -> std::io::Result<()> {
        let file = self.file.as_ref().ok_or(std::io::ErrorKind::NotFound)?;
        if on {
            if let Some(folder) = file.parent() {
                std::fs::create_dir_all(folder)?;
            }
            // Whole or not at all.
            let part = file.with_extension("part");
            std::fs::write(&part, self.value.get().map(|v| v.to_string()).unwrap_or_default())?;
            return std::fs::rename(part, file);
        }
        match std::fs::remove_file(file) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }
}

/// The marks of one phone.
#[derive(Default, Clone)]
pub struct Marks {
    udid: String,
    /// We turned the brightness down and have not turned it up again.
    pub dimmed: Rc<Mark>,
    /// We pressed Mute and have not pressed it again.
    pub muted: Rc<Mark>,
}

impl Marks {
    /// Switches to the phone that is connected now.
    pub fn follow(&mut self, udid: &str) {
        let folder = std::env::var_os("LOCALAPPDATA").map(|f| PathBuf::from(f).join("squircast"));
        self.follow_in(folder.as_deref(), udid);
    }

    fn follow_in(&mut self, folder: Option<&Path>, udid: &str) {
        if self.udid != udid {
            *self = Self {
                udid: udid.into(),
                dimmed: Rc::new(Mark::load(folder, "dimmed", udid)),
                muted: Rc::new(Mark::load(folder, "muted", udid)),
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_was_changed_is_known_after_a_restart_and_only_for_that_phone() {
        let folder = std::env::temp_dir().join(format!("iphone-mirror-marks-{}", std::process::id()));
        let of = |udid: &str| {
            let mut m = Marks::default();
            m.follow_in(Some(&folder), udid);
            m
        };
        let mut first = of("0000-A");
        assert!(!first.muted.get() && !first.dimmed.get());
        first.muted.set(true).unwrap();
        assert!(of("0000-A").muted.get(), "the app was started again");
        assert!(!of("0000-A").dimmed.get());
        assert!(!of("0000-B").muted.get(), "another phone was never muted");
        first.follow_in(Some(&folder), "0000-B");
        assert!(!first.muted.get());
        first.follow_in(Some(&folder), "0000-A");
        first.muted.set(false).unwrap();
        assert!(!of("0000-A").muted.get());
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn the_level_from_before_dimming_is_remembered() {
        let folder = std::env::temp_dir().join(format!("iphone-mirror-level-{}", std::process::id()));
        let load = || Mark::load(Some(&folder), "dimmed", "0000-A");
        let mark = load();
        mark.set_from(Some(0.59)).unwrap();
        mark.set_from(Some(0.0)).unwrap();
        assert_eq!(mark.before(), Some(0.59), "dimming again keeps the first");
        assert_eq!(load().before(), Some(0.59), "the app was started again");
        mark.set(false).unwrap();
        assert_eq!((mark.before(), load().before()), (None, None));
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn a_damaged_mark_still_counts_but_its_level_does_not() {
        let folder = std::env::temp_dir().join(format!("squircast-damaged-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let load = || Mark::load(Some(&folder), "dimmed", "0000-A");
        std::fs::write(folder.join("dimmed-0000-A.part"), "0.5").unwrap();
        assert!(!load().get(), "cut off before the change was made");
        for text in [&b""[..], b"\0\0\0\0", b"\xff\xfe", b"0.5x", b"NaN", b"inf", b"-0.1", b"59"] {
            std::fs::write(folder.join("dimmed-0000-A"), text).unwrap();
            assert_eq!((load().get(), load().before()), (true, None), "{text:?}");
        }
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn a_mark_that_could_not_be_removed_is_removed_the_next_time() {
        use std::os::windows::fs::OpenOptionsExt;
        let folder = std::env::temp_dir().join(format!("squircast-stuck-{}", std::process::id()));
        let load = || Mark::load(Some(&folder), "muted", "0000-A");
        let mark = load();
        mark.set(true).unwrap();
        // As a virus scanner may: open without letting others delete it.
        let held = std::fs::OpenOptions::new().read(true).share_mode(1).open(folder.join("muted-0000-A")).unwrap();
        assert!(mark.set(false).is_err());
        assert!(!mark.get() && load().get(), "the next start would press Mute on a phone that is not muted");
        drop(held);
        mark.set(false).unwrap();
        assert!(!load().get());
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn an_odd_id_never_becomes_a_path() {
        let m = Mark::load(Some(Path::new("x")), "muted", "..\\y");
        assert!(m.set(true).is_err(), "cannot be remembered");
        assert!(m.get());
    }
}
