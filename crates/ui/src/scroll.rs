//! Turns wheel / trackpad steps into finger drags (with momentum) and Ctrl+wheel into a pinch.
//! Positions are normalised native screen coordinates.
use crate::layout::point;
use crate::touchpad::PadFrame;
use mirror_core::{Input, Phase};

/// No wheel event for this long ends the direct part of a scroll.
const QUIET: f32 = 0.06;
const PINCH_QUIET: f32 = 0.18;
/// Momentum decay time constant, seconds.
const DECAY: f32 = 0.28;
/// Lift when slower than this (screens per second), so the phone adds no fling of its own.
const STOP: f32 = 0.05;
const MAX_SPEED: f32 = 4.0;
/// Time window of the wheel speed estimate, seconds.
const RATE: f32 = 0.15;
/// The finger stays this far from the edges: edge swipes mean system gestures on the phone.
const EDGE: f32 = 0.07;

fn touch(phase: Phase, a: (f32, f32), b: Option<(f32, f32)>) -> Input {
    Input::Touch { phase, at: point(a.0, a.1), second: b.map(|b| point(b.0, b.1)) }
}

fn inside(p: (f32, f32)) -> (f32, f32) {
    (p.0.clamp(EDGE, 1.0 - EDGE), p.1.clamp(EDGE, 1.0 - EDGE))
}

#[derive(Default)]
pub struct Scroll {
    finger: Option<(f32, f32)>,
    start: (f32, f32),
    pending: (f32, f32),
    velocity: (f32, f32),
    since_wheel: f32,
}

impl Scroll {
    pub fn active(&self) -> bool {
        self.finger.is_some()
    }

    /// `delta` is how far the finger should travel for this wheel step.
    pub fn wheel(&mut self, at: (f32, f32), delta: (f32, f32), out: &mut Vec<Input>) {
        self.start = inside(at);
        if self.finger.is_none() {
            self.finger = Some(self.start);
            self.velocity = (0.0, 0.0);
            self.pending = (0.0, 0.0);
            out.push(touch(Phase::Down, self.start, None));
        }
        // Reversing direction must not fight the old momentum.
        if delta.0 * self.velocity.0 + delta.1 * self.velocity.1 < 0.0 {
            self.velocity = (0.0, 0.0);
            self.pending = (0.0, 0.0);
        }
        self.pending = (self.pending.0 + delta.0, self.pending.1 + delta.1);
        // Steady steps of d every t seconds settle at about d / t.
        let keep = (-self.since_wheel / RATE).exp();
        let v = (self.velocity.0 * keep + delta.0 / RATE, self.velocity.1 * keep + delta.1 / RATE);
        let speed = v.0.hypot(v.1);
        let cap = if speed > MAX_SPEED { MAX_SPEED / speed } else { 1.0 };
        self.velocity = (v.0 * cap, v.1 * cap);
        self.since_wheel = 0.0;
    }

    pub fn tick(&mut self, dt: f32, out: &mut Vec<Input>) {
        let Some(from) = self.finger else { return };
        self.since_wheel += dt;
        // Spread each wheel step over a few ticks so it looks like a moving finger.
        let k = (dt * 25.0).min(1.0);
        let mut step = (self.pending.0 * k, self.pending.1 * k);
        self.pending = (self.pending.0 - step.0, self.pending.1 - step.1);
        if self.since_wheel > QUIET {
            let decay = (-dt / DECAY).exp();
            self.velocity = (self.velocity.0 * decay, self.velocity.1 * decay);
            if self.velocity.0.hypot(self.velocity.1) < STOP && self.pending.0.abs() + self.pending.1.abs() < 1e-3 {
                self.cancel(out);
                return;
            }
            step = (step.0 + self.velocity.0 * dt, step.1 + self.velocity.1 * dt);
        }
        let want = (from.0 + step.0, from.1 + step.1);
        let to = inside(want);
        if to != from {
            self.finger = Some(to);
            out.push(touch(Phase::Move, to, None));
        }
        if to != want {
            // Ran out of screen: lift, and put the finger down again at the pointer.
            out.push(touch(Phase::Up, to, None));
            self.finger = Some(self.start);
            out.push(touch(Phase::Down, self.start, None));
        }
    }

