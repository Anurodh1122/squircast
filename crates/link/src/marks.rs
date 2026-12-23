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
}

impl Mark {
    pub fn load(folder: Option<&Path>, what: &str, udid: &str) -> Self {
        // The id becomes part of a file name.
        let safe = !udid.is_empty() && udid.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
        let file = folder.filter(|_| safe).map(|f| f.join(format!("{what}-{udid}")));
        let on = Cell::new(file.as_ref().is_some_and(|f| f.exists()));
        Self { file, on }
    }

    pub fn get(&self) -> bool {
        self.on.get()
    }

    /// Changes it. An error means that it will be forgotten when the app ends.
    pub fn set(&self, on: bool) -> std::io::Result<()> {
        if self.on.replace(on) == on {
            return Ok(());
        }
        let file = self.file.as_ref().ok_or(std::io::ErrorKind::NotFound)?;
        if on {
            if let Some(folder) = file.parent() {
                std::fs::create_dir_all(folder)?;
            }
            return std::fs::write(file, "");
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
    fn an_odd_id_never_becomes_a_path() {
        let m = Mark::load(Some(Path::new("x")), "muted", "..\\y");
        assert!(m.set(true).is_err(), "cannot be remembered");
        assert!(m.get());
    }
}
