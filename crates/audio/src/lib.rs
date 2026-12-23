mod decode;
mod jitter;
mod wasapi;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{RecvTimeoutError, SyncSender, sync_channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Units waiting for the audio thread (10 ms each). More than this means it has stalled.
const QUEUE: usize = 32;
/// Without sound for this long the output device is released.
const IDLE: Duration = Duration::from_secs(5);

/// Decodes the phone's AAC-ELD sound and plays it on the default output.
pub struct Player {
    tx: Option<SyncSender<Vec<u8>>>,
    muted: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Player {
    /// A missing output device is not an error: the thread keeps trying to open one.
    pub fn new() -> anyhow::Result<Self> {
        let mut decoder = decode::Decoder::new()?;
        let (tx, rx) = sync_channel::<Vec<u8>>(QUEUE);
        let muted = Arc::new(AtomicBool::new(false));
        let m = muted.clone();
        let thread = std::thread::Builder::new().name("mirror-audio".into()).spawn(move || {
            let mut jitter = jitter::Jitter::new();
            let mut output = wasapi::Output::new();
            let mut last: Option<Instant> = None;
            loop {
                let idle = last.is_none_or(|t| t.elapsed() > IDLE);
                if idle {
                    output.rest();
                    jitter.clear();
                }
                // Feeds the device every 5 ms; asleep while there is nothing to play.
                match rx.recv_timeout(if idle { Duration::from_secs(3600) } else { Duration::from_millis(5) }) {
                    Ok(unit) => {
                        last = Some(Instant::now());
                        for unit in std::iter::once(unit).chain(rx.try_iter()) {
                            if let Some(pcm) = decoder.decode(&unit) {
                                jitter.push(pcm);
                            }
                        }
                    }
                    Err(RecvTimeoutError::Timeout) if idle => continue,
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
                output.feed(&mut jitter, m.load(Ordering::Relaxed));
            }
        })?;
        Ok(Self { tx: Some(tx), muted, thread: Some(thread) })
    }

    /// One raw AAC-ELD access unit. Must not block.
    pub fn push(&mut self, unit: &[u8]) {
        if let Some(tx) = &self.tx {
            // A full queue drops the unit rather than stalling the caller.
            let _ = tx.try_send(unit.to_vec());
        }
    }

    pub fn set_muted(&mut self, muted: bool) {
        self.muted.store(muted, Ordering::Relaxed);
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.tx = None; // ends the thread's loop
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}
