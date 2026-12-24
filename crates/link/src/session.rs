//! One mirroring session (tunnel, display streams, HID, feedback) and the reconnect loop.
//! Ported from iDevBench `standalone/src/screen/session.rs` (MIT, see THIRD_PARTY.md).

use crate::control::{self, Planner, Step};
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
        build_frame_ack, build_keyframe_request, build_liveness, build_screen_audio_offer, build_screen_video_offer,
        build_start_audio_parameters, build_start_video_parameters, is_rtcp,
    },
    core_device_proxy::CoreDeviceProxy,
    lockdown::LockdownClient,
    provider::{IdeviceProvider, RsdProvider},
    rsd::RsdHandshake,
    tcp::handle::AdapterHandle,
};
use mirror_core::{Button, Input, LinkEvent, LinkState, Need, Phase};
use std::cell::Cell;
use std::collections::VecDeque;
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
async fn within<T, E>(secs: u64, call: impl std::future::Future<Output = Result<T, E>>) -> Result<T, Problem>
where
    Problem: From<E>,
{
    match tokio::time::timeout(Duration::from_secs(secs), call).await {
        Ok(r) => Ok(r?),
        Err(_) => Err("Your iPhone did not answer. Unlock it and keep it nearby.".to_string().into()),
    }
}

/// How a session ended without a failure.
#[derive(Debug, PartialEq, Eq)]
enum End {
    /// The app ends, is turned off, or the PC goes to sleep.
    Closed,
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
}

impl Prefs {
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
}

