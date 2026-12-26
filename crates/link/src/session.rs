//! One mirroring session (tunnel, display streams, HID, feedback) and the reconnect loop.
//! Ported from iDevBench `standalone/src/screen/session.rs` (MIT, see THIRD_PARTY.md).

use crate::control::{self, Planner, Step};
use crate::delay::Delay;
use crate::device::{self, Problem};
use crate::inbox::Inbox;
use crate::marks::{Mark, Marks};
use crate::quiet::{self, Dimmer};
use crate::{clipboard, ddi, hevc};
use idevice::{
    IdeviceError, IdeviceService, ReadWrite, RsdService,
    core_device::{
        ButtonState, CallInfoBlob, CoreDeviceServiceClient, DisplayServiceClient, GENERAL_PASTEBOARD,
        IndigoHidClient, OrientationServiceClient, PasteboardServiceClient, ReportBlock, RotationDirection, RtpPacket,
        TOUCHSCREEN_STATE_CONTACT, TOUCHSCREEN_STATE_RELEASE, TouchscreenContact, UTI_PNG, UniversalHidServiceClient,
        build_frame_ack, build_keyframe_request, build_liveness, build_rctl, build_screen_audio_offer,
        build_screen_video_offer, build_start_audio_parameters, build_start_video_parameters, is_rtcp,
    },
    core_device_proxy::CoreDeviceProxy,
    lockdown::LockdownClient,
    provider::{IdeviceProvider, RsdProvider},
    rsd::RsdHandshake,
    tcp::handle::AdapterHandle,
};
use mirror_core::{Button, Input, LinkEvent, LinkState, Need, Phase};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

/// What Device Hub announces as its own features; the phone's own mask breaks negotiation.
const CLIENT_FEATURES: u64 = 140;
/// CoreDevice's error code while Camera or a recording app holds the camera or microphone.
const MEDIA_IN_USE: &str = "9022";
const SCREEN_SERVICE: &str = "com.apple.coredevice.displayservice";
/// Unanswered key frame requests before the stream is restarted.
const MAX_KEY_REQUESTS: u32 = 3;
/// No datagram at all (the phone reports every second) means the stream died.
const SILENCE: Duration = Duration::from_secs(6);
const SCREEN_OFF: &str = "Screen off. Click to wake.";

type Events = Sender<LinkEvent>;
type Stream = Box<dyn ReadWrite>;
type Hid = UniversalHidServiceClient<Stream>;
type Indigo = IndigoHidClient<Stream>;
type Pasteboard = PasteboardServiceClient<Stream>;

fn state(events: &Events, s: LinkState) {
    let _ = events.send(LinkEvent::State(s));
}

/// 1, 2, 4, then every 5 seconds: an unlocked phone should not wait long.
fn backoff(failures: u32) -> Duration {
    Duration::from_secs((1u64 << failures.min(3)).min(5))
}

/// The pause before the next attempt and the new failure count. Looking for a missing phone is
/// cheap, so a replugged one is found within a second.
fn retry(problem: &Problem, failures: u32) -> (Duration, u32) {
    match problem {
        Problem::NoPhone => (backoff(0), 0),
        Problem::Failed(_) | Problem::Blocked(..) => (backoff(failures), failures + 1),
    }
}

/// What to tell the app after a session ended, if anything: a new state, or the old one again when
/// "Connecting" or "Streaming" replaced it in between.
fn news(shown: &LinkState, now: LinkState, replaced: bool) -> Option<LinkState> {
    (replaced || *shown != now).then_some(now)
}

/// A bug met while connected (an answer no phone had given before) ends that session only: without
/// this it ends the connection thread, and the window waits for ever.
async fn caught<T>(session: impl Future<Output = Result<T, Problem>>) -> Result<T, Problem> {
    let mut session = std::pin::pin!(session);
    std::future::poll_fn(|cx| {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| session.as_mut().poll(cx)))
            .unwrap_or_else(|_| std::task::Poll::Ready(Err(lost())))
    })
    .await
}

/// The side tasks of a session, stopped with it however it ends.
#[derive(Default)]
struct Tasks(Vec<tokio::task::JoinHandle<()>>);

impl Drop for Tasks {
    fn drop(&mut self) {
        self.0.iter().for_each(|t| t.abort());
    }
}

/// A device call that never answers must not stall the reconnect loop.
pub async fn within<T, E>(secs: u64, call: impl std::future::Future<Output = Result<T, E>>) -> Result<T, Problem>
where
    Problem: From<E>,
{
    match tokio::time::timeout(Duration::from_secs(secs), call).await {
        Ok(r) => Ok(r?),
        Err(_) => Err("Your iPhone did not answer. Unlock it and keep it nearby.".to_string().into()),
    }
}

/// How a session ended without a failure.
enum End {
    /// The app ends, is turned off, or the PC is locked or goes to sleep.
    Closed,
    /// The phone is to be reached another way, at once: over this cable, or (`None`) its cable was
    /// pulled and it has to be found again.
    Moved(Option<device::Phone>),
}

/// How far a connection has come, for what may cut it off.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    Reaching,
    /// Putting the disk image on the phone. A download would go on by itself and meet the next one.
    Preparing,
    /// The phone may hold a stream that has to be stopped.
    Starting,
}

/// Whether a connection still being made is given up because the phone can be reached another way.
fn give_up(stage: Stage, pulled: bool) -> bool {
    match stage {
        Stage::Reaching => true,
        Stage::Preparing => false,
        // Plugged in: the stream is about to run, and the session moves from there.
        Stage::Starting => pulled,
    }
}

/// How long the last picture stays while the phone changes between cable and Wi-Fi.
const KEEP_PICTURE: Duration = Duration::from_secs(3);

/// The window clears its picture at every state but "Streaming". While the phone changes between
/// cable and Wi-Fi no other is sent, up to the time in here.
#[derive(Default)]
struct Kept(Cell<Option<Instant>>);

impl Kept {
    fn on(&self) -> bool {
        self.0.get().is_some()
    }

    /// Taking too long: says how it stands instead.
    fn check(&self, now: Instant, found: bool, events: &Events) {
        if self.0.get().is_some_and(|until| now >= until) {
            self.0.set(None);
            state(events, if found { LinkState::Connecting } else { LinkState::Searching });
        }
    }
}

/// What a session starts from.
#[derive(Default)]
struct Start {
    /// A retry keeps the failure text on screen instead of flashing "Connecting".
    quiet: bool,
    /// Found already.
    phone: Option<device::Phone>,
    kept: Kept,
}

/// Settings from the app. They arrive at any time and hold across reconnects.
#[derive(Default)]
struct Prefs {
    dim: bool,
    silent: bool,
    lock: bool,
    /// Ask for H.264: this PC cannot decode HEVC. Set once, at the start.
    h264: bool,
    /// What we changed on the connected phone.
    marks: Marks,
    /// How each phone (by UDID) was last turned, so that a reconnect does not turn the window.
    rotations: HashMap<String, Rc<Cell<u16>>>,
}

impl Prefs {
    /// The rotation a new session with this phone starts from, told to the app. The session keeps it
    /// up to date for the next one.
    fn start_rotation(&mut self, udid: &str, events: &Events) -> Rc<Cell<u16>> {
        let rotation = self.rotations.entry(udid.into()).or_default().clone();
        let _ = events.send(LinkEvent::Rotation(rotation.get()));
        rotation
    }

    /// Takes a setting; false for any other input.
    fn note(&mut self, input: &Input) -> bool {
        match *input {
            Input::SetDim(d) => self.dim = d,
            Input::SetLockOnExit(l) => self.lock = l,
            Input::SetSilent(s) => self.silent = s,
            _ => return false,
        }
        true
    }

    /// What a phone is told with its first picture. Also undone again if that was asked for while
    /// disconnected, or never came about.
    fn for_first_picture(&self) -> impl Iterator<Item = Input> {
        let silent = (self.silent || self.marks.muted.get()).then_some(Input::SetSilent(self.silent));
        let dim = (self.dim || self.marks.dimmed.get()).then_some(Input::SetDim(self.dim));
        silent.into_iter().chain(dim)
    }
}

/// Connects again and again until the `Link` is dropped. `parked` hears when a session has ended
/// because the PC goes to sleep.
pub async fn run(events: Events, mut input: Inbox, parked: Sender<()>, h264: bool) {
    let started = Instant::now();
    let mut failures = 0;
    let mut shown = LinkState::Searching;
    state(&events, shown.clone());
    let mut prefs = Prefs { h264, ..Prefs::default() };
    let mut handover: Option<Start> = None;
    loop {
        if input.paused() {
            handover = None;
            shown = LinkState::Searching;
            failures = 0;
            state(&events, shown.clone());
            loop {
                let _ = parked.send(());
                if !input.wake(|i| { prefs.note(&i); }).await {
                    break;
                }
            }
        }
        if input.closed() {
            return;
        }
        let attempt = Instant::now();
        // After a handover the window still shows what the last session said.
        let (mut replaced, mut streamed) = (handover.is_some(), false);
        let start = handover.take().unwrap_or_else(|| Start { quiet: matches!(shown, LinkState::Failed(_)), ..Start::default() });
        let problem = match caught(session(&events, &mut input, &mut prefs, started, start, &mut replaced, &mut streamed)).await {
            Ok(End::Closed) => continue,
            Ok(End::Moved(phone)) => {
                eprintln!("link: {}", if phone.is_some() { "plugged in, changing to the cable" } else { "cable pulled, looking for the phone on Wi-Fi" });
                let until = streamed.then(|| Instant::now() + KEEP_PICTURE);
                if streamed {
                    let text = if phone.is_some() { "Changing to the cable" } else { "Cable unplugged. Changing to Wi-Fi" };
                    let _ = events.send(LinkEvent::Notice(text.into()));
                }
                handover = Some(Start { quiet: false, phone, kept: Kept(Cell::new(until)) });
                failures = 0;
                continue;
            }
            Err(p) => p,
        };
        if streamed && attempt.elapsed() > Duration::from_secs(30) {
            failures = 0;
        }
        let (pause, next) = retry(&problem, failures);
        failures = next;
        let now = match problem {
            Problem::NoPhone => {
                let _ = events.send(LinkEvent::Need(Need::Phone));
                LinkState::Searching
            }
            Problem::Failed(why) => {
                let _ = events.send(LinkEvent::Need(Need::Other));
                LinkState::Failed(why)
            }
            Problem::Blocked(need, why) => {
                let _ = events.send(LinkEvent::Need(need));
                LinkState::Failed(why)
            }
        };
        if let Some(now) = news(&shown, now, replaced) {
            state(&events, now.clone());
            shown = now;
        }
        if rest(pause, device::cable_changed(), &mut input, &mut prefs).await {
            failures = 0;
        }
    }
}

