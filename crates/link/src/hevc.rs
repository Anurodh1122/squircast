//! RTP/HEVC (RFC 7798) or RTP/H.264 (RFC 6184) to Annex B access units.
//! Ported from iDevBench `standalone/src/screen/hevc.rs` (MIT, see THIRD_PARTY.md).

const NAL_VPS: u8 = 32;
const NAL_SPS: u8 = 33;
const NAL_PPS: u8 = 34;
const NAL_AUD: u8 = 35;
const NAL_AP: u8 = 48;
const NAL_FU: u8 = 49;

const START_CODE: [u8; 4] = [0, 0, 0, 1];

/// Apple's display service ends every coded slice with this footer. It is not HEVC.
const APPLE_SLICE_FOOTER: [u8; 14] = [0x04, 0xf0, 0x0a, 0xc0, 0x00, 0x00, 0x03, 0x00, 0x00, 0x04, 0xec, 0x0a, 0xb0, 0x03];

fn nal_type(nal: &[u8]) -> u8 {
    nal.first().map(|b| (b >> 1) & 0x3f).unwrap_or(0xff)
}

/// The footer Apple ends H.264 slices (types 1 to 5) with.
const APPLE_H264_FOOTER: [u8; 10] = [0x00, 0x00, 0x03, 0x00, 0x00, 0x04, 0xb6, 0x0a, 0x40, 0x02];

fn strip_footer_h264(mut nal: Vec<u8>) -> Vec<u8> {
    if nal.first().is_some_and(|b| (1..=5).contains(&(b & 0x1f))) && nal.ends_with(&APPLE_H264_FOOTER) {
        nal.truncate(nal.len() - APPLE_H264_FOOTER.len());
    }
    nal
}

fn strip_footer(mut nal: Vec<u8>) -> Vec<u8> {
    if nal_type(&nal) <= 31 && nal.ends_with(&APPLE_SLICE_FOOTER) {
        nal.truncate(nal.len() - APPLE_SLICE_FOOTER.len());
    }
    nal
}

/// The phone's H.264 parameter sets come in a packet of its own: an `avc1` sample description with
/// an `avcC` box (ISO 14496-15). Returns the first SPS and PPS.
fn avc_config(payload: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    let at = payload.windows(4).position(|w| w == b"avcC")? + 4;
    let mut rest = payload.get(at + 5..)?;
    let mut set = |mask: u8| {
        let (&count, after) = rest.split_first()?;
        let mut first = None;
        rest = after;
        for _ in 0..count & mask {
            let n = usize::from(u16::from_be_bytes([*rest.first()?, *rest.get(1)?]));
            let nal = rest.get(2..2 + n)?;
            first.get_or_insert_with(|| nal.to_vec());
            rest = &rest[2 + n..];
        }
        first
    };
    Some((set(0x1f)?, set(0xff)?))
}

/// One frame in Annex B; key frames start with the parameter sets.
#[derive(Debug, Clone, PartialEq)]
pub struct AccessUnit {
    pub rtp_ts: u32,
    pub key: bool,
    pub data: Vec<u8>,
}

#[derive(Debug, Default)]
pub struct Depacketizer {
    expect_seq: Option<u16>,
    fu: Option<Vec<u8>>,
    cur: Vec<Vec<u8>>,
    cur_ts: Option<u32>,
    cur_key: bool,
    /// A packet was lost: frames are held back until the next key frame.
    pub waiting_for_key: bool,
    h264: bool,
    vps: Option<Vec<u8>>,
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
}

impl Depacketizer {
    pub fn new() -> Self {
        Self { waiting_for_key: true, ..Default::default() }
    }

    pub fn h264() -> Self {
        Self { h264: true, ..Self::new() }
    }

