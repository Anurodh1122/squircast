//! Turns [`Input`] into HID steps. Button and gesture tables ported from iDevBench
//! `standalone/src/screen/mod.rs` (MIT, see THIRD_PARTY.md).

use mirror_core::{Button, Input, Phase, Point};

const LEFT_COMMAND: u16 = 0xE3;
const KEY_V: u16 = 0x19;
const KEY_SPACE: u16 = 0x2C;

/// One thing to send to the phone, or a pause.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// HID keyboard usage (page 7).
    Key(u16, bool),
    /// HID usage page, usage, down.
    Button(u16, u16, bool),
    Touch { touching: bool, at: Point },
    Pinch { touching: [bool; 2], at: [Point; 2] },
    Wait(u64),
}

/// A point on the upright picture (fractions) to the phone's native portrait coordinates.
pub fn upright_to_native(u: f64, v: f64, rotation: u16) -> Point {
    let (x, y) = match rotation {
        90 => (v, 1.0 - u),
        180 => (1.0 - u, 1.0 - v),
        270 => (1.0 - v, u),
        _ => (u, v),
    };
    let unit = |f: f64| (f.clamp(0.0, 1.0) * 65535.0).round() as u16;
    Point { x: unit(x), y: unit(y) }
}

/// (page, usage, hold in ms). Siri needs a long press.
pub fn button(b: Button) -> (u16, u16, u64) {
    match b {
        Button::Home => (0x0C, 0x40, 50),
        // A short press: at 500 ms the phone did not lock (it counts as holding the side button).
        Button::Lock => (0x0C, 0x30, 200),
        Button::VolumeUp => (0x0C, 0xE9, 50),
        Button::VolumeDown => (0x0C, 0xEA, 50),
        Button::Mute => (0x0C, 0xE2, 50),
        Button::Siri => (0x0C, 0xCF, 1000),
    }
}

fn chord(modifier: u16, usage: u16) -> Vec<Step> {
    vec![Step::Key(modifier, true), Step::Key(usage, true), Step::Wait(12), Step::Key(usage, false), Step::Key(modifier, false)]
}

/// The keys that paste what is on the phone's clipboard.
pub fn paste_chord() -> Vec<Step> {
    chord(LEFT_COMMAND, KEY_V)
}

fn brightness(usage: u16) -> [Step; 4] {
    [Step::Button(0x0C, usage, true), Step::Wait(40), Step::Button(0x0C, usage, false), Step::Wait(30)]
}

/// One of iOS's 16 brightness steps down.
pub fn darker() -> Vec<Step> {
    brightness(0x70).to_vec()
}

/// One step up.
pub fn brighter() -> Vec<Step> {
    brightness(0x6F).to_vec()
}

/// From the minimum back up to about half.
pub fn undim() -> Vec<Step> {
    brightness(0x6F).repeat(8)
}

/// An edge drag between two points of the upright screen, about 60 samples a second.
fn gesture(from: (f64, f64), to: (f64, f64), ms: u64, hold: u64, rotation: u16) -> Vec<Step> {
    let steps = (ms / 16).max(2);
    let at = |n: u64| {
        let f = n as f64 / steps as f64;
        upright_to_native(from.0 + (to.0 - from.0) * f, from.1 + (to.1 - from.1) * f, rotation)
    };
    let mut out: Vec<Step> = (0..=steps).flat_map(|n| [Step::Touch { touching: true, at: at(n) }, Step::Wait(16)]).collect();
    out.push(Step::Wait(hold));
    out.push(Step::Touch { touching: false, at: at(steps) });
    out
}

/// Keeps what is needed between touch events.
#[derive(Default)]
pub struct Planner {
    second: Option<Point>,
}

impl Planner {
    /// Pastes, `Rotate`, `SendFile`, `KeyFrame` and the settings are handled elsewhere and give no
    /// steps here.
    pub fn plan(&mut self, input: &Input, rotation: u16) -> Vec<Step> {
        match *input {
            Input::Touch { phase, at, second } => {
                let touching = phase != Phase::Up;
                let previous = std::mem::replace(&mut self.second, second.filter(|_| touching));
                match (second, previous) {
                    (Some(b), _) => vec![Step::Pinch { touching: [touching; 2], at: [at, b] }],
                    // The second finger left: lift it, or it stays on the screen.
                    (None, Some(b)) => vec![Step::Pinch { touching: [touching, false], at: [at, b] }],
                    (None, None) => vec![Step::Touch { touching, at }],
                }
            }
            Input::Button(b) => {
                let (page, usage, hold) = button(b);
                vec![Step::Button(page, usage, true), Step::Wait(hold), Step::Button(page, usage, false)]
            }
            // Two quick presses of Home. A drag up from the bottom edge did not open it on the phone.
            Input::AppSwitcher => {
                let press = [Step::Button(0x0C, 0x40, true), Step::Wait(50), Step::Button(0x0C, 0x40, false)];
                [&press[..], &[Step::Wait(90)], &press[..]].concat()
            }
            Input::ControlCentre => gesture((0.92, 0.004), (0.92, 0.45), 260, 0, rotation),
            Input::NotificationCentre => gesture((0.3, 0.004), (0.3, 0.6), 260, 0, rotation),
            Input::Spotlight => chord(LEFT_COMMAND, KEY_SPACE),
            Input::Key { usage, down } => vec![Step::Key(usage, down)],
            Input::Paste(_)
            | Input::PasteImage(_)
            | Input::Rotate
            | Input::KeyFrame
            | Input::SendFile(_)
            | Input::SetDim(_)
            | Input::SetSilent(_)
            | Input::SetLockOnExit(_) => Vec::new(),
        }
    }
}

