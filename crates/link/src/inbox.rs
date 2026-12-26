//! The session's side of the input queue. Closing the app and the PC going to sleep both end the
//! session the same careful way; after a sleep it starts again.

use mirror_core::Input;
use std::collections::VecDeque;
use std::time::Duration;
use tokio::sync::mpsc::UnboundedReceiver;

#[derive(Debug, PartialEq, Eq)]
pub enum Msg {
    Input(Input),
    /// The PC goes to sleep (true) or woke up.
    Sleep(bool),
    /// Turned off (true) or on again: from the tray, or by locking the PC.
    Off(bool),
    /// The app ends, also while something still holds the sending side.
    Close,
}

/// Windows always says that it woke up. Should that message be missed, look for the phone anyway.
const OVERSLEPT: Duration = Duration::from_secs(60);

pub struct Inbox {
    rx: UnboundedReceiver<Msg>,
    /// Seen by `falls_asleep`, not yet handled.
    held: VecDeque<Msg>,
    asleep: bool,
    closed: bool,
    off: bool,
}

impl Inbox {
    pub fn new(rx: UnboundedReceiver<Msg>, off: bool) -> Self {
        Self { rx, held: VecDeque::new(), asleep: false, closed: false, off }
    }

    async fn next(&mut self) -> Option<Msg> {
        match self.held.pop_front() {
            Some(m) => Some(m),
            None => self.rx.recv().await,
        }
    }

    /// Returns once the PC goes to sleep, for a session that is ending already. Every message is
    /// still handled later, in order. Safe to use in `select!`.
    pub async fn falls_asleep(&mut self) {
        while !self.held.contains(&Msg::Sleep(true)) {
            match self.rx.recv().await {
                Some(m) => self.held.push_back(m),
                None => std::future::pending().await,
            }
        }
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

    /// The phone gets its brightness and sound back now: the app ends, is turned off or the PC is
    /// locked. After a sleep the next session carries on where this one stopped.
    pub fn gives_back(&self) -> bool {
        self.closed || self.off
    }

    /// `None` from the moment the session has to end. Safe to use in `select!`.
    pub async fn recv(&mut self) -> Option<Input> {
        loop {
            if self.paused() || self.closed {
                return None;
            }
            let m = self.next().await;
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
            // Turned off stays off, however long: unlike waking, turning on and unlocking are always told.
            let m = if self.off {
                self.next().await
            } else {
                match tokio::time::timeout(OVERSLEPT, self.next()).await {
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

    /// The clock is tokio's paused one: hours pass at once.
    fn wait<T>(f: impl Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread().enable_time().start_paused(true).build().unwrap().block_on(f)
    }

    #[test]
    fn turning_off_ends_and_restarts_a_session_as_sleep_does() {
        for (end, again) in [(Msg::Sleep(true), Msg::Sleep(false)), (Msg::Off(true), Msg::Off(false))] {
            wait(async {
                let (tx, rx) = unbounded_channel();
                let mut inbox = Inbox::new(rx, false);
                for m in [end, Msg::Input(Input::SetDim(true)), again, Msg::Input(Input::Rotate)] {
                    tx.send(m).unwrap();
                }
                assert_eq!(inbox.recv().await, None);
                assert!(inbox.paused() && !inbox.closed());
                assert_eq!(inbox.recv().await, None, "stays ended");
                let mut noted = Vec::new();
                assert!(!inbox.wake(|i| noted.push(i)).await);
                assert_eq!(noted, [Input::SetDim(true)]);
                assert!(!inbox.paused());
                assert_eq!(inbox.recv().await, Some(Input::Rotate));
            });
        }
    }

    #[test]
    fn only_a_missed_wake_up_ends_by_itself() {
        wait(async {
            let hours = Duration::from_secs(8 * 3600);
            let (tx, rx) = unbounded_channel();
            let mut inbox = Inbox::new(rx, false);
            tx.send(Msg::Sleep(true)).unwrap();
            assert_eq!(inbox.recv().await, None);
            assert_eq!(tokio::time::timeout(hours, inbox.wake(|_| {})).await, Ok(false));
            tx.send(Msg::Off(true)).unwrap();
            assert_eq!(inbox.recv().await, None);
            assert!(tokio::time::timeout(hours, inbox.wake(|_| {})).await.is_err(), "off for the night");
            tx.send(Msg::Off(false)).unwrap();
            assert_eq!(tokio::time::timeout(hours, inbox.wake(|_| {})).await, Ok(false));
            assert!(!inbox.paused());
        });
    }

    #[test]
    fn quick_turns_and_a_sleep_in_between_never_leave_it_stuck() {
        use Msg::{Off, Sleep};
        // How often a session ends, and how often a sleep is answered while none runs.
        let cases = [
            (vec![Off(true), Off(false)], 1, 0),
            (vec![Off(true), Off(false), Off(true), Off(false)], 2, 0),
            (vec![Off(true), Off(true), Off(false), Off(false)], 1, 0),
            (vec![Off(true), Sleep(true), Sleep(false), Off(false)], 1, 1),
            (vec![Off(true), Sleep(true), Off(false), Sleep(false)], 1, 1),
            (vec![Sleep(true), Off(true), Sleep(false), Off(false)], 1, 0),
            // The wake-up was missed.
            (vec![Sleep(true), Off(true), Off(false)], 1, 0),
        ];
        for (n, (msgs, ends, answers)) in cases.into_iter().enumerate() {
            wait(async {
                let (tx, rx) = unbounded_channel();
                let mut inbox = Inbox::new(rx, false);
                for m in msgs.into_iter().chain([Msg::Input(Input::Rotate)]) {
                    tx.send(m).unwrap();
                }
                let mut seen = (0, 0);
                while inbox.recv().await.is_none() {
                    seen.0 += 1;
                    while inbox.wake(|_| {}).await {
                        seen.1 += 1;
                    }
                }
                assert_eq!(seen, (ends, answers), "case {n}");
                assert!(!inbox.paused() && !inbox.closed(), "case {n}");
            });
        }
    }

    #[test]
    fn listening_for_a_sleep_loses_nothing() {
        wait(async {
            let (tx, rx) = unbounded_channel();
            let mut inbox = Inbox::new(rx, false);
            for m in [Msg::Off(true), Msg::Off(false), Msg::Input(Input::Rotate)] {
                tx.send(m).unwrap();
            }
            assert_eq!(inbox.recv().await, None);
            let second = Duration::from_secs(1);
            assert!(tokio::time::timeout(second, inbox.falls_asleep()).await.is_err());
            assert!(inbox.paused(), "turning on waits until the session has ended");
            tx.send(Msg::Sleep(true)).unwrap();
            assert!(tokio::time::timeout(second, inbox.falls_asleep()).await.is_ok());
            assert!(!inbox.wake(|_| {}).await);
            assert_eq!(inbox.recv().await, Some(Input::Rotate));
            assert_eq!(inbox.recv().await, None);
            assert!(inbox.asleep());
            drop(tx);
            assert!(tokio::time::timeout(second, inbox.falls_asleep()).await.is_err());
            assert!(!inbox.wake(|_| {}).await && inbox.closed());
        });
    }
}
