//! Watching the phone's clipboard: text and pictures copied there, without echoing our own.

use idevice::{
    RsdService,
    core_device::{DataInclusionPolicy, GENERAL_PASTEBOARD, PasteboardPayload, PasteboardServiceClient, PasteboardSnapshot, UTI_JPEG, UTI_PNG},
    rsd::RsdHandshake,
    tcp::handle::AdapterHandle,
};
use mirror_core::LinkEvent;
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

/// Largest picture carried either way.
pub const MAX_IMAGE: usize = 30 << 20;
pub const TOO_LARGE: &str = "Picture over 30 MB";

/// What we last put on the phone (text or picture bytes), so it is not reported back.
pub type Ours = Rc<RefCell<Option<Vec<u8>>>>;

/// The picture of a snapshot, passed through as it is; the UI decodes it. In order of preference:
/// what every Windows can read first, then the iPhone's own photo formats.
const FORMATS: [&str; 5] = [UTI_PNG, UTI_JPEG, "public.heic", "public.heif", "public.tiff"];

#[derive(Debug, PartialEq, Eq)]
enum Image<'a> {
    Inline(&'a [u8]),
    Promised { item: i64, uti: &'static str },
    TooLarge,
}

fn image(snapshot: &PasteboardSnapshot) -> Option<Image<'_>> {
    for uti in FORMATS {
        for item in &snapshot.items {
            let Some(entry) = item.data.iter().find(|e| e.uti == uti) else { continue };
            match &entry.payload {
                PasteboardPayload::Inline(b) if b.len() > MAX_IMAGE => return Some(Image::TooLarge),
                PasteboardPayload::Inline(b) => return Some(Image::Inline(b)),
                PasteboardPayload::Promised { size } if size.is_some_and(|s| s > MAX_IMAGE as i64) => return Some(Image::TooLarge),
                PasteboardPayload::Promised { .. } => return Some(Image::Promised { item: item.index as i64, uti }),
                PasteboardPayload::Error(_) => {}
            }
        }
    }
    None
}

/// False if `content` is what we put there ourselves. Anything else forgets ours.
fn fresh(ours: &Ours, content: &[u8]) -> bool {
    let mut ours = ours.borrow_mut();
    if ours.as_deref() == Some(content) {
        return false;
    }
    ours.take();
    true
}

/// Fetches a promised item on a connection of its own: the watching one is busy with pushes.
async fn resolve(adapter: &mut AdapterHandle, hs: &mut RsdHandshake, item: i64, uti: &str) -> Option<Vec<u8>> {
    let fetch = async {
        let mut client = PasteboardServiceClient::connect_rsd(adapter, hs).await?;
        client.resolve(GENERAL_PASTEBOARD, item, uti).await
    };
    match tokio::time::timeout(Duration::from_secs(30), fetch).await {
        Ok(Ok(bytes)) => {
            if bytes.is_none() {
                eprintln!("link: picture not fetched: the phone no longer had it");
            }
            bytes
        }
        Ok(Err(e)) => {
            eprintln!("link: picture not fetched: {e}");
            None
        }
        Err(_) => {
            eprintln!("link: picture not fetched: no answer");
            None
        }
    }
}

/// Waits between attempts, the last one repeated. Each connect holds up the whole tunnel, touch and
/// picture included, so not faster.
const PAUSES: [Duration; 3] = [Duration::from_secs(2), Duration::from_secs(5), Duration::from_secs(10)];
/// A watcher that ran this long was fine: the next failure starts with the short wait again.
const HEALTHY: Duration = Duration::from_secs(60);

/// Runs `attempt` again each time it ends, and logs the reason it gives.
async fn keep(mut attempt: impl AsyncFnMut() -> String, pauses: [Duration; 3]) {
    let mut failures = 0;
    loop {
        let began = Instant::now();
        let why = attempt().await;
        if began.elapsed() > HEALTHY {
            failures = 0;
        }
        let pause = pauses[failures.min(pauses.len() - 1)];
        failures += 1;
        eprintln!("link: phone clipboard not watched: {why}; again in {} s", pause.as_secs());
        tokio::time::sleep(pause).await;
    }
}

/// Reports what is copied on the phone for as long as the session lasts.
pub async fn watch(mut adapter: AdapterHandle, mut hs: RsdHandshake, ours: Ours, events: Sender<LinkEvent>) {
    // The list of services does not change during a session.
    if !hs.services.contains_key(&*PasteboardServiceClient::<Box<dyn idevice::ReadWrite>>::rsd_service_name()) {
        eprintln!("link: phone clipboard not watched: this iPhone does not offer it");
        return;
    }
    keep(async || watch_once(&mut adapter, &mut hs, &ours, &events).await, PAUSES).await;
}

