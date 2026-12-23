//! Sending a dropped file to the phone. The media area that AFC serves (`/var/mobile/Media`) is not
//! shown by Files or Photos, so the file goes into the Documents folder of an app that shares it
//! with the Files app, through `house_arrest`.

use crate::device;
use idevice::{
    IdeviceError, IdeviceService,
    afc::{AfcClient, errors::AfcError, opcode::AfcFopenMode},
    house_arrest::HouseArrestClient,
    installation_proxy::InstallationProxyClient,
};
use mirror_core::LinkEvent;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::sync::mpsc::UnboundedReceiver;

/// Taken before any other app: made for opening files of every kind.
const PREFERRED: &str = "org.videolan.vlc-ios";
const NO_APP: &str = "no app on your iPhone can receive files. Install one that shows in Files, such as VLC, and drop it again";
const CHUNK: usize = 1 << 20;

/// Sends the files one after another until the `Link` is dropped.
pub async fn run(events: Sender<LinkEvent>, mut files: UnboundedReceiver<PathBuf>) {
    while let Some(path) = files.recv().await {
        if files.is_closed() {
            return;
        }
        let name = path.file_name().map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into_owned());
        let _ = events.send(LinkEvent::Notice(format!("Sending {name}...")));
        let message = match send(&path, &name, &files).await {
            Ok((_, app)) => format!("Sent to Files > {app}"),
            Err(why) => format!("Could not send {name}: {why}"),
        };
        let _ = events.send(LinkEvent::Notice(message));
    }
}

/// A phone call that fails or never answers, as text for the user.
async fn call<T>(secs: u64, f: impl Future<Output = Result<T, IdeviceError>>) -> Result<T, String> {
    match tokio::time::timeout(Duration::from_secs(secs), f).await {
        Ok(r) => r.map_err(|e| explain(&e)),
        Err(_) => Err("your iPhone did not answer. Unlock it and drop the file again".into()),
    }
}

fn explain(e: &IdeviceError) -> String {
    match e {
        IdeviceError::Afc(AfcError::NoSpaceLeft) => "there is not enough free space on your iPhone".into(),
        IdeviceError::PasswordProtected | IdeviceError::DeviceLocked => "unlock your iPhone and drop the file again".into(),
        other => {
            eprintln!("link: file transfer: {other}");
            "the connection to your iPhone failed. Unlock it and drop the file again".into()
        }
    }
}

/// `(bundle id, name shown in Files)` of the app to receive files. Files lists an app under
/// "On My iPhone" only if it shares its documents and opens them in place.
fn pick_app(apps: &HashMap<String, plist::Value>) -> Option<(String, String)> {
    apps.iter()
        .filter_map(|(id, info)| {
            let info = info.as_dictionary()?;
            let flag = |k: &str| info.get(k).and_then(|v| v.as_boolean()) == Some(true);
            if !flag("UIFileSharingEnabled") || !flag("LSSupportsOpeningDocumentsInPlace") {
                return None;
            }
            let text = |k: &str| info.get(k).and_then(|v| v.as_string());
            let name = text("CFBundleDisplayName").or_else(|| text("CFBundleName")).unwrap_or(id);
            Some((id.clone(), name.to_string()))
        })
        .min_by_key(|(id, name)| (id != PREFERRED, name.to_lowercase(), id.clone()))
}

/// `name`, or `name (2).ext` and so on, so nothing on the phone is overwritten.
fn free_name(name: &str, taken: &[String]) -> String {
    let used = |n: &str| taken.iter().any(|t| t.eq_ignore_ascii_case(n));
    let (stem, ext) = match name.rfind('.') {
        Some(dot) if dot > 0 => name.split_at(dot),
        _ => (name, ""),
    };
    let mut out = name.to_string();
    let mut n = 1;
    while used(&out) {
        n += 1;
        out = format!("{stem} ({n}){ext}");
    }
    out
}

