//! A crash leaves a small text file in `%LOCALAPPDATA%\squircast\crash`, offered once at the next
//! start. It stays on this PC: nothing is sent, the user decides whether to paste it anywhere.
use crate::{log, shell};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};

const LOG_LINES: usize = 50;
const LONGEST_LINE: usize = 300;

/// How the app's own log lines begin, and the panic messages that never quote data. Anything else
/// is left out: a panic can print the text it was working on, over several lines.
const KNOWN: [&str; 13] = [
    "squircast ",
    "Windows build ",
    "app: ",
    "audio: ",
    "link: ",
    "ui: ",
    "video: ",
    "thread '",
    "index out of bounds: ",
    "attempt to ",
    "called `Option::unwrap()` on a `None` value",
    "RefCell already ",
    "internal error: entered unreachable code",
];

fn is_private(word: &str) -> bool {
    let word = word.trim_end_matches('.');
    let bare = word.strip_suffix(':').unwrap_or(word);
    let address = |w: &str| {
        let w = w.split('%').next().unwrap_or(w);
        w.parse::<IpAddr>().is_ok() || w.parse::<SocketAddr>().is_ok()
    };
    let hex = |w: &str| w.chars().all(|c| c.is_ascii_hexdigit());
    let mac = [':', '-'].iter().any(|&by| bare.split(by).count() == 6 && bare.split(by).all(|p| p.len() == 2 && hex(p)));
    // The iPhone's identifier, with or without its dash.
    let id = bare.len() >= 24 && hex(&bare.replace('-', ""));
    address(word) || address(bare) || mac || id || bare.contains('@') || bare.to_ascii_lowercase().ends_with(".local")
}

/// Errors can repeat what the iPhone answered: quoted text and addresses are taken out.
fn clean(line: &str) -> String {
    let unquoted: String = line.split('"').enumerate().map(|(i, part)| if i % 2 == 0 { part } else { "\"...\"" }).collect();
    let mut out = String::new();
    let mut word = String::new();
    for c in unquoted.chars().map(Some).chain([None]) {
        match c {
            Some(c) if c.is_alphanumeric() || ".:-%@_".contains(c) => word.push(c),
            _ => {
                out += if is_private(&word) { "[removed]" } else { &word };
                word.clear();
                out.extend(c);
            }
        }
    }
    out.chars().take(LONGEST_LINE).collect()
}

fn report(version: &str, when: &str, why: &str, log: &str) -> String {
    let mut lines: Vec<String> = log.lines().rev().filter(|l| KNOWN.iter().any(|k| l.starts_with(k))).take(LOG_LINES).map(clean).collect();
    lines.reverse();
    let why = clean(&why.replace(['\r', '\n'], " "));
    format!("SquirCast {version}\nTime: {when}\nStopped: {why}\n\nLast log lines:\n{}\n", lines.join("\n"))
}

fn folder() -> Option<PathBuf> {
    Some(Path::new(&std::env::var_os("LOCALAPPDATA")?).join("squircast"))
}

fn write(folder: &Path, text: &str) -> std::io::Result<()> {
    std::fs::create_dir_all(folder)?;
    std::fs::write(folder.join("crash"), text)
}

/// The app has to stop: keeps what happened for the next start.
pub fn write_crash_report(version: &str, why: &str) {
    let Some(folder) = folder() else { return };
    let log = log::current().and_then(|p| std::fs::read(p).ok()).unwrap_or_default();
    let text = report(version, &log::now(), why, &String::from_utf8_lossy(&log));
    if let Err(e) = write(&folder, &text) {
        eprintln!("app: no crash report: {e}");
    }
}

fn offer(folder: &Path, wanted: impl FnOnce() -> bool, open: impl FnOnce(&Path)) {
    let shown = folder.join("crash.txt");
    // Moved before asking, so that it is never offered twice, and not deleted once opened: the
    // editor may not have read it yet.
    if std::fs::rename(folder.join("crash"), &shown).is_err() {
        return;
    }
    if wanted() {
        open(&shown);
    } else {
        let _ = std::fs::remove_file(shown);
    }
}

/// Asks whether to open the report of an earlier crash, if there is one.
pub fn offer_crash_report() {
    if let Some(folder) = folder() {
        let question = "SquirCast had a problem last time. Open the report?\n\nIt holds the version, what happened and the last log lines, and nothing from your iPhone's screen, clipboard or keyboard. It is only on this PC and is not sent anywhere.";
        offer(&folder, || shell::confirm(question), shell::open_file);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_report_says_what_happened_with_the_last_log_lines() {
        let log: String = (1..=80).map(|n| format!("link: line {n}\n")).collect();
        let text = report("1.2.3", "2026-01-02 03:04", "an internal\nerror", &log);
        assert!(text.starts_with("SquirCast 1.2.3\nTime: 2026-01-02 03:04\nStopped: an internal error\n\nLast log lines:\nlink: line 31\n"), "{text}");
        assert!(text.ends_with("link: line 80\n"));
        assert_eq!(text.lines().filter(|l| l.starts_with("link: ")).count(), LOG_LINES);
    }

    #[test]
    fn the_report_holds_nothing_private() {
        let log = "squircast 1.2.3, 2026-01-02 03:04\n\
            link: iPhone17,1 with iOS 27.2.1\n\
            link: odd answer: String(\"Anna's iPhone\")\n\
            link: no answer from 192.168.1.20:62078, fe80::1%12 or 02:00:00:aa:bb:45@fe80::1\n\
            link: found 02:00:00:aa:bb:45: 00008140-001A2B3C4D5E6F70 (Annas-iPhone.local.)\n\
            thread 'main' (42) panicked at crates\\ui\\src\\app.rs:12:5:\n\
            byte index 1 is not a char boundary; it is inside 'é' of `my secret\n\
            second secret`\n\
            ui: drawing failed: 0x887A0005\n";
        let text = report("1.2.3", "now", "refused by 10.0.0.7", log);
        for private in ["Anna", "192.168", "fe80", "aa:bb", "00008140", "secret", "10.0.0.7"] {
            assert!(!text.contains(private), "{private} in {text}");
        }
        for useful in ["iPhone17,1 with iOS 27.2.1", "panicked at crates\\ui\\src\\app.rs:12:5:", "0x887A0005", "2026-01-02 03:04"] {
            assert!(text.contains(useful), "{useful} not in {text}");
        }
    }

    #[test]
    fn a_report_is_offered_once() {
        let folder = std::env::temp_dir().join(format!("squircast-crash-{}", std::process::id()));
        offer(&folder, || panic!("nothing to offer"), |_| panic!("nothing to open"));

        write(&folder, "first").unwrap();
        let mut opened = String::new();
        offer(&folder, || true, |p| opened = std::fs::read_to_string(p).unwrap());
        assert_eq!(opened, "first");
        assert!(folder.join("crash.txt").exists(), "the editor may still be reading it");
        offer(&folder, || panic!("offered twice"), |_| panic!("opened twice"));

        write(&folder, "second").unwrap();
        offer(&folder, || false, |_| panic!("opened after No"));
        assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 0);
        std::fs::remove_dir_all(folder).unwrap();
    }
}