/// Connects and reports until something fails; returns what did.
async fn watch_once(adapter: &mut AdapterHandle, hs: &mut RsdHandshake, ours: &Ours, events: &Sender<LinkEvent>) -> String {
    let subscribe = async {
        let mut watcher = PasteboardServiceClient::connect_rsd(adapter, hs).await?;
        // Big items are only promised; pictures are then fetched one by one.
        let policy = Some(DataInclusionPolicy::Threshold(1 << 20));
        watcher.set_change_notifications(true, GENERAL_PASTEBOARD, policy).await?;
        Ok::<_, idevice::IdeviceError>(watcher)
    };
    let mut watcher = match tokio::time::timeout(Duration::from_secs(5), subscribe).await {
        Ok(Ok(w)) => w,
        Ok(Err(e)) => return e.to_string(),
        Err(_) => return "no answer".into(),
    };
    loop {
        let snapshot = match watcher.recv_push().await {
            Ok(s) => s,
            Err(e) => return e.to_string(),
        };
        // Format names only, never the content.
        let formats: Vec<&str> = snapshot.items.iter().flat_map(|i| i.data.iter().map(|e| e.uti.as_str())).collect();
        eprintln!("link: phone clipboard holds {formats:?}");
        if let Some(text) = snapshot.text() {
            if fresh(ours, text.as_bytes()) {
                let _ = events.send(LinkEvent::Clipboard(text));
            }
            continue;
        }
        let bytes = match image(&snapshot) {
            Some(Image::Inline(b)) => b.to_vec(),
            Some(Image::Promised { item, uti }) => match resolve(adapter, hs, item, uti).await {
                Some(b) => b,
                None => continue,
            },
            Some(Image::TooLarge) => {
                let _ = events.send(LinkEvent::Notice(TOO_LARGE.into()));
                continue;
            }
            None => continue,
        };
        if bytes.len() > MAX_IMAGE {
            let _ = events.send(LinkEvent::Notice(TOO_LARGE.into()));
        } else if fresh(ours, &bytes) {
            let _ = events.send(LinkEvent::ClipboardImage(bytes));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use idevice::core_device::{PasteboardEntry, PasteboardItem};

    fn snapshot(entries: Vec<(&str, PasteboardPayload)>) -> PasteboardSnapshot {
        let data = entries.into_iter().map(|(uti, payload)| PasteboardEntry { uti: uti.into(), payload }).collect();
        PasteboardSnapshot { pasteboard_name: None, change_count: None, items: vec![PasteboardItem { index: 0, types: Vec::new(), data }] }
    }

    #[test]
    fn a_png_is_preferred_and_other_formats_are_skipped() {
        let inline = |b: u8| PasteboardPayload::Inline(vec![b]);
        assert_eq!(image(&snapshot(vec![(UTI_JPEG, inline(1)), (UTI_PNG, inline(2))])), Some(Image::Inline(&[2])));
        assert_eq!(image(&snapshot(vec![(UTI_JPEG, inline(1))])), Some(Image::Inline(&[1])));
        assert_eq!(image(&snapshot(vec![("public.heic", inline(3))])), Some(Image::Inline(&[3])));
        assert_eq!(image(&snapshot(vec![("com.adobe.pdf", inline(1))])), None);
    }

    #[test]
    fn promised_pictures_are_fetched_unless_too_large() {
        let promised = |size| snapshot(vec![(UTI_PNG, PasteboardPayload::Promised { size })]);
        assert_eq!(image(&promised(Some(5 << 20))), Some(Image::Promised { item: 0, uti: UTI_PNG }));
        assert_eq!(image(&promised(None)), Some(Image::Promised { item: 0, uti: UTI_PNG }));
        assert_eq!(image(&promised(Some(31 << 20))), Some(Image::TooLarge));
    }

    #[test]
    fn a_watcher_that_fails_is_started_again() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        let mut starts = 0;
        let watcher = async || {
            starts += 1;
            if starts > 1 {
                // Works from the second time on.
                std::future::pending::<()>().await;
            }
            "connection reset".to_string()
        };
        rt.block_on(async {
            let kept = keep(watcher, [Duration::from_millis(1); 3]);
            assert!(tokio::time::timeout(Duration::from_millis(500), kept).await.is_err(), "it never gives up");
        });
        assert_eq!(starts, 2);
    }

    #[test]
    fn a_watcher_that_keeps_failing_is_started_less_often() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        let mut starts = Vec::new();
        let watcher = async || {
            starts.push(Instant::now());
            if starts.len() == 5 {
                std::future::pending::<()>().await;
            }
            "refused".to_string()
        };
        let pauses = [20, 50, 100].map(Duration::from_millis);
        rt.block_on(async {
            let _ = tokio::time::timeout(Duration::from_secs(2), keep(watcher, pauses)).await;
        });
        let waited: Vec<Duration> = starts.windows(2).map(|w| w[1] - w[0]).collect();
        assert_eq!(waited.len(), 4);
        for (waited, least) in waited.iter().zip([20, 50, 100, 100]) {
            assert!(*waited >= Duration::from_millis(least), "{waited:?} for {least} ms");
        }
        assert_eq!(PAUSES.map(|p| p.as_secs()), [2, 5, 10]);
    }

    #[test]
    fn our_own_paste_is_not_reported_back() {
        let ours = Ours::default();
        *ours.borrow_mut() = Some(vec![1]);
        assert!(!fresh(&ours, &[1]));
        assert!(!fresh(&ours, &[1]));
        assert!(fresh(&ours, &[2]));
        assert!(fresh(&ours, &[1]), "copied again on the phone after something else");
    }
}