    fn push_h264(&mut self, payload: &[u8]) {
        // The forbidden bit is never set in a NAL unit: this is Apple's configuration packet.
        if payload[0] & 0x80 != 0 {
            if let Some((sps, pps)) = avc_config(payload) {
                (self.sps, self.pps) = (Some(crate::sps::in_order(&sps)), Some(pps));
            }
            return;
        }
        match payload[0] & 0x1f {
            // STAP-A: several units, each with its length.
            24 => {
                let mut i = 1;
                while i + 2 <= payload.len() {
                    let n = usize::from(u16::from_be_bytes([payload[i], payload[i + 1]]));
                    i += 2;
                    if n == 0 || i + n > payload.len() {
                        break;
                    }
                    self.add_h264(strip_footer_h264(payload[i..i + n].to_vec()));
                    i += n;
                }
            }
            // FU-A: one unit in pieces.
            28 => {
                let h = payload[1];
                if h & 0x80 != 0 {
                    let mut nal = vec![(payload[0] & 0xe0) | (h & 0x1f)];
                    nal.extend_from_slice(&payload[2..]);
                    self.fu = Some(nal);
                } else if let Some(buf) = self.fu.as_mut() {
                    buf.extend_from_slice(&payload[2..]);
                }
                if h & 0x40 != 0
                    && let Some(nal) = self.fu.take() {
                        self.add_h264(strip_footer_h264(nal));
                    }
            }
            _ => self.add_h264(strip_footer_h264(payload.to_vec())),
        }
    }

    fn add_h264(&mut self, nal: Vec<u8>) {
        match nal.first().map(|b| b & 0x1f) {
            Some(7) => self.sps = Some(crate::sps::in_order(&nal)),
            Some(8) => self.pps = Some(nal),
            Some(9) | None => {}
            Some(t) => {
                self.cur_key |= t == 5;
                self.cur.push(nal);
            }
        }
    }

    /// Feed one RTP packet. Returns the frames it completed (usually zero or one).
    pub fn push(&mut self, seq: u16, ts: u32, marker: bool, payload: &[u8]) -> Vec<AccessUnit> {
        let mut done = Vec::new();
        if let Some(expect) = self.expect_seq {
            let gap = seq.wrapping_sub(expect);
            if gap >= 0x8000 {
                return done; // late or duplicate
            }
            if gap != 0 {
                self.fu = None;
                self.cur.clear();
                self.cur_key = false;
                self.cur_ts = None;
                self.waiting_for_key = true;
            }
        }
        self.expect_seq = Some(seq.wrapping_add(1));

        if self.cur_ts.is_some_and(|t| t != ts) {
            self.finish(&mut done);
        }
        self.cur_ts = Some(ts);

        if payload.len() < 2 {
            return done;
        }
        if self.h264 {
            self.push_h264(payload);
            if marker {
                self.finish(&mut done);
            }
            return done;
        }
        match nal_type(payload) {
            NAL_AP => {
                let mut i = 2;
                while i + 2 <= payload.len() {
                    let n = u16::from_be_bytes([payload[i], payload[i + 1]]) as usize;
                    i += 2;
                    if n == 0 || i + n > payload.len() {
                        break;
                    }
                    self.add_nal(strip_footer(payload[i..i + n].to_vec()));
                    i += n;
                }
            }
            NAL_FU => {
                if payload.len() < 3 {
                    return done;
                }
                let h = payload[2];
                let (start, end, t) = (h & 0x80 != 0, h & 0x40 != 0, h & 0x3f);
                if start {
                    let mut nal = vec![(payload[0] & 0x81) | (t << 1), payload[1]];
                    nal.extend_from_slice(&payload[3..]);
                    self.fu = Some(nal);
                } else if let Some(buf) = self.fu.as_mut() {
                    buf.extend_from_slice(&payload[3..]);
                }
                if end
                    && let Some(nal) = self.fu.take() {
                        self.add_nal(strip_footer(nal));
                    }
            }
            _ => self.add_nal(strip_footer(payload.to_vec())),
        }
        if marker {
            self.finish(&mut done);
        }
        done
    }

