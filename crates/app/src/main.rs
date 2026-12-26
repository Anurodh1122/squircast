#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use mirror_ui::System;
use std::rc::Rc;
use std::time::Duration;

fn main() -> anyhow::Result<()> {
    if std::env::args().any(|a| a == "--version") {
        println!("squircast {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    if !mirror_ui::media_foundation() {
        mirror_ui::fatal(
            "This edition of Windows has no media playback parts. Add them in Settings > System > Optional features: \"Media Feature Pack\", restart, then start SquirCast again.",
        );
        return Ok(());
    }
    // One offscreen picture: no phone needed, so none is looked for.
    if std::env::var_os("MIRROR_SHOT").is_some() {
        return mirror_ui::run(std::sync::mpsc::channel().1, Box::new(|_| {}), Box::new(|_| {}), Box::new(|_| {}), false);
    }
    // Before the link starts: a second start must not touch the phone.
    // Start with Windows: hidden in the tray and turned off.
    let off = mirror_ui::starts_off(std::env::args_os());
    if !mirror_ui::single_instance(off) {
        return Ok(());
    }
    if !mirror_ui::end_earlier_version() {
        mirror_ui::fatal("The earlier version, iPhone Mirroring, is still running. Quit it from its tray icon, then start SquirCast again.");
        return Ok(());
    }
    mirror_ui::migrate_data();
    mirror_ui::log_to_file(env!("CARGO_PKG_VERSION"));
    // Not at sign-in: the question would hold up the start in the tray. It waits for a normal start.
    if !off {
        mirror_ui::offer_crash_report();
    }
    let h264 = mirror_video::preferred_codec() == mirror_video::Codec::H264;
    if h264 {
        eprintln!("app: no HEVC decoder, asking the iPhone for H.264");
    }
    let link = mirror_link::start(off, h264);
    let control = Rc::new(link.control);
    // Sound is optional: the mirror still works without an output device.
    let mut player = mirror_audio::Player::new().inspect_err(|e| eprintln!("app: no sound: {e:#}")).ok();
    let on_audio = Box::new(move |unit: &[u8]| {
        if let Some(p) = &mut player {
            p.push(unit);
        }
    });
    let phone = control.clone();
    let on_system = Box::new(move |s| match s {
        System::Sleep => phone.sleep(),
        System::Wake => phone.wake(),
        System::End => phone.close(Duration::from_secs(4)),
        System::Off => phone.turn(false),
        System::On => phone.turn(true),
    });
    let run = || mirror_ui::run(link.events, link.input, on_audio, on_system, off);
    // Even after a bug in the window, the phone gets its brightness and sound back.
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run));
    control.close(Duration::from_secs(5));
    let why = match &result {
        Ok(Ok(())) => return Ok(()),
        Ok(Err(e)) => format!("{e:#}"),
        Err(_) => "an internal error".into(),
    };
    eprintln!("app: ended: {why}");
    mirror_ui::write_crash_report(env!("CARGO_PKG_VERSION"), &why);
    mirror_ui::fatal(&format!("SquirCast had to stop: {why}.\n\nDetails are in %LOCALAPPDATA%\\squircast\\log."));
    result.unwrap_or(Ok(()))
}
