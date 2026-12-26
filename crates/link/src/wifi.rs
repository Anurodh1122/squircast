//! Finding the iPhone on the network ourselves, without Apple's device service: the last
//! address first, then the phone's own `_apple-mobdev2._tcp` announcement. The service was
//! seen to leave out a phone that was announcing itself (2026-12-22).

use crate::net::{self, Network};
use idevice::{IdeviceError, IdeviceService, lockdown::LockdownClient, pairing_file::PairingFile};
use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;
use std::time::Duration;

const BROWSE: &str = "_apple-mobdev2._tcp.local.";

/// The last phone that streamed: its UDID and the last network address that worked.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Known {
    pub udid: String,
    pub ip: Option<IpAddr>,
}

impl Known {
    fn parse(text: &str) -> Option<Self> {
        let mut lines = text.lines().map(str::trim);
        let udid = lines.next().filter(|u| !u.is_empty() && u.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'))?;
        Some(Self { udid: udid.into(), ip: lines.next().and_then(|l| l.parse().ok()) })
    }

    fn text(&self) -> String {
        format!("{}\n{}\n", self.udid, self.ip.map(|i| i.to_string()).unwrap_or_default())
    }
}

fn file() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("squircast").join("phone"))
}

pub fn known() -> Option<Known> {
    Known::parse(&std::fs::read_to_string(file()?).ok()?)
}

/// Keeps the earlier address when the same phone is now on the cable.
pub fn remember(udid: &str, ip: Option<IpAddr>) {
    let ip = ip.or_else(|| known().filter(|k| k.udid == udid).and_then(|k| k.ip));
    if let Some(path) = file() {
        let _ = path.parent().map(std::fs::create_dir_all);
        let _ = std::fs::write(path, Known { udid: udid.into(), ip }.text());
    }
}

/// The MAC address at the front of an announced name (`aa:bb:..@fe80::..._apple-mobdev2...`).
fn announces(fullname: &str, mac: &str) -> bool {
    fullname.split('@').next().is_some_and(|m| m.eq_ignore_ascii_case(mac))
}

/// The pairing this computer made over the cable.
fn pairing(udid: &str) -> Option<PairingFile> {
    let base = PathBuf::from(std::env::var_os("ProgramData")?);
    PairingFile::read_from_file(base.join("Apple").join("Lockdown").join(format!("{udid}.plist"))).ok()
}

/// What an address said to one pairing.
enum Answer<T> {
    Yes(T),
    /// Something is there, but it does not take this pairing.
    Refused,
    /// Nothing there: no other pairing will do better.
    Silent,
}

/// The first address and pairing (by number) that fit. A silent address costs one wait, not one
/// for every pairing: with a few old pairings the search used to run out of time.
async fn first_match<T>(addresses: &[IpAddr], pairings: usize, check: impl AsyncFn(IpAddr, usize) -> Answer<T>) -> Option<(T, usize)> {
    for &ip in addresses {
        for n in 0..pairings {
            match check(ip, n).await {
                Answer::Yes(t) => return Some((t, n)),
                Answer::Refused => {}
                Answer::Silent => break,
            }
        }
    }
    None
}

/// A provider for `ip`, if an iPhone there accepts our pairing.
async fn verified(ip: IpAddr, pairing_file: &PairingFile) -> Answer<Network> {
    past_or_through(net::past_a_vpn(ip), async |from| asked(ip, from, pairing_file).await).await
}

/// Asks from `past`, the address that avoids a VPN, if there is one, else the way Windows chooses.
async fn past_or_through<T>(past: Option<Ipv4Addr>, ask: impl AsyncFn(Option<Ipv4Addr>) -> Answer<T>) -> Answer<T> {
    if past.is_some() {
        eprintln!("link: a VPN takes the traffic of this network, connecting past it");
        let direct = ask(past).await;
        if !matches!(direct, Answer::Silent) {
            return direct;
        }
        // Perhaps a network elsewhere with the same addresses.
        eprintln!("link: no answer past the VPN, going through it");
    }
    ask(None).await
}

async fn asked(ip: IpAddr, from: Option<Ipv4Addr>, pairing_file: &PairingFile) -> Answer<Network> {
    let reached = std::cell::Cell::new(false);
    let no = || if reached.get() { Answer::Refused } else { Answer::Silent };
    let provider = Network { addr: ip, from, pairing_file: pairing_file.clone() };
    let check = async {
        let mut ld = LockdownClient::connect(&provider).await.map_err(|e| e.to_string())?;
        reached.set(true);
        // The reason, for one that is not the paired phone: the error itself says only "io failed".
        ld.start_session(pairing_file).await.map_err(|e| match e {
            IdeviceError::Socket(io) => io.to_string(),
            e => e.to_string(),
        })?;
        let kind = ld.get_value(Some("ProductType"), None).await.map_err(|e| e.to_string())?;
        kind.as_string().filter(|k| k.starts_with("iPhone")).map(|_| ()).ok_or_else(|| "not an iPhone".to_string())
    };
    match tokio::time::timeout(Duration::from_secs(4), check).await {
        Ok(Ok(())) => {}
        Ok(Err(why)) => {
            // Never the address itself: logs are shared.
            eprintln!("link: a network address refused: {why}");
            return no();
        }
        Err(_) => {
            eprintln!("link: a network address did not answer");
            return no();
        }
    }
    Answer::Yes(provider)
}