    fn add_nal(&mut self, nal: Vec<u8>) {
        match nal_type(&nal) {
            NAL_VPS => self.vps = Some(nal),
            NAL_SPS => self.sps = Some(nal),
            NAL_PPS => self.pps = Some(nal),
            NAL_AUD => {}
            t => {
                // IRAP pictures (BLA, IDR, CRA) can be decoded on their own.
                self.cur_key |= (16..=21).contains(&t);
                self.cur.push(nal);
            }
        }
    }

    fn finish(&mut self, done: &mut Vec<AccessUnit>) {
        let nals = std::mem::take(&mut self.cur);
        let key = std::mem::replace(&mut self.cur_key, false);
        let ts = self.cur_ts.take().unwrap_or(0);
        self.fu = None;
        if nals.is_empty() {
            return;
        }
        let params = match (&self.vps, &self.sps, &self.pps) {
            (Some(v), Some(s), Some(p)) => Some(vec![v, s, p]),
            (None, Some(s), Some(p)) if self.h264 => Some(vec![s, p]),
            _ => None,
        };
        if self.waiting_for_key {
            if !key || params.is_none() {
                return;
            }
            self.waiting_for_key = false;
        }
        let mut data = Vec::new();
        let front = if key { params } else { None };
        for n in front.iter().flatten().copied().chain(&nals) {
            data.extend_from_slice(&START_CODE);
            data.extend_from_slice(n);
        }
        done.push(AccessUnit { rtp_ts: ts, key, data });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nal(t: u8, body: &[u8]) -> Vec<u8> {
        let mut v = vec![t << 1, 1];
        v.extend_from_slice(body);
        v
    }

    fn annex_b(nals: &[&[u8]]) -> Vec<u8> {
        nals.iter().flat_map(|n| [&START_CODE[..], n].concat()).collect()
    }

    fn params(d: &mut Depacketizer) -> u16 {
        for (seq, t) in [NAL_VPS, NAL_SPS, NAL_PPS].into_iter().enumerate() {
            assert!(d.push(seq as u16, 1000, false, &nal(t, &[t])).is_empty());
        }
        3
    }

    fn sets() -> [Vec<u8>; 3] {
        [NAL_VPS, NAL_SPS, NAL_PPS].map(|t| nal(t, &[t]))
    }

    #[test]
    fn key_frame_has_parameter_sets_and_no_footer() {
        let mut d = Depacketizer::new();
        let seq = params(&mut d);
        let idr = nal(19, &[9, 9]);
        let out = d.push(seq, 1000, true, &[&idr[..], &APPLE_SLICE_FOOTER].concat());
        let [v, s, p] = sets();
        assert_eq!(out, vec![AccessUnit { rtp_ts: 1000, key: true, data: annex_b(&[&v, &s, &p, &idr]) }]);
        let trail = nal(1, &[7]);
        let out = d.push(seq + 1, 1001, true, &trail);
        assert_eq!(out[0].data, annex_b(&[&trail]));
    }

    #[test]
    fn aggregation_and_fragmentation() {
        let mut d = Depacketizer::new();
        let [v, s, p] = sets();
        let idr = nal(19, &[1, 2]);
        let mut ap = vec![NAL_AP << 1, 1];
        for n in [&v, &s, &p, &idr] {
            ap.extend_from_slice(&(n.len() as u16).to_be_bytes());
            ap.extend_from_slice(n);
        }
        assert_eq!(d.push(0, 1, true, &ap)[0].data, annex_b(&[&v, &s, &p, &idr]));

        let body: Vec<u8> = (0..30).collect();
        let fu = |flags: u8, part: &[u8]| [&[NAL_FU << 1, 1, flags | 1][..], part].concat();
        assert!(d.push(1, 2, false, &fu(0x80, &body[..10])).is_empty());
        assert!(d.push(2, 2, false, &fu(0, &body[10..20])).is_empty());
        let out = d.push(3, 2, true, &fu(0x40, &body[20..]));
        assert_eq!(out[0].data, annex_b(&[&nal(1, &body)]));
    }

    #[test]
    fn loss_holds_frames_until_a_key_frame() {
        let mut d = Depacketizer::new();
        let seq = params(&mut d);
        assert_eq!(d.push(seq, 1, true, &nal(19, &[1])).len(), 1);
        assert!(d.push(seq + 2, 2, true, &nal(1, &[1])).is_empty());
        assert!(d.waiting_for_key);
        assert!(d.push(seq + 3, 3, true, &nal(1, &[1])).is_empty());
        assert!(d.push(seq + 4, 4, true, &nal(20, &[1]))[0].key);
        assert!(d.push(seq + 1, 2, true, &nal(1, &[1])).is_empty());
    }

    #[test]
    fn timestamp_change_closes_a_frame_and_sequence_wraps() {
        let mut d = Depacketizer::new();
        let [v, s, p] = sets();
        for (i, n) in [v, s, p].iter().enumerate() {
            d.push(65532 + i as u16, 1, false, n);
        }
        assert!(d.push(65535, 10, false, &nal(19, &[1])).is_empty());
        let out = d.push(0, 11, false, &nal(1, &[2]));
        assert_eq!((out.len(), out[0].rtp_ts), (1, 10));
        assert!(!d.waiting_for_key);
    }

    /// The configuration packet as the iPhone sent it (iOS 27.2.1), from `avcC` on.
    const CONFIG: &[u8] = &[
        0x92, 0xe6, b'a', b'v', b'c', b'C', 0x01, 0x64, 0x00, 0x33, 0xff, 0xe1, 0x00, 0x11, 0x27, 0x64, 0x00, 0x33,
        0x4b, 0x04, 0xc5, 0x14, 0x04, 0xc0, 0x14, 0xda, 0x6e, 0x04, 0x04, 0x04, 0x04, 0x01, 0x00, 0x04, 0x28, 0x4a,
        0xe3, 0xcb, 0x02, 0x00,
    ];

    #[test]
    fn h264_takes_its_parameter_sets_from_apples_packet_and_joins_pieces() {
        let mut d = Depacketizer::h264();
        assert!(d.push(0, 1, false, CONFIG).is_empty());
        let (sps, pps) = avc_config(CONFIG).unwrap();
        assert_eq!((sps.len(), sps[0], pps), (17, 0x27, vec![0x28, 0x4a, 0xe3, 0xcb]));
        assert!(d.push(1, 1, false, &[0x3c, 0x85, 1, 2]).is_empty());
        let out = d.push(2, 1, true, &[&[0x3c, 0x45, 3][..], &APPLE_H264_FOOTER].concat());
        let sps = crate::sps::in_order(&sps);
        let pps: &[u8] = &[0x28, 0x4a, 0xe3, 0xcb];
        assert_eq!(out, vec![AccessUnit { rtp_ts: 1, key: true, data: annex_b(&[&sps, pps, &[0x25, 1, 2, 3]]) }]);
        assert_eq!(d.push(3, 2, true, &[0x21, 9])[0].data, annex_b(&[&[0x21, 9]]));
        // Cut short anywhere: no panic.
        for n in 1..CONFIG.len() {
            let _ = avc_config(&CONFIG[..n]);
        }
        for (seq, p) in [&[0x3c_u8][..], &[0x3c, 0x85], &[24, 0xff, 0xff, 1]].iter().enumerate() {
            d.push(4 + seq as u16, 3, true, p);
        }
    }

    #[test]
    fn garbage_does_not_panic() {
        let mut d = Depacketizer::new();
        for (seq, p) in [&[][..], &[0x60], &[NAL_AP << 1, 1, 0xff], &[NAL_AP << 1, 1, 0xff, 0xff, 1], &[NAL_FU << 1, 1]].iter().enumerate() {
            assert!(d.push(seq as u16, 1, true, p).is_empty());
        }
    }
}
