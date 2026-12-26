//! Finding and pairing the iPhone through usbmuxd (Apple Devices on Windows).
//! Ported from iDevBench `standalone/src/device/idev.rs` (MIT, see THIRD_PARTY.md).

use idevice::{
    IdeviceError, IdeviceService,
    amfi::AmfiClient,
    lockdown::LockdownClient,
    provider::IdeviceProvider,
    usbmuxd::{Connection, UsbmuxdAddr, UsbmuxdConnection, UsbmuxdDevice},
};
use std::time::Duration;

use crate::marks::Mark;
use crate::session::within;
use mirror_core::Need;

const LABEL: &str = "squircast";
const DEVELOPER_MODE: &str = "Turn on Developer Mode on your iPhone: Settings > Privacy & Security > Developer Mode.";
const NO_TRUST: &str = "Your iPhone does not trust this computer any more. Connect the cable and tap Trust.";

/// Why a session ended with an error.
#[derive(Debug)]
pub enum Problem {
    /// Nothing plugged in or on Wi-Fi: keep searching quietly.
    NoPhone,
    /// Text for the user.
    Failed(String),
    /// A failure that the setup list has a line for.
    Blocked(Need, String),
}

impl From<String> for Problem {
    fn from(s: String) -> Self {
        Self::Failed(s)
    }
}

impl From<IdeviceError> for Problem {
    fn from(e: IdeviceError) -> Self {
        match need(&e) {
            Some(n) => Self::Blocked(n, friendly(&e)),
            None => Self::Failed(friendly(&e)),
        }
    }
}

fn need(e: &IdeviceError) -> Option<Need> {
    match e {
        IdeviceError::Socket(io) if matches!(io.kind(), std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound) => {
            Some(Need::Service)
        }
        IdeviceError::PairingDialogResponsePending | IdeviceError::UserDeniedPairing | IdeviceError::InvalidHostID => Some(Need::Trust),
        IdeviceError::DeveloperModeNotEnabled => Some(Need::DeveloperMode),
        _ => None,
    }
}

pub fn friendly(e: &IdeviceError) -> String {
    match e {
        IdeviceError::Socket(io) if matches!(io.kind(), std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound) => {
            "Cannot reach the Apple device service. Install the Apple Devices app and open it once.".into()
        }
        IdeviceError::PairingDialogResponsePending => "Tap Trust on your iPhone and enter the passcode.".into(),
        IdeviceError::UserDeniedPairing => "Your iPhone did not trust this computer. Unplug it, plug it back in and tap Trust.".into(),
        IdeviceError::InvalidHostID => NO_TRUST.into(),
        IdeviceError::PasswordProtected | IdeviceError::DeviceLocked => "Unlock your iPhone.".into(),
        IdeviceError::DeveloperModeNotEnabled => {
            DEVELOPER_MODE.into()
        }
        other => {
            eprintln!("link: {other}");
            "Lost the connection to your iPhone. Unlock it and check the cable.".into()
        }
    }
}

fn addr() -> UsbmuxdAddr {
    UsbmuxdAddr::from_env_var().unwrap_or_default()
}

async fn usbmux() -> Result<UsbmuxdConnection, IdeviceError> {
    addr().connect(1).await
}

pub struct Phone {
    pub provider: Box<dyn IdeviceProvider>,
    pub udid: String,
    /// Reached over the network: it expects heartbeats, on this second handle.
    pub beat: Option<Box<dyn IdeviceProvider>>,
    /// On the cable: the number Apple's service gave it, a new one each time it is plugged in.
    pub cable: Option<u32>,
}

/// How often to look at the cable while something else goes on: a Wi-Fi search, a session, a pause.
const CABLE_POLL: Duration = Duration::from_secs(1);

/// What Apple's service lists, plugged in or on the network.
async fn listed() -> Result<Vec<UsbmuxdDevice>, IdeviceError> {
    usbmux().await?.get_devices().await
}

fn is_usb(d: &UsbmuxdDevice) -> bool {
    matches!(d.connection_type, Connection::Usb)
}

