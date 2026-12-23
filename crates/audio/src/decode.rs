//! AAC-ELD to PCM. Configuration from iPhone-location-spoofer (MIT), see THIRD_PARTY.md.

use fdk_aac::dec;

/// AudioSpecificConfig: AAC-ELD, 48 kHz, stereo, frameLengthFlag = 1 (480 samples).
pub const ASC: [u8; 4] = [0xF8, 0xE6, 0x50, 0x00];

pub struct Decoder {
    dec: dec::Decoder,
    pcm: Vec<i16>,
}

impl Decoder {
    pub fn new() -> anyhow::Result<Self> {
        let mut dec = dec::Decoder::new(dec::Transport::Raw);
        dec.config_raw(&ASC).map_err(|e| anyhow::anyhow!("AAC-ELD setup failed: {e}"))?;
        Ok(Self { dec, pcm: vec![0; 4096] })
    }

    /// Decode one access unit (one RTP payload) to interleaved stereo samples.
    pub fn decode(&mut self, unit: &[u8]) -> Option<&[i16]> {
        self.dec.fill(unit).ok()?;
        self.dec.decode_frame(&mut self.pcm).ok()?;
        self.pcm.get(..self.dec.decoded_frame_size())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fdk_aac_sys as sys;
    use std::ffi::c_void;
    use std::ptr::null_mut;

    /// Encode a stereo sine to raw AAC-ELD access units; also returns the encoder's ASC.
    fn encode_tone(hz: f32, amplitude: f32, units: usize) -> (Vec<Vec<u8>>, Vec<u8>) {
        unsafe {
            let mut enc: sys::HANDLE_AACENCODER = null_mut();
            assert_eq!(sys::aacEncOpen(&mut enc, 0, 2), 0);
            for (param, value) in [
                (sys::AACENC_PARAM_AACENC_AOT, 39), // ER AAC ELD
                (sys::AACENC_PARAM_AACENC_SAMPLERATE, 48_000),
                (sys::AACENC_PARAM_AACENC_CHANNELMODE, 2),
                (sys::AACENC_PARAM_AACENC_GRANULE_LENGTH, 480),
                (sys::AACENC_PARAM_AACENC_SBR_MODE, 0),
                (sys::AACENC_PARAM_AACENC_BITRATE, 128_000),
                (sys::AACENC_PARAM_AACENC_TRANSMUX, 0), // raw
            ] {
                assert_eq!(sys::aacEncoder_SetParam(enc, param, value), 0, "param {param}");
            }
            assert_eq!(sys::aacEncEncode(enc, null_mut(), null_mut(), null_mut(), null_mut()), 0);
            let mut info: sys::AACENC_InfoStruct = std::mem::zeroed();
            assert_eq!(sys::aacEncInfo(enc, &mut info), 0);
            let asc = info.confBuf[..info.confSize as usize].to_vec();

            let mut out = Vec::new();
            let mut t = 0u32;
            while out.len() < units {
                let mut pcm = [0i16; 960];
                for frame in pcm.chunks_exact_mut(2) {
                    let v = (t as f32 * hz * std::f32::consts::TAU / 48_000.0).sin();
                    frame.fill((v * amplitude) as i16);
                    t += 1;
                }
                let mut bytes = [0u8; 4096];
                let (mut in_ptr, mut out_ptr) = (pcm.as_mut_ptr().cast::<c_void>(), bytes.as_mut_ptr().cast::<c_void>());
                let (mut in_id, mut out_id) = (
                    sys::AACENC_BufferIdentifier_IN_AUDIO_DATA as i32,
                    sys::AACENC_BufferIdentifier_OUT_BITSTREAM_DATA as i32,
                );
                let (mut in_size, mut out_size) = (std::mem::size_of_val(&pcm) as i32, bytes.len() as i32);
                let (mut in_el, mut out_el) = (2i32, 1i32);
                let in_desc = sys::AACENC_BufDesc {
                    numBufs: 1,
                    bufs: &mut in_ptr,
                    bufferIdentifiers: &mut in_id,
                    bufSizes: &mut in_size,
                    bufElSizes: &mut in_el,
                };
                let out_desc = sys::AACENC_BufDesc {
                    numBufs: 1,
                    bufs: &mut out_ptr,
                    bufferIdentifiers: &mut out_id,
                    bufSizes: &mut out_size,
                    bufElSizes: &mut out_el,
                };
                let in_args = sys::AACENC_InArgs { numInSamples: pcm.len() as i32, numAncBytes: 0 };
                let mut out_args: sys::AACENC_OutArgs = std::mem::zeroed();
                assert_eq!(sys::aacEncEncode(enc, &in_desc, &out_desc, &in_args, &mut out_args), 0);
                if out_args.numOutBytes > 0 {
                    out.push(bytes[..out_args.numOutBytes as usize].to_vec());
                }
            }
            sys::aacEncClose(&mut enc);
            (out, asc)
        }
    }

    #[test]
    fn decodes_an_encoded_tone() {
        let (units, asc) = encode_tone(1000.0, 10_000.0, 50);
        assert_eq!(asc, ASC, "the phone's setup is what FDK itself writes for this format");
        let mut d = Decoder::new().unwrap();
        let mut left = Vec::new();
        for u in &units {
            let pcm = d.decode(u).expect("unit decodes");
            assert_eq!(pcm.len(), 960);
            left.extend(pcm.chunks_exact(2).map(|f| f[0] as f32));
        }
        let s = &left[4800..]; // past the codec delay
        let rms = (s.iter().map(|v| v * v).sum::<f32>() / s.len() as f32).sqrt();
        assert!((6000.0..8200.0).contains(&rms), "rms {rms}");
        let rising = s.windows(2).filter(|w| w[0] < 0.0 && w[1] >= 0.0).count() as f32;
        let hz = rising * 48_000.0 / s.len() as f32;
        assert!((980.0..1020.0).contains(&hz), "frequency {hz}");
    }

    #[test]
    fn survives_garbage() {
        let mut d = Decoder::new().unwrap();
        assert!(d.decode(&[0xff; 7]).is_none());
        assert!(d.decode(&[]).is_none());
        let (units, _) = encode_tone(440.0, 1000.0, 3);
        assert!(units.iter().filter_map(|u| d.decode(u).map(|_| ())).count() > 0, "recovers");
    }
}