/// The pause between two attempts. True: cut short because something changed at the cable.
async fn rest(pause: Duration, changed: impl Future<Output = ()>, input: &mut Inbox, prefs: &mut Prefs) -> bool {
    let (mut wait, mut changed) = (std::pin::pin!(tokio::time::sleep(pause)), std::pin::pin!(changed));
    loop {
        tokio::select! {
            _ = &mut wait => return false,
            _ = &mut changed => return true,
            // Input for a phone that is gone is thrown away, not replayed later.
            i = input.recv() => match i {
                None => return false,
                Some(i) => { prefs.note(&i); }
            },
        }
    }
}

/// Everything set up for a running stream.
struct Live {
    adapter: AdapterHandle,
    video: idevice::tcp::handle::UdpSocketHandle,
    audio: idevice::tcp::handle::UdpSocketHandle,
    /// Phone's RTP port, our SSRC, phone's SSRC.
    v: (u16, u32, u32),
    a: (u16, u32, u32),
    hs: RsdHandshake,
}

/// The `streamConfig` of a start answer: the phone's RTP port and both SSRCs (ours, the phone's).
fn stream_config(answer: &plist::Value) -> (u16, u32, u32) {
    let cfg = answer
        .as_dictionary()
        .and_then(|d| d.get("connection"))
        .and_then(|c| c.as_dictionary())
        .and_then(|c| c.get("streamConfig"))
        .and_then(|c| c.as_dictionary());
    let num = |k: &str| cfg.and_then(|c| c.get(k)).and_then(|v| v.as_unsigned_integer()).unwrap_or(0);
    // Named from the phone's side: LocalSSRC is the phone's, RemoteSSRC is ours.
    (num("SourcePort") as u16, num("RemoteSSRC") as u32, num("LocalSSRC") as u32)
}

/// Longest wait for the tunnel to take a packet; a dead one (cable pulled, PC slept) may never.
const SEND_WAIT: Duration = Duration::from_secs(2);

async fn send(socket: &idevice::tcp::handle::UdpSocketHandle, port: u16, data: Vec<u8>) -> Result<(), Problem> {
    match tokio::time::timeout(SEND_WAIT, socket.send_to(port, data)).await {
        // A packet that could not be sent is covered by the silence check.
        Ok(_) => Ok(()),
        Err(_) => Err(lost()),
    }
}

fn lost() -> Problem {
    Problem::Failed("Lost the connection to your iPhone. Unlock it and check the cable.".into())
}

fn start_error(what: &str, e: IdeviceError) -> String {
    if format!("{e:?}").contains(MEDIA_IN_USE) {
        return "Close the app on your iPhone that uses the camera or microphone (for example Camera or Voice Memos).".into();
    }
    eprintln!("link: {what} did not start: {e}");
    format!("Unlock your iPhone. The {what} could not be started.")
}

async fn tunnel(provider: &dyn IdeviceProvider) -> Result<(AdapterHandle, RsdHandshake), Problem> {
    let proxy = CoreDeviceProxy::connect(provider).await?;
    let rsd_port = proxy.tunnel_info().server_rsd_port;
    let mut adapter = proxy.create_software_tunnel()?.to_async_handle();
    let rsd = adapter.connect(rsd_port).await.map_err(|e| format!("Could not open the connection to your iPhone ({e})."))?;
    let hs = RsdHandshake::new(rsd).await?;
    Ok((adapter, hs))
}

fn major(version: &str) -> u32 {
    version.split('.').next().and_then(|x| x.parse().ok()).unwrap_or(0)
}

/// The phone asks "Trust This Computer?": says so in the window until it is answered.
fn ask_for_trust(events: &Events) {
    let _ = events.send(LinkEvent::Need(Need::Trust));
    state(events, LinkState::Failed(device::friendly(&IdeviceError::PairingDialogResponsePending)));
}

/// `replaced`: a new state was sent.
async fn pair(events: &Events, phone: &device::Phone, replaced: &mut bool) -> Result<(), Problem> {
    let mut asked = false;
    device::pair(phone, || {
        (asked, *replaced) = (true, true);
        ask_for_trust(events);
    })
    .await?;
    if asked {
        state(events, LinkState::Connecting);
    }
    Ok(())
}

async fn connect(events: &Events, phone: &device::Phone, wifi: bool, stage: &Cell<Stage>, h264: bool, replaced: &mut bool) -> Result<Live, Problem> {
    let provider = &*phone.provider;
    let open = async || {
        let pairing = device::record(within(10, async { Ok::<_, Problem>(provider.get_pairing_file().await) }).await?)?;
        let mut ld = within(10, LockdownClient::connect(provider)).await?;
        within(10, async { Ok::<_, Problem>(ld.start_session(&pairing).await) }).await??;
        Ok(ld)
    };
    let (mut ld, paired) = device::trusted(wifi, open, async || pair(events, phone, replaced).await).await?;
    let version = within(10, ld.get_value(Some("ProductVersion"), None)).await?;
    let version = version.as_string().unwrap_or_default().to_string();
    // For reports from other PCs: the model and system, never the name.
    let model = within(10, ld.get_value(Some("ProductType"), None)).await.ok();
    eprintln!("link: {} with iOS {version}", model.as_ref().and_then(|m| m.as_string()).unwrap_or("unknown model"));
    if let Ok(name) = within(10, ld.get_value(Some("DeviceName"), None)).await
        && let Some(name) = name.as_string().map(String::from) {
        let _ = events.send(LinkEvent::DeviceName(name));
    }
    if major(&version) < 27 {
        return Err(Problem::Blocked(Need::Ios, format!("Mirroring needs iOS 27 or newer. This iPhone has iOS {version}.")));
    }
    // Last on this connection: a late answer would be taken for that of the next question.
    let set = ld.set_value("EnableWifiConnections", true.into(), Some("com.apple.mobile.wireless_lockdown"));
    device::allow_wifi(wifi, paired, &device::wifi_allowed(&phone.udid), set).await;
    drop(ld);

    let open = || within(30, async { Ok::<_, Problem>(tunnel(provider).await) });
    let opened = open().await.and_then(|r| r);
    // Not asked on the usual way, where the screen service is there.
    if opened.as_ref().map_or(true, |(_, hs)| !hs.services.contains_key(SCREEN_SERVICE))
        && let Some(p) = device::developer_mode_off(provider).await
    {
        return Err(p);
    }
    let (mut adapter, mut hs) = opened?;
    if !hs.services.contains_key(SCREEN_SERVICE) {
        // The first time this downloads the image, so it may take long.
        let first = || { let _ = events.send(LinkEvent::Notice("Preparing your iPhone (first time only)".into())); };
        stage.set(Stage::Preparing);
        within(900, ddi::ensure(&mut adapter, &mut hs, first)).await.map_err(|p| match p {
            Problem::Failed(why) => Problem::Blocked(Need::Image, why),
            other => other,
        })?;
        // A fresh handshake lists the services the image added.
        stage.set(Stage::Reaching);
        (adapter, hs) = open().await??;
    }
    let mut display = within(15, DisplayServiceClient::connect_rsd(&mut adapter, &mut hs)).await?;

    let io = |e: std::io::Error| format!("Could not open the video connection ({e}).");
    let bind = |r: Result<Result<_, std::io::Error>, tokio::time::error::Elapsed>| r.map_err(|e| io(e.into())).and_then(|r| r.map_err(io));
    let audio = bind(tokio::time::timeout(Duration::from_secs(5), adapter.bind_udp(0)).await)?;
    let video = bind(tokio::time::timeout(Duration::from_secs(5), adapter.bind_udp(0)).await)?;
    let (host, peer) = (adapter.host_ip().to_string(), adapter.peer_ip().to_string());
    // Values from a captured Device Hub offer that the phone accepts.
    let call_info = CallInfoBlob {
        call_id: 0,
        client_version: 1,
        device_type: "Mac17,7".into(),
        framework_version: "2205.3.1".into(),
        os_version: "25F71".into(),
        device_name: None,
        audio_device_uid: None,
    };
    let call_id = || uuid::Uuid::new_v4().hyphenated().to_string().to_uppercase();
    let session_id = uuid::Uuid::new_v4();
    // From here the phone may hold a stream that has to be stopped.
    stage.set(Stage::Starting);
    // The sound stream goes first: it sets up the screen-sharing session the video joins.
    let offer = build_screen_audio_offer(&call_id(), &call_info)?;
    let params = build_start_audio_parameters(&host, audio.local_port(), &peer, 50000, offer, CLIENT_FEATURES, session_id);
    let answer = within(20, async { Ok::<_, Problem>(display.start_media_stream(params).await) }).await?;
    let a = stream_config(&answer.map_err(|e| start_error("sound", e))?);
    let our_ssrc = uuid::Uuid::new_v4().as_u128() as u32;
    let mut offer = build_screen_video_offer(&call_id(), &call_info, our_ssrc)?;
    if h264 {
        // Should the offer ever look different, HEVC is asked for as before.
        offer = crate::offer::h264_only(&offer).unwrap_or(offer);
    }
    // Display 1 is the built-in screen.
    let params = build_start_video_parameters(&host, video.local_port(), &peer, 50001, offer, CLIENT_FEATURES, 1, session_id);
    let answer = within(20, async { Ok::<_, Problem>(display.start_media_stream(params).await) }).await;
    let answer = match answer.and_then(|a| a.map_err(|e| Problem::from(start_error("screen", e)))) {
        Ok(a) => a,
        Err(p) => {
            stop_streams(&mut adapter, &mut hs).await;
            return Err(p);
        }
    };
    let mut v = stream_config(&answer);
    if v.1 == 0 {
        v.1 = our_ssrc;
    }
    Ok(Live { adapter, video, audio, v, a, hs })
}

/// Tells the phone to stop, on a new connection: stopping on the one that started the streams
/// breaks the teardown (pymobiledevice3 PR 1956).
async fn stop_streams(adapter: &mut AdapterHandle, hs: &mut RsdHandshake) {
    let stop = async {
        match DisplayServiceClient::connect_rsd(adapter, hs).await {
            Ok(mut display) => display.stop_media_stream().await.map(drop),
            Err(e) => Err(e),
        }
    };
    match tokio::time::timeout(Duration::from_secs(2), stop).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => eprintln!("link: stop failed: {e}"),
        Err(_) => eprintln!("link: stop was not answered"),
    }
}

/// Extended highest RTP sequence number (RFC 3550): wrap count in the high 16 bits.
#[derive(Default)]
struct SeqCounter(Option<u32>);

impl SeqCounter {
    /// False for a duplicate or late packet.
    fn add(&mut self, seq: u16) -> bool {
        let Some(cur) = self.0 else {
            self.0 = Some(seq as u32);
            return true;
        };
        let d = seq.wrapping_sub(cur as u16) as i16;
        if d > 0 {
            self.0 = Some(cur.wrapping_add(d as u32));
        }
        d > 0
    }

    fn report(&self, source_ssrc: u32) -> ReportBlock {
        ReportBlock { source_ssrc, highest_seq: self.0.unwrap_or(0), ..Default::default() }
    }
}

