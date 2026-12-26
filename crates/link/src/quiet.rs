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
    /// That was in this session, so nobody can have settled on another brightness since.
    pub here: Rc<Cell<bool>>,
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

    /// Until no gesture is under way, but not for ever.
    pub async fn gesture_over(&self) {
        let since = Instant::now();
        while self.hold_off(since, Instant::now()) {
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
        self.here.set(true);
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

/// How far a level may be from where the presses should have left it: the steps are uneven.
const NEAR: f64 = 0.1;
/// Presses for a phone whose level from before is not known: from the minimum to about half.
const HALF: i32 = 8;
/// One press with its pauses. None is started that would not end in time: a key must not stay down.
const PRESS: Duration = Duration::from_millis(100);
/// Readings after restoring, and the pause between two: the slider may follow a little later.
const CHECKS: u32 = 4;
const CHECK_PAUSE: Duration = Duration::from_millis(150);

/// Whether a phone that reads `after` once `target` was restored needs nothing more. One that does
/// not tell is not asked for ever.
fn restored(target: f64, after: Option<f64>) -> bool {
    after.is_none_or(|l| !still_dim(Some(l)) || target <= DARK)
}

/// The phone's slider and brightness keys; the tests have one of their own.
pub trait Backlight {
    async fn level(&mut self) -> Option<f64>;
    async fn press(&mut self, brighter: bool) -> Result<(), IdeviceError>;
}

pub struct Phone<'a> {
    buttons: &'a mut Indigo,
    adapter: &'a mut AdapterHandle,
    hs: &'a mut RsdHandshake,
    reader: Reader,
}

impl<'a> Phone<'a> {
    pub fn new(buttons: &'a mut Indigo, adapter: &'a mut AdapterHandle, hs: &'a mut RsdHandshake) -> Self {
        Self { buttons, adapter, hs, reader: Reader::default() }
    }
}

impl Backlight for Phone<'_> {
    async fn level(&mut self) -> Option<f64> {
        self.reader.level(self.adapter, self.hs).await
    }

    async fn press(&mut self, brighter: bool) -> Result<(), IdeviceError> {
        let step = if brighter { control::brighter() } else { control::darker() };
        within(press(self.buttons, step)).await.ok_or(IdeviceError::Socket(std::io::ErrorKind::TimedOut.into()))
    }
}

/// Presses the brightness back to where it was before dimming, in one run that may land a little
/// off. The mark goes only when the phone is seen to be no longer dark, or does not tell. Out of
/// time (`until`, which may move), or ignored by the phone, it stays, and the next session goes on
/// from there.
pub async fn restore(phone: &mut impl Backlight, dimmer: &Dimmer, until: impl Fn() -> Option<Instant>) -> Result<(), IdeviceError> {
    let mark = &dimmer.dimmed;
    let here = dimmer.here.replace(false);
    let read = match phone.level().await {
        None => tokio::time::timeout(Duration::from_millis(700), phone.level()).await.ok().flatten(),
        level => level,
    };
    let ours = |l: f64| here || still_dim(Some(l)) || mark.partway().is_some_and(|p| (l - p).abs() < NEAR);
    if let Some(l) = read.filter(|&l| !ours(l)) {
        // Dimmed in an earlier session and set by iOS or by hand since: that is what is wanted now.
        eprintln!("link: brightness is {l:.2} by now, left alone");
        dimmer.mark(false);
        return Ok(());
    }
    let (target, presses) = match (read, mark.before()) {
        (Some(from), Some(target)) => (target, first_presses(target, from)),
        _ => (0.5, if still_dim(read.or(dimmer.level.get())) { HALF } else { 0 }),
    };
    for n in 0..=presses.abs() {
        if let Some(from) = read {
            mark.undone_to(from + f64::from(n * presses.signum()) / FULL as f64);
        }
        if n == presses.abs() {
            break;
        }
        if until().is_some_and(|t| Instant::now() + PRESS > t) {
            eprintln!("link: brightness: out of time after {n} of {presses} presses");
            return Ok(());
        }
        phone.press(presses > 0).await?;
    }
    eprintln!("link: brightness {read:.2?} -> {target:.2}, {presses} presses");
    if presses != 0 {
        for n in 1.. {
            if restored(target, phone.level().await) {
                break;
            }
            if n == CHECKS {
                eprintln!("link: the phone is still dark, tried again on the next connection");
                return Ok(());
            }
            tokio::time::sleep(CHECK_PAUSE).await;
        }
    }
    dimmer.mark(false);
    Ok(())
}

