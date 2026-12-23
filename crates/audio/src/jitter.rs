//! A small buffer between the network and the sound card. Samples are interleaved stereo.

use std::collections::VecDeque;

/// Buffered before playback starts, and after running dry: 30 ms at 48 kHz.
const TARGET: usize = 1440 * 2;
/// Above this (100 ms) the oldest sound is dropped back to the target, so latency cannot grow.
const MAX: usize = 4800 * 2;
/// Sound that is never needed only makes it late against the picture. Once a second of playing,
/// what always stayed in the buffer beyond 10 ms is shortened, by at most 10 ms.
const WINDOW: usize = 48_000 * 2;
const SPARE: usize = 480 * 2;
const CUT: usize = 480 * 2;
/// The joint is faded over 5 ms, so it does not click.
const FADE: usize = 240 * 2;

#[derive(Default)]
pub struct Jitter {
    samples: VecDeque<i16>,
    playing: bool,
    /// Samples played in this window, and the least that was left over.
    played: usize,
    least: Option<usize>,
}

impl Jitter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, pcm: &[i16]) {
        self.samples.extend(pcm);
        if self.samples.len() > MAX {
            self.samples.drain(..self.samples.len() - TARGET);
        }
    }

    /// Stereo frames ready to play: none until enough has collected.
    pub fn ready(&mut self) -> usize {
        self.playing |= self.samples.len() >= TARGET;
        if self.playing { self.samples.len() / 2 } else { 0 }
    }

    /// Fill `out` from the front; `out` must hold no more than `ready()` frames.
    pub fn pop(&mut self, out: &mut [i16]) {
        let n = out.len().min(self.samples.len());
        for (o, s) in out.iter_mut().zip(self.samples.drain(..n)) {
            *o = s;
        }
        self.played += n;
        self.least = Some(self.least.map_or(self.samples.len(), |l| l.min(self.samples.len())));
        if self.played >= WINDOW {
            let spare = self.least.take().unwrap_or(0).saturating_sub(SPARE).min(CUT);
            self.shorten(spare & !1);
            self.played = 0;
        }
    }

    /// Leaves out the next `cut` samples.
    fn shorten(&mut self, cut: usize) {
        if cut == 0 || self.samples.len() < cut + FADE {
            return;
        }
        for i in 0..FADE {
            let t = (i / 2) as f32 / (FADE / 2) as f32;
            let (from, to) = (self.samples[i] as f32, self.samples[cut + i] as f32);
            self.samples[cut + i] = (from + (to - from) * t) as i16;
        }
        self.samples.drain(..cut);
    }

    /// The sound card ran dry: collect up to the target again before resuming.
    pub fn underrun(&mut self) {
        if self.samples.is_empty() {
            self.playing = false;
            (self.played, self.least) = (0, None);
        }
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unit(v: i16) -> Vec<i16> {
        vec![v; 960]
    }

    #[test]
    fn waits_for_the_target_then_plays_in_order() {
        let mut j = Jitter::new();
        j.push(&unit(1));
        j.push(&unit(2));
        assert_eq!(j.ready(), 0);
        j.push(&unit(3));
        assert_eq!(j.ready(), 1440);
        let mut out = vec![0; 1920];
        j.pop(&mut out);
        assert_eq!((out[0], out[959], out[960], out[1919]), (1, 1, 2, 2));
        assert_eq!(j.ready(), 480, "keeps playing below the target");
    }

    #[test]
    fn drops_old_sound_instead_of_growing() {
        let mut j = Jitter::new();
        for v in 0..11 {
            j.push(&unit(v));
        }
        assert_eq!(j.ready(), 1440);
        let mut out = vec![0; 2880];
        j.pop(&mut out);
        assert_eq!((out[0], out[2879]), (8, 10));
    }

    /// Plays `seconds` in 10 ms steps with one unit arriving for each; returns what is then buffered.
    fn play(j: &mut Jitter, seconds: usize) -> usize {
        let mut out = vec![0; 960];
        for _ in 0..seconds * 100 {
            j.push(&unit(7));
            j.pop(&mut out);
            assert!(out.iter().all(|&v| v == 7), "no gap and no click in a steady sound");
        }
        j.samples.len()
    }

    #[test]
    fn a_delay_left_by_a_stall_is_worked_off() {
        let mut j = Jitter::new();
        // A stall delivered 90 ms at once: without shortening the sound stays that late for good.
        for _ in 0..9 {
            j.push(&unit(7));
        }
        assert_eq!(j.ready(), 4320);
        assert_eq!(play(&mut j, 20), SPARE);
        assert_eq!(play(&mut j, 5), SPARE, "a normal reserve is kept");
    }

    #[test]
    fn underrun_rebuffers_only_when_empty() {
        let mut j = Jitter::new();
        for v in 0..3 {
            j.push(&unit(v));
        }
        j.ready();
        j.underrun();
        assert_eq!(j.ready(), 1440, "not empty: still playing");
        j.pop(&mut vec![0; 2880]);
        j.underrun();
        j.push(&unit(4));
        assert_eq!(j.ready(), 0);
    }
}
