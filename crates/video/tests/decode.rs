use mirror_video::{Codec, Decoder, Frame, create_device};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12;

const SMALL: &[u8] = include_bytes!("fixtures/p590x1280.h265");
const LARGE: &[u8] = include_bytes!("fixtures/p1206x2622.h265");

/// Splits on access unit delimiters (NAL type 35).
fn units(data: &[u8]) -> Vec<&[u8]> {
    let mut starts: Vec<usize> = (0..data.len().saturating_sub(5))
        .filter(|&i| data[i..i + 4] == [0, 0, 0, 1] && (data[i + 4] >> 1) == 35)
        .collect();
    starts.push(data.len());
    starts.windows(2).map(|w| &data[w[0]..w[1]]).collect()
}

fn check(frame: &Frame, width: u32, height: u32) {
    assert_eq!((frame.width, frame.height), (width, height));
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    unsafe { frame.texture.GetDesc(&mut desc) };
    assert_eq!(desc.Format, DXGI_FORMAT_NV12);
    assert!(desc.Width >= width && desc.Height >= height);
    assert!(frame.slice < desc.ArraySize);
    assert_ne!(desc.BindFlags & D3D11_BIND_SHADER_RESOURCE.0 as u32, 0);
}

/// One picture per access unit, immediately (low latency).
fn play(decoder: &mut Decoder, clip: &[u8], width: u32, height: u32) {
    let units = units(clip);
    assert_eq!(units.len(), 30);
    let mut held = None;
    for (i, unit) in units.iter().enumerate() {
        let pts = i as u64 * 16_667;
        let frame = decoder
            .decode(unit, pts)
            .unwrap()
            .unwrap_or_else(|| panic!("no picture for unit {i}"));
        check(&frame, width, height);
        assert_eq!(frame.pts_us, pts);
        held = Some(frame);
    }
    assert!(held.is_some());
}

#[test]
fn portrait_and_size_changes() {
    let (device, _context) = create_device(None).unwrap();
    let mut decoder = Decoder::new(&device, Codec::Hevc).unwrap();
    play(&mut decoder, SMALL, 590, 1280);
    play(&mut decoder, LARGE, 1206, 2622);
    play(&mut decoder, SMALL, 590, 1280);
}

/// Opening and closing many times must not crash, fail or run out of anything.
#[test]
fn many_decoders_in_a_row() {
    let (device, _context) = create_device(None).unwrap();
    let units = units(SMALL);
    for i in 0..200 {
        let mut decoder = Decoder::new(&device, Codec::Hevc).unwrap_or_else(|e| panic!("decoder {i}: {e:#}"));
        assert!(decoder.decode(units[0], 0).unwrap().is_some(), "decoder {i}");
    }
}

#[test]
fn starts_only_on_a_key_frame() {
    let (device, _context) = create_device(None).unwrap();
    let mut decoder = Decoder::new(&device, Codec::Hevc).unwrap();
    let units = units(SMALL);
    let mut asked = 0;
    for i in 0..60 {
        match decoder.decode(units[1 + i % 14], i as u64) {
            Ok(frame) => assert!(frame.is_none()),
            Err(_) => asked += 1,
        }
    }
    assert_eq!(asked, 2);
    assert!(decoder.decode(units[0], 0).unwrap().is_some());
}

#[test]
fn recovers_after_garbage() {
    let (device, _context) = create_device(None).unwrap();
    let mut decoder = Decoder::new(&device, Codec::Hevc).unwrap();
    let units = units(SMALL);
    assert!(decoder.decode(units[0], 0).unwrap().is_some());
    let junk: Vec<u8> = [0, 0, 0, 1, 0x02, 0x01]
        .into_iter()
        .chain((0..4000u32).map(|i| (i * 37 % 251) as u8 | 1))
        .collect();
    let mut errors = 0;
    for i in 0..40 {
        errors += decoder.decode(&junk, i).is_err() as u32;
    }
    println!("errors from garbage: {errors}");
    play(&mut decoder, LARGE, 1206, 2622);
}
