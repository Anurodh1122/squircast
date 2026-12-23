//! Keeps the phone dark while it is mirrored. iOS changes the brightness by itself, so the level is
//! read back instead of assumed.

use crate::control::{self, Step};
use crate::marks::Mark;
use idevice::{
    IdeviceError, RsdService,
    core_device::{ButtonState, IndigoHidClient},
    diagnostics_relay::DiagnosticsRelayClient,
    rsd::RsdHandshake,
    tcp::handle::AdapterHandle,
};
use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};

type Indigo = IndigoHidClient<Box<dyn idevice::ReadWrite>>;

/// For 30 s after the screen lights up, auto-brightness may overrule a brightness set by hand a few
/// seconds later. After that the setting holds: the phone learns it.
const SETTLE: Duration = Duration::from_secs(34);
/// The slider's range is 0..=1; one press is a sixteenth.
const DARK: f64 = 0.03;
/// Presses that reach the minimum from anywhere, and how many go out between two readings.
const FULL: usize = 16;
const BATCH: usize = 4;
/// Dimming shares the connection with touch and picture: it waits for a finger to be up this long,
/// but no longer than `PATIENCE` in all.
const REST: Duration = Duration::from_millis(400);
const PATIENCE: Duration = Duration::from_secs(6);

/// Shared by the dimming task and the controls of one session.
#[derive(Clone, Default)]
pub struct Dimmer {
    pub want: Rc<Cell<bool>>,
    /// We turned the brightness down and have not turned it up again.
    pub dimmed: Rc<Mark>,
    /// The slider as last read.
    pub level: Rc<Cell<Option<f64>>>,
    /// A press is on its way: wait for it before pressing the other way.
    pub pressing: Rc<Cell<bool>>,
    /// A finger is on the screen, and when it last did something.
    pub finger: Rc<Cell<(bool, Option<Instant>)>>,
}

impl Dimmer {
    pub fn touched(&self, down: bool, now: Instant) {
        self.finger.set((down, Some(now)));
    }

    /// Whether to leave the connection to a gesture; `since` is when the waiting began.
    fn hold_off(&self, since: Instant, now: Instant) -> bool {
        let (down, last) = self.finger.get();
        (down || last.is_some_and(|t| now - t < REST)) && now - since < PATIENCE
    }

