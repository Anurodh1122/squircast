//! Prints the time each access unit takes to decode, including the GPU finishing.
//! `cargo run --release -p mirror-video --example timing [file.h265]`

use mirror_video::{Codec, Decoder, create_device};
use std::time::Instant;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows_core::Interface;

fn main() -> anyhow::Result<()> {
    let data = match std::env::args().nth(1) {
        Some(path) => std::fs::read(path)?,
        None => include_bytes!("../tests/fixtures/p1206x2622.h265").to_vec(),
    };
    // Needs access unit delimiters, as the fixtures have.
    let mut starts: Vec<usize> = (0..data.len().saturating_sub(5))
        .filter(|&i| data[i..i + 4] == [0, 0, 0, 1] && (data[i + 4] >> 1) == 35)
        .collect();
    starts.push(data.len());

    let (device, context) = create_device(None)?;
    let mut decoder = Decoder::new(&device, Codec::Hevc)?;
    let adapter = unsafe { device.cast::<IDXGIDevice>()?.GetAdapter()?.GetDesc()? };
    println!(
        "GPU: {}",
        String::from_utf16_lossy(&adapter.Description).trim_end_matches(['\0', ' '])
    );
    let query = unsafe {
        let mut q = None;
        let desc = D3D11_QUERY_DESC {
            Query: D3D11_QUERY_EVENT,
            MiscFlags: 0,
        };
        device.CreateQuery(&desc, Some(&mut q))?;
        q.unwrap()
    };
    for (i, w) in starts.windows(2).enumerate() {
        let start = Instant::now();
        let frame = decoder.decode(&data[w[0]..w[1]], i as u64 * 16_667)?;
        let call = start.elapsed();
        unsafe {
            context.End(&query);
            context.Flush();
            let mut done = 0i32;
            while done == 0 {
                // S_FALSE (not ready) leaves `done` at zero.
                context.GetData(&query, Some((&raw mut done).cast()), 4, 0)?;
                std::thread::yield_now();
            }
        }
        println!(
            "unit {i:3}: {:6.2} ms call, {:6.2} ms with GPU{}",
            call.as_secs_f64() * 1e3,
            start.elapsed().as_secs_f64() * 1e3,
            match &frame {
                Some(f) => format!("  {}x{} slice {}", f.width, f.height, f.slice),
                None => "  no picture".into(),
            }
        );
    }
    Ok(())
}