#[cfg(test)]
pub async fn accepts(ip: IpAddr, pairing_file: &PairingFile) -> bool {
    matches!(verified(ip, pairing_file).await, Answer::Yes(_))
}

/// Every pairing this computer has, the last used phone first.
fn pairings() -> Vec<(String, PairingFile)> {
    let Some(base) = std::env::var_os("ProgramData") else { return Vec::new() };
    let folder = PathBuf::from(base).join("Apple").join("Lockdown");
    let last = known().map(|k| k.udid);
    let mut udids: Vec<String> = std::fs::read_dir(folder)
        .into_iter()
        .flatten()
        .filter_map(|e| Some(e.ok()?.path().file_stem()?.to_str()?.to_string()))
        .filter(|n| n != "SystemConfiguration")
        .collect();
    udids.sort_by_key(|u| Some(u) != last.as_ref());
    udids.into_iter().filter_map(|u| pairing(&u).map(|p| (u, p))).collect()
}

/// An address the user set (a VPN or fixed address), tried before searching. One line: IP or name.
fn set_address() -> Option<String> {
    let path = file()?.with_file_name("address");
    let text = std::fs::read_to_string(path).ok()?;
    let line = text.lines().next()?.trim().to_string();
    (!line.is_empty()).then_some(line)
}

/// The phone over the network: the set address, the last address, then its own announcement.
/// Needs one earlier "Trust This Computer" over the cable.
pub async fn find() -> Option<(Network, String)> {
    let pairings = pairings();
    either(at_known_address(&pairings), announced(&pairings)).await
}

/// How long the known addresses are asked alone. A phone that is still there answers sooner.
const HEAD_START: Duration = Duration::from_millis(500);

/// What `first` or `second` finds, whichever is sooner. `second` starts late, or once `first` has
/// found nothing: an old address that is silent must not hold up the search for the new one.
async fn either<T>(first: impl Future<Output = Option<T>>, second: impl Future<Output = Option<T>>) -> Option<T> {
    let (mut first, mut second) = (std::pin::pin!(first), std::pin::pin!(second));
    if let Ok(found) = tokio::time::timeout(HEAD_START, &mut first).await {
        return if found.is_some() { found } else { second.await };
    }
    tokio::select! {
        biased;
        found = &mut first => if found.is_some() { found } else { second.await },
        found = &mut second => if found.is_some() { found } else { first.await },
    }
}

async fn at_known_address(pairings: &[(String, PairingFile)]) -> Option<(Network, String)> {
    let mut addresses = Vec::new();
    if let Some(host) = set_address()
        && let Ok(Ok(found)) = tokio::time::timeout(Duration::from_secs(3), tokio::net::lookup_host((host.as_str(), 62078u16))).await
    {
        // A name may have an IPv6 and an IPv4 address.
        addresses.extend(found.map(|a| a.ip()).take(2));
    }
    if let Some(last) = known().and_then(|k| k.ip).filter(|ip| !addresses.contains(ip)) {
        addresses.push(last);
    }
    let (p, n) = first_match(&addresses, pairings.len(), async |ip, n| verified(ip, &pairings[n].1).await).await?;
    let udid = &pairings[n].0;
    // Only a searched address is remembered: a set one is kept in its own file.
    remember(udid, None);
    eprintln!("link: network phone found at its set or last address");
    Some((p, udid.clone()))
}

async fn announced(pairings: &[(String, PairingFile)]) -> Option<(Network, String)> {
    let macs: Vec<&str> = pairings.iter().map(|(_, p)| p.wifi_mac_address.as_str()).collect();
    for (n, ip) in browse(&macs, Duration::from_secs(3)).await {
        let (udid, pairing) = &pairings[n];
        if let Answer::Yes(p) = verified(ip.into(), pairing).await {
            remember(udid, Some(ip.into()));
            eprintln!("link: network phone found by its announcement");
            return Some((p, udid.clone()));
        }
    }
    None
}

/// Stops the search's thread and sockets, also when the search is dropped half-way (a cable won).
struct Daemon(mdns_sd::ServiceDaemon);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.shutdown();
    }
}