/// Returns the name the file got and the app that has it.
async fn send(path: &Path, name: &str, stop: &UnboundedReceiver<PathBuf>) -> Result<(String, String), String> {
    let meta = tokio::fs::metadata(path).await.map_err(|e| format!("it could not be read ({e})"))?;
    if !meta.is_file() {
        return Err("folders cannot be sent, only files".into());
    }
    let mut source = tokio::fs::File::open(path).await.map_err(|e| format!("it could not be read ({e})"))?;

    let found = tokio::time::timeout(Duration::from_secs(10), device::find()).await;
    let phone = found.ok().and_then(Result::ok).ok_or("your iPhone is not connected")?;
    let provider = phone.provider;
    let mut installed = call(15, InstallationProxyClient::connect(&*provider)).await?;
    let apps = call(60, installed.get_apps(Some("User"), None)).await?;
    let (bundle, app) = pick_app(&apps).ok_or(NO_APP)?;
    let house = call(15, HouseArrestClient::connect(&*provider)).await?;
    let mut afc = call(15, house.vend_documents(bundle)).await?;

    let taken = call(30, afc.list_dir("/Documents")).await?;
    let saved = free_name(name, &taken);
    // Written under another name, so a broken transfer never looks complete.
    let part = format!("/Documents/{}", free_name(&format!("{saved}.part"), &taken));
    let done = match copy(&mut afc, &mut source, &part, stop).await {
        Ok(()) => call(30, afc.rename(part.clone(), format!("/Documents/{saved}"))).await,
        Err(why) => Err(why),
    };
    if let Err(why) = done {
        // Fails too if the connection is gone; then the .part file stays.
        let _ = call(5, afc.remove(part)).await;
        return Err(why);
    }
    Ok((saved, app))
}

async fn copy(afc: &mut AfcClient, source: &mut tokio::fs::File, to: &str, stop: &UnboundedReceiver<PathBuf>) -> Result<(), String> {
    let mut file = call(30, afc.open(to, AfcFopenMode::WrOnly)).await?;
    let mut buffer = vec![0; CHUNK];
    let result = loop {
        if stop.is_closed() {
            break Err("SquirCast was closed".to_string());
        }
        let n = match source.read(&mut buffer).await {
            Ok(0) => break Ok(()),
            Ok(n) => n,
            Err(e) => break Err(format!("it could not be read ({e})")),
        };
        match tokio::time::timeout(Duration::from_secs(30), file.write_entire(&buffer[..n])).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => break Err(explain(&e)),
            Err(_) => {
                // The connection is mid-packet, so it cannot be closed; dropping an open AFC file
                // panics in debug builds.
                std::mem::forget(file);
                return Err("your iPhone stopped answering".into());
            }
        }
    };
    let closed = call(30, file.close()).await;
    result.and(closed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(name: &str, sharing: bool, in_place: bool) -> plist::Value {
        let mut d = plist::Dictionary::new();
        d.insert("CFBundleDisplayName".into(), name.into());
        d.insert("UIFileSharingEnabled".into(), sharing.into());
        d.insert("LSSupportsOpeningDocumentsInPlace".into(), in_place.into());
        d.into()
    }

    #[test]
    fn only_apps_shown_in_files_receive_and_the_choice_is_stable() {
        let mut apps = HashMap::from([
            ("a.hidden".to_string(), app("A", true, false)),
            ("z.notes".to_string(), app("notes", true, true)),
            ("b.zeta".to_string(), app("Zeta", true, true)),
        ]);
        assert_eq!(pick_app(&apps), Some(("z.notes".into(), "notes".into())));
        apps.insert(PREFERRED.into(), app("VLC", true, true));
        assert_eq!(pick_app(&apps), Some((PREFERRED.into(), "VLC".into())));
        assert_eq!(pick_app(&HashMap::new()), None);
    }

    #[test]
    fn an_existing_file_is_never_overwritten() {
        let taken = ["a.jpg", "A (2).JPG", ".env", "notes"].map(String::from);
        assert_eq!(free_name("b.jpg", &taken), "b.jpg");
        assert_eq!(free_name("a.jpg", &taken), "a (3).jpg");
        assert_eq!(free_name(".env", &taken), ".env (2)");
        assert_eq!(free_name("notes", &taken), "notes (2)");
    }
}
