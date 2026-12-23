//! Test hooks that need no phone and no desktop input.
//!
//! MIRROR_SHOT=<png>        render one frame offscreen and exit
//!   MIRROR_SHOT_STATE=streaming|searching|connecting|failed, MIRROR_SHOT_ROT=0|90|180|270,
//!   MIRROR_SHOT_BAR=1, MIRROR_SHOT_SIZE=smaller|actual|larger, MIRROR_SHOT_DPI=<scale>
//! MIRROR_SCRIPT="ms=action;..."  actions fed inside the app:
//!   down:x,y move:x,y up:x,y (window pixels), leave, wheel:d, hwheel:d, pinch:d,
//!   key:vk[+ctrl][+shift][+alt], char:text, blur, notice:text, drop:<path>, shot:<png>,
//!   close (as the close button), quit
//! MIRROR_SHOT_TOAST=<text> show a toast in the screenshot
//! MIRROR_SETTINGS=<file>   remember window and settings there, not in %LOCALAPPDATA%
//! MIRROR_TRACE=<file>      log every Input sent
//! MIRROR_POS=x,y           window position; the window is then not activated
//! MIRROR_TEST_PICTURE=1    show the test picture while Streaming without video
use crate::layout::{SCREEN_H, SCREEN_W};
use std::path::Path;

#[derive(Debug, PartialEq)]
pub struct Step {
    pub ms: u64,
    pub action: String,
    pub arg: String,
}

pub fn parse_script(s: &str) -> Vec<Step> {
    let mut v: Vec<Step> = s
        .split(';')
        .filter_map(|item| {
            let (ms, rest) = item.trim().split_once('=')?;
            let (action, arg) = rest.split_once(':').unwrap_or((rest, ""));
            Some(Step { ms: ms.parse().ok()?, action: action.into(), arg: arg.into() })
        })
        .collect();
    v.sort_by_key(|s| s.ms);
    v
}

/// NV12 (BT.709, full range, like the phone): wallpaper, island, status marks and an icon grid.
pub fn test_picture(w: usize, h: usize) -> Vec<u8> {
    let rounded = |x: f32, y: f32, l: f32, t: f32, bw: f32, bh: f32, r: f32| {
        let qx = (x - l - bw / 2.0).abs() - bw / 2.0 + r;
        let qy = (y - t - bh / 2.0).abs() - bh / 2.0 + r;
        qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) <= r
    };
    let scale = SCREEN_W / w as f32;
    let rgb = |x: f32, y: f32| -> [f32; 3] {
        // Drawn in the phone's own pixels.
        let (x, y) = (x * scale, y * scale);
        let (u, v) = (x / SCREEN_W, y / SCREEN_H);
        // Dynamic Island.
        if rounded(x, y, 415.0, 42.0, 376.0, 110.0, 55.0) {
            return [0.0, 0.0, 0.0];
        }
        if rounded(x, y, 110.0, 75.0, 130.0, 46.0, 10.0) || rounded(x, y, 960.0, 75.0, 140.0, 46.0, 10.0) {
            return [1.0, 1.0, 1.0];
        }
        for row in 0..6 {
            for col in 0..4 {
                let (l, t) = (78.0 + col as f32 * 280.0, 260.0 + row as f32 * 310.0);
                if rounded(x, y, l, t, 200.0, 200.0, 46.0) {
                    let n = (row * 4 + col) as f32;
                    return [0.5 + 0.5 * (n * 0.9).sin(), 0.5 + 0.5 * (n * 0.9 + 2.1).sin(), 0.5 + 0.5 * (n * 0.9 + 4.2).sin()];
                }
            }
        }
        if rounded(x, y, 60.0, 2290.0, 1086.0, 260.0, 90.0) {
            return [0.55, 0.6, 0.72];
        }
        [0.10 + 0.35 * v, 0.20 + 0.20 * u, 0.55 - 0.15 * v]
    };
    let yuv = |c: [f32; 3]| {
        let y = 0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2];
        (y, (c[2] - y) / 1.8556, (c[0] - y) / 1.5748)
    };
    let mut out = vec![0u8; w * h * 3 / 2];
    for y in 0..h {
        for x in 0..w {
            out[y * w + x] = (255.0 * yuv(rgb(x as f32, y as f32)).0).round() as u8;
        }
    }
    for y in 0..h / 2 {
        for x in 0..w / 2 {
            let (_, cb, cr) = yuv(rgb((x * 2) as f32 + 0.5, (y * 2) as f32 + 0.5));
            let at = w * h + y * w + x * 2;
            out[at] = (128.0 + 255.0 * cb).round() as u8;
            out[at + 1] = (128.0 + 255.0 * cr).round() as u8;
        }
    }
    out
}

/// Minimal PNG writer (stored deflate blocks; no compression).
pub fn write_png(path: &Path, w: u32, h: u32, rgba: &[u8]) -> std::io::Result<()> {
    fn crc(data: &[u8]) -> u32 {
        !data.iter().fold(!0u32, |mut c, &b| {
            c ^= b as u32;
            for _ in 0..8 {
                c = (c >> 1) ^ (0xEDB8_8320 & 0u32.wrapping_sub(c & 1));
            }
            c
        })
    }
    fn chunk(out: &mut Vec<u8>, kind: &[u8], data: &[u8]) {
        out.extend((data.len() as u32).to_be_bytes());
        let start = out.len();
        out.extend(kind);
        out.extend(data);
        let c = crc(&out[start..]);
        out.extend(c.to_be_bytes());
    }
    let mut raw = Vec::new();
    for row in rgba.chunks(w as usize * 4) {
        raw.push(0);
        raw.extend(row);
    }
    let mut z = vec![0x78, 0x01];
    let blocks = raw.chunks(65535).count();
    for (i, block) in raw.chunks(65535).enumerate() {
        z.push((i + 1 == blocks) as u8);
        z.extend((block.len() as u16).to_le_bytes());
        z.extend((!(block.len() as u16)).to_le_bytes());
        z.extend(block);
    }
    let (mut a, mut b) = (1u32, 0u32);
    for &x in &raw {
        a = (a + x as u32) % 65521;
        b = (b + a) % 65521;
    }
    z.extend((b << 16 | a).to_be_bytes());
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut ihdr = Vec::new();
    ihdr.extend(w.to_be_bytes());
    ihdr.extend(h.to_be_bytes());
    ihdr.extend([8, 6, 0, 0, 0]);
    chunk(&mut out, b"IHDR", &ihdr);
    chunk(&mut out, b"IDAT", &z);
    chunk(&mut out, b"IEND", &[]);
    std::fs::write(path, out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_picture_is_full_range() {
        let p = test_picture(602, 1310);
        let y = &p[..602 * 1310];
        // Black island and white status marks reach the ends of the range.
        assert_eq!((y.iter().min(), y.iter().max()), (Some(&0), Some(&255)));
    }

    #[test]
    fn script_parses_in_time_order() {
        let s = parse_script("200=key:65+ctrl; 10=down:1,2;bad;300=quit");
        assert_eq!(s.len(), 3);
        assert_eq!((s[0].ms, s[0].action.as_str(), s[0].arg.as_str()), (10, "down", "1,2"));
        assert_eq!(s[2].action, "quit");
    }
}