/// A finger move that is immediately followed by another one need not be sent.
pub fn superseded(current: &Input, next: Option<&Input>) -> bool {
    match (current, next) {
        (Input::Touch { phase: Phase::Move, second: a, .. }, Some(Input::Touch { phase: Phase::Move, second: b, .. })) => {
            a.is_some() == b.is_some()
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(x: u16, y: u16) -> Point {
        Point { x, y }
    }

    #[test]
    fn upright_points_map_to_the_native_screen() {
        assert_eq!(upright_to_native(0.25, 0.0, 0), p(16384, 0));
        assert_eq!(upright_to_native(0.0, 0.25, 90), p(16384, 65535));
        assert_eq!(upright_to_native(1.0, 1.0, 180), p(0, 0));
        assert_eq!(upright_to_native(0.0, 0.25, 270), p(49151, 0));
    }

    #[test]
    fn touches_are_already_native_and_a_lifted_second_finger_is_released() {
        let mut pl = Planner::default();
        let touch = |phase, second| Input::Touch { phase, at: p(1, 2), second };
        assert_eq!(pl.plan(&touch(Phase::Down, None), 90), [Step::Touch { touching: true, at: p(1, 2) }]);
        assert_eq!(pl.plan(&touch(Phase::Down, Some(p(3, 4))), 0), [Step::Pinch { touching: [true, true], at: [p(1, 2), p(3, 4)] }]);
        assert_eq!(pl.plan(&touch(Phase::Move, None), 0), [Step::Pinch { touching: [true, false], at: [p(1, 2), p(3, 4)] }]);
        assert_eq!(pl.plan(&touch(Phase::Up, None), 0), [Step::Touch { touching: false, at: p(1, 2) }]);
    }

    #[test]
    fn keys_buttons_and_chords() {
        let mut pl = Planner::default();
        assert_eq!(pl.plan(&Input::Key { usage: 4, down: true }, 0), [Step::Key(4, true)]);
        assert_eq!(
            pl.plan(&Input::Button(Button::Siri), 0),
            [Step::Button(0x0C, 0xCF, true), Step::Wait(1000), Step::Button(0x0C, 0xCF, false)]
        );
        let keys = |s: Vec<Step>| s.into_iter().filter(|s| matches!(s, Step::Key(..))).collect::<Vec<_>>();
        let cmd = |u| [Step::Key(0xE3, true), Step::Key(u, true), Step::Key(u, false), Step::Key(0xE3, false)];
        assert_eq!(keys(pl.plan(&Input::Spotlight, 0)), cmd(0x2C));
        assert_eq!(keys(paste_chord()), cmd(0x19));
        assert!(pl.plan(&Input::Rotate, 0).is_empty());
    }

    #[test]
    fn gestures_start_at_the_upright_edge_and_end_lifted() {
        for (rotation, start) in [(0, upright_to_native(0.92, 0.004, 0)), (90, upright_to_native(0.92, 0.004, 90))] {
            let steps = Planner::default().plan(&Input::ControlCentre, rotation);
            assert_eq!(steps[0], Step::Touch { touching: true, at: start });
            assert!(matches!(steps.last(), Some(Step::Touch { touching: false, .. })));
        }
    }

    #[test]
    fn brightness_goes_down_a_step_and_back_to_the_middle() {
        let count = |steps: Vec<Step>, usage| steps.iter().filter(|s| **s == Step::Button(0x0C, usage, true)).count();
        assert_eq!((count(darker(), 0x70), count(darker(), 0x6F)), (1, 0));
        assert_eq!((count(undim(), 0x6F), count(undim(), 0x70)), (8, 0));
    }

    #[test]
    fn lock_is_a_short_press() {
        assert_eq!(Planner::default().plan(&Input::Button(Button::Lock), 0)[1], Step::Wait(200));
    }

    #[test]
    fn app_switcher_is_a_double_home_press() {
        let steps = Planner::default().plan(&Input::AppSwitcher, 0);
        let presses = steps.iter().filter(|s| **s == Step::Button(0x0C, 0x40, true)).count();
        assert_eq!(presses, 2);
        assert!(!steps.iter().any(|s| matches!(s, Step::Touch { .. })));
    }

    #[test]
    fn only_piled_up_moves_are_skipped() {
        let t = |phase| Input::Touch { phase, at: p(0, 0), second: None };
        assert!(superseded(&t(Phase::Move), Some(&t(Phase::Move))));
        assert!(!superseded(&t(Phase::Move), Some(&t(Phase::Up))));
        assert!(!superseded(&t(Phase::Down), Some(&t(Phase::Move))));
        assert!(!superseded(&t(Phase::Move), None));
    }
}