fn phone(d: &UsbmuxdDevice, wifi: bool) -> Phone {
    Phone {
        provider: Box::new(d.to_provider(addr(), LABEL)),
        udid: d.udid.clone(),
        beat: wifi.then(|| Box::new(d.to_provider(addr(), LABEL)) as _),
        cable: (!wifi).then_some(d.device_id),
    }
}

/// `MIRROR_WIFI=1` skips the cable, to test Wi-Fi with it plugged in.
fn wifi_only() -> bool {
    std::env::var_os("MIRROR_WIFI").is_some()
}

/// The plugged-in device to take, and whether it is surely the one (see `choose`).
async fn plugged<'a>(devices: impl Iterator<Item = &'a UsbmuxdDevice>) -> Option<(&'a UsbmuxdDevice, bool)> {
    let known = crate::wifi::known().map(|k| k.udid);
    let mut plugged = Vec::new();
    for d in devices.filter(|d| is_usb(d)) {
        plugged.push((d, Some(&d.udid) == known.as_ref(), is_iphone(&d.to_provider(addr(), LABEL)).await));
    }
    let (n, sure) = choose(&plugged.iter().map(|p| (p.1, p.2)).collect::<Vec<_>>())?;
    Some((plugged[n].0, sure))
}

/// Runs the Wi-Fi search, but asks for a cable every `CABLE_POLL` meanwhile: `Ok` is the cable, and
/// the search is dropped. `Err` is what the search ended with.
async fn cable_or<C, W>(mut cable: impl AsyncFnMut() -> Option<C>, wifi: impl Future<Output = W>) -> Result<C, W> {
    let plugged_in = async {
        loop {
            tokio::time::sleep(CABLE_POLL).await;
            if let Some(c) = cable().await {
                return c;
            }
        }
    };
    tokio::select! {
        biased;
        c = plugged_in => Ok(c),
        w = wifi => Err(w),
    }
}

/// The cable when the phone is plugged in (also during the Wi-Fi search), else Wi-Fi: our own search
/// first, then whatever Apple's service lists.
pub async fn find() -> Result<Phone, Problem> {
    let wifi_only = wifi_only();
    // Apple's service may be down; our own Wi-Fi search does not need it.
    let listed_first = listed().await;
    let devices = listed_first.as_deref().unwrap_or_default();
    let cable = if wifi_only { None } else { plugged(devices.iter()).await };
    if let Some((d, true)) = cable {
        return Ok(phone(d, false));
    }
    // Plugged in and not an iPhone: not asked again during this search.
    let mut others: Vec<String> = devices.iter().filter(|d| is_usb(d)).map(|d| d.udid.clone()).collect();
    let newly_plugged = async || {
        if wifi_only {
            return None;
        }
        let now = listed().await.ok()?;
        if let Some((d, true)) = plugged(now.iter().filter(|d| !others.contains(&d.udid))).await {
            return Some(phone(d, false));
        }
        others.extend(now.iter().filter(|d| is_usb(d)).map(|d| d.udid.clone()));
        None
    };
    let on_wifi = match cable_or(newly_plugged, crate::wifi::find()).await {
        Ok(phone) => return Ok(phone),
        Err(found) => found,
    };
    if let Some((provider, udid)) = on_wifi {
        let beat = crate::wifi::same(&provider);
        return Ok(Phone { provider: Box::new(provider), udid, beat: Some(Box::new(beat)), cable: None });
    }
    if let Some((d, _)) = cable {
        return Ok(phone(d, false));
    }
    if let Some(d) = devices.iter().find(|d| !is_usb(d)) {
        return Ok(phone(d, true));
    }
    listed_first?;
    Err(Problem::NoPhone)
}

/// What is plugged in now, by number, or only the phone `udid`. `None`: the service did not say.
async fn on_cable(udid: Option<&str>) -> Option<Vec<UsbmuxdDevice>> {
    let mut devices = tokio::time::timeout(Duration::from_secs(2), listed()).await.ok()?.ok()?;
    devices.retain(|d| is_usb(d) && udid.is_none_or(|u| d.udid == u));
    Some(devices)
}

