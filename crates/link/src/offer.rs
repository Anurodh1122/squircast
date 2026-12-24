//! The video offer for a PC that cannot decode HEVC. The offer `idevice` builds lists H.264 and
//! HEVC, and the iPhone takes HEVC; without that entry it sends H.264.

use std::io::{Read, Write};

/// The offer's zlib-packed protobuf.
const BLOB: &str = "avcMediaStreamNegotiatorMediaBlob";
/// HEVC's RTP payload type, the first field of its entry.
const HEVC_ENTRY: [u8; 2] = [0x08, 100];

fn varint(b: &[u8], i: &mut usize) -> Option<u64> {
    let mut v = 0;
    for shift in (0..64).step_by(7) {
        let x = *b.get(*i)?;
        *i += 1;
        v |= u64::from(x & 0x7f) << shift;
        if x < 0x80 {
            return Some(v);
        }
    }
    None
}

fn put(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push(v as u8 | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

/// Copies a message without the HEVC entry: field 3 inside field 5. None for bytes that are not
/// the expected message.
fn without_hevc(b: &[u8], inside: bool, dropped: &mut bool) -> Option<Vec<u8>> {
    let (mut i, mut out) = (0, Vec::new());
    while i < b.len() {
        let key = varint(b, &mut i)?;
        let value = varint(b, &mut i)?;
        match key & 7 {
            0 => {
                put(&mut out, key);
                put(&mut out, value);
            }
            2 => {
                let body = b.get(i..i.checked_add(usize::try_from(value).ok()?)?)?;
                i += body.len();
                if inside && key >> 3 == 3 && body.starts_with(&HEVC_ENTRY) {
                    *dropped = true;
                    continue;
                }
                let body = if !inside && key >> 3 == 5 { without_hevc(body, true, dropped)? } else { body.to_vec() };
                put(&mut out, key);
                put(&mut out, body.len() as u64);
                out.extend(body);
            }
            _ => return None,
        }
    }
    Some(out)
}

/// The same offer for H.264 alone. None if it does not look as expected.
pub fn h264_only(offer: &[u8]) -> Option<Vec<u8>> {
    let mut offer: plist::Value = plist::from_bytes(offer).ok()?;
    let slot = offer.as_dictionary_mut()?.get_mut(BLOB)?;
    let mut raw = Vec::new();
    flate2::read::ZlibDecoder::new(slot.as_data()?).read_to_end(&mut raw).ok()?;
    let mut dropped = false;
    let cut = without_hevc(&raw, false, &mut dropped)?;
    if !dropped {
        return None;
    }
    let mut packed = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    packed.write_all(&cut).ok()?;
    *slot = plist::Value::Data(packed.finish().ok()?);
    let mut out = Vec::new();
    plist::to_writer_binary(&mut out, &offer).ok()?;
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use idevice::core_device::{CallInfoBlob, build_screen_video_offer};

    /// The payload types an offer lists.
    fn codecs(offer: &[u8]) -> Vec<u8> {
        let v: plist::Value = plist::from_bytes(offer).unwrap();
        let data = v.as_dictionary().unwrap()[BLOB].as_data().unwrap();
        let mut raw = Vec::new();
        flate2::read::ZlibDecoder::new(data).read_to_end(&mut raw).unwrap();
        [100, 123].into_iter().filter(|&t| raw.windows(3).any(|w| w[1..] == [0x08, t] && w[0] < 0x80)).collect()
    }

    #[test]
    fn the_h264_offer_is_the_usual_one_without_hevc() {
        let offer = build_screen_video_offer("id", &CallInfoBlob::default(), 7).unwrap();
        assert_eq!(codecs(&offer), [100, 123], "what idevice offers");
        assert_eq!(codecs(&h264_only(&offer).unwrap()), [123]);
        assert_eq!(h264_only(b"junk"), None);
    }
}
