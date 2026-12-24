//! `cargo run -p mirror-link --example poke <dir>`: drive the phone through a few harmless
//! steps (Spotlight, typing, Control Centre, page swipes) and save the stream after each one.

use mirror_core::{Input, LinkEvent, LinkState, Phase, Point};
use std::time::{Duration, Instant};

fn main() -> std::io::Result<()> {
    let dir = std::path::PathBuf::from(std::env::args().nth(1).unwrap_or_else(|| ".".into()));
    let link = mirror_link::start(false, false);
    let mut video = Vec::new();

    let end = Instant::now() + Duration::from_secs(60);
    let mut streaming = false;
    while !streaming && Instant::now() < end {
        match link.events.recv_timeout(Duration::from_millis(200)) {
            Ok(LinkEvent::State(s)) => {
                println!("state: {s:?}");
                streaming = s == LinkState::Streaming;
            }
            Ok(LinkEvent::Video { data, .. }) => video.extend(data),
            _ => {}
        }
    }
    if !streaming {
        println!("never started streaming");
        return Ok(());
    }

    // Collects video for `secs`, then writes everything so far (its last picture is the result).
    let mut settle = |name: &str, secs: u64| -> std::io::Result<()> {
        let end = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < end {
            match link.events.recv_timeout(Duration::from_millis(50)) {
                Ok(LinkEvent::Video { data, .. }) => video.extend(data),
                Ok(LinkEvent::State(s)) => println!("state: {s:?}"),
                _ => {}
            }
        }
        println!("saved {name}");
        std::fs::write(dir.join(format!("{name}.h265")), &video)
    };
    let send = |i| (link.input)(i);
    let swipe = |from: u16, to: u16| {
        let at = |x| Point { x, y: 36_000 };
        send(Input::Touch { phase: Phase::Down, at: at(from), second: None });
        for step in 1..=12i32 {
            std::thread::sleep(Duration::from_millis(16));
            let x = from as i32 + (to as i32 - from as i32) * step / 12;
            send(Input::Touch { phase: Phase::Move, at: at(x as u16), second: None });
        }
        send(Input::Touch { phase: Phase::Up, at: at(to), second: None });
    };

    settle("0-start", 2)?;
    send(Input::Spotlight);
    settle("1-spotlight", 3)?;
    // HID usages for "cal".
    for usage in [6, 4, 15] {
        send(Input::Key { usage, down: true });
        send(Input::Key { usage, down: false });
        std::thread::sleep(Duration::from_millis(80));
    }
    settle("2-typed", 3)?;
    send(Input::Button(mirror_core::Button::Home));
    settle("3-home", 3)?;
    send(Input::ControlCentre);
    settle("4-control-centre", 3)?;
    send(Input::Button(mirror_core::Button::Home));
    settle("5-home", 3)?;
    swipe(55_000, 10_000);
    settle("6-swiped", 3)?;
    swipe(10_000, 55_000);
    settle("7-swiped-back", 3)?;

    let mirror_link::Link { input, control, .. } = link;
    drop(input);
    control.close(Duration::from_secs(5));
    Ok(())
}