/// No phone's darkest level is thought to read higher. A level stuck above this more likely means
/// that the presses were not taken, so it is tried again once the screen has been off.
const HIGHEST_FLOOR: f64 = 0.2;

/// When the screen lit up and when we last dimmed it.
#[derive(Default)]
struct Hold {
    lit: Option<Instant>,
    last: Option<Instant>,
    /// Where the last full run of presses ended, if not in the dark.
    ended: Option<f64>,
    /// The darkest this phone goes, if that reads higher than `DARK`.
    floor: Option<f64>,
}

impl Hold {
    /// Levels up to this one are as dark as the phone gets.
    fn darkest(&self) -> f64 {
        self.floor.map_or(DARK, |f| DARK.max(f + SAME))
    }

    /// After a run of `sent` presses that ended at `level`: two full runs that end at the same level
    /// mean that the phone does not go darker.
    fn ran(&mut self, sent: usize, level: Option<f64>) {
        let stuck = level.filter(|&l| sent >= FULL && l > self.darkest());
        if let (Some(l), Some(e)) = (stuck, self.ended)
            && (l - e).abs() < SAME
        {
            eprintln!("link: brightness stays at {l:.2}, taken as the darkest");
            self.floor = stuck;
        }
        self.ended = stuck;
    }

    /// Dimming starts over; what was learned about the phone stays.
    fn start_over(&mut self) {
        *self = Self { floor: self.floor.filter(|&f| f <= HIGHEST_FLOOR), ..Self::default() };
    }