/// Addresses announced by the phones with these Wi-Fi MACs (and which one), in their order. Waits
/// `wait`, or until the first of them, the last used phone, is found.
async fn browse(macs: &[&str], wait: Duration) -> Vec<(usize, Ipv4Addr)> {
    if macs.is_empty() {
        return Vec::new();
    }
    let Ok(daemon) = mdns_sd::ServiceDaemon::new().map(Daemon) else { return Vec::new() };
    let mut found = Vec::new();
    if let Ok(events) = daemon.0.browse(BROWSE) {
        let _ = tokio::time::timeout(wait, async {
            while let Ok(event) = events.recv_async().await {
                if let mdns_sd::ServiceEvent::ServiceResolved(s) = event
                    && let Some(n) = macs.iter().position(|mac| announces(s.get_fullname(), mac))
                {
                    found.extend(s.get_addresses_v4().into_iter().map(|ip| (n, ip)));
                    if found.iter().any(|f| f.0 == 0) {
                        break;
                    }
                }
            }
        })
        .await;
    }
    found.sort();
    found.dedup();
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_remembered_phone_round_trips_and_junk_is_refused() {
        let k = Known { udid: "00008100-0000000000000001".into(), ip: "192.0.2.7".parse().ok() };
        assert_eq!(Known::parse(&k.text()), Some(k));
        assert_eq!(Known::parse("abc\n\n"), Some(Known { udid: "abc".into(), ip: None }));
        assert_eq!(Known::parse("..\\..\\x\n"), None);
        assert_eq!(Known::parse(""), None);
    }

    #[test]
    fn a_silent_address_is_asked_once_and_a_refusal_tries_the_next_pairing() {
        let [gone, phone] = ["10.0.0.1", "10.0.0.2"].map(|a| a.parse::<IpAddr>().unwrap());
        let asked = std::cell::RefCell::new(Vec::new());
        let check = async |ip: IpAddr, n: usize| {
            asked.borrow_mut().push((ip, n));
            match (ip == phone, n) {
                (false, _) => Answer::Silent,
                (true, 2) => Answer::Yes("phone"),
                (true, _) => Answer::Refused,
            }
        };
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        assert_eq!(rt.block_on(first_match(&[gone, phone], 3, check)), Some(("phone", 2)));
        assert_eq!(asked.into_inner(), [(gone, 0), (phone, 0), (phone, 1), (phone, 2)]);
    }

    #[test]
    fn a_phone_that_does_not_answer_past_the_vpn_is_asked_through_it() {
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let ways = |past: Option<Ipv4Addr>, direct: fn() -> Answer<()>| {
            let asked = std::cell::RefCell::new(Vec::new());
            let ask = async |from: Option<Ipv4Addr>| {
                asked.borrow_mut().push(from);
                if from.is_some() { direct() } else { Answer::Yes(()) }
            };
            rt.block_on(past_or_through(past, ask));
            asked.into_inner()
        };
        let home = Some(Ipv4Addr::new(192, 168, 7, 20));
        assert_eq!(ways(home, || Answer::Yes(())), [home]);
        assert_eq!(ways(home, || Answer::Refused), [home]);
        assert_eq!(ways(home, || Answer::Silent), [home, None]);
        assert_eq!(ways(None, || Answer::Silent), [None]);
    }

    #[test]
    fn a_silent_old_address_does_not_hold_up_the_announcement() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        let after = |ms: u64, found: Option<&'static str>| async move {
            tokio::time::sleep(Duration::from_millis(ms)).await;
            found
        };
        let run = |a, b| {
            let start = std::time::Instant::now();
            (rt.block_on(either(a, b)), start.elapsed())
        };
        let (found, took) = run(after(4000, None), after(200, Some("announced")));
        assert_eq!(found, Some("announced"));
        assert!(took < Duration::from_millis(1500), "waited {took:?} for the old address");
        assert_eq!(run(after(50, Some("known")), after(0, Some("announced"))).0, Some("known"), "the known address goes first");
        assert_eq!(run(after(700, Some("known")), after(10, None)).0, Some("known"), "a slow one still counts");
        let (found, took) = run(after(0, None), after(10, Some("announced")));
        assert_eq!(found, Some("announced"));
        assert!(took < Duration::from_millis(400), "nothing there: no head start to wait for");
        assert_eq!(run(after(600, None), after(10, None)).0, None);
    }

    #[test]
    fn the_log_never_holds_an_address() {
        let logged: Vec<&str> = include_str!("wifi.rs").lines().map(str::trim).filter(|l| l.starts_with("eprintln!")).collect();
        assert!(!logged.is_empty());
        for line in logged {
            assert!(!["{ip", "ip)", "addr)", "addr:", "{p", "{host", "{last"].iter().any(|a| line.contains(a)), "{line}");
        }
    }

    #[test]
    fn an_announcement_is_matched_by_the_mac_at_its_front() {
        let name = "02:00:00:aa:bb:45@fe80::ff:feaa:bb45-supportsRP-26._apple-mobdev2._tcp.local.";
        assert!(announces(name, "02:00:00:AA:BB:45"));
        assert!(!announces(name, "02:00:00:aa:bb:46"));
    }
}
