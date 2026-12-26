//! `MIRROR_DELAY=1`: a line in the log for every minute of streaming that says how evenly the
//! phone's packets arrive. A stutter with small numbers here comes from decoding or drawing; one
//! with large numbers comes from the network.

use std::time::{Duration, Instant};

/// The phone sends one unit of sound this often, also while the picture stands still.
const UNIT: f64 = 10.0;
/// Longer than this without sound may only mean that the phone was silent.
const PAUSE: f64 = 1000.0;
/// A wait that can be seen or heard.
const LONG: f64 = 60.0;
const EVERY: Duration = Duration::from_secs(60);

pub struct Delay {
    since: Instant,
    /// The last unit: its number, when it came, and its lateness against the first one.
    last: Option<(u32, Instant, f64)>,
    late: Vec<f64>,
    waits: u32,
    video: Option<u32>,
    packets: u32,
    missing: u32,
}

impl Delay {
    pub fn wanted() -> Option<Self> {
        std::env::var_os("MIRROR_DELAY").map(|_| Self::new(Instant::now()))
    }

    fn new(since: Instant) -> Self {
        Self { since, last: None, late: Vec::new(), waits: 0, video: None, packets: 0, missing: 0 }
    }

    /// A unit of sound, by its extended sequence number.
    pub fn sound(&mut self, seq: u32, now: Instant) {
        let mut late = 0.0;
        if let Some((before, at, was)) = self.last {
            let gap = (now - at).as_secs_f64() * 1000.0;
            late = if gap > PAUSE { was } else { was + gap - f64::from(seq.wrapping_sub(before)) * UNIT };
            self.waits += u32::from((LONG..=PAUSE).contains(&gap));
        }
        self.last = Some((seq, now, late));
        self.late.push(late);
    }

    /// The highest video packet so far, by its extended sequence number.
    pub fn video(&mut self, seq: u32) {
        self.packets += 1;
        self.missing += self.video.map_or(0, |v| seq.wrapping_sub(v).saturating_sub(1));
        self.video = Some(seq);
    }

    /// The line for the log, once a minute.
    pub fn report(&mut self, now: Instant) -> Option<String> {
        if now - self.since < EVERY {
            return None;
        }
        self.late.sort_by(f64::total_cmp);
        let of = |percent: usize| self.late.get((self.late.len().max(1) - 1) * percent / 100).map_or(0.0, |l| l - self.late[0]);
        let line = format!(
            "sound came late by {:.0} ms (median), {:.0} ms (95%), {:.0} ms (worst), {} waits over {LONG} ms; {} video packets, {} missing",
            of(50), of(95), of(100), self.waits, self.packets, self.missing,
        );
        *self = Self { last: self.last, video: self.video, ..Self::new(now) };
        Some(line)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Units that come `at` these milliseconds, and the line after a minute.
    fn line(at: impl Iterator<Item = (u32, u64)>) -> String {
        let began = Instant::now();
        let mut d = Delay::new(began);
        for (seq, ms) in at {
            assert_eq!(d.report(began + Duration::from_millis(ms.min(59_000))), None);
            d.sound(seq, began + Duration::from_millis(ms));
        }
        d.report(began + EVERY).unwrap()
    }

    #[test]
    fn lateness_is_counted_from_the_unit_that_came_soonest() {
        let steady = line((0..1000).map(|n| (n, u64::from(n) * 10 + 30)));
        assert!(steady.starts_with("sound came late by 0 ms (median), 0 ms (95%), 0 ms (worst), 0 waits"), "{steady}");
        // Every fifth packet brings the four before it, as with late acknowledgements.
        let bursts = line((0..1000).map(|n| (n, u64::from(n / 5 * 5 + 4) * 10)));
        assert!(bursts.starts_with("sound came late by 20 ms (median), 40 ms (95%), 40 ms (worst), 0 waits"), "{bursts}");
        // One stall of 130 ms, then what had waited comes at once.
        let stall = line((0..1000).map(|n| (n, if (500..513).contains(&n) { 5130 } else { u64::from(n) * 10 })));
        assert!(stall.starts_with("sound came late by 0 ms (median), 0 ms (95%), 130 ms (worst), 1 waits"), "{stall}");
    }

    #[test]
    fn a_silent_phone_is_not_late() {
        let line = line((0..100).map(|n| (n, u64::from(n) * 10 + if n < 50 { 0 } else { 8000 })));
        assert!(line.contains("0 ms (worst), 0 waits"), "{line}");
    }

    #[test]
    fn missing_video_packets_are_counted_and_every_minute_starts_anew() {
        let began = Instant::now();
        let mut d = Delay::new(began);
        for seq in [0xffff, 0x1_0000, 0x1_0003, 0x1_0004] {
            d.video(seq);
        }
        assert!(d.report(began + EVERY).unwrap().ends_with("4 video packets, 2 missing"));
        assert_eq!(d.report(began + EVERY), None);
        d.video(0x1_0005);
        assert!(d.report(began + 2 * EVERY).unwrap().ends_with("1 video packets, 0 missing"));
    }
}