fn numbers(devices: &[UsbmuxdDevice]) -> Vec<u32> {
    devices.iter().map(|d| d.device_id).collect()
}

/// Ends when the phone of a running session is to be reached another way: `None` when its cable
/// (`cable`) was pulled, the phone on the cable when it was on Wi-Fi and got plugged in.
pub async fn moved(udid: &str, cable: Option<u32>) -> Option<Phone> {
    if cable.is_none() && wifi_only() {
        return std::future::pending().await;
    }
    let mut refused = false;
    let ready = async |d: UsbmuxdDevice| {
        let phone = phone(&d, false);
        let ok = answers(&phone).await;
        if !ok && !std::mem::replace(&mut refused, true) {
            eprintln!("link: plugged in, but not ready on the cable: staying on Wi-Fi");
        }
        ok.then_some(phone)
    };
    another_way(cable, async || on_cable(Some(udid)).await, |d| d.device_id, ready).await
}

/// `list` gives this phone's cable connections. A service that does not answer says nothing about the
/// cable. A plugged-in phone that is not `ready` leaves the session alone and is asked less often.
async fn another_way<D, P>(
    cable: Option<u32>,
    mut list: impl AsyncFnMut() -> Option<Vec<D>>,
    number: impl Fn(&D) -> u32,
    mut ready: impl AsyncFnMut(D) -> Option<P>,
) -> Option<P> {
    let mut pause = CABLE_POLL;
    loop {
        tokio::time::sleep(pause).await;
        let Some(now) = list().await else { continue };
        if let Some(cable) = cable {
            if !now.iter().any(|d| number(d) == cable) {
                return None;
            }
            continue;
        }
        pause = CABLE_POLL;
        for d in now {
            if let Some(phone) = ready(d).await {
                return Some(phone);
            }
            pause = CABLE_POLL * 5;
        }
    }
}

/// Whether the phone takes our pairing on this connection, before a working one is given up for it.
async fn answers(phone: &Phone) -> bool {
    let ask = async {
        let pairing = phone.provider.get_pairing_file().await?;
        LockdownClient::connect(&*phone.provider).await?.start_session(&pairing).await
    };
    matches!(tokio::time::timeout(Duration::from_secs(3), ask).await, Ok(Ok(_)))
}

/// Whether a session on this cable failed because it was pulled.
pub async fn unplugged(cable: Option<u32>) -> bool {
    let Some(cable) = cable else { return false };
    on_cable(None).await.is_some_and(|now| !numbers(&now).contains(&cable))
}

/// Ends when something is plugged in or pulled: a reason not to wait any longer before trying again.
/// What is plugged in all along is not: a phone that keeps failing is still tried less and less often.
pub async fn cable_changed() {
    if wifi_only() {
        return std::future::pending().await;
    }
    changed(async || on_cable(None).await.map(|now| numbers(&now))).await
}

async fn changed(mut list: impl AsyncFnMut() -> Option<Vec<u32>>) {
    let mut before = list().await;
    loop {
        tokio::time::sleep(CABLE_POLL).await;
        let Some(now) = list().await else { continue };
        match &before {
            Some(b) if *b != now => return,
            _ => before = Some(now),
        }
    }
}

/// False only if the device says it is something else (an iPad that is charging).
async fn is_iphone(provider: &dyn IdeviceProvider) -> bool {
    let ask = async {
        let mut ld = LockdownClient::connect(provider).await.ok()?;
        ld.get_value(Some("ProductType"), None).await.ok()?.as_string().map(|t| t.starts_with("iPhone"))
    };
    tokio::time::timeout(std::time::Duration::from_secs(3), ask).await.ok().flatten().unwrap_or(true)
}

/// Which plugged-in device to take, from (used last time, is an iPhone) of each. False with it: an
/// unknown iPad, so an iPhone on Wi-Fi goes first.
fn choose(plugged: &[(bool, bool)]) -> Option<(usize, bool)> {
    let n = (0..plugged.len()).min_by_key(|&n| (!plugged[n].0, !plugged[n].1))?;
    Some((n, plugged[n].0 || plugged[n].1))
}