    pub fn cancel(&mut self, out: &mut Vec<Input>) {
        if let Some(p) = self.finger.take() {
            out.push(touch(Phase::Up, p, None));
        }
        self.velocity = (0.0, 0.0);
        self.pending = (0.0, 0.0);
    }
}

/// Finger travel on the phone (fraction of its screen) per whole width / height of the touchpad.
const PAD_GAIN: (f32, f32) = (1.6, 0.9);
/// Pad travel before the finger goes down, so that two-finger taps do nothing.
const PAD_SLOP: f32 = 0.012;
/// A change of finger distance this large (and larger than the movement) is a pinch.
const PAD_PINCH: f32 = 0.03;
/// No report for this long: the fingers are gone.
const PAD_LOST: f32 = 0.25;
/// Width of a touchpad over its height: pad points are given in pad heights.
pub const PAD_ASPECT: f32 = 1.6;
/// Pinch: screen widths on the phone per pad height, the same in every direction.
const PINCH_GAIN: f32 = 0.75;

#[derive(Clone, Copy)]
enum Touching {
    /// One finger that follows the centre of the two on the pad.
    Swipe((f32, f32)),
    /// Two fingers: phone position of the gesture's centre, then the fingers.
    Pinch((f32, f32), [(f32, f32); 2]),
}

/// Two fingers on the touchpad. Moving them together is one finger on the phone, moved exactly as
/// they move; moving them apart or together is two fingers on the phone.
#[derive(Default)]
pub struct Pad {
    /// Centre and contacts of the last report, contacts kept in the same order.
    last: Option<((f32, f32), [(f32, f32); 2])>,
    /// Pad centre of the contacts and their distance when the gesture began.
    start: ((f32, f32), f32),
    travel: (f32, f32),
    finger: Option<Touching>,
    quiet: f32,
}

fn distance(a: (f32, f32), b: (f32, f32)) -> f32 {
    (a.0 - b.0).hypot(a.1 - b.1)
}

fn middle(p: [(f32, f32); 2]) -> (f32, f32) {
    ((p[0].0 + p[1].0) / 2.0, (p[0].1 + p[1].1) / 2.0)
}

impl Pad {
    pub fn active(&self) -> bool {
        self.finger.is_some()
    }

    /// `at` is where the pointer is on the phone; None if it is not over the screen.
    /// `f.centre` is in pad fractions, `f.points` in pad heights, both turned with the phone.
    pub fn frame(&mut self, at: Option<(f32, f32)>, f: PadFrame, out: &mut Vec<Input>) {
        self.quiet = 0.0;
        if f.fingers != 2 {
            self.cancel(out);
            return;
        }
        let mut p = f.points;
        let Some((last_centre, q)) = self.last else {
            self.last = Some((f.centre, p));
            (self.start, self.travel) = ((middle(p), distance(p[0], p[1])), (0.0, 0.0));
            return;
        };
        // The pad may report the contacts in the other order: each finger keeps its own.
        if distance(p[0], q[1]) + distance(p[1], q[0]) < distance(p[0], q[0]) + distance(p[1], q[1]) {
            p.swap(0, 1);
        }
        self.last = Some((f.centre, p));
        let mut delta = (f.centre.0 - last_centre.0, f.centre.1 - last_centre.1);
        if self.finger.is_none() {
            self.travel = (self.travel.0 + delta.0, self.travel.1 + delta.1);
            let Some(at) = at else { return };
            let spread = (distance(p[0], p[1]) - self.start.1).abs();
            let moved = distance(middle(p), self.start.0) / PAD_ASPECT;
            if spread > PAD_PINCH && spread > moved {
                let c = (at.0.clamp(0.3, 0.7), at.1.clamp(0.2, 0.8));
                // Down where the fingers were when the gesture began, then on to where they are.
                let k = self.start.1 / distance(p[0], p[1]).max(1e-3);
                let m = middle(p);
                let began = p.map(|x| (m.0 + (x.0 - m.0) * k, m.1 + (x.1 - m.1) * k));
                let [a, b] = self.on_phone(c, began);
                out.push(touch(Phase::Down, a, Some(b)));
                self.finger = Some(Touching::Pinch(c, [a, b]));
            } else if self.travel.0.hypot(self.travel.1) > PAD_SLOP && moved >= spread {
                let start = inside(at);
                self.finger = Some(Touching::Swipe(start));
                out.push(touch(Phase::Down, start, None));
                delta = self.travel;
            }
        }
        // Sent even when nothing moved: a finger resting mid-gesture holds the page there.
        match self.finger {
            Some(Touching::Swipe(from)) => {
                let to = inside((from.0 + delta.0 * PAD_GAIN.0, from.1 + delta.1 * PAD_GAIN.1));
                self.finger = Some(Touching::Swipe(to));
                out.push(touch(Phase::Move, to, None));
            }
            Some(Touching::Pinch(c, _)) => {
                let [a, b] = self.on_phone(c, p);
                self.finger = Some(Touching::Pinch(c, [a, b]));
                out.push(touch(Phase::Move, a, Some(b)));
            }
            None => {}
        }
    }

