//! The mirror window fed with fake link events, printing what it would send to the phone.
//! Shows the test picture, then turns to landscape and back. MIRROR_SCRIPT etc. work here too.
use mirror_core::{LinkEvent, LinkState};
use std::sync::mpsc;
use std::time::Duration;

fn main() -> anyhow::Result<()> {
    // Set before any other thread exists.
    unsafe { std::env::set_var("MIRROR_TEST_PICTURE", "1") };
    // The demo must not change the remembered window.
    if std::env::var_os("MIRROR_SETTINGS").is_none() {
        unsafe { std::env::set_var("MIRROR_SETTINGS", std::env::temp_dir().join("iphone-mirror-demo-settings")) };
    }
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for (ms, event) in [
            (100, LinkEvent::State(LinkState::Searching)),
            (1200, LinkEvent::DeviceName("Demo iPhone".into())),
            (100, LinkEvent::State(LinkState::Connecting)),
            (1200, LinkEvent::State(LinkState::Streaming)),
            (4000, LinkEvent::Rotation(90)),
            (3000, LinkEvent::Rotation(0)),
        ] {
            std::thread::sleep(Duration::from_millis(ms));
            if tx.send(event).is_err() {
                return;
            }
        }
        std::thread::park();
    });
    mirror_ui::run(rx, Box::new(|i| println!("{i:?}")), Box::new(|_| {}), Box::new(|s| println!("{s:?}")), false)
}
