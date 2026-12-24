//! The developer disk image. iOS 27 takes the Cryptex image through `cryptexd`; without it the
//! phone has no screen service. It is gone after every phone restart.
//! Download-and-cache ported from iDevBench `standalone/src/device/idev.rs` (MIT).

use idevice::{
    cryptexd::{Cryptex1Assets, install_ddi, installed_ddi},
    rsd::RsdHandshake,
    tcp::handle::AdapterHandle,
};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const BASE: &str = "https://raw.githubusercontent.com/doronz88/DeveloperDiskImage/main/PersonalizedImages/Xcode_iOS_DDI_Cryptex";
const FILES: [&str; 5] =
    ["BuildManifest.plist", "Image.dmg", "Image.dmg.trustcache", "Image.dmg.cryptex_info", "Image.dmg.root_hash"];

fn cache_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    base.join("squircast").join("ddi")
}

/// A server that never answers must not hold up the connection for ever.
fn agent(answer: Duration) -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_connect(Some(answer))
        .timeout_recv_response(Some(answer))
        .timeout_recv_body(Some(Duration::from_secs(600)))
        .build()
        .into()
}

fn fetch(name: &str) -> Result<Vec<u8>, String> {
    let bytes = agent(Duration::from_secs(20))
        .get(format!("{BASE}/{name}"))
        .call()
        .and_then(|mut r| r.body_mut().with_config().limit(1 << 30).read_to_vec())
        .map_err(|e| e.to_string())?;
    if bytes.is_empty() {
        return Err("empty file".into());
    }
    Ok(bytes)
}

/// The image kept from an earlier time may be too old for a newer iOS: downloads it anew and
/// replaces the kept one only when every file arrived. True if anything changed.
fn renew(dir: &Path, get: impl Fn(&str) -> Result<Vec<u8>, String>) -> Result<bool, String> {
    let new = FILES.iter().map(|f| get(f)).collect::<Result<Vec<_>, _>>()?;
    let mut changed = false;
    for (name, bytes) in FILES.iter().zip(new) {
        let dest = dir.join(name);
        if std::fs::read(&dest).is_ok_and(|old| old == bytes) {
            continue;
        }
        std::fs::write(&dest, bytes).map_err(|e| e.to_string())?;
        changed = true;
    }
    Ok(changed)
}

/// Writes to a `.part` file first, so a broken download is never taken as complete.
fn download(dir: &Path, name: &str) -> Result<(), String> {
    let dest = dir.join(name);
    if std::fs::metadata(&dest).is_ok_and(|m| m.len() > 0) {
        return Ok(());
    }
    let fail = |e: String| format!("Could not download Apple's developer disk image ({e}). Check the Internet connection.");
    let bytes = fetch(name).map_err(fail)?;
    let part = dir.join(format!("{name}.part"));
    std::fs::write(&part, bytes).and_then(|()| std::fs::rename(&part, &dest)).map_err(|e| fail(e.to_string()))
}

/// Mounts the image if it is not mounted. Needs an unlocked phone and Internet. `first` is called
/// when the image has to be downloaded.
pub async fn ensure(adapter: &mut AdapterHandle, hs: &mut RsdHandshake, first: impl FnOnce()) -> Result<(), String> {
    let explain = |e: idevice::IdeviceError| {
        format!(
            "Could not prepare your iPhone for mirroring ({e}). Unlock it and check that Developer Mode is on \
             (Settings > Privacy & Security)."
        )
    };
    if installed_ddi(adapter, hs).await.map_err(explain)?.is_some() {
        return Ok(());
    }
    let dir = cache_dir();
    let target = dir.clone();
    let kept = FILES.iter().all(|f| dir.join(f).exists());
    if !kept {
        first();
    }
    tokio::task::spawn_blocking(move || {
        std::fs::create_dir_all(&target).map_err(|e| format!("Could not create {}: {e}", target.display()))?;
        FILES.iter().try_for_each(|f| download(&target, f))
    })
    .await
    .map_err(|e| e.to_string())??;
    let assets = match Cryptex1Assets::load(&dir).await {
        Ok(a) => a,
        Err(e) => {
            // A damaged cache would fail forever: fetch it again next time.
            for f in FILES {
                let _ = std::fs::remove_file(dir.join(f));
            }
            return Err(explain(e));
        }
    };
    let Err(refused) = install_ddi(adapter, hs, &assets).await else { return Ok(()) };
    // Once per run: it is a large download, and the refusal may have another reason.
    static RENEWED: AtomicBool = AtomicBool::new(false);
    let locked = matches!(refused, idevice::IdeviceError::DeviceLocked | idevice::IdeviceError::PasswordProtected);
    if !kept || locked || RENEWED.swap(true, Ordering::Relaxed) {
        return Err(explain(refused));
    }
    eprintln!("link: kept disk image refused ({refused}), looking for a newer one");
    let target = dir.clone();
    let changed = tokio::task::spawn_blocking(move || renew(&target, fetch)).await.map_err(|e| e.to_string())?;
    if !matches!(changed, Ok(true)) {
        return Err(explain(refused));
    }
    let assets = Cryptex1Assets::load(&dir).await.map_err(explain)?;
    install_ddi(adapter, hs, &assets).await.map_err(explain)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_kept_image_is_renewed_whole_or_not_at_all() {
        let dir = std::env::temp_dir().join(format!("squircast-ddi-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for f in FILES {
            std::fs::write(dir.join(f), "old").unwrap();
        }
        let read = || FILES.map(|f| std::fs::read_to_string(dir.join(f)).unwrap());
        let broken = |f: &str| if f == FILES[3] { Err("offline".into()) } else { Ok(b"new".to_vec()) };
        assert!(renew(&dir, broken).is_err());
        assert_eq!(read(), ["old"; 5], "a half download changes nothing");
        assert_eq!(renew(&dir, |_| Ok(b"old".to_vec())), Ok(false), "no newer image: no second try");
        assert_eq!(renew(&dir, |_| Ok(b"new".to_vec())), Ok(true));
        assert_eq!(read(), ["new"; 5]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_silent_server_is_given_up() {
        crate::use_ring();
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/x", server.local_addr().unwrap());
        let began = std::time::Instant::now();
        assert!(agent(Duration::from_millis(300)).get(url).call().is_err());
        assert!(began.elapsed() < Duration::from_secs(5));
    }
}