/// How often Apple's Device Hub tells the phone's encoder what has arrived.
const FEEDBACK_EVERY: Duration = Duration::from_millis(50);

/// What the `RCTL` packet reports about the video. The encoder picks its reference pictures by it;
/// without it, fast motion is said to smear the picture while decoding reports no error.
struct Feedback {
    /// Only differences of this clock matter.
    opened: tokio::time::Instant,
    /// The first sequence number: the highest one is told relative to it.
    first_seq: Option<u32>,
    /// Pictures received whole, the same ones that are acknowledged.
    pictures: u16,
}

impl Feedback {
    fn new() -> Self {
        Self { opened: tokio::time::Instant::now(), first_seq: None, pictures: 0 }
    }

    /// Nothing to tell before the first packet. All three numbers wrap at 16 bits.
    fn packet(&self, our_ssrc: u32, seq: &SeqCounter) -> Option<Vec<u8>> {
        let packets = seq.0?.wrapping_sub(self.first_seq?);
        Some(build_rctl(our_ssrc, self.opened.elapsed().as_millis() as u16, self.pictures, packets as u16))
    }
}

/// The heartbeat task, stopped with its session.
struct Beat(tokio::task::JoinHandle<()>);

impl Drop for Beat {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Connects and streams until the `Link` is dropped, a pause or a failure.
async fn session(
    events: &Events,
    input: &mut Inbox,
    prefs: &mut Prefs,
    started: Instant,
    start: Start,
    replaced: &mut bool,
    streamed: &mut bool,
) -> Result<End, Problem> {
    let Start { quiet, phone: known, kept } = start;
    let stage = Cell::new(Stage::Reaching);
    let mut beat = None;
    // The phone, and its cable if it is on one.
    let found = RefCell::new(None);
    let mut wifi = false;
    let h264 = prefs.h264;
    let mut live = {
        let setup = async {
            let mut provider = match known {
                Some(phone) => phone,
                None => within(30, async { Ok::<_, Problem>(device::find().await) }).await??,
            };
            if !quiet && !kept.on() {
                state(events, LinkState::Connecting);
                *replaced = true;
            }
            if let Some(other) = provider.beat.take() {
                wifi = true;
                beat = Some(Beat(tokio::task::spawn_local(device::heartbeat(other))));
            }
            found.replace(Some((provider.udid.clone(), provider.cable)));
            let moved = async {
                loop {
                    let to = device::moved(&provider.udid, provider.cable).await;
                    if give_up(stage.get(), to.is_none()) {
                        break to;
                    }
                }
            };
            let connected = tokio::select! {
                biased;
                r = connect(events, &provider, wifi, &stage, h264, replaced) => r,
                to = moved => return Ok(Err(End::Moved(to))),
            };
            match connected {
                Err(_) if device::unplugged(provider.cable).await => Ok(Err(End::Moved(None))),
                r => r.map(Ok),
            }
        };
        tokio::pin!(setup);
        let mut look = tokio::time::interval(Duration::from_millis(250));
        let connected: Result<Live, End> = loop {
            tokio::select! {
                r = &mut setup => break r?,
                _ = look.tick() => kept.check(Instant::now(), found.borrow().is_some(), events),
                i = input.recv() => match i {
                    None => {
                        if stage.get() != Stage::Starting {
                            return Ok(End::Closed);
                        }
                        // Finish starting, so that the streams are stopped properly below.
                        match tokio::time::timeout(Duration::from_secs(2), &mut setup).await {
                            Ok(r) => break r?,
                            Err(_) => return Ok(End::Closed),
                        }
                    }
                    Some(i) => { prefs.note(&i); }
                },
            }
        };
        match connected {
            Ok(live) => live,
            Err(end) => return Ok(end),
        }
    };

    let (udid, cable) = found.into_inner().unwrap_or_default();
    if !udid.is_empty() {
        // Connected once: this is the phone to look for on Wi-Fi.
        crate::wifi::remember(&udid, None);
        prefs.marks.follow(&udid);
    }
    let _ = events.send(LinkEvent::Via { wifi, h264 });
    let rotation = prefs.start_rotation(&udid, events);
    let dark = Rc::new(Cell::new(false));
    let lit = Rc::new(Cell::new(false));
    let (input_tx, input_rx) = unbounded_channel();
    // Each side service has its own task, so none of them can hold up the picture.
    let mut tasks = Tasks::default();
    let (adapter, hs) = (&mut live.adapter, &mut live.hs);
    // Touch and buttons are refused until the phone has matched them to the new stream.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let leave = Rc::new(Cell::new(None));
    let dimmer = Dimmer { dimmed: prefs.marks.dimmed.clone(), ..Dimmer::default() };
    let mut controls = Controls {
        adapter: adapter.clone(),
        hs: hs.clone(),
        hid: None,
        indigo: None,
        orientation: None,
        clipboard: None,
        rotation: rotation.clone(),
        dark: dark.clone(),
        lit: lit.clone(),
        dimmer: dimmer.clone(),
        muted: prefs.marks.muted.clone(),
        silent: None,
        leave: leave.clone(),
        events: events.clone(),
        pasted: clipboard::Ours::default(),
        opened: Instant::now(),
    };
    controls.reopen().await;
    let touched = dimmer.clone();
    tasks.0.push(tokio::task::spawn_local(follow_display(events.clone(), rotation, dark.clone(), lit, adapter.clone(), hs.clone())));
    tasks.0.push(tokio::task::spawn_local(quiet::keep_dim(dimmer, dark.clone(), adapter.clone(), hs.clone())));
    tasks.0.push(tokio::task::spawn_local(clipboard::watch(adapter.clone(), hs.clone(), controls.pasted.clone(), events.clone())));
    let mut controls = tokio::task::spawn_local(controls.run(input_rx));

    let moved = async {
        let to = device::moved(&udid, cable).await;
        if to.is_some() {
            // The old connection still works: a drag is not cut off.
            touched.gesture_over().await;
        }
        to
    };
    let streaming = receive(events, input, prefs, &input_tx, &live, &dark, started, &kept, replaced, streamed);
    let mut result = while_input_works(unless_moved(streaming, moved), &mut controls).await;
    if result.is_err() && device::unplugged(cable).await {
        result = Ok(End::Moved(None));
    }
    *replaced |= *streamed;
    if let Ok(End::Moved(None)) = result {
        // Nothing can reach the phone any more: no last input, no stop, no waiting for either.
        controls.abort();
        return result;
    }
    // Let queued input reach the phone first, so no finger or key stays held down.
    // On a clean end, but for a PC sleep, the brightness and sound are restored too; then the phone is
    // locked if asked.
    leave.set(match result {
        Ok(End::Closed) => Some(leaving(prefs.lock, input, Instant::now())),
        // Brightness and sound stay as they are for the next session.
        Ok(End::Moved(_)) | Err(_) => None,
    });
    let busy = leave.get().is_some_and(|(l, _)| l.lock || prefs.marks.dimmed.get() || prefs.marks.muted.get() || prefs.dim);
    drop(input_tx);
    let wait = Duration::from_millis(if busy { LONGEST } else { 500 });
    // A task that already ended must not be waited for a second time.
    if !controls.is_finished() {
        let_go(&mut controls, input, &leave, wait).await;
    }
    drop(tasks);
    stop_streams(&mut live.adapter, &mut live.hs).await;
    result
}

/// Ends the session when the phone can be reached another way, instead of waiting for `SILENCE`, or
/// staying on Wi-Fi with the cable in.
async fn unless_moved(
    streaming: impl Future<Output = Result<End, Problem>>,
    moved: impl Future<Output = Option<device::Phone>>,
) -> Result<End, Problem> {
    tokio::select! {
        biased;
        r = streaming => r,
        to = moved => Ok(End::Moved(to)),
    }
}

/// Ends the session if the input task stops before it: the picture would go on, but touch and keys
/// would stay dead. While streaming that task only ends by a bug.
async fn while_input_works(
    streaming: impl Future<Output = Result<End, Problem>>,
    controls: &mut tokio::task::JoinHandle<()>,
) -> Result<End, Problem> {
    tokio::select! {
        biased;
        r = streaming => r,
        ended = controls => {
            eprintln!("link: the input task stopped: {}", ended.err().map_or("ended early".into(), |e| e.to_string()));
            Err(Problem::Failed("Touch and keys stopped working. Connecting again.".into()))
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn receive(
    events: &Events,
    input: &mut Inbox,
    prefs: &mut Prefs,
    input_tx: &UnboundedSender<Input>,
    live: &Live,
    dark: &Cell<bool>,
    started: Instant,
    kept: &Kept,
    replaced: &mut bool,
    streamed: &mut bool,
) -> Result<End, Problem> {
    let (v_port, v_ours, v_phone) = live.v;
    let (a_port, a_ours, a_phone) = live.a;
    let (video, audio) = (&live.video, &live.audio);
    let mut depack = if prefs.h264 { hevc::Depacketizer::h264() } else { hevc::Depacketizer::new() };
    let (mut v_seq, mut a_seq) = (SeqCounter::default(), SeqCounter::default());
    let mut last_request: Option<Instant> = None;
    let (mut fir_seq, mut want_key, mut requests) = (0u8, false, 0u32);
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    // After the PC slept, do not fire every missed tick at once.
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut feedback = Feedback::new();
    let mut delay = Delay::wanted();
    let mut feedback_tick = tokio::time::interval(FEEDBACK_EVERY);
    // Keeps the rhythm: Windows timers wake late, and `Delay` would add that up.
    feedback_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let (mut last_datagram, mut opened) = (Instant::now(), Instant::now());
    let mut was_dark = false;
    let stopped = || Problem::Failed("Your iPhone stopped sending its screen. Unlock it.".into());

    loop {
        // A dark screen sends no picture: stay connected until it is lit again.
        if dark.get() {
            if !was_dark {
                if *streamed {
                    let _ = events.send(LinkEvent::Notice(SCREEN_OFF.into()));
                } else {
                    // Stays on screen until the first picture.
                    // Clicks reach the phone only once there is a picture.
                    state(events, LinkState::Failed("Your iPhone's screen is off. Press Ctrl+1 to wake it.".into()));
                    *replaced = true;
                }
            }
            (requests, opened) = (0, Instant::now());
        }
        was_dark = dark.get();
        if !was_dark && (want_key || depack.waiting_for_key) && v_phone != 0 && last_request.is_none_or(|t| t.elapsed() > Duration::from_secs(1)) {
            if requests >= MAX_KEY_REQUESTS {
                return Err(stopped());
            }
            requests += 1;
            let request = build_keyframe_request(v_ours, "", v_phone, &[v_seq.report(v_phone)], fir_seq);
            send(video, v_port, request).await?;
            fir_seq = fir_seq.wrapping_add(1);
            last_request = Some(Instant::now());
            want_key = false;
        }
        // Silence, or packets but never a picture.
        if last_datagram.elapsed() > SILENCE || (!*streamed && opened.elapsed() > Duration::from_secs(15)) {
            return Err(stopped());
        }
        tokio::select! {
            datagram = video.recv() => {
                let datagram = datagram.map_err(|_| lost())?;
                last_datagram = Instant::now();
                if is_rtcp(&datagram.data) { continue; }
                let Some(p) = RtpPacket::parse(&datagram.data) else { continue };
                if v_seq.add(p.sequence_number)
                    && let (Some(d), Some(seq)) = (&mut delay, v_seq.0)
                {
                    d.video(seq);
                }
                feedback.first_seq = feedback.first_seq.or(v_seq.0);
                for au in depack.push(p.sequence_number, p.timestamp, p.marker, p.payload) {
                    if au.key {
                        (requests, want_key) = (0, false);
                    }
                    if !*streamed {
                        *streamed = true;
                        state(events, LinkState::Streaming);
                        for i in prefs.for_first_picture() {
                            let _ = input_tx.send(i);
                        }
                    }
                    let pts_us = started.elapsed().as_micros() as u64;
                    let _ = events.send(LinkEvent::Video { data: au.data, keyframe: au.key, pts_us });
                    feedback.pictures = feedback.pictures.wrapping_add(1);
                    send(video, v_port, build_frame_ack(v_ours, au.rtp_ts)).await?;
                }
            }
            datagram = audio.recv() => {
                let datagram = datagram.map_err(|_| lost())?;
                last_datagram = Instant::now();
                if is_rtcp(&datagram.data) { continue; }
                let Some(p) = RtpPacket::parse(&datagram.data) else { continue };
                if a_seq.add(p.sequence_number) && !p.payload.is_empty() {
                    if let (Some(d), Some(seq)) = (&mut delay, a_seq.0) {
                        d.sound(seq, last_datagram);
                    }
                    let _ = events.send(LinkEvent::Audio(p.payload.to_vec()));
                }
            }
            _ = feedback_tick.tick() => {
                if let Some(packet) = feedback.packet(v_ours, &v_seq) {
                    send(video, v_port, packet).await?;
                }
            }
            _ = tick.tick() => {
                if !*streamed {
                    kept.check(Instant::now(), true, events);
                }
                if let Some(line) = delay.as_mut().and_then(|d| d.report(Instant::now())) {
                    eprintln!("link: {line}");
                }
                // Receiver reports keep both streams alive; without them the phone stops after ~20 s.
                if v_phone != 0 {
                    send(video, v_port, build_liveness(v_ours, "", &[v_seq.report(v_phone)])).await?;
                }
                if a_phone != 0 && a_port != 0 {
                    send(audio, a_port, build_liveness(a_ours, "", &[a_seq.report(a_phone)])).await?;
                }
            }
            i = input.recv() => match i {
                None => return Ok(End::Closed),
                Some(Input::KeyFrame) => want_key = true,
                Some(i) => {
                    let setting = prefs.note(&i);
                    if !setting || *streamed && matches!(i, Input::SetDim(_) | Input::SetSilent(_)) {
                        let _ = input_tx.send(i);
                    }
                }
            }
        }
    }
}

/// The Mute key flips the phone's state and the state cannot be read, so a mark remembers that we
/// muted it: after a pulled cable or a crash it must not be pressed again.
fn press_mute(want: bool, muted: bool) -> bool {
    want != muted
}

/// One Mute press with its pause. None is started that would not end in time: a key must not stay
/// down.
const MUTE_PRESS: Duration = Duration::from_millis(150);

/// Presses the Mute key down with `press` and keeps the mark true to it, as far as can be told: the
/// phone confirms no press, only a failed sending is noticed. `by`: when the session has to be over.
async fn flip_mute(
    mark: &Mark,
    want: bool,
    by: Option<Instant>,
    press: impl Future<Output = Result<(), IdeviceError>>,
) -> Result<bool, IdeviceError> {
    if !press_mute(want, mark.get()) {
        // An earlier change may not have reached the file.
        if let Err(e) = mark.set(want) {
            eprintln!("link: mute still not written down: {e}");
        }
        return Ok(false);
    }
    if by.is_some_and(|t| Instant::now() + MUTE_PRESS > t) {
        eprintln!("link: Mute not pressed, no time left; done on the next connection");
        return Ok(false);
    }
    // Remembered before the press: a mute that would be forgotten could never be undone.
    if want && let Err(e) = mark.set(true) {
        eprintln!("link: not muted, it could not be remembered: {e}");
        let _ = mark.set(false);
        return Ok(false);
    }
    let pressed = match tokio::time::timeout(Duration::from_secs(2), press).await {
        Ok(r) => r,
        Err(_) => Err(IdeviceError::Socket(std::io::ErrorKind::TimedOut.into())),
    };
    // Pressed to unmute, or not pressed at all: either way it is not muted by us.
    if want == pressed.is_err()
        && let Err(e) = mark.set(false)
    {
        eprintln!("link: mute not forgotten: {e}");
    }
    if pressed.is_ok() {
        eprintln!("link: Mute pressed to {} the phone, which does not confirm it", if want { "silence" } else { "unmute" });
    }
    pressed.map(|()| true)
}

/// What to do once the queued input is through, on a clean end.
#[derive(Clone, Copy)]
struct Leave {
    lock: bool,
    /// Give the phone its brightness and sound back. Not when the PC goes to sleep: the presses may
    /// not arrive, so our changes and their marks stay for the next session.
    undo: bool,
    /// The PC is going to sleep: there is less time.
    sleeping: bool,
}

/// Going to sleep, the connection may already be dying: a Mute press then may or may not arrive, and
/// the Mute key only flips. So the phone stays muted, also when it was just turned off.
fn should_unmute(leave: Leave) -> bool {
    leave.undo && !leave.sleeping
}

/// A Lock press on a dark phone would wake it: only when the screen is known to be lit.
fn should_lock(leave: Leave, lit: bool) -> bool {
    leave.lock && lit
}

/// Milliseconds a clean end may take, and the time Windows gives before the PC sleeps.
const LONGEST: u64 = 3500;
const BEFORE_SLEEP: u64 = 1900;
/// Kept free at the end of either for the Lock press.
const LOCK_TURN: u64 = 700;

/// How long undoing our changes may take.
fn undo_time(leave: Leave) -> Duration {
    Duration::from_millis(match leave {
        Leave { lock: false, .. } => LONGEST,
        Leave { sleeping: true, .. } => BEFORE_SLEEP - LOCK_TURN,
        Leave { sleeping: false, .. } => LONGEST - LOCK_TURN,
    })
}

/// How to end from `now` on, and by when our changes have to be undone.
fn leaving(lock: bool, input: &Inbox, now: Instant) -> (Leave, Instant) {
    let leave = Leave { lock, undo: input.gives_back(), sleeping: input.asleep() };
    (leave, now + undo_time(leave))
}

/// Undoes our changes, as far as `leave` says. That may change while it runs.
async fn undo_changes<P>(
    phone: &mut P,
    leave: impl Fn() -> Option<Leave>,
    unmute: impl AsyncFnOnce(&mut P),
    brighten: impl AsyncFnOnce(&mut P),
) {
    // Before locking: the phone gets its sound back.
    if leave().is_some_and(should_unmute) {
        unmute(phone).await;
    }
    if leave().is_some_and(|l| l.undo) {
        brighten(phone).await;
    }
}

/// Gives the input task `wait` to end. Locking the PC may be followed at once by its sleep, which
/// leaves less time than turning off does.
async fn let_go(controls: &mut tokio::task::JoinHandle<()>, input: &mut Inbox, leave: &Cell<Option<(Leave, Instant)>>, wait: Duration) {
    let mut over = std::pin::pin!(tokio::time::sleep(wait));
    loop {
        tokio::select! {
            // First, so that a sleep already in the queue is known before the task undoes anything.
            biased;
            () = input.falls_asleep(), if leave.get().is_some_and(|(l, _)| !l.sleeping) => {
                leave.set(leave.get().map(|(l, by)| {
                    let l = Leave { sleeping: true, ..l };
                    (l, by.min(Instant::now() + undo_time(l)))
                }));
            }
            _ = &mut *controls => return,
            () = &mut over => return controls.abort(),
        }
    }
}

/// Runs `undo` no longer than until `by`, which may move, then `lock` whatever became of it.
async fn undo_then_lock<P>(
    phone: &mut P,
    by: impl Fn() -> Option<Instant>,
    undo: impl AsyncFnOnce(&mut P),
    lock: impl AsyncFnOnce(&mut P),
) {
    let late = async {
        while by().is_none_or(|t| Instant::now() < t) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::select! {
        biased;
        () = undo(phone) => {}
        () = late => eprintln!("link: closing, brightness or sound not restored in time"),
    }
    lock(phone).await;
}

struct Controls {
    adapter: AdapterHandle,
    hs: RsdHandshake,
    hid: Option<Hid>,
    indigo: Option<Indigo>,
    orientation: Option<OrientationServiceClient<Stream>>,
    clipboard: Option<Pasteboard>,
    rotation: Rc<Cell<u16>>,
    dark: Rc<Cell<bool>>,
    /// The screen said it is on; false when unknown.
    lit: Rc<Cell<bool>>,
    dimmer: Dimmer,
    muted: Rc<Mark>,
    /// Whether the phone should be muted, once that was said.
    silent: Option<bool>,
    /// How to end, and by when our changes have to be undone. A sleep may still change both.
    leave: Rc<Cell<Option<(Leave, Instant)>>>,
    events: Events,
    pasted: clipboard::Ours,
    opened: Instant,
}

/// Opens one input service; `None` (and a log line) if the phone does not give it.
async fn open<T>(what: &str, connect: impl Future<Output = Result<T, IdeviceError>>) -> Option<T> {
    match tokio::time::timeout(Duration::from_secs(3), connect).await {
        Ok(r) => r.map_err(|e| eprintln!("link: no {what}: {e}")).ok(),
        Err(_) => {
            eprintln!("link: no {what}: no answer");
            None
        }
    }
}

impl Controls {
    /// Connects every input service again.
    async fn reopen(&mut self) {
        let (adapter, hs) = (&mut self.adapter, &mut self.hs);
        self.hid = open("touch input", Hid::connect_rsd(adapter, hs)).await;
        self.indigo = open("key input", Indigo::connect_rsd(adapter, hs)).await;
        self.orientation = open("rotate", OrientationServiceClient::connect_rsd(adapter, hs)).await;
        self.clipboard = open("clipboard", Pasteboard::connect_rsd(adapter, hs)).await;
        self.opened = Instant::now();
    }

    /// In order, on its own task: a held button or a swipe must not stop the picture.
    async fn run(mut self, mut rx: UnboundedReceiver<Input>) {
        let mut planner = Planner::default();
        let mut queue = VecDeque::new();
        let mut gate = Gate::default();
        loop {
            if queue.is_empty() {
                let Some(i) = rx.recv().await else { break };
                queue.push_back(i);
            }
            while let Ok(i) = rx.try_recv() {
                queue.push_back(i);
            }
            let Some(i) = queue.pop_front() else { continue };
            if control::superseded(&i, queue.front()) {
                continue;
            }
            let Some(i) = gate.pass(i, self.dark.get()) else { continue };
            // Missing since the start or an earlier failure; not tried for every single move.
            if (self.hid.is_none() || self.indigo.is_none()) && self.opened.elapsed() > Duration::from_secs(5) {
                self.reopen().await;
                self.keep_silent().await;
            }
            if let Input::Touch { phase, .. } = &i {
                self.dimmer.touched(*phase != Phase::Up, Instant::now());
            }
            let failed = match tokio::time::timeout(Duration::from_secs(10), self.apply(&i, &mut planner)).await {
                Ok(Ok(())) => continue,
                Ok(Err(e)) => e.to_string(),
                Err(_) => "no answer".to_string(),
            };
            eprintln!("link: input failed: {failed}");
            // The failed input is not repeated: half of it may have arrived.
            planner = Planner::default();
            self.reopen().await;
            self.keep_silent().await;
        }
        self.finish(&mut planner).await;
    }

    /// After an input service came back: a mute that failed or had no service is made up for.
    async fn keep_silent(&mut self) {
        if let Some(want) = self.silent
            && let Err(e) = self.set_silent(want).await
        {
            eprintln!("link: mute: {e}");
        }
    }

    async fn set_silent(&mut self, want: bool) -> Result<(), IdeviceError> {
        self.silent = Some(want);
        let Some(i) = self.indigo.as_mut() else { return Ok(()) };
        let (page, usage, hold) = control::button(Button::Mute);
        let by = self.leave.get().map(|(_, by)| by);
        if flip_mute(&self.muted, want, by, i.send_button(page.into(), usage.into(), ButtonState::Down)).await? {
            tokio::time::sleep(Duration::from_millis(hold)).await;
            i.send_button(page.into(), usage.into(), ButtonState::Up).await?;
        }
        Ok(())
    }

    async fn finish(&mut self, planner: &mut Planner) {
        let end = self.leave.clone();
        let Some((leave, _)) = end.get() else { return };
        let by = || end.get().map(|(_, by)| by);
        let undo = async |(c, _): &mut (&mut Self, &mut Planner)| {
            let unmute = async |c: &mut &mut Self| {
                if let Err(e) = c.set_silent(false).await {
                    eprintln!("link: not unmuted: {e}");
                }
            };
            let brighten = async |c: &mut &mut Self| {
                if c.dimmer.dimmed.get()
                    && let Err(e) = c.undim(by).await
                {
                    eprintln!("link: brightness not restored: {e}");
                }
            };
            undo_changes(c, || end.get().map(|(l, _)| l), unmute, brighten).await;
            // The dimming task is stopped next: not between a key's down and up.
            c.dimmer.release().await;
        };
        let lock = async |(c, planner): &mut (&mut Self, &mut Planner)| {
            if leave.lock {
                eprintln!("link: closing, lock asked, screen known lit: {}", c.lit.get());
            }
            if should_lock(leave, c.lit.get()) {
                match c.apply(&Input::Button(Button::Lock), planner).await {
                    Ok(()) => eprintln!("link: lock button sent (input service: {})", c.indigo.is_some()),
                    Err(e) => eprintln!("link: not locked: {e}"),
                }
            }
        };
        undo_then_lock(&mut (self, planner), by, undo, lock).await;
    }

    /// Stops dimming and brings the brightness back, if we dimmed it.
    async fn undim(&mut self, until: impl Fn() -> Option<Instant>) -> Result<(), IdeviceError> {
        self.dimmer.release().await;
        match self.indigo.as_mut() {
            Some(i) if self.dimmer.dimmed.get() => {
                quiet::restore(&mut quiet::Phone::new(i, &mut self.adapter, &mut self.hs), &self.dimmer, until).await
            }
            _ => Ok(()),
        }
    }

    async fn apply(&mut self, input: &Input, planner: &mut Planner) -> Result<(), IdeviceError> {
        let steps = match input {
            Input::Paste(text) => {
                let Some(clipboard) = self.clipboard.as_mut() else { return Ok(()) };
                *self.pasted.borrow_mut() = Some(text.clone().into_bytes());
                clipboard.set_text(text, GENERAL_PASTEBOARD).await?;
                control::paste_chord()
            }
            Input::PasteImage(png) => {
                if png.len() > clipboard::MAX_IMAGE {
                    let _ = self.events.send(LinkEvent::Notice(clipboard::TOO_LARGE.into()));
                    return Ok(());
                }
                let Some(clipboard) = self.clipboard.as_mut() else { return Ok(()) };
                *self.pasted.borrow_mut() = Some(png.clone());
                clipboard.set_image(png, UTI_PNG, GENERAL_PASTEBOARD).await?;
                control::paste_chord()
            }
            &Input::SetDim(dim) => {
                if dim {
                    // Its own task does the pressing.
                    self.dimmer.want.set(true);
                    return Ok(());
                }
                return self.undim(|| None).await;
            }
            &Input::SetSilent(silent) => return self.set_silent(silent).await,
            Input::Rotate => {
                if let Some(o) = self.orientation.as_mut() {
                    o.rotate(RotationDirection::Right).await?;
                }
                return Ok(());
            }
            other => planner.plan(other, self.rotation.get()),
        };
        let button = |down| if down { ButtonState::Down } else { ButtonState::Up };
        let contact = |down| if down { TOUCHSCREEN_STATE_CONTACT } else { TOUCHSCREEN_STATE_RELEASE };
        for step in steps {
            match step {
                Step::Wait(ms) => tokio::time::sleep(Duration::from_millis(ms)).await,
                Step::Key(usage, down) => {
                    if let Some(i) = self.indigo.as_mut() {
                        i.send_keyboard(usage.into(), button(down)).await?;
                    }
                }
                Step::Button(page, usage, down) => {
                    if let Some(i) = self.indigo.as_mut() {
                        i.send_button(page.into(), usage.into(), button(down)).await?;
                    }
                }
                Step::Touch { touching, at } => {
                    if let Some(h) = self.hid.as_mut() {
                        h.send_touchscreen(contact(touching), at.x, at.y, None).await?;
                    }
                }
                Step::Pinch { touching, at } => {
                    if let Some(h) = self.hid.as_mut() {
                        let contacts = [0, 1].map(|n| TouchscreenContact {
                            identity: 2 + n as u8,
                            touching: touching[n],
                            x: at[n].x,
                            y: at[n].y,
                        });
                        h.send_multitouch(&contacts, None).await?;
                    }
                }
            }
        }
        if let Input::Button(Button::Lock) = input {
            // The screen is going off: do not press Lock again before it says so.
            self.lit.set(false);
        }
        Ok(())
    }
}

/// The dark state is asked for twice a second: further clicks this soon are not Home presses too.
const WAKING: Duration = Duration::from_secs(1);

/// The phone ignores touches on a dark screen: a click becomes a Home press, which wakes it. Buttons
/// and keys pass, the rest of that touch is dropped. A finger already down is still lifted.
#[derive(Default)]
struct Gate {
    down: bool,
    woke: Option<Instant>,
}

impl Gate {
    fn pass(&mut self, input: Input, dark: bool) -> Option<Input> {
        match input {
            Input::Touch { phase: Phase::Down, .. } if dark => {
                if self.woke.is_some_and(|t| t.elapsed() < WAKING) {
                    return None;
                }
                self.woke = Some(Instant::now());
                Some(Input::Button(Button::Home))
            }
            Input::Touch { phase, .. } => {
                let was = self.down;
                self.down = phase == Phase::Down || was && phase == Phase::Move;
                (was || phase == Phase::Down).then_some(input)
            }
            other => Some(other),
        }
    }
}

/// Asks twice a second which way the screen is turned and whether it is lit. A service that stops
/// answering is opened again.
async fn follow_display(events: Events, rotation: Rc<Cell<u16>>, dark: Rc<Cell<bool>>, lit: Rc<Cell<bool>>, mut adapter: AdapterHandle, hs: RsdHandshake) {
    let Some(port) = hs.services.get("com.apple.coredevice.deviceinfo").map(|s| s.port) else { return };
    let mut size = None;
    loop {
        let connect = async { CoreDeviceServiceClient::new(adapter.connect_to_service_port(port).await?).await };
        if let Some(mut info) = open("screen information", connect).await {
            loop {
                let ask = info.invoke("com.apple.coredevice.feature.getdisplayinfo", None);
                let Ok(Ok(answer)) = tokio::time::timeout(Duration::from_secs(3), ask).await else { break };
                dark.set(screen_dark(&answer));
                lit.set(screen_lit(&answer));
                let s = screen_size(&answer);
                if s.is_some() && s != size {
                    size = s;
                    let _ = s.map(|(width, height)| events.send(LinkEvent::Screen { width, height }));
                }
                let r = display_rotation(&answer);
                if r != rotation.get() {
                    rotation.set(r);
                    let _ = events.send(LinkEvent::Rotation(r));
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }
        // Unknown now. Left dark, every click would press Home instead of touching.
        dark.set(false);
        lit.set(false);
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

/// True only if the answer says so: every built-in display reports its backlight as off.
fn screen_dark(info: &plist::Value) -> bool {
    let mut lights = backlights(info).peekable();
    lights.peek().is_some() && lights.all(|b| b == "off")
}

/// True only if a built-in display reports its backlight as not off.
fn screen_lit(info: &plist::Value) -> bool {
    backlights(info).any(|b| b != "off")
}

fn backlights(info: &plist::Value) -> impl Iterator<Item = &str> {
    let displays = info.as_dictionary().and_then(|d| d.get("displays")).and_then(|v| v.as_array()).map(Vec::as_slice).unwrap_or(&[]);
    displays
        .iter()
        .filter_map(|d| d.as_dictionary())
        .filter(|d| d.get("external").and_then(|v| v.as_boolean()) != Some(true))
        .filter_map(|d| d.get("backlightState").and_then(|v| v.as_string()))
}

/// The built-in display in use, else the primary one.
fn display(info: &plist::Value) -> Option<&plist::Dictionary> {
    let displays = info.as_dictionary().and_then(|d| d.get("displays")).and_then(|v| v.as_array()).map(Vec::as_slice).unwrap_or(&[]);
    let all = || displays.iter().filter_map(|d| d.as_dictionary());
    let flag = |d: &plist::Dictionary, k: &str| d.get(k).and_then(|v| v.as_boolean()).unwrap_or(false);
    let built_in = || all().filter(|d| !flag(d, "external"));
    built_in()
        .find(|d| flag(d, "active"))
        .or_else(|| built_in().find(|d| d.get("backlightState").and_then(|v| v.as_string()).is_some_and(|b| b != "off")))
        .or_else(|| all().find(|d| flag(d, "primary")))
        .or_else(|| all().next())
}

/// Clockwise degrees that turn the picture upright, from a `getdisplayinfo` answer.
fn display_rotation(info: &plist::Value) -> u16 {
    match display(info).and_then(|d| d.get("currentOrientation")).and_then(|v| v.as_string()) {
        Some("rot90") => 90,
        Some("rot180") => 180,
        Some("rot270") => 270,
        _ => 0,
    }
}

/// The screen's size in pixels, upright, if the answer says it: `nativeSize` `[w, h]` or `bounds`
/// `[[x, y], [w, h]]`. The picture is a little larger than this, padded with black.
fn screen_size(info: &plist::Value) -> Option<(u32, u32)> {
    let number = |v: &plist::Value| v.as_real().or_else(|| v.as_unsigned_integer().map(|n| n as f64));
    let pair = |v: &plist::Value| {
        let v = v.as_array()?;
        let (a, b) = (number(v.first()?)?, number(v.get(1)?)?);
        ((100.0..20_000.0).contains(&a) && (100.0..20_000.0).contains(&b)).then(|| (a.min(b).round() as u32, a.max(b).round() as u32))
    };
    let d = display(info)?;
    d.get("nativeSize").and_then(pair).or_else(|| pair(d.get("bounds")?.as_array()?.get(1)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dict(pairs: &[(&str, plist::Value)]) -> plist::Value {
        plist::Value::Dictionary(pairs.iter().map(|(k, v)| (k.to_string(), v.clone())).collect())
    }

    #[test]
    fn sequence_numbers_extend_across_wraps_and_flag_late_packets() {
        let mut s = SeqCounter::default();
        let fresh: Vec<bool> = [65534, 65535, 0, 1, 65535, 2].into_iter().map(|n| s.add(n)).collect();
        assert_eq!(fresh, [true, true, true, true, false, true]);
        assert_eq!(s.0, Some(0x1_0002));
    }

    #[test]
    fn feedback_counts_from_the_first_packet_and_wraps() {
        let (mut f, mut seq) = (Feedback::new(), SeqCounter::default());
        assert_eq!(f.packet(9, &seq), None, "nothing arrived yet");
        seq.add(65534);
        (f.first_seq, f.pictures) = (seq.0, 7);
        let of = |f: &Feedback, seq: &SeqCounter| {
            let p = f.packet(9, seq).unwrap();
            (u16::from_be_bytes([p[16], p[17]]), u16::from_be_bytes([p[28], p[29]]))
        };
        assert_eq!(of(&f, &seq), (7, 0));
        for n in [65535, 0, 1, 65535] {
            seq.add(n);
        }
        assert_eq!(of(&f, &seq), (7, 3));
    }

    /// The real receive loop against a pretend phone at the other end of an in-memory tunnel.
    /// The clock is tokio's paused one, so the time does not depend on this PC.
    #[test]
    fn the_phone_is_told_every_50_ms_what_arrived() {
        use idevice::tcp::adapter::Adapter;
        const PHONE: u16 = 50001;
        let rt = tokio::runtime::Builder::new_current_thread().enable_time().start_paused(true).build().unwrap();
        rt.block_on(async {
            let (here, there) = tokio::io::duplex(1 << 20);
            let ip = |s: &str| s.parse::<std::net::IpAddr>().unwrap();
            let adapter = Adapter::new(Box::new(here), ip("fd00::2"), ip("fd00::1")).to_async_handle();
            let phone = Adapter::new(Box::new(there), ip("fd00::1"), ip("fd00::2")).to_async_handle();
            let socket = phone.bind_udp(PHONE).await.unwrap();
            let (video, audio) = (adapter.bind_udp(0).await.unwrap(), adapter.bind_udp(0).await.unwrap());
            let to = video.local_port();
            let hs = RsdHandshake { services: HashMap::new(), protocol_version: 0, properties: HashMap::new(), uuid: String::new() };
            let live = Live { adapter, video, audio, v: (PHONE, 9, 7), a: (0, 0, 0), hs };

            let (events, _seen) = std::sync::mpsc::channel();
            let (_app, rx) = unbounded_channel();
            let (input_tx, _input) = unbounded_channel();
            let (mut inbox, mut prefs) = (Inbox::new(rx, false), Prefs::default());
            let (dark, mut replaced, mut streamed) = (Cell::new(false), false, false);
            let kept = Kept::default();
            let receiving = receive(
                &events, &mut inbox, &mut prefs, &input_tx, &live, &dark, Instant::now(), &kept, &mut replaced, &mut streamed,
            );

            let playing = async {
                // Every RCTL within `ms`: when it came, its clock, pictures and packets.
                let began = tokio::time::Instant::now();
                let listen = async |ms: u64| {
                    let (end, mut got) = (tokio::time::Instant::now() + Duration::from_millis(ms), Vec::new());
                    while let Ok(d) = tokio::time::timeout_at(end, socket.recv()).await {
                        let d = d.unwrap().data;
                        if d.len() == 32 && d[1] == 204 && &d[8..12] == b"RCTL" {
                            assert_eq!(d[4..8], 9u32.to_be_bytes(), "our own SSRC");
                            let n = |at: usize| u16::from_be_bytes([d[at], d[at + 1]]);
                            got.push((began.elapsed().as_millis() as u64, n(24), n(16), n(28)));
                        }
                    }
                    got
                };
                assert_eq!(listen(500).await, [], "sent before the first packet");
                // Parameter sets and a key frame, then one more picture: five packets, two pictures.
                let packets = [(32u8, 0u32, false), (33, 0, false), (34, 0, false), (19, 0, true), (1, 750, true)];
                for (seq, (kind, ts, last)) in (65533u16..=65535).chain(0..).zip(packets) {
                    let mut p = vec![0x80, 100 | u8::from(last) << 7];
                    p.extend(seq.to_be_bytes());
                    p.extend(ts.to_be_bytes());
                    p.extend(7u32.to_be_bytes());
                    p.extend([kind << 1, 1, 5]);
                    socket.send_to(to, p).await.unwrap();
                }
                listen(1000).await
            };
            let got = tokio::select! {
                r = receiving => panic!("the session ended: {}", r.is_ok()),
                got = playing => got,
            };
            assert!((19..=21).contains(&got.len()), "{} in a second", got.len());
            for (a, b) in got.iter().zip(&got[1..]) {
                assert!((45..=55).contains(&(b.0 - a.0)), "{got:?}");
                assert!((45..=55).contains(&b.1.wrapping_sub(a.1)), "{got:?}");
            }
            let last = got.last().unwrap();
            assert_eq!((last.2, last.3), (2, 4), "pictures, packets after the first");
        });
    }

    #[test]
    fn reads_the_stream_config() {
        let n = |v: u64| plist::Value::Integer(v.into());
        let cfg = dict(&[("SourcePort", n(50001)), ("LocalSSRC", n(7)), ("RemoteSSRC", n(9))]);
        let answer = dict(&[("connection", dict(&[("streamConfig", cfg)]))]);
        assert_eq!(stream_config(&answer), (50001, 9, 7));
        assert_eq!(stream_config(&plist::Value::Boolean(true)), (0, 0, 0));
    }

    #[test]
    fn reads_the_screen_rotation() {
        let s = |v: &str| plist::Value::String(v.into());
        let info = dict(&[(
            "displays",
            plist::Value::Array(vec![
                dict(&[("external", true.into()), ("currentOrientation", s("rot180"))]),
                dict(&[("primary", true.into()), ("currentOrientation", s("rot90"))]),
                dict(&[("active", true.into()), ("currentOrientation", s("rot270"))]),
            ]),
        )]);
        assert_eq!(display_rotation(&info), 270);
        assert_eq!(display_rotation(&plist::Value::Boolean(true)), 0);
    }

    #[test]
    fn reads_the_screen_size_upright() {
        let n = |v: f64| plist::Value::Real(v);
        let pair = |a, b| plist::Value::Array(vec![a, b]);
        let info = |k: &str, v| dict(&[("displays", plist::Value::Array(vec![dict(&[("active", true.into()), (k, v)])]))]);
        assert_eq!(screen_size(&info("nativeSize", pair(1320.into(), 2868.into()))), Some((1320, 2868)));
        assert_eq!(screen_size(&info("bounds", pair(pair(0.into(), 0.into()), pair(n(2622.0), n(1206.0))))), Some((1206, 2622)));
        assert_eq!(screen_size(&info("bounds", pair(0.into(), 0.into()))), None);
        assert_eq!(screen_size(&plist::Value::Boolean(true)), None);
    }

    #[test]
    fn a_failure_is_reported_once_unless_something_replaced_it() {
        let failed = LinkState::Failed("Unlock your iPhone.".into());
        assert_eq!(news(&failed, failed.clone(), false), None);
        assert_eq!(news(&failed, failed.clone(), true), Some(failed.clone()));
        assert_eq!(news(&LinkState::Searching, failed.clone(), false), Some(failed));
    }

    #[test]
    fn a_bug_in_a_session_does_not_end_the_connection_thread() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        rt.block_on(async {
            let bug = caught::<()>(async {
                tokio::time::sleep(Duration::from_millis(1)).await;
                panic!("an answer nobody expected");
            });
            assert!(matches!(bug.await, Err(Problem::Failed(_))));
            assert!(matches!(caught(async { Ok::<_, Problem>(1) }).await, Ok(1)));
        });
    }

    #[test]
    fn an_input_task_that_panics_ends_the_session() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        tokio::task::LocalSet::new().block_on(&rt, async {
            let mut broken = tokio::task::spawn_local(async { panic!("a bug in the input task") });
            let session = while_input_works(std::future::pending(), &mut broken);
            let ended = tokio::time::timeout(Duration::from_secs(5), session).await.expect("the session went on");
            assert!(matches!(ended, Err(Problem::Failed(_))));
            assert!(broken.is_finished(), "the clean-up must not wait for it again");

            let mut working = tokio::task::spawn_local(std::future::pending());
            assert!(matches!(while_input_works(async { Ok(End::Closed) }, &mut working).await, Ok(End::Closed)));
            assert!(!working.is_finished());
        });
    }

    fn wait<T>(f: impl Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap().block_on(f)
    }

    #[test]
    fn a_pulled_cable_ends_a_silent_session_at_once() {
        let began = Instant::now();
        // Silent, as `receive` is until `SILENCE` is over.
        let silent = async {
            tokio::time::sleep(SILENCE).await;
            Err(lost())
        };
        let pulled = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            None
        };
        assert!(matches!(wait(unless_moved(silent, pulled)), Ok(End::Moved(None))));
        assert!(began.elapsed() < Duration::from_secs(1), "waited for the silence");
        assert!(matches!(wait(unless_moved(async { Err(lost()) }, std::future::pending())), Err(Problem::Failed(_))));
    }

    #[test]
    fn a_cable_plugged_in_ends_the_pause_between_attempts() {
        let run = |cable: Option<u64>, close: bool| {
            let (tx, rx) = unbounded_channel();
            let (mut inbox, mut prefs) = (Inbox::new(rx, false), Prefs::default());
            tx.send(crate::inbox::Msg::Input(Input::SetDim(true))).unwrap();
            if close {
                tx.send(crate::inbox::Msg::Close).unwrap();
            }
            let changed = async {
                match cable {
                    Some(ms) => tokio::time::sleep(Duration::from_millis(ms)).await,
                    None => std::future::pending().await,
                }
            };
            let began = Instant::now();
            let cut = wait(rest(Duration::from_secs(2), changed, &mut inbox, &mut prefs));
            assert!(prefs.dim, "a setting changed meanwhile is kept");
            (cut, began.elapsed() < Duration::from_secs(1))
        };
        assert_eq!(run(Some(100), false), (true, true));
        assert_eq!(run(None, false), (false, false), "nothing changed: the whole pause");
        assert_eq!(run(None, true), (false, true), "closing does not wait");
    }

    #[test]
    fn what_may_cut_off_a_connection_being_made() {
        assert!(give_up(Stage::Reaching, true) && give_up(Stage::Reaching, false));
        assert!(give_up(Stage::Starting, true) && !give_up(Stage::Starting, false));
        assert!(!give_up(Stage::Preparing, true) && !give_up(Stage::Preparing, false));
    }

    #[test]
    fn the_picture_stays_during_a_handover_but_not_for_ever() {
        let (events, seen) = std::sync::mpsc::channel();
        let told = || seen.try_iter().map(|e| if let LinkEvent::State(s) = e { s } else { panic!("{e:?}") }).collect::<Vec<_>>();
        let now = Instant::now();
        for (found, says) in [(false, LinkState::Searching), (true, LinkState::Connecting)] {
            let kept = Kept(Cell::new(Some(now + KEEP_PICTURE)));
            kept.check(now + Duration::from_secs(2), found, &events);
            assert!(kept.on() && told().is_empty());
            kept.check(now + KEEP_PICTURE, found, &events);
            kept.check(now + KEEP_PICTURE * 2, found, &events);
            assert!(!kept.on());
            assert_eq!(told(), [says], "said once");
        }
        Kept::default().check(now, true, &events);
        assert!(told().is_empty(), "not a handover");
    }

    #[test]
    fn a_reconnect_starts_from_the_last_rotation_of_that_phone() {
        let (events, seen) = std::sync::mpsc::channel();
        let told = || seen.try_iter().map(|e| if let LinkEvent::Rotation(r) = e { r } else { panic!("{e:?}") }).collect::<Vec<_>>();
        let mut prefs = Prefs::default();
        let first = prefs.start_rotation("A", &events);
        assert_eq!(told(), [0]);
        first.set(90);
        assert_eq!(prefs.start_rotation("A", &events).get(), 90);
        assert_eq!(told(), [90], "no turn to portrait and back");
        assert_eq!(prefs.start_rotation("B", &events).get(), 0, "another phone");
        assert_eq!(told(), [0]);
    }

    #[test]
    fn the_trust_question_comes_with_its_line_in_the_setup_list() {
        let (tx, rx) = std::sync::mpsc::channel();
        ask_for_trust(&tx);
        assert!(matches!(rx.try_recv(), Ok(LinkEvent::Need(Need::Trust))), "before the state");
        assert!(matches!(rx.try_recv(), Ok(LinkEvent::State(LinkState::Failed(t))) if t.contains("Tap Trust")));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn a_missing_phone_is_looked_for_every_second() {
        assert_eq!(retry(&Problem::NoPhone, 9), (Duration::from_secs(1), 0));
        assert_eq!(retry(&Problem::Failed(String::new()), 9), (Duration::from_secs(5), 10));
    }

    #[test]
    fn only_a_reported_backlight_off_counts_as_dark() {
        let s = |v: &str| plist::Value::String(v.into());
        let info = |d: Vec<plist::Value>| dict(&[("displays", plist::Value::Array(d))]);
        let off = dict(&[("backlightState", s("off"))]);
        let lit = dict(&[("backlightState", s("activeOn"))]);
        let tv = dict(&[("external", true.into()), ("backlightState", s("activeOn"))]);
        assert!(screen_dark(&info(vec![off.clone(), tv])));
        assert!(!screen_dark(&info(vec![off, lit])));
        assert!(!screen_dark(&info(vec![dict(&[])])));
        assert!(!screen_dark(&plist::Value::Boolean(true)));
        // Unknown is neither dark nor lit.
        assert!(screen_lit(&info(vec![dict(&[("backlightState", s("activeOn"))])])));
        assert!(!screen_lit(&info(vec![dict(&[])])));
        assert!(!screen_lit(&plist::Value::Boolean(true)));
    }

    #[test]
    fn a_click_on_a_dark_screen_wakes_it() {
        let touch = |phase| Input::Touch { phase, at: mirror_core::Point { x: 0, y: 0 }, second: None };
        let mut g = Gate::default();
        assert_eq!(g.pass(touch(Phase::Down), true), Some(Input::Button(Button::Home)));
        // Lit in the middle of that click: the rest of it is not a touch.
        assert_eq!(g.pass(touch(Phase::Move), false), None);
        assert_eq!(g.pass(touch(Phase::Up), false), None);
        assert_eq!(g.pass(touch(Phase::Down), true), None, "a double click is one Home press");
        assert_eq!(g.pass(Input::Rotate, true), Some(Input::Rotate));
    }

    #[test]
    fn a_finger_down_when_the_screen_goes_dark_is_lifted() {
        let touch = |phase| Input::Touch { phase, at: mirror_core::Point { x: 0, y: 0 }, second: None };
        let mut g = Gate::default();
        for (phase, dark) in [(Phase::Down, false), (Phase::Move, false), (Phase::Up, true)] {
            assert_eq!(g.pass(touch(phase), dark), Some(touch(phase)));
        }
        assert_eq!(g.pass(touch(Phase::Up), true), None);
    }

    #[test]
    fn settings_are_kept_and_other_input_is_not() {
        let mut p = Prefs::default();
        for i in [Input::SetDim(true), Input::SetLockOnExit(true)] {
            assert!(p.note(&i));
        }
        assert!(p.dim && p.lock);
        assert!(!p.note(&Input::Rotate));
    }

    #[test]
    fn mute_is_pressed_only_to_change_the_phone() {
        assert!(press_mute(true, false) && press_mute(false, true));
        assert!(!press_mute(true, true), "a second press would unmute");
        assert!(!press_mute(false, false), "closing must not mute an untouched phone");
    }

    #[test]
    fn the_mute_mark_stays_true_when_the_press_fails() {
        let folder = std::env::temp_dir().join(format!("iphone-mirror-mute-{}", std::process::id()));
        let mark = Mark::load(Some(&folder), "muted", "A");
        let on_disk = || Mark::load(Some(&folder), "muted", "A").get();
        let ok = || std::future::ready(Ok(()));
        let fails = || std::future::ready(Err(IdeviceError::Socket(std::io::ErrorKind::BrokenPipe.into())));
        let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        rt.block_on(async {
            let flip_mute = async |mark: &Mark, want, press| flip_mute(mark, want, None, press).await;
            assert!(flip_mute(&mark, true, fails()).await.is_err());
            assert!(!mark.get() && !on_disk(), "closing must not mute a phone that never was");
            assert!(flip_mute(&mark, true, ok()).await.unwrap());
            assert!(mark.get() && on_disk());
            assert!(!flip_mute(&mark, true, ok()).await.unwrap(), "already muted");
            assert!(flip_mute(&mark, false, fails()).await.is_err());
            assert!(mark.get() && on_disk(), "still muted: unmuted the next time");
            assert!(flip_mute(&mark, false, ok()).await.unwrap());
            assert!(!mark.get() && !on_disk());
            // Nowhere to remember it: the phone is left alone.
            let nowhere = Mark::default();
            assert!(!flip_mute(&nowhere, true, ok()).await.unwrap() && !nowhere.get());
        });
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn mute_is_not_pressed_without_the_time_to_let_go_of_it() {
        let folder = std::env::temp_dir().join(format!("squircast-mute-late-{}", std::process::id()));
        let load = || Mark::load(Some(&folder), "muted", "A");
        let mark = load();
        mark.set(true).unwrap();
        let presses = Cell::new(0);
        let unmute = |left: Duration| {
            let press = async {
                presses.set(presses.get() + 1);
                Ok(())
            };
            wait(flip_mute(&mark, false, Some(Instant::now() + left), press)).unwrap()
        };
        assert!(!unmute(Duration::from_millis(40)));
        assert!(presses.get() == 0 && mark.get() && load().get(), "undone on the next connection");
        assert!(unmute(Duration::from_secs(1)));
        assert!(presses.get() == 1 && !mark.get() && !load().get());
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn a_mute_mark_stuck_on_disk_is_cleared_without_another_press() {
        use std::os::windows::fs::OpenOptionsExt;
        let folder = std::env::temp_dir().join(format!("squircast-mute-stuck-{}", std::process::id()));
        let load = || Mark::load(Some(&folder), "muted", "A");
        let mark = load();
        mark.set(true).unwrap();
        let held = std::fs::OpenOptions::new().read(true).share_mode(1).open(folder.join("muted-A")).unwrap();
        assert!(wait(flip_mute(&mark, false, None, async { Ok(()) })).unwrap());
        assert!(load().get(), "the file is held");
        drop(held);
        assert!(!wait(flip_mute(&mark, false, None, async { panic!("a second press would mute it") })).unwrap());
        assert!(!load().get());
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn sleep_never_presses_mute() {
        assert!(!should_unmute(Leave { lock: false, undo: true, sleeping: true }));
        assert!(should_unmute(Leave { lock: false, undo: true, sleeping: false }));
    }

    #[test]
    fn lock_on_exit_needs_a_lit_screen() {
        for undo in [true, false] {
            assert!(should_lock(Leave { lock: true, undo, sleeping: false }, true));
            assert!(!should_lock(Leave { lock: true, undo, sleeping: false }, false));
            assert!(!should_lock(Leave { lock: false, undo, sleeping: false }, true));
        }
    }

    #[test]
    fn a_slow_brightness_restore_does_not_keep_the_phone_unlocked() {
        let time = |lock, sleeping| undo_time(Leave { lock, undo: true, sleeping }).as_millis();
        assert_eq!((time(true, true), time(true, false), time(false, true)), (1200, 2800, 3500));
        let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        let end = |by: Duration, takes: Duration| {
            let (mut sent, began) = (Vec::new(), Instant::now());
            let undo = async |sent: &mut Vec<&str>| {
                tokio::time::sleep(takes).await;
                sent.push("bright");
            };
            rt.block_on(undo_then_lock(&mut sent, || Some(began + by), undo, async |sent| sent.push("lock")));
            assert!(began.elapsed() < Duration::from_secs(5), "waited for the slow restore");
            sent
        };
        assert_eq!(end(Duration::from_millis(50), Duration::from_secs(10)), ["lock"]);
        assert_eq!(end(Duration::from_secs(3), Duration::from_millis(10)), ["bright", "lock"]);
    }

    #[test]
    fn turned_off_while_dimmed_the_brightness_comes_back_as_on_closing() {
        use crate::quiet::tests::{at, dimmed_from, fake};
        for end in [crate::inbox::Msg::Off(true), crate::inbox::Msg::Close] {
            wait(async {
                let (tx, rx) = unbounded_channel();
                let mut inbox = Inbox::new(rx, false);
                tx.send(end).unwrap();
                assert_eq!(inbox.recv().await, None);
                let (leave, by) = leaving(true, &inbox, Instant::now());
                assert!(should_unmute(leave) && should_lock(leave, true));
                let (mut phone, dimmer) = (fake(Some(0.0)), dimmed_from(0.59, true));
                phone.slow = Duration::from_millis(100);
                let undo = async |p: &mut _| quiet::restore(p, &dimmer, || Some(by)).await.unwrap();
                let mut locked = false;
                undo_then_lock(&mut phone, || Some(by), undo, async |p| locked = at(p, 0.59)).await;
                assert!(locked, "bright before the phone is locked");
                assert!(!dimmer.dimmed.get(), "no mark left for the next session");
            });
        }
    }

    /// A phone whose Mute key only flips it, and what the app keeps about it.
    struct Handset {
        muted: bool,
        mute_presses: u32,
        screen: quiet::tests::Fake,
        dimmer: Dimmer,
        prefs: Prefs,
    }

    impl Handset {
        /// As it is while mirrored: muted, and dimmed from 0.59.
        fn mirrored(folder: &std::path::Path) -> Self {
            let mute = Mark::load(Some(folder), "muted", "A");
            mute.set(true).unwrap();
            let dimmer = quiet::tests::dimmed_from(0.59, true);
            let mut prefs = Prefs { silent: true, dim: true, ..Prefs::default() };
            (prefs.marks.muted, prefs.marks.dimmed) = (Rc::new(mute), dimmer.dimmed.clone());
            Self { muted: true, mute_presses: 0, screen: quiet::tests::fake(Some(0.0)), dimmer, prefs }
        }

        async fn set_silent(&mut self, want: bool) {
            let press = async {
                self.muted = !self.muted;
                self.mute_presses += 1;
                Ok(())
            };
            flip_mute(&self.prefs.marks.muted, want, None, press).await.unwrap();
        }

        async fn brighten(&mut self) {
            quiet::restore(&mut self.screen, &self.dimmer, || None).await.unwrap();
        }

        fn untouched(&self) -> bool {
            self.muted && self.prefs.marks.muted.get() && self.mute_presses == 0 && self.dimmer.dimmed.get() && self.screen.presses == 0
        }

        /// Undone, and known to be.
        fn given_back(&self) -> bool {
            !self.muted && !self.prefs.marks.muted.get() && !self.dimmer.dimmed.get() && quiet::tests::at(&self.screen, 0.59)
        }

        /// A session ends the way `end` asks for.
        async fn end(&mut self, inbox: &mut Inbox, tx: &UnboundedSender<crate::inbox::Msg>, end: crate::inbox::Msg) {
            tx.send(end).unwrap();
            assert_eq!(inbox.recv().await, None);
            let (leave, _) = leaving(false, inbox, Instant::now());
            undo_changes(self, || Some(leave), async |p| p.set_silent(false).await, async |p| p.brighten().await).await;
        }

        /// The next session, with another `Dimmer` for the same mark, shows its first picture.
        async fn first_picture(&mut self) {
            self.dimmer = Dimmer { dimmed: self.prefs.marks.dimmed.clone(), ..Dimmer::default() };
            for i in self.prefs.for_first_picture().collect::<Vec<_>>() {
                match i {
                    Input::SetSilent(want) => self.set_silent(want).await,
                    Input::SetDim(false) => self.brighten().await,
                    Input::SetDim(true) => {
                        // As `keep_dim` does.
                        self.dimmer.here.set(true);
                        self.dimmer.dimmed.set_from(self.screen.level).unwrap_or_default();
                        self.screen.level = Some(0.0);
                    }
                    other => panic!("{other:?}"),
                }
            }
        }
    }

    fn mark_folder(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("iphone-mirror-{name}-{}", std::process::id()))
    }

    #[test]
    fn locking_gives_the_phone_back_and_unlocking_silences_and_dims_it_again() {
        use crate::inbox::Msg;
        let folder = mark_folder("lock");
        wait(async {
            let (tx, rx) = unbounded_channel();
            let (mut inbox, mut phone) = (Inbox::new(rx, false), Handset::mirrored(&folder));
            for n in 0..3 {
                phone.end(&mut inbox, &tx, Msg::Off(true)).await;
                assert!(phone.given_back() && phone.mute_presses == 2 * n + 1, "usable while the PC is locked");
                tx.send(Msg::Off(false)).unwrap();
                assert!(!inbox.wake(|_| {}).await && !inbox.paused());
                phone.first_picture().await;
                assert!(phone.muted && phone.prefs.marks.muted.get() && phone.mute_presses == 2 * n + 2, "pressed once");
                assert!(phone.prefs.marks.dimmed.get() && phone.screen.level == Some(0.0));
            }
        });
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn sleep_leaves_sound_and_brightness_to_the_next_session() {
        use crate::inbox::Msg;
        let folder = mark_folder("sleep");
        wait(async {
            let (tx, rx) = unbounded_channel();
            let (mut inbox, mut phone) = (Inbox::new(rx, false), Handset::mirrored(&folder));
            for _ in 0..3 {
                phone.end(&mut inbox, &tx, Msg::Sleep(true)).await;
                assert!(phone.untouched(), "nothing is pressed into a connection that may be dying");
                tx.send(Msg::Sleep(false)).unwrap();
                assert!(!inbox.wake(|_| {}).await && !inbox.paused());
                phone.first_picture().await;
                assert!(phone.untouched(), "as before, and not flipped");
                assert_eq!(phone.prefs.marks.dimmed.before(), Some(0.59));
            }
            phone.end(&mut inbox, &tx, Msg::Sleep(true)).await;
            (phone.prefs.silent, phone.prefs.dim) = (false, false);
            phone.first_picture().await;
            assert!(phone.given_back() && phone.mute_presses == 1, "switched off meanwhile: undone now");
        });
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn closing_gives_sound_and_brightness_back() {
        let folder = mark_folder("close");
        wait(async {
            let (tx, rx) = unbounded_channel();
            let (mut inbox, mut phone) = (Inbox::new(rx, false), Handset::mirrored(&folder));
            phone.end(&mut inbox, &tx, crate::inbox::Msg::Close).await;
            assert!(phone.given_back() && phone.mute_presses == 1);
        });
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn a_sleep_right_after_turning_off_leaves_less_time() {
        use crate::inbox::Msg;
        // What the input task finds when it starts to undo, and when it ends.
        let run = |queued: Vec<Msg>, later: Option<Msg>, had: Duration| {
            wait(tokio::task::LocalSet::new().run_until(async move {
                let (tx, rx) = unbounded_channel();
                let mut inbox = Inbox::new(rx, false);
                queued.into_iter().for_each(|m| tx.send(m).unwrap());
                assert_eq!(inbox.recv().await, None);
                let began = Instant::now();
                let leave = Rc::new(Cell::new(Some((Leave { lock: true, undo: true, sleeping: false }, began + had))));
                let (seen, told) = (Rc::new(Cell::new(None)), leave.clone());
                let mut controls = tokio::task::spawn_local({
                    let seen = seen.clone();
                    async move {
                        let first = told.get().unwrap().0.sleeping;
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        if let Some(m) = later {
                            tx.send(m).unwrap();
                        }
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        let (end, by) = told.get().unwrap();
                        assert!(end.lock && end.undo);
                        seen.set(Some((first, end.sleeping, by - began)));
                    }
                });
                let_go(&mut controls, &mut inbox, &leave, Duration::from_secs(5)).await;
                assert!(inbox.paused());
                seen.get().unwrap()
            }))
        };
        let long = undo_time(Leave { lock: true, undo: true, sleeping: false });
        let short = |d: Duration| d < Duration::from_millis(BEFORE_SLEEP);
        let (first, last, by) = run(vec![Msg::Off(true), Msg::Sleep(true)], None, long);
        assert!(first && last && short(by), "known before anything is undone: {by:?}");
        let (first, last, by) = run(vec![Msg::Off(true)], Some(Msg::Sleep(true)), long);
        assert!(!first && last && short(by), "while undoing: {by:?}");
        assert_eq!(run(vec![Msg::Off(true), Msg::Off(false)], None, long), (false, false, long), "unlocked at once");
        let little = Duration::from_millis(300);
        assert_eq!(run(vec![Msg::Off(true)], Some(Msg::Sleep(true)), little), (false, true, little), "never more time");
    }

    #[test]
    fn an_input_task_that_hangs_is_given_up_on_after_a_quick_off_and_on() {
        use crate::inbox::Msg;
        wait(tokio::task::LocalSet::new().run_until(async {
            let (tx, rx) = unbounded_channel();
            let mut inbox = Inbox::new(rx, false);
            for m in [Msg::Off(true), Msg::Off(false), Msg::Input(Input::Rotate)] {
                tx.send(m).unwrap();
            }
            assert_eq!(inbox.recv().await, None);
            let leave = Cell::new(Some(leaving(false, &inbox, Instant::now())));
            let mut controls = tokio::task::spawn_local(std::future::pending());
            let_go(&mut controls, &mut inbox, &leave, Duration::from_millis(50)).await;
            assert!(controls.await.unwrap_err().is_cancelled());
            assert!(!inbox.wake(|_| {}).await);
            assert_eq!(inbox.recv().await, Some(Input::Rotate), "the next session runs");
        }));
    }

    #[test]
    fn turned_off_no_phone_is_looked_for() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let (tx, rx) = unbounded_channel();
        let ((events, seen), (parked_tx, parked)) = (std::sync::mpsc::channel(), std::sync::mpsc::channel());
        let close = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            tx.send(crate::inbox::Msg::Close).unwrap();
        });
        rt.block_on(run(events, Inbox::new(rx, true), parked_tx, false));
        close.join().unwrap();
        assert!(parked.try_recv().is_ok());
        let states: Vec<LinkEvent> = seen.try_iter().collect();
        assert!(states.iter().all(|e| matches!(e, LinkEvent::State(LinkState::Searching))), "{states:?}");
    }

    #[test]
    fn backoff_grows_and_is_capped() {
        assert_eq!([0, 1, 2, 3, 4, 99].map(|n| backoff(n).as_secs()), [1, 2, 4, 5, 5, 5]);
        assert_eq!(major("27.2.1"), 27);
    }
}