/// Connects again and again until the `Link` is dropped. `parked` hears when a session has ended
/// because the PC goes to sleep.
pub async fn run(events: Events, mut input: Inbox, parked: Sender<()>, h264: bool) {
    let started = Instant::now();
    let mut failures = 0;
    let mut shown = LinkState::Searching;
    state(&events, shown.clone());
    let mut prefs = Prefs { h264, ..Prefs::default() };
    loop {
        if input.paused() {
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
        let (mut replaced, mut streamed) = (false, false);
        // A retry keeps the failure text on screen instead of flashing "Connecting".
        let quiet = matches!(shown, LinkState::Failed(_));
        let problem = match caught(session(&events, &mut input, &mut prefs, started, quiet, &mut replaced, &mut streamed)).await {
            Ok(End::Closed) => continue,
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
        let wait = tokio::time::sleep(pause);
        tokio::pin!(wait);
        loop {
            tokio::select! {
                _ = &mut wait => break,
                // Input for a phone that is gone is thrown away, not replayed later.
                i = input.recv() => match i {
                    None => break,
                    Some(i) => { prefs.note(&i); }
                },
            }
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

async fn connect(events: &Events, phone: &device::Phone, starting: &Cell<bool>, h264: bool) -> Result<Live, Problem> {
    within(60, async { Ok::<_, Problem>(device::ensure_paired(phone).await) }).await??;
    let provider = &*phone.provider;
    let pairing = within(10, provider.get_pairing_file()).await?;
    let mut ld = within(10, LockdownClient::connect(provider)).await?;
    within(10, ld.start_session(&pairing)).await?;
    let version = within(10, ld.get_value(Some("ProductVersion"), None)).await?;
    let version = version.as_string().unwrap_or_default().to_string();
    // For reports from other PCs: the model and system, never the name.
    let model = within(10, ld.get_value(Some("ProductType"), None)).await.ok();
    eprintln!("link: {} with iOS {version}", model.as_ref().and_then(|m| m.as_string()).unwrap_or("unknown model"));
    if let Ok(name) = within(10, ld.get_value(Some("DeviceName"), None)).await
        && let Some(name) = name.as_string().map(String::from) {
        let _ = events.send(LinkEvent::DeviceName(name));
    }
    drop(ld);
    if major(&version) < 27 {
        return Err(Problem::Blocked(Need::Ios, format!("Mirroring needs iOS 27 or newer. This iPhone has iOS {version}.")));
    }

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
        within(900, ddi::ensure(&mut adapter, &mut hs, first)).await.map_err(|p| match p {
            Problem::Failed(why) => Problem::Blocked(Need::Image, why),
            other => other,
        })?;
        // A fresh handshake lists the services the image added.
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
    starting.set(true);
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
    quiet: bool,
    replaced: &mut bool,
    streamed: &mut bool,
) -> Result<End, Problem> {
    let starting = Cell::new(false);
    let mut beat = None;
    let mut found = None;
    let mut wifi = false;
    let h264 = prefs.h264;
    let mut live = {
        let setup = async {
            let mut provider = within(30, async { Ok::<_, Problem>(device::find().await) }).await??;
            if !quiet {
                state(events, LinkState::Connecting);
                *replaced = true;
            }
            if let Some(other) = provider.beat.take() {
                wifi = true;
                beat = Some(Beat(tokio::task::spawn_local(device::heartbeat(other))));
            }
            found = Some(provider.udid.clone());
            connect(events, &provider, &starting, h264).await
        };
        tokio::pin!(setup);
        loop {
            tokio::select! {
                r = &mut setup => break r?,
                i = input.recv() => match i {
                    None => {
                        if !starting.get() {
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
        }
    };

    if let Some(udid) = found {
        // Connected once: this is the phone to look for on Wi-Fi.
        crate::wifi::remember(&udid, None);
        prefs.marks.follow(&udid);
    }
    let _ = events.send(LinkEvent::Via { wifi, h264 });
    let rotation = Rc::new(Cell::new(0u16));
    let dark = Rc::new(Cell::new(false));
    let lit = Rc::new(Cell::new(false));
    let _ = events.send(LinkEvent::Rotation(0));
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
    tasks.0.push(tokio::task::spawn_local(follow_display(events.clone(), rotation, dark.clone(), lit, adapter.clone(), hs.clone())));
    tasks.0.push(tokio::task::spawn_local(quiet::keep_dim(dimmer, dark.clone(), adapter.clone(), hs.clone())));
    if let Ok(watcher) = within(5, Pasteboard::connect_rsd(adapter, hs)).await {
        let watch = clipboard::watch(watcher, adapter.clone(), hs.clone(), controls.pasted.clone(), events.clone());
        tasks.0.push(tokio::task::spawn_local(watch));
    }
    let mut controls = tokio::task::spawn_local(controls.run(input_rx));

    let result = receive(events, input, prefs, &input_tx, &live, &dark, started, replaced, streamed).await;
    *replaced |= *streamed;
    // Let queued input reach the phone first, so no finger or key stays held down.
    // On a clean end the brightness is restored too, and on exit the phone locked if asked.
    leave.set(match result {
        Ok(End::Closed) => Some(Leave { lock: prefs.lock, sleeping: input.asleep() }),
        Err(_) => None,
    });
    let busy = leave.get().is_some_and(|l| l.lock || prefs.marks.dimmed.get() || prefs.marks.muted.get() || prefs.dim);
    drop(input_tx);
    let wait = Duration::from_millis(if busy { 3500 } else { 500 });
    if tokio::time::timeout(wait, &mut controls).await.is_err() {
        controls.abort();
    }
    drop(tasks);
    stop_streams(&mut live.adapter, &mut live.hs).await;
    result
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
                v_seq.add(p.sequence_number);
                for au in depack.push(p.sequence_number, p.timestamp, p.marker, p.payload) {
                    if au.key {
                        (requests, want_key) = (0, false);
                    }
                    if !*streamed {
                        *streamed = true;
                        state(events, LinkState::Streaming);
                        // Also undone again if that was asked for while disconnected.
                        if prefs.silent || prefs.marks.muted.get() {
                            let _ = input_tx.send(Input::SetSilent(prefs.silent));
                        }
                        if prefs.dim || prefs.marks.dimmed.get() {
                            let _ = input_tx.send(Input::SetDim(prefs.dim));
                        }
                    }
                    let pts_us = started.elapsed().as_micros() as u64;
                    let _ = events.send(LinkEvent::Video { data: au.data, keyframe: au.key, pts_us });
                    send(video, v_port, build_frame_ack(v_ours, au.rtp_ts)).await?;
                }
            }
            datagram = audio.recv() => {
                let datagram = datagram.map_err(|_| lost())?;
                last_datagram = Instant::now();
                if is_rtcp(&datagram.data) { continue; }
                let Some(p) = RtpPacket::parse(&datagram.data) else { continue };
                if a_seq.add(p.sequence_number) && !p.payload.is_empty() {
                    let _ = events.send(LinkEvent::Audio(p.payload.to_vec()));
                }
            }
            _ = tick.tick() => {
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

/// Presses the Mute key down with `press` and keeps the mark true to it, whatever fails.
async fn flip_mute(mark: &Mark, want: bool, press: impl Future<Output = Result<(), IdeviceError>>) -> Result<bool, IdeviceError> {
    if !press_mute(want, mark.get()) {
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
    pressed.map(|()| true)
}

/// What to do once the queued input is through, on a clean end.
#[derive(Clone, Copy)]
struct Leave {
    lock: bool,
    /// The PC is going to sleep, not closing the app.
    sleeping: bool,
}

/// Going to sleep, the connection may already be dying: a Mute press then may or may not arrive, and
/// the Mute key only flips. So the phone stays muted until the app is really closed.
fn should_unmute(leave: Leave) -> bool {
    !leave.sleeping
}

/// A Lock press on a dark phone would wake it: only when the screen is known to be lit.
fn should_lock(leave: Leave, lit: bool) -> bool {
    leave.lock && lit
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
    leave: Rc<Cell<Option<Leave>>>,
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
        if flip_mute(&self.muted, want, i.send_button(page.into(), usage.into(), ButtonState::Down)).await? {
            tokio::time::sleep(Duration::from_millis(hold)).await;
            i.send_button(page.into(), usage.into(), ButtonState::Up).await?;
        }
        Ok(())
    }

    async fn finish(&mut self, planner: &mut Planner) {
        let Some(leave) = self.leave.get() else { return };
        // Before locking: the phone gets its sound back.
        if should_unmute(leave)
            && let Err(e) = self.set_silent(false).await
        {
            eprintln!("link: not unmuted: {e}");
        }
        if self.dimmer.dimmed.get()
            && let Err(e) = self.apply(&Input::SetDim(false), planner).await
        {
            eprintln!("link: brightness not restored: {e}");
        }
        if leave.lock {
            eprintln!("link: closing, lock asked, screen known lit: {}", self.lit.get());
        }
        if should_lock(leave, self.lit.get()) {
            match self.apply(&Input::Button(Button::Lock), planner).await {
                Ok(()) => eprintln!("link: lock button sent (input service: {})", self.indigo.is_some()),
                Err(e) => eprintln!("link: not locked: {e}"),
            }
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
                self.dimmer.release().await;
                // Nothing to undo if we never dimmed.
                if self.indigo.is_none() || !self.dimmer.dimmed.get() {
                    return Ok(());
                }
                if let Some(before) = self.dimmer.dimmed.before()
                    && let Some(i) = self.indigo.as_mut()
                    && quiet::restore(i, &mut self.adapter, &mut self.hs, before).await?
                {
                    self.dimmer.mark(false);
                    return Ok(());
                }
                // Read now: iOS or a hand on the phone may have changed it since.
                let now = quiet::level_now(&mut self.adapter, &mut self.hs).await;
                if quiet::still_dim(now.or(self.dimmer.level.get())) { control::undim() } else { Vec::new() }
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
        match input {
            Input::SetDim(false) => self.dimmer.mark(false),
            // The screen is going off: do not press Lock again before it says so.
            Input::Button(Button::Lock) => self.lit.set(false),
            _ => {}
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
    fn sleep_never_presses_mute() {
        assert!(!should_unmute(Leave { lock: false, sleeping: true }));
        assert!(should_unmute(Leave { lock: false, sleeping: false }));
    }

    #[test]
    fn lock_on_exit_needs_a_lit_screen() {
        assert!(should_lock(Leave { lock: true, sleeping: false }, true));
        assert!(!should_lock(Leave { lock: true, sleeping: false }, false));
        assert!(!should_lock(Leave { lock: false, sleeping: false }, true));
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