    fn on_phone(&self, c: (f32, f32), p: [(f32, f32); 2]) -> [(f32, f32); 2] {
        let o = self.start.0;
        let tall = crate::layout::SCREEN_W / crate::layout::SCREEN_H;
        p.map(|x| inside((c.0 + (x.0 - o.0) * PINCH_GAIN, c.1 + (x.1 - o.1) * PINCH_GAIN * tall)))
    }

    pub fn tick(&mut self, dt: f32, out: &mut Vec<Input>) {
        self.quiet += dt;
        if self.quiet > PAD_LOST {
            self.cancel(out);
        }
    }

    pub fn cancel(&mut self, out: &mut Vec<Input>) {
        match self.finger.take() {
            Some(Touching::Swipe(p)) => out.push(touch(Phase::Up, p, None)),
            Some(Touching::Pinch(_, [a, b])) => out.push(touch(Phase::Up, a, Some(b))),
            None => {}
        }
        self.last = None;
    }
}

#[derive(Default)]
pub struct Pinch {
    state: Option<((f32, f32), f32)>,
    since: f32,
}

impl Pinch {
    fn fingers(c: (f32, f32), half: f32) -> ((f32, f32), (f32, f32)) {
        ((c.0 - half, c.1 - half * 0.46), (c.0 + half, c.1 + half * 0.46))
    }

    pub fn active(&self) -> bool {
        self.state.is_some()
    }

    /// `notches` > 0 spreads the fingers (zoom in).
    pub fn wheel(&mut self, at: (f32, f32), notches: f32, out: &mut Vec<Input>) {
        let (c, half) = match self.state {
            Some(s) => s,
            None => {
                let c = (at.0.clamp(0.3, 0.7), at.1.clamp(0.2, 0.8));
                let half = if notches > 0.0 { 0.08 } else { 0.24 };
                let (a, b) = Self::fingers(c, half);
                out.push(touch(Phase::Down, a, Some(b)));
                (c, half)
            }
        };
        let half = (half * 1.18f32.powf(notches)).clamp(0.04, 0.29);
        let (a, b) = Self::fingers(c, half);
        out.push(touch(Phase::Move, a, Some(b)));
        self.state = Some((c, half));
        self.since = 0.0;
    }

    pub fn tick(&mut self, dt: f32, out: &mut Vec<Input>) {
        self.since += dt;
        if self.since > PINCH_QUIET {
            self.cancel(out);
        }
    }