/// Why a lockdown session could not be opened.
pub enum Refusal {
    /// No pairing record here, or the phone does not know it any more (erased, or its location and
    /// privacy settings were reset).
    Untrusted,
    Other(Problem),
}

impl From<IdeviceError> for Refusal {
    fn from(e: IdeviceError) -> Self {
        match e {
            IdeviceError::InvalidHostID => Self::Untrusted,
            e => Self::Other(e.into()),
        }
    }
}

impl From<Problem> for Refusal {
    fn from(p: Problem) -> Self {
        Self::Other(p)
    }
}

/// The pairing record of this computer. Apple's service answers without one if there is none; if it
/// cannot be reached, nothing is known about the pairing.
pub fn record<T>(answer: Result<T, IdeviceError>) -> Result<T, Refusal> {
    answer.map_err(|e| match e {
        e @ IdeviceError::Socket(_) => e.into(),
        _ => Refusal::Untrusted,
    })
}

/// Opens a session, pairing first if the phone does not trust this computer: once, and only over the
/// cable, as it cannot be done over Wi-Fi. True with it: paired just now.
pub async fn trusted<S>(wifi: bool, mut open: impl AsyncFnMut() -> Result<S, Refusal>, pair: impl AsyncFnOnce() -> Result<(), Problem>) -> Result<(S, bool), Problem> {
    match open().await {
        Ok(s) => return Ok((s, false)),
        Err(Refusal::Other(p)) => return Err(p),
        // Not `Need::Trust`: its line in the setup list would cover this text.
        Err(Refusal::Untrusted) if wifi => return Err(Problem::Failed(NO_TRUST.into())),
        Err(Refusal::Untrusted) => {}
    }
    pair().await?;
    match open().await {
        Ok(s) => Ok((s, true)),
        Err(Refusal::Other(p)) => Err(p),
        Err(Refusal::Untrusted) => Err(IdeviceError::InvalidHostID.into()),
    }
}

/// Pairs this computer and keeps the record. `waiting` is called once if the phone asks "Trust This
/// Computer?"; the answer may take as long as it needs, a phone that is gone ends it.
pub async fn pair(phone: &Phone, waiting: impl FnOnce()) -> Result<(), Problem> {
    let mut ld = within(10, LockdownClient::connect(&*phone.provider)).await?;
    let buid = within(10, async { usbmux().await?.get_buid().await }).await?;
    let host_id = uuid::Uuid::new_v4().hyphenated().to_string().to_uppercase();
    // Every attempt makes new keys, which is slow in a debug build.
    let attempt = async || within(30, async { Ok::<_, Problem>(ld.pair_once(&host_id, &buid, Some(LABEL)).await) }).await;
    let pairing = until_answered(attempt, std::time::Duration::from_secs(1), waiting).await?;
    let record = pairing.serialize()?;
    within(10, async { usbmux().await?.save_pair_record(&phone.udid, record).await }).await
}

/// Not the library's own `pair`: that waits for the answer without saying so.
async fn until_answered<T>(
    mut attempt: impl AsyncFnMut() -> Result<Result<T, IdeviceError>, Problem>,
    pause: std::time::Duration,
    waiting: impl FnOnce(),
) -> Result<T, Problem> {
    let mut waiting = Some(waiting);
    loop {
        match attempt().await? {
            Err(IdeviceError::PairingDialogResponsePending) => {
                if let Some(tell) = waiting.take() {
                    tell();
                }
                tokio::time::sleep(pause).await;
            }
            answer => return Ok(answer?),
        }
    }
}

