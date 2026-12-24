//! Finding and pairing the iPhone through usbmuxd (Apple Devices on Windows).
//! Ported from iDevBench `standalone/src/device/idev.rs` (MIT, see THIRD_PARTY.md).

use idevice::{
    IdeviceError, IdeviceService,
    amfi::AmfiClient,
    lockdown::LockdownClient,
    provider::IdeviceProvider,
    usbmuxd::{Connection, UsbmuxdAddr, UsbmuxdConnection},
};

use mirror_core::Need;

const LABEL: &str = "squircast";
const DEVELOPER_MODE: &str = "Turn on Developer Mode on your iPhone: Settings > Privacy & Security > Developer Mode.";

/// Why a session ended with an error.
#[derive(Debug)]
pub enum Problem {
    /// Nothing plugged in or on Wi-Fi: keep searching quietly.
    NoPhone,
    /// Text for the user.
    Failed(String),
    /// A failure that the setup list has a line for.
    Blocked(Need, String),
}

impl From<String> for Problem {
    fn from(s: String) -> Self {
        Self::Failed(s)
    }
}

impl From<IdeviceError> for Problem {
    fn from(e: IdeviceError) -> Self {
        match need(&e) {
            Some(n) => Self::Blocked(n, friendly(&e)),
            None => Self::Failed(friendly(&e)),
        }
    }
}

fn need(e: &IdeviceError) -> Option<Need> {
    match e {
        IdeviceError::Socket(io) if matches!(io.kind(), std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound) => {
            Some(Need::Service)
        }
        IdeviceError::PairingDialogResponsePending | IdeviceError::UserDeniedPairing => Some(Need::Trust),
        IdeviceError::DeveloperModeNotEnabled => Some(Need::DeveloperMode),
        _ => None,
    }
}

pub fn friendly(e: &IdeviceError) -> String {
    match e {
        IdeviceError::Socket(io) if matches!(io.kind(), std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound) => {
            "Cannot reach the Apple device service. Install the Apple Devices app and open it once.".into()
        }
        IdeviceError::PairingDialogResponsePending => "Tap Trust on your iPhone and enter the passcode.".into(),
        IdeviceError::UserDeniedPairing => "Your iPhone did not trust this computer. Unplug it, plug it back in and tap Trust.".into(),
        IdeviceError::PasswordProtected | IdeviceError::DeviceLocked => "Unlock your iPhone.".into(),
        IdeviceError::DeveloperModeNotEnabled => {
            DEVELOPER_MODE.into()
        }
        other => {
            eprintln!("link: {other}");
            "Lost the connection to your iPhone. Unlock it and check the cable.".into()
        }
    }
}

fn addr() -> UsbmuxdAddr {
    UsbmuxdAddr::from_env_var().unwrap_or_default()
}

async fn usbmux() -> Result<UsbmuxdConnection, IdeviceError> {
    addr().connect(1).await
}

pub struct Phone {
    pub provider: Box<dyn IdeviceProvider>,
    pub udid: String,
    /// Reached over the network: it expects heartbeats, on this second handle.
    pub beat: Option<Box<dyn IdeviceProvider>>,
}

/// The cable when the phone is plugged in, else Wi-Fi: our own search first, then whatever
/// Apple's service lists. `MIRROR_WIFI=1` skips the cable, to test Wi-Fi with it plugged in.
pub async fn find() -> Result<Phone, Problem> {
    let wifi_only = std::env::var_os("MIRROR_WIFI").is_some();
    // Apple's service may be down; our own Wi-Fi search does not need it.
    let listed = match usbmux().await {
        Ok(mut u) => u.get_devices().await,
        Err(e) => Err(e),
    };
    let devices = listed.as_deref().unwrap_or_default();
    let on = |usb: bool| devices.iter().find(|d| matches!(d.connection_type, Connection::Usb) == usb);
    let from = |d: &idevice::usbmuxd::UsbmuxdDevice, wifi: bool| Phone {
        provider: Box::new(d.to_provider(addr(), LABEL)),
        udid: d.udid.clone(),
        beat: wifi.then(|| Box::new(d.to_provider(addr(), LABEL)) as _),
    };
    let mut cable = None;
    if on(true).is_some() && !wifi_only {
        let known = crate::wifi::known().map(|k| k.udid);
        let mut plugged = Vec::new();
        for d in devices.iter().filter(|d| matches!(d.connection_type, Connection::Usb)) {
            plugged.push((d, Some(&d.udid) == known.as_ref(), is_iphone(&d.to_provider(addr(), LABEL)).await));
        }
        if let Some((n, sure)) = choose(&plugged.iter().map(|p| (p.1, p.2)).collect::<Vec<_>>()) {
            if sure {
                return Ok(from(plugged[n].0, false));
            }
            cable = Some(plugged[n].0);
        }
    }
    if let Some((provider, udid)) = crate::wifi::find().await {
        let beat = crate::wifi::same(&provider);
        return Ok(Phone { provider: Box::new(provider), udid, beat: Some(Box::new(beat)) });
    }
    if let Some(d) = cable {
        return Ok(from(d, false));
    }
    if let Some(d) = on(false) {
        return Ok(from(d, true));
    }
    listed?;
    Err(Problem::NoPhone)
}

