//! `cargo run -p mirror-link --example dump [out.h265]`: connect, record 30 s of video, print counts.

use mirror_core::LinkEvent;
use std::io::Write;
use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, Instant};

fn main() -> std::io::Result<()> {
    let path = std::env::args().nth(1).unwrap_or_else(|| "dump.h265".into());
    let link = mirror_link::start(false, std::env::var_os("MIRROR_H264").is_some());
    let mut file: Option<std::fs::File> = None;
    let (mut frames, mut keys, mut bytes, mut audio) = (0u64, 0u64, 0u64, 0u64);
    // Up to 3 minutes for the first picture (the first run downloads the developer disk image).
    let mut end = Instant::now() + Duration::from_secs(180);
    while Instant::now() < end {
        match link.events.recv_timeout(Duration::from_millis(200)) {
            Ok(LinkEvent::Video { data, keyframe, .. }) => {
                if file.is_none() {
                    file = Some(std::fs::File::create(&path)?);
                    end = Instant::now() + Duration::from_secs(30);
                }
                if let Some(f) = file.as_mut() {
                    f.write_all(&data)?;
                }
                frames += 1;
                keys += keyframe as u64;
                bytes += data.len() as u64;
            }
            Ok(LinkEvent::Audio(_)) => audio += 1,
            Ok(LinkEvent::Need(n)) => println!("needs: {n:?}"),
            Ok(LinkEvent::Via { wifi, h264 }) => println!("over Wi-Fi: {wifi}, H.264: {h264}"),
            Ok(LinkEvent::State(s)) => println!("state: {s:?}"),
            Ok(LinkEvent::DeviceName(n)) => println!("device: {n}"),
            Ok(LinkEvent::Rotation(r)) => println!("rotation: {r}"),
            Ok(LinkEvent::Screen { width, height }) => println!("screen: {width}x{height}"),
            Ok(LinkEvent::Notice(n)) => println!("notice: {n}"),
            Ok(LinkEvent::Clipboard(t)) => println!("clipboard changed ({} chars)", t.chars().count()),
            Ok(LinkEvent::ClipboardImage(i)) => println!("picture copied ({} bytes)", i.len()),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    println!("video frames {frames} (key {keys}), {bytes} bytes; audio packets {audio}");
    if file.is_some() {
        println!("written: {path}");
    }
    // Drop the input side and wait, so the phone is told to stop.
    let mirror_link::Link { input, control, .. } = link;
    drop(input);
    control.close(Duration::from_secs(5));
    Ok(())
}
