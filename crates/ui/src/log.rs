//! The messages of a windowed app go nowhere: they are kept in `%LOCALAPPDATA%\squircast\log`,
//! with the run before it in `log.old`. No content from the phone is written, only what happened.
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::windows::io::IntoRawHandle;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Console::{GetStdHandle, STD_ERROR_HANDLE, SetStdHandle};
use windows::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::core::w;

/// An app left in the tray for weeks must not fill the disk.
const LARGEST: u64 = 2 << 20;

static CURRENT: OnceLock<PathBuf> = OnceLock::new();

/// The log of this run; none if the messages go to a console.
pub fn current() -> Option<&'static Path> {
    CURRENT.get().map(PathBuf::as_path)
}

pub fn now() -> String {
    let t = unsafe { GetLocalTime() };
    format!("{}-{:02}-{:02} {:02}:{:02}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute)
}

fn open(folder: &Path) -> std::io::Result<File> {
    std::fs::create_dir_all(folder)?;
    let path = folder.join("log");
    let _ = std::fs::rename(&path, folder.join("log.old"));
    // Appending: after `trim` the next line lands at the start again.
    OpenOptions::new().create(true).append(true).open(path)
}

fn trim(path: &Path) {
    if std::fs::metadata(path).is_ok_and(|m| m.len() > LARGEST) {
        let _ = OpenOptions::new().write(true).open(path).and_then(|f| f.set_len(0));
    }
}

/// The data folder had the app's earlier name: moved over, so that the settings and the dimmed and
/// muted marks survive. Call before anything reads or writes there, and once the earlier app has ended.
pub fn migrate_data() {
    if let Some(base) = std::env::var_os("LOCALAPPDATA") {
        migrate(&Path::new(&base).join("iphone-mirror"), &Path::new(&base).join("squircast"));
    }
}

fn migrate(old: &Path, new: &Path) {
    if !old.is_dir() || (!new.exists() && std::fs::rename(old, new).is_ok()) {
        return;
    }
    // Something holds the folder, or an earlier move was cut short: one by one, the rest next time.
    // Never copied: a mark left behind would come back after it was cleared, and Mute only flips.
    let _ = std::fs::create_dir_all(new);
    for entry in std::fs::read_dir(old).into_iter().flatten().flatten() {
        let (from, to) = (entry.path(), new.join(entry.file_name()));
        if !to.exists() {
            let _ = std::fs::rename(from, to);
        } else if is_mark(&entry.file_name().to_string_lossy()) {
            let _ = std::fs::remove_file(from);
        }
    }
    // Only if nothing is left in it.
    let _ = std::fs::remove_dir(old);
}

/// See mirror-link's marks.rs: an empty file that says something by being there.
fn is_mark(name: &str) -> bool {
    name.starts_with("muted-") || name.starts_with("dimmed-")
}

fn windows_build() -> Option<String> {
    let mut text = [0u16; 32];
    let mut bytes = size_of_val(&text) as u32;
    let key = w!("SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion");
    let read = unsafe {
        RegGetValueW(HKEY_LOCAL_MACHINE, key, w!("CurrentBuildNumber"), RRF_RT_REG_SZ, None, Some(text.as_mut_ptr().cast()), Some(&mut bytes))
    };
    read.ok().ok()?;
    Some(String::from_utf16_lossy(&text).trim_end_matches('\0').to_string())
}

/// Sends error output (and panics) to the file, unless it already goes somewhere.
pub fn log_to_file(version: &str) {
    unsafe {
        if GetStdHandle(STD_ERROR_HANDLE).is_ok_and(|h| !h.is_invalid()) {
            return;
        }
        let Some(folder) = std::env::var_os("LOCALAPPDATA").map(|f| Path::new(&f).join("squircast")) else { return };
        let Ok(mut file) = open(&folder) else { return };
        let _ = writeln!(file, "squircast {version}, {}", now());
        let _ = CURRENT.set(folder.join("log"));
        // Open until the process ends.
        let _ = SetStdHandle(STD_ERROR_HANDLE, HANDLE(file.into_raw_handle()));
        eprintln!("Windows build {}", windows_build().unwrap_or_default());
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(Duration::from_secs(3600));
                trim(&folder.join("log"));
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_windows_build_is_read() {
        assert!(windows_build().unwrap().parse::<u32>().unwrap() >= 19041);
    }

    #[test]
    fn the_old_data_folder_is_moved_once() {
        let base = std::env::temp_dir().join(format!("squircast-migrate-{}", std::process::id()));
        let (old, new) = (base.join("iphone-mirror"), base.join("squircast"));
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(old.join("muted-A"), "").unwrap();
        std::fs::write(old.join("settings"), "zoom=2").unwrap();
        migrate(&old, &new);
        assert!(!old.exists() && new.join("muted-A").exists());
        assert_eq!(std::fs::read_to_string(new.join("settings")).unwrap(), "zoom=2");
        // An old folder that comes back never replaces what is there now.
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(old.join("settings"), "zoom=9").unwrap();
        migrate(&old, &new);
        assert_eq!(std::fs::read_to_string(new.join("settings")).unwrap(), "zoom=2");
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn a_move_that_was_cut_short_is_finished_and_no_mark_comes_back() {
        let base = std::env::temp_dir().join(format!("squircast-migrate-part-{}", std::process::id()));
        let (old, new) = (base.join("iphone-mirror"), base.join("squircast"));
        for d in [&old.join("ddi"), &new] {
            std::fs::create_dir_all(d).unwrap();
        }
        for f in [old.join("muted-A"), old.join("dimmed-A"), new.join("dimmed-A")] {
            std::fs::write(f, "").unwrap();
        }
        std::fs::write(old.join("settings"), "zoom=2").unwrap();
        migrate(&old, &new);
        assert_eq!(std::fs::read_to_string(new.join("settings")).unwrap(), "zoom=2");
        assert!(new.join("muted-A").exists() && new.join("dimmed-A").exists() && new.join("ddi").is_dir());
        assert!(!old.exists());
        // Unmuted by the new app: the next start must not find the mark again.
        std::fs::remove_file(new.join("muted-A")).unwrap();
        migrate(&old, &new);
        assert!(!new.join("muted-A").exists());
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn the_log_keeps_one_earlier_run_and_stays_small() {
        let folder = std::env::temp_dir().join(format!("iphone-mirror-log-{}", std::process::id()));
        writeln!(open(&folder).unwrap(), "first").unwrap();
        let mut second = open(&folder).unwrap();
        writeln!(second, "second").unwrap();
        let read = |n: &str| std::fs::read_to_string(folder.join(n)).unwrap();
        assert_eq!((read("log.old"), read("log")), ("first\n".into(), "second\n".into()));
        second.write_all(&vec![b'x'; LARGEST as usize]).unwrap();
        trim(&folder.join("log"));
        writeln!(second, "after").unwrap();
        assert_eq!(read("log"), "after\n");
        drop(second);
        std::fs::remove_dir_all(folder).unwrap();
    }
}
