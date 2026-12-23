//! The session's side of the input queue. Closing the app and the PC going to sleep both end the
//! session the same careful way; after a sleep it starts again.

use mirror_core::Input;
use std::time::Duration;
use tokio::sync::mpsc::UnboundedReceiver;

#[derive(Debug, PartialEq, Eq)]
pub enum Msg {
    Input(Input),
    /// The PC goes to sleep (true) or woke up.
    Sleep(bool),
    /// Turned off (true) or on again from the tray.
    Off(bool),
    /// The app ends, also while something still holds the sending side.
    Close,
}

/// Windows always says that it woke up. Should that message be missed, look for the phone anyway.
const OVERSLEPT: Duration = Duration::from_secs(60);

pub struct Inbox {
    rx: UnboundedReceiver<Msg>,
    asleep: bool,
    closed: bool,
    off: bool,
}

impl Inbox {
    pub fn new(rx: UnboundedReceiver<Msg>, off: bool) -> Self {
        Self { rx, asleep: false, closed: false, off }
    }

    fn take(&mut self, m: Option<Msg>) -> Option<Input> {
        match m {
            Some(Msg::Input(i)) => return Some(i),
            Some(Msg::Sleep(on)) => self.asleep = on,
            Some(Msg::Off(off)) => {
                self.off = off;
                // Turned on by a click: the PC is awake, whatever was missed.
                self.asleep &= off;
            }
            Some(Msg::Close) | None => self.closed = true,
        }
        None
    }

    /// No session may run: the PC sleeps or the app is turned off.
    pub fn paused(&self) -> bool {
        self.asleep || self.off
    }

    /// `None` from the moment the session has to end. Safe to use in `select!`.
    pub async fn recv(&mut self) -> Option<Input> {
        loop {
            if self.paused() || self.closed {
                return None;
            }
            let m = self.rx.recv().await;
            if let Some(i) = self.take(m) {
                return Some(i);
            }
        }
    }

    pub fn asleep(&self) -> bool {
        self.asleep
    }

    pub fn closed(&self) -> bool {
        self.closed
    }

    /// Returns false when a session may run again or the app ends; other input goes to `note`.
    /// True: the PC is about to sleep while nothing runs, which has to be answered; call again.
    pub async fn wake(&mut self, mut note: impl FnMut(Input)) -> bool {
        while self.paused() && !self.closed {
            // Turned off stays off, however long.
            let m = if self.off {
                self.rx.recv().await
            } else {
                match tokio::time::timeout(OVERSLEPT, self.rx.recv()).await {
                    Ok(m) => m,
                    Err(_) => {
                        self.asleep = false;
                        continue;
                    }
                }
            };
            let sleeps = m == Some(Msg::Sleep(true));
            if let Some(i) = self.take(m) {
                note(i);
            }
            if sleeps {
                return true;
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc::unbounded_channel;

    #[test]
    fn sleep_ends_the_session_and_waking_starts_the_next() {
        tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap().block_on(async {
            let (tx, rx) = unbounded_channel();
            let mut inbox = Inbox::new(rx, false);
            for m in [Msg::Input(Input::Rotate), Msg::Sleep(true), Msg::Input(Input::SetDim(true)), Msg::Sleep(false), Msg::Input(Input::Rotate)] {
                tx.send(m).unwrap();
            }
            assert_eq!(inbox.recv().await, Some(Input::Rotate));
            assert_eq!(inbox.recv().await, None);
            assert_eq!(inbox.recv().await, None, "stays ended until the PC wakes");
            assert!(inbox.asleep() && !inbox.closed());
            let mut noted = Vec::new();
            assert!(!inbox.wake(|i| noted.push(i)).await);
            assert_eq!(noted, [Input::SetDim(true)], "a setting changed meanwhile is kept");
            assert_eq!(inbox.recv().await, Some(Input::Rotate));
            // Closed although `tx` is still held.
            tx.send(Msg::Close).unwrap();
            assert_eq!(inbox.recv().await, None);
            assert!(inbox.closed());
        });
    }

    #[test]
    fn turned_off_stays_off_until_turned_on() {
        tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap().block_on(async {
            let (tx, rx) = unbounded_channel();
            let mut inbox = Inbox::new(rx, false);
            tx.send(Msg::Off(true)).unwrap();
            assert_eq!(inbox.recv().await, None);
            assert!(inbox.paused() && !inbox.asleep() && !inbox.closed());
            // The PC sleeps and wakes meanwhile: the sleep is answered, and it stays off.
            for m in [Msg::Sleep(true), Msg::Input(Input::SetDim(true)), Msg::Sleep(false)] {
                tx.send(m).unwrap();
            }
            let mut noted = Vec::new();
            assert!(inbox.wake(|i| noted.push(i)).await);
            assert!(tokio::time::timeout(Duration::from_millis(50), inbox.wake(|i| noted.push(i))).await.is_err());
            assert_eq!(noted, [Input::SetDim(true)]);
            tx.send(Msg::Off(false)).unwrap();
            assert!(!inbox.wake(|_| {}).await);
            assert!(!inbox.paused());
        });
    }
}