/// False only if the device says it is something else (an iPad that is charging).
async fn is_iphone(provider: &dyn IdeviceProvider) -> bool {
    let ask = async {
        let mut ld = LockdownClient::connect(provider).await.ok()?;
        ld.get_value(Some("ProductType"), None).await.ok()?.as_string().map(|t| t.starts_with("iPhone"))
    };
    tokio::time::timeout(std::time::Duration::from_secs(3), ask).await.ok().flatten().unwrap_or(true)
}

/// Which plugged-in device to take, from (used last time, is an iPhone) of each. False with it: an
/// unknown iPad, so an iPhone on Wi-Fi goes first.
fn choose(plugged: &[(bool, bool)]) -> Option<(usize, bool)> {
    let n = (0..plugged.len()).min_by_key(|&n| (!plugged[n].0, !plugged[n].1))?;
    Some((n, plugged[n].0 || plugged[n].1))
}

/// Pairs if this computer has no pairing record yet (the phone asks "Trust This Computer?").
pub async fn ensure_paired(phone: &Phone) -> Result<(), Problem> {
    let provider = &*phone.provider;
    if provider.get_pairing_file().await.is_ok() {
        return Ok(());
    }
    let mut ld = LockdownClient::connect(provider).await?;
    let buid = usbmux().await?.get_buid().await?;
    let host_id = uuid::Uuid::new_v4().hyphenated().to_string().to_uppercase();
    let pairing = ld.pair(host_id, buid, Some(LABEL)).await?;
    usbmux().await?.save_pair_record(&phone.udid, pairing.serialize()?).await?;
    Ok(())
}

/// For a phone that offers no screen: if Developer Mode is off, says so. iOS hides the switch until
/// a computer asks for it, so that is done too. It is never turned on from here.
pub async fn developer_mode_off(provider: &dyn IdeviceProvider) -> Option<Problem> {
    let status = async {
        let mut ld = LockdownClient::connect(provider).await.ok()?;
        ld.start_session(&provider.get_pairing_file().await.ok()?).await.ok()?;
        ld.get_value(Some("DeveloperModeStatus"), Some("com.apple.security.mac.amfi")).await.ok()?.as_boolean()
    };
    let show = async { AmfiClient::connect(provider).await?.reveal_developer_mode_option_in_ui().await };
    ask_for_developer_mode(status, show).await
}

async fn ask_for_developer_mode(status: impl Future<Output = Option<bool>>, show: impl Future<Output = Result<(), IdeviceError>>) -> Option<Problem> {
    let wait = std::time::Duration::from_secs(5);
    // Not known: go on as if it were on.
    if tokio::time::timeout(wait, status).await.ok().flatten() != Some(false) {
        return None;
    }
    match tokio::time::timeout(wait, show).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => eprintln!("link: Developer Mode switch not shown: {e}"),
        Err(_) => eprintln!("link: Developer Mode switch not shown: no answer"),
    }
    Some(Problem::Blocked(Need::DeveloperMode, DEVELOPER_MODE.into()))
}

/// Answers the phone's keep-alive; without it iOS drops network connections after a while.
pub async fn heartbeat(provider: Box<dyn IdeviceProvider>) {
    let Ok(mut client) = idevice::heartbeat::HeartbeatClient::connect(&*provider).await else { return };
    let mut interval = 15;
    while let Ok(next) = client.get_marco(interval + 5).await {
        interval = next;
        if client.send_polo().await.is_err() {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_phone_without_developer_mode_is_asked_to_show_the_switch() {
        let ask = |status: Option<bool>, works: bool| {
            let shown = std::cell::Cell::new(false);
            let show = async {
                shown.set(true);
                if works { Ok(()) } else { Err(IdeviceError::UserDeniedPairing) }
            };
            let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
            let told = rt.block_on(ask_for_developer_mode(std::future::ready(status), show));
            (matches!(told, Some(Problem::Blocked(Need::DeveloperMode, t)) if t.contains("Developer Mode")), shown.get())
        };
        assert_eq!(ask(Some(false), true), (true, true));
        assert_eq!(ask(Some(false), false), (true, true), "still told what to do");
        assert_eq!(ask(Some(true), true), (false, false));
        assert_eq!(ask(None, true), (false, false), "unknown: nothing is changed");
    }

    #[test]
    fn with_several_devices_the_last_used_then_an_iphone_is_taken() {
        let (last, iphone) = ((true, true), (false, true));
        let ipad = (false, false);
        assert_eq!(choose(&[iphone, last]), Some((1, true)));
        assert_eq!(choose(&[ipad, iphone]), Some((1, true)));
        assert_eq!(choose(&[ipad]), Some((0, false)), "a charging iPad: look for the iPhone on Wi-Fi first");
        assert_eq!(choose(&[(true, false)]), Some((0, true)), "an iPad that was mirrored before");
        assert_eq!(choose(&[]), None);
    }
}
