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
use std::time::Duration;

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

/// Reports what is copied on the phone until the connection ends.
pub async fn watch(
    mut watcher: PasteboardServiceClient<Box<dyn idevice::ReadWrite>>,
    mut adapter: AdapterHandle,
    mut hs: RsdHandshake,
    ours: Ours,
    events: Sender<LinkEvent>,
) {
    // Big items are only promised; pictures are then fetched one by one.
    let policy = Some(DataInclusionPolicy::Threshold(1 << 20));
    if watcher.set_change_notifications(true, GENERAL_PASTEBOARD, policy).await.is_err() {
        return;
    }
    while let Ok(snapshot) = watcher.recv_push().await {
        // Format names only, never the content.
        let formats: Vec<&str> = snapshot.items.iter().flat_map(|i| i.data.iter().map(|e| e.uti.as_str())).collect();
        eprintln!("link: phone clipboard holds {formats:?}");
        if let Some(text) = snapshot.text() {
            if fresh(&ours, text.as_bytes()) {
                let _ = events.send(LinkEvent::Clipboard(text));
            }
            continue;
        }
        let bytes = match image(&snapshot) {
            Some(Image::Inline(b)) => b.to_vec(),
            Some(Image::Promised { item, uti }) => match resolve(&mut adapter, &mut hs, item, uti).await {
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
        } else if fresh(&ours, &bytes) {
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
    fn our_own_paste_is_not_reported_back() {
        let ours = Ours::default();
        *ours.borrow_mut() = Some(vec![1]);
        assert!(!fresh(&ours, &[1]));
        assert!(!fresh(&ours, &[1]));
        assert!(fresh(&ours, &[2]));
        assert!(fresh(&ours, &[1]), "copied again on the phone after something else");
    }
}