/// Lets the phone be reached over Wi-Fi once the cable is out (a setting of the phone, off until a
/// computer turns it on). Once per phone, so that it stays off if the user turns it off later;
/// `paired` just now: a phone that was erased has lost it. A failure is only logged.
pub async fn allow_wifi(wifi: bool, paired: bool, done: &Mark, set: impl Future<Output = Result<(), IdeviceError>>) {
    if wifi || done.get() && !paired {
        return;
    }
    match tokio::time::timeout(std::time::Duration::from_secs(5), set).await {
        Ok(Ok(())) => {
            eprintln!("link: Wi-Fi connections turned on on the phone");
            if let Err(e) = done.set(true) {
                eprintln!("link: this could not be remembered: {e}");
            }
        }
        Ok(Err(e)) => eprintln!("link: Wi-Fi connections not turned on: {e}"),
        Err(_) => eprintln!("link: Wi-Fi connections not turned on: no answer"),
    }
}

/// Whether `allow_wifi` was done for this phone.
pub fn wifi_allowed(udid: &str) -> Mark {
    let folder = std::env::var_os("LOCALAPPDATA").map(|f| std::path::PathBuf::from(f).join("squircast"));
    Mark::load(folder.as_deref(), "wifi", udid)
}

/// For a phone that offers no screen: if Developer Mode is off, says so. iOS hides the switch until
/// a computer asks for it, so that is done too. It is never turned on from here.
pub async fn developer_mode_off(provider: &dyn IdeviceProvider) -> Option<Problem> {
    let status = async {
        let mut ld = LockdownClient::connect(provider).await.ok()?;
        ld.start_session(&provider.get_pairing_file().await.ok()?).await.ok()?;
        ld.get_value(Some("DeveloperModeStatus"), Some("com.apple.security.mac.amfi")).await.ok()?.as_boolean()
    };
    let show = async { AmfiClient::connect(provider).await?.reveal_developer_mode_option_in_ui().await };
    ask_for_developer_mode(status, show).await
}

async fn ask_for_developer_mode(status: impl Future<Output = Option<bool>>, show: impl Future<Output = Result<(), IdeviceError>>) -> Option<Problem> {
    let wait = std::time::Duration::from_secs(5);
    // Not known: go on as if it were on.
    if tokio::time::timeout(wait, status).await.ok().flatten() != Some(false) {
        return None;
    }
    match tokio::time::timeout(wait, show).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => eprintln!("link: Developer Mode switch not shown: {e}"),
        Err(_) => eprintln!("link: Developer Mode switch not shown: no answer"),
    }
    Some(Problem::Blocked(Need::DeveloperMode, DEVELOPER_MODE.into()))
}

