//! The phone side of iPhone mirroring: find the iPhone, open the CoreDevice tunnel, receive
//! its screen and sound, send input back. See THIRD_PARTY.md for what was ported.

mod clipboard;
mod control;
mod ddi;
mod delay;
mod device;
mod files;
mod hevc;
#[cfg(test)]
mod identity;
mod inbox;
mod marks;
mod net;
mod offer;
mod quiet;
mod session;
mod sps;
mod wifi;

use inbox::{Inbox, Msg};
use mirror_core::{Input, LinkEvent, LinkState};
use std::sync::mpsc;
use std::time::Duration;
use tokio::sync::mpsc::{UnboundedSender, WeakUnboundedSender, unbounded_channel};

/// Handle to the phone session running on its own thread. Dropping `input` ends the session.
pub struct Link {
    pub events: mpsc::Receiver<LinkEvent>,
    pub input: Box<dyn Fn(Input) + Send>,
    pub control: Control,
}

/// Ends or suspends the session from outside the input queue. `sleep` and `close` wait until the
/// phone has been told, but not for long; with `close` it has its brightness and sound back by then.
pub struct Control {
    input: WeakUnboundedSender<Msg>,
    parked: mpsc::Receiver<()>,
    done: mpsc::Receiver<()>,
}

impl Control {
    fn tell(&self, m: Msg) -> bool {
        self.input.upgrade().is_some_and(|tx| tx.send(m).is_ok())
    }

    /// The PC goes to sleep: Windows gives an app about two seconds.
    pub fn sleep(&self) {
        while self.parked.try_recv().is_ok() {}
        if self.tell(Msg::Sleep(true)) {
            let _ = self.parked.recv_timeout(Duration::from_millis(1900));
        }
    }

    pub fn wake(&self) {
        self.tell(Msg::Sleep(false));
    }

    /// Off ends the session as closing does and looks for no phone until on again. Does not wait.
    pub fn turn(&self, on: bool) {
        self.tell(Msg::Off(!on));
    }

    /// Call before the process exits (usually under 3 s).
    pub fn close(&self, longest: Duration) {
        self.tell(Msg::Close);
        let _ = self.done.recv_timeout(longest);
    }
}

/// Ring for every TLS connection in the process (the phone's and the image download).
// rustls marks ring deprecated (no post-quantum); it is what this project uses.
#[allow(deprecated)]
fn use_ring() {
    // Fails only if a provider is already installed, which is fine.
    let _ = rustls::crypto::ring::default_provider().install_default();
}

/// Files have their own queue: they are accepted while the screen is not connected.
fn route(input: &UnboundedSender<Msg>, files: &UnboundedSender<std::path::PathBuf>, i: Input) {
    match i {
        Input::SendFile(path) => {
            let _ = files.send(path);
        }
        other => {
            let _ = input.send(Msg::Input(other));
        }
    }
}

/// `off`: turned off from the start, so no phone is looked for until `Control::turn`.
/// `h264`: ask the phone for H.264, for a PC that cannot decode HEVC.
pub fn start(off: bool, h264: bool) -> Link {
    use_ring();
    let (event_tx, events) = mpsc::channel();
    let (input_tx, input_rx) = unbounded_channel();
    let (files_tx, files_rx) = unbounded_channel();
    let (done_tx, done) = mpsc::channel::<()>();
    let (parked_tx, parked) = mpsc::channel::<()>();
    let control = Control { input: input_tx.downgrade(), parked, done };
    let thread_events = event_tx.clone();
    // The idevice futures are not `Send`: one thread, a single-threaded runtime and a LocalSet.
    // Windows gives threads 2 MB; the connect futures overflow that.
    let spawned = std::thread::Builder::new().name("iphone-link".into()).stack_size(16 << 20).spawn(move || {
        match tokio::runtime::Builder::new_current_thread().enable_all().build() {
            Ok(rt) => {
                tokio::task::LocalSet::new().block_on(&rt, async {
                    let files = tokio::task::spawn_local(files::run(thread_events.clone(), files_rx));
                    session::run(thread_events, Inbox::new(input_rx, off), parked_tx, h264).await;
                    // Give a transfer in progress the time to remove its partial file.
                    let _ = tokio::time::timeout(Duration::from_millis(500), files).await;
                });
                let _ = done_tx.send(());
                // A download still running must not hold up the exit.
                rt.shutdown_background();
            }
            Err(e) => {
                let _ = thread_events.send(LinkEvent::State(LinkState::Failed(format!("Could not start the phone connection: {e}"))));
            }
        }
    });
    if let Err(e) = spawned {
        let _ = event_tx.send(LinkEvent::State(LinkState::Failed(format!("Could not start the phone connection: {e}"))));
    }
    Link { events, input: Box::new(move |i| route(&input_tx, &files_tx, i)), control }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_have_their_own_queue() {
        let (input_tx, mut input_rx) = unbounded_channel();
        let (files_tx, mut files_rx) = unbounded_channel();
        route(&input_tx, &files_tx, Input::SendFile("a.txt".into()));
        route(&input_tx, &files_tx, Input::Rotate);
        assert_eq!(files_rx.try_recv().ok(), Some("a.txt".into()));
        assert_eq!(input_rx.try_recv().ok(), Some(Msg::Input(Input::Rotate)));
    }

    #[test]
    fn sleep_waits_for_the_session_to_end_and_close_ends_it_while_input_is_held() {
        let (input, mut rx) = unbounded_channel();
        let ((parked_tx, parked), (done_tx, done)) = (mpsc::channel(), mpsc::channel());
        let control = Control { input: input.downgrade(), parked, done };
        let session = std::thread::spawn(move || {
            let mut seen = Vec::new();
            while let Some(m) = rx.blocking_recv() {
                match m {
                    Msg::Sleep(true) => parked_tx.send(()).unwrap(),
                    Msg::Close => done_tx.send(()).unwrap(),
                    _ => {}
                }
                let end = m == Msg::Close;
                seen.push(m);
                if end {
                    break;
                }
            }
            seen
        });
        let began = std::time::Instant::now();
        control.sleep();
        control.wake();
        control.close(Duration::from_secs(5));
        assert!(began.elapsed() < Duration::from_secs(1), "answered, not timed out");
        assert_eq!(session.join().unwrap(), [Msg::Sleep(true), Msg::Sleep(false), Msg::Close]);
        drop(input);
        control.sleep();
    }

    #[test]
    fn turning_off_and_on_reaches_the_session() {
        let (input, mut rx) = unbounded_channel();
        let ((_parked_tx, parked), (_done_tx, done)) = (mpsc::channel(), mpsc::channel());
        let control = Control { input: input.downgrade(), parked, done };
        control.turn(false);
        control.turn(true);
        assert_eq!((rx.try_recv().ok(), rx.try_recv().ok()), (Some(Msg::Off(true)), Some(Msg::Off(false))));
    }

    #[test]
    fn tls_has_a_provider() {
        super::use_ring();
        assert!(rustls::crypto::CryptoProvider::get_default().is_some());
        // Panics if ureq cannot build its TLS setup.
        let _ = ureq::get("https://localhost:1/").call();
    }
}