    async fn wait_for_a_pause(&self, since: Instant) {
        while self.want.get() && self.hold_off(since, Instant::now()) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    pub fn mark(&self, dimmed: bool) {
        if let Err(e) = self.dimmed.set(dimmed) {
            eprintln!("link: dimming not remembered: {e}");
        }
    }

    /// Before a press: the first one since the last restore remembers the level.
    fn darkening(&self, before: Option<f64>) {
        if let Err(e) = self.dimmed.set_from(before) {
            eprintln!("link: dimming not remembered: {e}");
        }
    }

    /// Stops dimming; returns once no press is under way.
    pub async fn release(&self) {
        self.want.set(false);
        while self.pressing.get() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

/// Undoing is needed only while the phone is still dim. Pressing "brighter" after auto-brightness
/// has done it already ends at full brightness, which the phone then learns and insists on.
pub fn still_dim(level: Option<f64>) -> bool {
    level.is_none_or(|l| l <= DARK)
}

/// Readings this close are the same level.
const SAME: f64 = 0.012;

/// Presses to send in one run: a started sixteenth counts, as some steps are smaller than that.
/// Positive is brighter.
fn first_presses(target: f64, level: f64) -> i32 {
    let off = target - level;
    (((off.abs() - SAME).max(0.0) * FULL as f64).ceil()).copysign(off) as i32
}

/// Presses the brightness back towards `target` in one run, without checking afterwards: it may
/// land a little off. `false`: the level cannot be read and nothing was pressed.
pub async fn restore(buttons: &mut Indigo, adapter: &mut AdapterHandle, hs: &mut RsdHandshake, target: f64) -> Result<bool, IdeviceError> {
    let Some(from) = Reader::default().level(adapter, hs).await else { return Ok(false) };
    let presses = first_presses(target, from);
    for _ in 0..presses.unsigned_abs() {
        let step = if presses > 0 { control::brighter() } else { control::darker() };
        within(press(buttons, step)).await.ok_or(IdeviceError::Socket(std::io::ErrorKind::TimedOut.into()))?;
    }
    eprintln!("link: brightness {from:.2} -> {target:.2}, {presses} presses");
    Ok(true)
}

/// When the screen lit up and when we last dimmed it.
#[derive(Default)]
struct Hold {
    lit: Option<Instant>,
    last: Option<Instant>,
}

impl Hold {
    /// How many times to press "darker" now. `level` is the slider, unknown if it cannot be read.
    fn presses(&mut self, now: Instant, dark: bool, level: Option<f64>) -> usize {
        if dark {
            // Lit again later: auto-brightness starts over.
            *self = Self::default();
            return 0;
        }
        let lit = *self.lit.get_or_insert(now);
        let due = match level {
            // The reading is not even across the range: all 16 steps, whatever it says.
            Some(l) => l > DARK,
            // Blind: once now and once when it lasts.
            None => self.last.is_none_or(|t| now - lit >= SETTLE && t - lit < SETTLE),
        };
        if due {
            self.last = Some(now);
        }
        if due { FULL } else { 0 }
    }

    fn pause(&self, now: Instant) -> Duration {
        let settling = self.lit.is_none_or(|t| now - t < SETTLE);
        Duration::from_millis(if settling { 250 } else { 2000 })
    }
}

/// How many presses to send next, after `sent`: none once the phone is dark, except for a last few
/// that take it all the way down (`ending`).
fn batch(sent: usize, level: Option<f64>, ending: bool) -> usize {
    match level {
        _ if ending => 0,
        Some(l) if l <= DARK => 2,
        _ => BATCH.min(FULL.saturating_sub(sent)),
    }
}

/// Reads the slider. A phone that does not tell is asked rarely: every new connection holds up the
/// whole tunnel, picture and touch included.
#[derive(Default)]
struct Reader {
    client: Option<DiagnosticsRelayClient>,
    failures: u32,
    again: Option<Instant>,
}

impl Reader {
    fn allowed(&self, now: Instant) -> bool {
        self.again.is_none_or(|t| now >= t)
    }

    fn note(&mut self, worked: bool, now: Instant) {
        self.failures = if worked { 0 } else { self.failures + 1 };
        self.again = (self.failures >= 3).then(|| now + Duration::from_secs(60));
    }

    async fn level(&mut self, adapter: &mut AdapterHandle, hs: &mut RsdHandshake) -> Option<f64> {
        if !self.allowed(Instant::now()) {
            return None;
        }
        if self.client.is_none() {
            self.client = within(DiagnosticsRelayClient::connect_rsd(adapter, hs)).await;
        }
        let level = match self.client.as_mut() {
            Some(r) => within(r.ioregistry(None, None, Some("AppleARMBacklight"))).await.flatten().as_ref().and_then(slider),
            None => None,
        };
        if level.is_none() {
            self.client = None;
        }
        self.note(level.is_some(), Instant::now());
        level
    }
}

/// One reading on a connection of its own, without waiting long.
pub async fn level_now(adapter: &mut AdapterHandle, hs: &mut RsdHandshake) -> Option<f64> {
    tokio::time::timeout(Duration::from_millis(700), Reader::default().level(adapter, hs)).await.ok()?
}

/// The brightness slider, 0..=1, from the backlight's registry entry.
fn slider(entry: &plist::Dictionary) -> Option<f64> {
    let b = entry.get("IODisplayParameters")?.as_dictionary()?.get("brightness")?.as_dictionary()?;
    let n = |k: &str| b.get(k)?.as_signed_integer();
    let max = n("max").filter(|&m| m > 0)?;
    Some(n("value")? as f64 / max as f64)
}

/// Runs for the whole session, on connections of its own so that it never delays a touch.
pub async fn keep_dim(dimmer: Dimmer, dark: Rc<Cell<bool>>, mut adapter: AdapterHandle, mut hs: RsdHandshake) {
    let mut buttons: Option<Indigo> = None;
    let mut reader = Reader::default();
    let mut hold = Hold::default();
    loop {
        tokio::time::sleep(hold.pause(Instant::now())).await;
        if !dimmer.want.get() {
            hold.last = None;
            continue;
        }
        if dark.get() {
            // Nothing to dim, and nothing to ask.
            hold.presses(Instant::now(), true, None);
            continue;
        }
        // One allowance for the whole round, or constant scrolling would stretch it out for minutes.
        let round = Instant::now();
        dimmer.wait_for_a_pause(round).await;
        if !dimmer.want.get() {
            continue;
        }
        if buttons.is_none() {
            buttons = within(Indigo::connect_rsd(&mut adapter, &mut hs)).await;
        }
        let mut level = reader.level(&mut adapter, &mut hs).await;
        dimmer.level.set(level);
        let Some(b) = buttons.as_mut() else { continue };
        if hold.presses(Instant::now(), dark.get(), level) == 0 {
            continue;
        }
        let (mut sent, mut ending, mut failed) = (0, false, false);
        while !failed {
            let n = batch(sent, level, ending);
            if n == 0 {
                break;
            }
            ending = level.is_some_and(|l| l <= DARK);
            for _ in 0..n {
                dimmer.wait_for_a_pause(round).await;
                if !dimmer.want.get() {
                    failed = true;
                    break;
                }
                dimmer.darkening(level);
                dimmer.level.set(None);
                dimmer.pressing.set(true);
                let pressed = within(press(b, control::darker())).await;
                dimmer.pressing.set(false);
                if pressed.is_none() {
                    failed = true;
                    break;
                }
                sent += 1;
            }
            if !failed && !ending {
                level = reader.level(&mut adapter, &mut hs).await;
                dimmer.level.set(level);
            }
        }
        if failed {
            buttons = None;
        }
    }
}

async fn within<T>(call: impl Future<Output = Result<T, IdeviceError>>) -> Option<T> {
    tokio::time::timeout(Duration::from_secs(3), call).await.ok()?.ok()
}

async fn press(buttons: &mut Indigo, steps: Vec<Step>) -> Result<(), IdeviceError> {
    for step in steps {
        match step {
            Step::Wait(ms) => tokio::time::sleep(Duration::from_millis(ms)).await,
            Step::Button(page, usage, down) => {
                let state = if down { ButtonState::Down } else { ButtonState::Up };
                buttons.send_button(page.into(), usage.into(), state).await?;
            }
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: fn(f32) -> Duration = Duration::from_secs_f32;

    #[test]
    fn a_phone_that_brightens_by_itself_is_dimmed_again() {
        let (mut h, t) = (Hold::default(), Instant::now());
        // Level as read on the phone: auto-brightness brings it back after a few seconds.
        for (at, level, presses) in [(0.0, 0.59, 16), (1.5, 0.0, 0), (5.0, 0.33, 16), (7.0, 0.0, 0), (600.0, 0.5, 16)] {
            assert_eq!(h.presses(t + S(at), false, Some(level)), presses, "after {at} s");
        }
    }

    #[test]
    fn a_dark_screen_is_left_alone_and_dimmed_when_lit() {
        let (mut h, t) = (Hold::default(), Instant::now());
        assert_eq!(h.presses(t, true, Some(0.6)), 0);
        assert_eq!(h.presses(t + S(1.0), false, Some(0.6)), 16);
        assert_eq!(h.presses(t + S(100.0), true, None), 0);
        assert_eq!(h.presses(t + S(101.0), false, None), 16);
    }

    #[test]
    fn dimming_works_without_reading_the_level() {
        let (mut h, t) = (Hold::default(), Instant::now());
        let at: Vec<usize> = [0.0, 10.0, 35.0, 40.0].map(|s| h.presses(t + S(s), false, None)).into();
        assert_eq!(at, [16, 0, 16, 0]);
    }

    #[test]
    fn a_phone_that_is_bright_again_is_not_pushed_to_full_brightness() {
        assert!(still_dim(Some(0.0)));
        assert!(!still_dim(Some(0.59)));
        assert!(still_dim(None), "unknown: better too bright than left dark");
    }

    #[test]
    fn the_brightness_is_pressed_back_to_where_it_was() {
        // Levels read on the phone after each press up from dark: the last step is a smaller one.
        let grid = [0.0074, 0.068, 0.128, 0.188, 0.250, 0.286, 0.34, 0.40];
        for (n, &target) in grid.iter().enumerate() {
            assert_eq!(first_presses(target, grid[0]) as usize, n, "one run reaches {target}");
        }
        assert_eq!(first_presses(0.33, 0.9), -9);
    }

    #[test]
    fn dimming_stops_when_the_phone_is_dark() {
        // `after` is the slider reading after that many presses.
        let count = |after: &dyn Fn(usize) -> Option<f64>| {
            let (mut sent, mut ending) = (0, false);
            loop {
                let level = if sent == 0 { Some(0.5) } else { after(sent) };
                let n = batch(sent, level, ending);
                if n == 0 {
                    return sent;
                }
                ending = level.is_some_and(|l| l <= DARK);
                sent += n;
            }
        };
        assert_eq!(count(&|_| Some(0.0)), 6, "raised a little: a few presses, not 16");
        assert_eq!(count(&|_| Some(0.4)), 16, "never dark: all of them, then the next round");
        assert_eq!(count(&|_| None), 16, "unknown: all of them");
    }

    #[test]
    fn dimming_waits_for_a_gesture_but_not_for_ever() {
        let (d, t) = (Dimmer::default(), Instant::now());
        assert!(!d.hold_off(t, t), "nothing touched yet");
        d.touched(true, t);
        assert!(d.hold_off(t, t + S(3.0)), "a finger resting on the screen");
        assert!(!d.hold_off(t, t + S(6.5)));
        d.touched(false, t + S(1.0));
        assert!(d.hold_off(t, t + S(1.2)), "between two swipes");
        assert!(!d.hold_off(t, t + S(1.5)));
    }

    #[test]
    fn a_phone_without_a_readable_slider_is_asked_rarely() {
        let (mut r, t) = (Reader::default(), Instant::now());
        for n in 0..3 {
            assert!(r.allowed(t + S(n as f32)));
            r.note(false, t + S(n as f32));
        }
        assert!(!r.allowed(t + S(10.0)));
        assert!(r.allowed(t + S(63.0)));
        r.note(true, t + S(63.0));
        assert!(r.allowed(t + S(63.1)));
    }

    #[test]
    fn reads_the_brightness_slider() {
        let n = |v: i64| plist::Value::Integer(v.into());
        let dict = |p: &[(&str, plist::Value)]| p.iter().map(|(k, v)| (k.to_string(), v.clone())).collect::<plist::Dictionary>();
        let b = dict(&[("max", n(65536)), ("min", n(0)), ("value", n(32768))]);
        let entry = dict(&[("IODisplayParameters", plist::Value::Dictionary(dict(&[("brightness", plist::Value::Dictionary(b))])))]);
        assert_eq!(slider(&entry), Some(0.5));
        assert_eq!(slider(&dict(&[])), None);
    }
}