    pub fn cancel(&mut self, out: &mut Vec<Input>) {
        if let Some((c, half)) = self.state.take() {
            let (a, b) = Self::fingers(c, half);
            out.push(touch(Phase::Up, a, Some(b)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(s: &mut Scroll, out: &mut Vec<Input>) -> usize {
        let mut n = 0;
        while s.active() && n < 600 {
            s.tick(1.0 / 60.0, out);
            n += 1;
        }
        n
    }

    fn balanced(out: &[Input]) -> bool {
        let mut down = false;
        for i in out {
            let Input::Touch { phase, .. } = i else { return false };
            match phase {
                Phase::Down if down => return false,
                Phase::Down => down = true,
                Phase::Move if !down => return false,
                Phase::Move => {}
                Phase::Up if !down => return false,
                Phase::Up => down = false,
            }
        }
        !down
    }

    #[test]
    fn scroll_moves_the_finger_glides_and_always_lifts() {
        let (mut s, mut out) = (Scroll::default(), Vec::new());
        s.wheel((0.5, 0.5), (0.0, 0.1), &mut out);
        let n = run(&mut s, &mut out);
        assert!(n > 10 && n < 200, "{n}");
        assert!(balanced(&out));
        let Some(Input::Touch { at, .. }) = out.last() else { panic!() };
        // Momentum carries the finger further than the wheel step alone.
        assert!(at.y > (0.62 * 65535.0) as u16 && at.x == 32768, "{at:?}");
    }

    #[test]
    fn long_scroll_relifts_instead_of_reaching_the_edge() {
        let (mut s, mut out) = (Scroll::default(), Vec::new());
        for _ in 0..40 {
            s.wheel((0.5, 0.5), (0.0, -0.1), &mut out);
            s.tick(1.0 / 60.0, &mut out);
        }
        run(&mut s, &mut out);
        assert!(balanced(&out));
        assert!(out.iter().filter(|i| matches!(i, Input::Touch { phase: Phase::Down, .. })).count() > 1);
        assert!(out.iter().all(|i| matches!(i, Input::Touch { at, .. } if at.y >= (EDGE * 65000.0) as u16)));
    }

    #[test]
    fn touchpad_swipe_follows_the_fingers_holds_and_lifts() {
        use crate::touchpad::frame_of;
        let (mut p, mut out) = (Pad::default(), Vec::new());
        let two = |y: f32| frame_of(&[(0.4, y), (0.6, y)]);
        for y in [0.5, 0.505, 0.55, 0.6, 0.6, 0.6] {
            p.frame(Some((0.5, 0.5)), two(y), &mut out);
        }
        assert!(p.active(), "held mid-swipe");
        let Some(Input::Touch { phase: Phase::Move, at, .. }) = out.last() else { panic!("{out:?}") };
        assert_eq!(at.y, point(0.5, 0.5 + 0.1 * PAD_GAIN.1).y);
        p.frame(Some((0.5, 0.5)), frame_of(&[(0.4, 0.6)]), &mut out);
        assert!(!p.active() && balanced(&out));
    }

    #[test]
    fn touchpad_tap_does_not_touch_the_phone() {
        use crate::touchpad::frame_of;
        let (mut p, mut out) = (Pad::default(), Vec::new());
        for x in [0.4, 0.402, 0.401] {
            p.frame(Some((0.5, 0.5)), frame_of(&[(x, 0.5), (x + 0.3, 0.5)]), &mut out);
        }
        p.frame(Some((0.5, 0.5)), frame_of(&[]), &mut out);
        assert!(out.is_empty(), "{out:?}");
    }

    #[test]
    fn touchpad_pinch_follows_both_contacts_holds_and_lifts() {
        use crate::touchpad::frame_of;
        let (mut p, mut out) = (Pad::default(), Vec::new());
        let width = |i: &Input| match i {
            Input::Touch { at, second: Some(b), .. } => b.x as i32 - at.x as i32,
            _ => panic!("{i:?}"),
        };
        let apart = |h: f32| frame_of(&[(0.8 - h, 0.5), (0.8 + h, 0.5)]);
        for h in [0.1, 0.11, 0.15, 0.2, 0.25, 0.25, 0.25] {
            p.frame(Some((0.5, 0.5)), apart(h), &mut out);
        }
        assert!(p.active(), "held");
        assert!(matches!(out[0], Input::Touch { phase: Phase::Down, .. }));
        let held = width(out.last().unwrap());
        assert!(held > 2 * width(&out[0]), "{held}");
        // Back together, with the pad reporting the contacts in the other order.
        p.frame(Some((0.5, 0.5)), frame_of(&[(0.95, 0.5), (0.65, 0.5)]), &mut out);
        let now = width(out.last().unwrap());
        assert!(now > 0 && now < held, "{now} {held}");
        p.frame(Some((0.5, 0.5)), frame_of(&[(0.8, 0.5)]), &mut out);
        assert!(!p.active());
        assert!(matches!(out.last(), Some(Input::Touch { phase: Phase::Up, second: Some(_), .. })));
        assert!(balanced(&out));
    }

    #[test]
    fn pinch_uses_two_fingers_and_lifts_when_quiet() {
        let (mut p, mut out) = (Pinch::default(), Vec::new());
        p.wheel((0.5, 0.5), 1.0, &mut out);
        p.wheel((0.5, 0.5), 1.0, &mut out);
        for _ in 0..30 {
            p.tick(1.0 / 60.0, &mut out);
        }
        assert!(!p.active() && balanced(&out));
        assert!(out.iter().all(|i| matches!(i, Input::Touch { second: Some(_), .. })));
    }
}