    /// How many times to press "darker" now. `level` is the slider, unknown if it cannot be read.
    fn presses(&mut self, now: Instant, dark: bool, level: Option<f64>) -> usize {
        if dark {
            // Lit again later: auto-brightness starts over.
            self.start_over();
            return 0;
        }
        if let (Some(l), Some(f)) = (level, self.floor)
            && l < f - SAME
        {
            // It does go darker.
            self.floor = None;
        }
        let lit = *self.lit.get_or_insert(now);
        let due = match level {
            // The reading is not even across the range: all 16 steps, whatever it says.
            Some(l) => l > self.darkest(),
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
/// that take it all the way down (`ending`). `darkest` is the phone's `Hold::darkest`.
fn batch(sent: usize, level: Option<f64>, ending: bool, darkest: f64) -> usize {
    match level {
        _ if ending => 0,
        Some(l) if l <= darkest => 2,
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
        // Taken out while it is asked: given up halfway, its late answer must not be the next one's.
        let mut client = self.client.take();
        if client.is_none() {
            client = within(DiagnosticsRelayClient::connect_rsd(adapter, hs)).await;
        }
        let level = match client.as_mut() {
            Some(r) => within(r.ioregistry(None, None, Some("AppleARMBacklight"))).await.flatten().as_ref().and_then(slider),
            None => None,
        };
        if level.is_some() {
            self.client = client;
        }
        self.note(level.is_some(), Instant::now());
        level
    }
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
            hold.ended = None;
            hold.floor = hold.floor.filter(|&f| f <= HIGHEST_FLOOR);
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
            let n = batch(sent, level, ending, hold.darkest());
            if n == 0 {
                break;
            }
            ending = level.is_some_and(|l| l <= hold.darkest());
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
        } else {
            hold.ran(sent, level);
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
pub(crate) mod tests {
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

    /// A phone with even steps that counts its presses.
    pub(crate) struct Fake {
        pub(crate) level: Option<f64>,
        pub(crate) presses: usize,
        /// Screen off or locked: the keys do nothing.
        ignores: bool,
        /// Time each press takes.
        pub(crate) slow: Duration,
    }

    impl Backlight for Fake {
        async fn level(&mut self) -> Option<f64> {
            self.level
        }

        async fn press(&mut self, brighter: bool) -> Result<(), IdeviceError> {
            tokio::time::sleep(self.slow).await;
            self.presses += 1;
            if !self.ignores {
                self.level = self.level.map(|l| (l + if brighter { 0.0625 } else { -0.0625 }).clamp(0.0, 1.0));
            }
            Ok(())
        }
    }

    pub(crate) fn fake(level: Option<f64>) -> Fake {
        Fake { level, presses: 0, ignores: false, slow: Duration::ZERO }
    }

    /// A phone dimmed from `before`: in this session, or known from an earlier one.
    pub(crate) fn dimmed_from(before: f64, here: bool) -> Dimmer {
        let d = Dimmer::default();
        d.darkening(Some(before));
        d.here.set(here);
        d
    }

    fn run(phone: &mut Fake, d: &Dimmer, until: Option<Instant>) {
        let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        rt.block_on(restore(phone, d, || until)).unwrap();
    }

    pub(crate) fn at(phone: &Fake, target: f64) -> bool {
        (phone.level.unwrap() - target).abs() < 0.0626
    }

    #[test]
    fn the_dim_mark_stays_until_the_phone_is_seen_bright() {
        assert!(!restored(0.59, Some(0.0)));
        assert!(restored(0.59, Some(0.5)));
        assert!(restored(0.59, None), "does not tell: not asked for ever");
        assert!(restored(0.02, Some(0.02)), "it was that dark before");

        let (mut p, d) = (Fake { ignores: true, ..fake(Some(0.0)) }, dimmed_from(0.59, true));
        run(&mut p, &d, None);
        assert_eq!((d.dimmed.get(), d.dimmed.before()), (true, Some(0.59)), "the presses were ignored");
        p.ignores = false;
        run(&mut p, &d, None);
        assert!(!d.dimmed.get() && at(&p, 0.59), "made up for: {:?}", p.level);

        let (mut p, d) = (fake(None), dimmed_from(0.59, true));
        run(&mut p, &d, None);
        assert_eq!((p.presses, d.dimmed.get()), (8, false));
    }

    #[test]
    fn an_old_dim_mark_does_not_change_a_phone_that_is_bright_again() {
        for level in [0.1, 0.5, 1.0] {
            let (mut p, d) = (fake(Some(level)), dimmed_from(0.8, false));
            run(&mut p, &d, None);
            assert_eq!((p.presses, d.dimmed.get()), (0, false), "at {level}");
        }
        let (mut p, d) = (fake(Some(0.0)), dimmed_from(0.8, false));
        run(&mut p, &d, None);
        assert!(!d.dimmed.get() && at(&p, 0.8), "still dark after a crash: {:?}", p.level);
        // iOS raised it a little while we were dimming: still back to where it was.
        let (mut p, d) = (fake(Some(0.33)), dimmed_from(0.8, true));
        run(&mut p, &d, None);
        assert!(!d.dimmed.get() && at(&p, 0.8), "{:?}", p.level);
    }

    #[test]
    fn a_restore_that_ran_out_of_time_is_finished_by_the_next_session() {
        let cut = || {
            let (mut p, d) = (Fake { slow: Duration::from_millis(30), ..fake(Some(0.0)) }, dimmed_from(0.8, true));
            run(&mut p, &d, Some(Instant::now() + Duration::from_millis(250)));
            assert!(d.dimmed.get() && (1..13).contains(&p.presses), "{} presses", p.presses);
            (p, d)
        };
        let (mut p, d) = cut();
        run(&mut p, &d, None);
        assert!(!d.dimmed.get() && at(&p, 0.8), "{:?}", p.level);
        // Set by hand in between: left alone.
        let (mut p, d) = cut();
        (p.level, p.presses) = (Some(0.95), 0);
        run(&mut p, &d, None);
        assert_eq!((p.presses, d.dimmed.get()), (0, false));
    }

    #[test]
    fn a_restore_ends_sooner_when_its_time_is_cut_during_it() {
        let (mut p, d) = (Fake { slow: Duration::from_millis(30), ..fake(Some(0.0)) }, dimmed_from(0.8, true));
        let began = Instant::now();
        let until = || Some(began + if began.elapsed() < S(0.1) { S(60.0) } else { S(0.25) });
        let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        rt.block_on(restore(&mut p, &d, until)).unwrap();
        assert!(d.dimmed.get() && (1..13).contains(&p.presses), "{} presses", p.presses);
        run(&mut p, &d, None);
        assert!(!d.dimmed.get() && at(&p, 0.8), "{:?}", p.level);
    }

    #[test]
    fn dimming_stops_when_the_phone_is_dark() {
        // `after` is the slider reading after that many presses.
        let count = |after: &dyn Fn(usize) -> Option<f64>| {
            let (mut sent, mut ending) = (0, false);
            loop {
                let level = if sent == 0 { Some(0.5) } else { after(sent) };
                let n = batch(sent, level, ending, DARK);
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

    /// The rounds of `keep_dim` on a phone that never gets darker than `floor`; the presses of each.
    fn rounds(h: &mut Hold, t: Instant, level: &mut f64, floor: f64, count: usize) -> Vec<usize> {
        let round = |n: usize| {
            if h.presses(t + S(n as f32), false, Some(*level)) == 0 {
                return 0;
            }
            let (mut sent, mut ending) = (0, false);
            loop {
                let n = batch(sent, Some(*level), ending, h.darkest());
                if n == 0 {
                    break;
                }
                ending = *level <= h.darkest();
                sent += n;
                *level = (*level - n as f64 / FULL as f64).max(floor);
            }
            h.ran(sent, Some(*level));
            sent
        };
        (0..count).map(round).collect()
    }

    #[test]
    fn a_phone_whose_darkest_level_reads_higher_is_not_pressed_for_ever() {
        let (mut h, t, mut level) = (Hold::default(), Instant::now(), 0.05);
        assert_eq!(rounds(&mut h, t, &mut level, 0.05, 6), [16, 16, 0, 0, 0, 0]);
        // Brighter by itself: dimmed again, and the darkest level is still known.
        level = 0.3;
        assert_eq!(rounds(&mut h, t, &mut level, 0.05, 3), [6, 0, 0]);
        h.presses(t, true, None);
        assert_eq!(rounds(&mut h, t, &mut level, 0.05, 2), [0, 0], "known after the screen was off");
        level = 0.0;
        assert_eq!(rounds(&mut h, t, &mut level, 0.0, 1), [0]);
        assert_eq!(h.floor, None, "it goes darker after all");
    }

    #[test]
    fn a_bright_level_that_did_not_move_is_tried_again_after_the_screen_was_off() {
        let (mut h, t, mut level) = (Hold::default(), Instant::now(), 0.6);
        assert_eq!(rounds(&mut h, t, &mut level, 0.6, 4), [16, 16, 0, 0]);
        h.presses(t, true, None);
        assert_eq!(rounds(&mut h, t, &mut level, 0.0, 2), [14, 0]);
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
    fn a_change_of_connection_waits_for_the_finger() {
        tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap().block_on(async {
            let over = |d: Dimmer| async move { tokio::time::timeout(Duration::from_secs(1), d.gesture_over()).await.is_ok() };
            let d = Dimmer::default();
            assert!(over(d.clone()).await, "nothing touched");
            d.touched(true, Instant::now());
            assert!(!over(d.clone()).await, "a finger is down");
            d.touched(false, Instant::now());
            assert!(over(d).await);
        });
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