/// Answers the phone's keep-alive; without it iOS drops network connections after a while.
pub async fn heartbeat(provider: Box<dyn IdeviceProvider>) {
    let Ok(mut client) = idevice::heartbeat::HeartbeatClient::connect(&*provider).await else { return };
    let mut interval = 15;
    while let Ok(next) = client.get_marco(interval + 5).await {
        interval = next;
        if client.send_polo().await.is_err() {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cable_plugged_in_during_a_wifi_search_is_taken_at_once() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        // The search takes `secs`; the cable is there after 100 ms, or never.
        let run = |secs: f32, comes: bool| {
            let start = std::time::Instant::now();
            let cable = async || (comes && start.elapsed() >= Duration::from_millis(100)).then_some("cable");
            let search = async {
                tokio::time::sleep(Duration::from_secs_f32(secs)).await;
                "wifi"
            };
            (rt.block_on(cable_or(cable, search)), start.elapsed())
        };
        let (got, took) = run(8.0, true);
        assert_eq!(got, Ok("cable"));
        assert!(took < Duration::from_millis(1500), "waited {took:?} for the Wi-Fi search");
        assert_eq!(run(0.05, true).0, Err("wifi"), "a phone found quickly is not held up");
        assert_eq!(run(1.2, false).0, Err("wifi"), "no cable: the search ends as usual");
    }

    /// Waits at most `secs`; `None` if it did not end.
    fn ends<T>(secs: f32, f: impl Future<Output = T>) -> Option<T> {
        wait(async { tokio::time::timeout(Duration::from_secs_f32(secs), f).await.ok() })
    }

    #[test]
    fn a_session_moves_when_its_cable_is_pulled_or_plugged_in() {
        let start = std::time::Instant::now;
        // The cable of a session, what is listed before and after 100 ms, and whether the phone answers there.
        let run = |cable: Option<u32>, before: Option<Vec<u32>>, after: Option<Vec<u32>>, ok: bool| {
            let began = start();
            let list = async || if began.elapsed() < Duration::from_millis(100) { before.clone() } else { after.clone() };
            ends(1.6, another_way(cable, list, |d| *d, async |d| ok.then_some(d)))
        };
        let on = |n: u32| Some(vec![n]);
        assert_eq!(run(Some(4), on(4), Some(vec![]), true), Some(None), "pulled: told within about a second, not after 6");
        assert_eq!(run(Some(4), on(4), on(5), true), Some(None), "pulled and plugged in again: the old connection is dead");
        assert_eq!(run(Some(4), on(4), on(4), true), None, "still there");
        assert_eq!(run(Some(4), on(4), None, true), None, "the service is silent: nothing is known");
        assert_eq!(run(None, Some(vec![]), on(7), true), Some(Some(7)), "on Wi-Fi and plugged in");
        assert_eq!(run(None, Some(vec![]), on(7), false), None, "a cable that does not work does not end Wi-Fi");
        assert_eq!(run(None, Some(vec![]), Some(vec![]), true), None);
    }

    #[test]
    fn only_a_change_at_the_cable_cuts_a_wait_short() {
        let run = |lists: Vec<Option<Vec<u32>>>| {
            let mut lists = lists.into_iter();
            let mut last = None;
            let list = async || {
                last = lists.next().or(last.take());
                last.clone().flatten()
            };
            ends(2.6, changed(list)).is_some()
        };
        assert!(run(vec![Some(vec![]), Some(vec![3])]), "plugged in");
        assert!(run(vec![Some(vec![3]), Some(vec![])]), "pulled");
        assert!(run(vec![Some(vec![3]), None, Some(vec![4])]), "plugged in again while the service was silent");
        assert!(!run(vec![Some(vec![3])]), "a plugged-in phone that keeps failing still waits its turn");
        assert!(!run(vec![Some(vec![])]), "a missing phone too");
        assert!(!run(vec![None, Some(vec![3])]), "not known before: no change");
    }

    #[test]
    fn a_phone_without_developer_mode_is_asked_to_show_the_switch() {
        let ask = |status: Option<bool>, works: bool| {
            let shown = std::cell::Cell::new(false);
            let show = async {
                shown.set(true);
                if works { Ok(()) } else { Err(IdeviceError::UserDeniedPairing) }
            };
            let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
            let told = rt.block_on(ask_for_developer_mode(std::future::ready(status), show));
            (matches!(told, Some(Problem::Blocked(Need::DeveloperMode, t)) if t.contains("Developer Mode")), shown.get())
        };
        assert_eq!(ask(Some(false), true), (true, true));
        assert_eq!(ask(Some(false), false), (true, true), "still told what to do");
        assert_eq!(ask(Some(true), true), (false, false));
        assert_eq!(ask(None, true), (false, false), "unknown: nothing is changed");
    }

    fn wait<T>(f: impl Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap().block_on(f)
    }

    #[test]
    fn the_trust_question_is_shown_once_and_before_the_answer() {
        let ask = |last: Result<&'static str, IdeviceError>| {
            let log = std::cell::RefCell::new(Vec::new());
            let mut answers = vec![last, Err(IdeviceError::PairingDialogResponsePending), Err(IdeviceError::PairingDialogResponsePending)];
            let attempt = async || {
                log.borrow_mut().push("ask");
                Ok(answers.pop().expect("asked again after the answer"))
            };
            let r = wait(until_answered(attempt, std::time::Duration::ZERO, || log.borrow_mut().push("tap Trust")));
            (r, log.into_inner())
        };
        let (r, log) = ask(Ok("paired"));
        assert_eq!(r.unwrap(), "paired");
        assert_eq!(log, ["ask", "tap Trust", "ask", "ask"]);
        let (r, log) = ask(Err(IdeviceError::UserDeniedPairing));
        assert!(matches!(r, Err(Problem::Blocked(Need::Trust, _))));
        assert_eq!(log.len(), 4);
    }

    /// Opens a session that is refused with each of `errors` in turn: the outcome, how often it was
    /// opened and how often it was paired.
    fn refused(wifi: bool, errors: Vec<Refusal>) -> (Result<bool, Problem>, usize, usize) {
        let (opened, paired) = (std::cell::Cell::new(0), std::cell::Cell::new(0));
        let mut errors = errors.into_iter();
        let open = async || {
            opened.set(opened.get() + 1);
            errors.next().map_or(Ok(()), Err)
        };
        let pair = async || {
            paired.set(paired.get() + 1);
            Ok(())
        };
        let r = wait(trusted(wifi, open, pair)).map(|s| s.1);
        (r, opened.get(), paired.get())
    }

    #[test]
    fn a_phone_that_forgot_this_computer_is_paired_again_once() {
        let forgot = || Refusal::from(IdeviceError::InvalidHostID);
        assert!(matches!(refused(false, vec![]), (Ok(false), 1, 0)));
        assert!(matches!(refused(false, vec![forgot()]), (Ok(true), 2, 1)));
        assert!(matches!(refused(false, vec![forgot(), forgot()]), (Err(Problem::Blocked(Need::Trust, _)), 2, 1)));
        let (r, opened, paired) = refused(true, vec![forgot()]);
        assert!(matches!(r, Err(Problem::Failed(t)) if t.contains("Connect the cable") && t.contains("tap Trust")));
        assert_eq!((opened, paired), (1, 0), "not possible over Wi-Fi");
    }

    #[test]
    fn no_other_error_pairs_again() {
        let lost = || IdeviceError::Socket(std::io::ErrorKind::ConnectionReset.into());
        for e in [lost(), IdeviceError::PasswordProtected, IdeviceError::SessionInactive, IdeviceError::UserDeniedPairing] {
            assert!(matches!(refused(false, vec![e.into()]), (Err(_), 1, 0)));
        }
        // Reading the record: none there is a reason to pair, a service that is gone is not.
        assert!(matches!(record::<()>(Err(lost())), Err(Refusal::Other(_))));
        assert!(matches!(record::<()>(Err(IdeviceError::UnexpectedResponse("none".into()))), Err(Refusal::Untrusted)));
    }

    #[test]
    fn wifi_is_allowed_once_over_the_cable_and_a_failure_is_not_fatal() {
        let folder = std::env::temp_dir().join(format!("squircast-wifi-{}", std::process::id()));
        let load = || Mark::load(Some(&folder), "wifi", "0000-A");
        let calls = |wifi: bool, paired: bool, works: bool| {
            let called = std::cell::Cell::new(false);
            let set = async {
                called.set(true);
                if works { Ok(()) } else { Err(IdeviceError::GetProhibited) }
            };
            wait(allow_wifi(wifi, paired, &load(), set));
            called.get()
        };
        assert!(!calls(true, false, true), "never over Wi-Fi");
        assert!(!load().get());
        assert!(calls(false, false, false));
        assert!(!load().get(), "failed: tried again at the next connection");
        assert!(calls(false, false, true));
        assert!(!calls(false, false, true), "once per phone, also after a restart");
        assert!(calls(false, true, true), "a phone paired again may have been erased");
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn with_several_devices_the_last_used_then_an_iphone_is_taken() {
        let (last, iphone) = ((true, true), (false, true));
        let ipad = (false, false);
        assert_eq!(choose(&[iphone, last]), Some((1, true)));
        assert_eq!(choose(&[ipad, iphone]), Some((1, true)));
        assert_eq!(choose(&[ipad]), Some((0, false)), "a charging iPad: look for the iPhone on Wi-Fi first");
        assert_eq!(choose(&[(true, false)]), Some((0, true)), "an iPad that was mirrored before");
        assert_eq!(choose(&[]), None);
    }
}
