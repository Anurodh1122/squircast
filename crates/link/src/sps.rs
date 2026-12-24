//! Says in an H.264 sequence parameter set (ITU-T H.264, 7.3.2.1.1 and E.1.1) that pictures come in
//! the order they are shown. The iPhone's says nothing, so Windows' decoder holds back a dozen
//! pictures in case a later one belongs before them: 0.2 s of delay.

struct Bits<'a> {
    data: &'a [u8],
    at: usize,
    out: Vec<bool>,
}

impl Bits<'_> {
    /// Reads `n` bits and copies them out.
    fn copy(&mut self, n: u32) -> Option<u32> {
        let mut v = 0;
        for _ in 0..n {
            let bit = self.data.get(self.at / 8)? >> (7 - self.at % 8) & 1;
            self.at += 1;
            self.out.push(bit == 1);
            v = v << 1 | u32::from(bit);
        }
        Some(v)
    }

    /// An Exp-Golomb number (ue(v), and the length of se(v)).
    fn golomb(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.copy(1)? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        Some((1 << zeros) - 1 + self.copy(zeros)?)
    }

    fn put(&mut self, value: u32, n: u32) {
        self.out.extend((0..n).rev().map(|i| value >> i & 1 == 1));
    }

    fn put_golomb(&mut self, value: u32) {
        let n = 32 - (value + 1).leading_zeros();
        self.put(0, n - 1);
        self.put(value + 1, n);
    }

    fn hrd(&mut self) -> Option<()> {
        let count = self.golomb()?.checked_add(1).filter(|&c| c <= 32)?;
        self.copy(8)?;
        for _ in 0..count {
            self.golomb()?;
            self.golomb()?;
            self.copy(1)?;
        }
        self.copy(20)?;
        Some(())
    }
}

fn rewrite(rbsp: &[u8]) -> Option<Vec<u8>> {
    let mut b = Bits { data: rbsp, at: 0, out: Vec::new() };
    let profile = b.copy(8)?;
    b.copy(16)?;
    b.golomb()?; // seq_parameter_set_id
    if [100, 110, 122, 244, 44, 83, 86, 118, 128, 138, 139, 134, 135].contains(&profile) {
        if b.golomb()? == 3 {
            b.copy(1)?;
        }
        b.golomb()?;
        b.golomb()?;
        b.copy(1)?;
        // Scaling matrices: the phone sends none, and without the rewrite it still plays.
        if b.copy(1)? == 1 {
            return None;
        }
    }
    b.golomb()?; // log2_max_frame_num
    match b.golomb()? {
        0 => {
            b.golomb()?;
        }
        1 => {
            b.copy(1)?;
            b.golomb()?;
            b.golomb()?;
            for _ in 0..b.golomb()?.min(256) {
                b.golomb()?;
            }
        }
        _ => {}
    }
    let references = b.golomb()?;
    b.copy(1)?;
    b.golomb()?; // width
    b.golomb()?; // height
    if b.copy(1)? == 0 {
        b.copy(1)?;
    }
    b.copy(1)?;
    if b.copy(1)? == 1 {
        for _ in 0..4 {
            b.golomb()?;
        }
    }
    // vui_parameters_present_flag, written as present either way.
    let vui = b.copy(1)? == 1;
    *b.out.last_mut()? = true;
    if vui {
        if b.copy(1)? == 1 && b.copy(8)? == 255 {
            b.copy(32)?;
        }
        if b.copy(1)? == 1 {
            b.copy(1)?;
        }
        if b.copy(1)? == 1 {
            b.copy(4)?;
            if b.copy(1)? == 1 {
                b.copy(24)?;
            }
        }
        if b.copy(1)? == 1 {
            b.golomb()?;
            b.golomb()?;
        }
        if b.copy(1)? == 1 {
            b.copy(32)?;
            b.copy(32)?;
            b.copy(1)?;
        }
        let nal = b.copy(1)? == 1;
        if nal {
            b.hrd()?;
        }
        let vcl = b.copy(1)? == 1;
        if vcl {
            b.hrd()?;
        }
        if nal || vcl {
            b.copy(1)?;
        }
        b.copy(1)?;
        // It already says something about the order: leave it.
        if b.copy(1)? == 1 {
            return None;
        }
        b.out.pop();
    } else {
        // Aspect, overscan, signal, chroma, timing, both HRDs and pic_struct: all absent.
        b.put(0, 8);
    }
    b.put(1, 1); // bitstream_restriction_flag
    b.put(1, 1); // motion vectors may cross the picture's edge
    for v in [2, 1, 16, 16, 0, references] {
        b.put_golomb(v);
    }
    b.put(1, 1); // rbsp stop bit
    Some(b.out.chunks(8).map(|c| c.iter().enumerate().fold(0, |v, (i, &bit)| v | u8::from(bit) << (7 - i))).collect())
}

/// The SPS NAL unit with that said, or unchanged if it cannot be read.
pub fn in_order(nal: &[u8]) -> Vec<u8> {
    let Some((&header, body)) = nal.split_first() else { return nal.to_vec() };
    // Without the bytes that keep start codes out of the payload.
    let mut zeros = 0;
    let rbsp: Vec<u8> = body
        .iter()
        .copied()
        .filter(|&x| {
            let escape = zeros >= 2 && x == 3;
            zeros = if x == 0 { zeros + 1 } else { 0 };
            !escape
        })
        .collect();
    let Some(new) = rewrite(&rbsp) else { return nal.to_vec() };
    let mut out = vec![header];
    zeros = 0;
    for x in new {
        if zeros >= 2 && x <= 3 {
            out.push(3);
            zeros = 0;
        }
        zeros = if x == 0 { zeros + 1 } else { 0 };
        out.push(x);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// As the iPhone 16 Pro sent it (iOS 27.2.1).
    const PHONE: [u8; 17] = [0x27, 0x64, 0x00, 0x33, 0x4b, 0x04, 0xc5, 0x14, 0x04, 0xc0, 0x14, 0xda, 0x6e, 0x04, 0x04, 0x04, 0x04];

    #[test]
    fn the_phones_parameter_set_is_told_that_nothing_is_reordered() {
        let new = in_order(&PHONE);
        assert_ne!(new, PHONE);
        assert_eq!(new[..5], PHONE[..5], "profile and level stay");
        assert_eq!(in_order(&new), new, "read back as already said");
        for n in 0..PHONE.len() {
            let _ = in_order(&PHONE[..n]);
        }
        assert_eq!(in_order(&[0x27, 0xff]), [0x27, 0xff]);
    }
}
