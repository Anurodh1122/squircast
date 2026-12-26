//! The connection to the iPhone over the network, kept clear of two things on this PC that make
//! picture and sound arrive in bursts: a VPN that takes over the home network, and late answers to
//! small packets.

use idevice::{Idevice, IdeviceError, pairing_file::PairingFile, provider::IdeviceProvider};
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::os::windows::io::AsRawSocket;
use std::pin::Pin;
use tokio::net::{TcpSocket, TcpStream};
use windows::Win32::NetworkManagement::IpHelper::{GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST, GetAdaptersAddresses, IP_ADAPTER_ADDRESSES_LH};
use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
use windows::Win32::Networking::WinSock::{AF_INET, SIO_TCP_SET_ACK_FREQUENCY, SOCKADDR_IN, SOCKET, WSAIoctl};

/// The iPhone at a network address.
#[derive(Debug, Clone)]
pub struct Network {
    pub addr: IpAddr,
    /// The address of this PC to connect from, if Windows would choose a worse one.
    pub from: Option<Ipv4Addr>,
    pub pairing_file: PairingFile,
}

impl IdeviceProvider for Network {
    fn connect(&self, port: u16) -> Pin<Box<dyn Future<Output = Result<Idevice, IdeviceError>> + Send>> {
        let (to, from) = (SocketAddr::new(self.addr, port), self.from);
        Box::pin(async move { Ok(Idevice::new(Box::new(open(to, from).await?), "squircast")) })
    }

    fn label(&self) -> &str {
        "squircast"
    }

    fn get_pairing_file(&self) -> Pin<Box<dyn Future<Output = Result<PairingFile, IdeviceError>> + Send>> {
        let pairing_file = self.pairing_file.clone();
        Box::pin(async move { Ok(pairing_file) })
    }
}

async fn open(to: SocketAddr, from: Option<Ipv4Addr>) -> io::Result<TcpStream> {
    let socket = if to.is_ipv4() { TcpSocket::new_v4()? } else { TcpSocket::new_v6()? };
    if let Some(from) = from {
        socket.bind((from, 0).into())?;
    }
    let stream = socket.connect(to).await?;
    // Small packets (touch) must not wait for an acknowledgement.
    let _ = stream.set_nodelay(true);
    if let Err(e) = answer_at_once(&stream) {
        eprintln!("link: Windows keeps answering the iPhone late: {e}");
    }
    Ok(stream)
}

/// Windows acknowledges a single packet only after about 40 ms, and the phone holds back its next
/// small one until then: sound sent every 10 ms came in bursts, and the end of a picture came late.
fn answer_at_once(stream: &TcpStream) -> io::Result<()> {
    let (every, mut returned) = (1u32, 0);
    let socket = SOCKET(stream.as_raw_socket() as usize);
    let failed = unsafe { WSAIoctl(socket, SIO_TCP_SET_ACK_FREQUENCY, Some((&raw const every).cast()), 4, None, 0, &mut returned, None, None) };
    if failed != 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

/// One address of a network adapter that is in use.
#[derive(Debug, Clone, Copy)]
struct Adapter {
    ip: Ipv4Addr,
    prefix: u8,
    /// Windows prefers the lower one.
    metric: u32,
}

impl Adapter {
    /// Whether `ip` is in this adapter's own network, reached without a router.
    fn reaches(&self, ip: Ipv4Addr) -> bool {
        (1..=30).contains(&self.prefix) && (self.ip.to_bits() ^ ip.to_bits()) >> (32 - self.prefix) == 0
    }
}

/// The address to connect to `to` from, if Windows would send this PC's own network through
/// something else. A VPN such as Tailscale does that when another machine shares the home network:
/// every packet to an iPhone in the same room then goes through that machine.
pub fn past_a_vpn(to: IpAddr) -> Option<Ipv4Addr> {
    let IpAddr::V4(to) = to else { return None };
    // Connecting a UDP socket sends nothing, it only chooses the way.
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    socket.connect((to, 9)).ok()?;
    let IpAddr::V4(usual) = socket.local_addr().ok()?.ip() else { return None };
    better(to, usual, &adapters())
}

fn better(to: Ipv4Addr, usual: Ipv4Addr, adapters: &[Adapter]) -> Option<Ipv4Addr> {
    let near = || adapters.iter().filter(|a| a.reaches(to));
    if near().any(|a| a.ip == usual) {
        return None;
    }
    near().min_by_key(|a| a.metric).map(|a| a.ip)
}

fn adapters() -> Vec<Adapter> {
    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    let mut size = 32 << 10;
    // The list may grow between two calls.
    for _ in 0..3 {
        let mut buffer = vec![0u64; size as usize / 8 + 1];
        let first: *mut IP_ADAPTER_ADDRESSES_LH = buffer.as_mut_ptr().cast();
        // SAFETY: the buffer is aligned and at least `size` bytes; the list points into it.
        unsafe {
            match GetAdaptersAddresses(AF_INET.0.into(), flags, None, Some(first), &mut size) {
                0 => return listed(first),
                111 => {} // ERROR_BUFFER_OVERFLOW: `size` is now what it takes.
                _ => break,
            }
        }
    }
    Vec::new()
}

/// # Safety
/// `at` is null or the start of a list from `GetAdaptersAddresses` for IPv4.
unsafe fn listed(mut at: *const IP_ADAPTER_ADDRESSES_LH) -> Vec<Adapter> {
    let mut found = Vec::new();
    unsafe {
        while let Some(adapter) = at.as_ref() {
            let mut address = adapter.FirstUnicastAddress;
            while let Some(a) = address.as_ref().filter(|_| adapter.OperStatus == IfOperStatusUp) {
                if let Some(s) = a.Address.lpSockaddr.cast::<SOCKADDR_IN>().as_ref() {
                    let ip = Ipv4Addr::from_bits(u32::from_be(s.sin_addr.S_un.S_addr));
                    found.push(Adapter { ip, prefix: a.OnLinkPrefixLength, metric: adapter.Ipv4Metric });
                }
                address = a.Next;
            }
            at = adapter.Next;
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn ip(s: &str) -> Ipv4Addr {
        s.parse().unwrap()
    }

    fn at(s: &str, prefix: u8, metric: u32) -> Adapter {
        Adapter { ip: ip(s), prefix, metric }
    }

    #[test]
    fn a_vpn_that_takes_over_the_home_network_is_passed_by() {
        let phone = ip("192.168.7.30");
        let (vpn, slow, fast) = (at("100.64.0.5", 32, 5), at("192.168.7.21", 24, 50), at("192.168.7.20", 24, 35));
        let all = [vpn, slow, fast];
        assert_eq!(better(phone, vpn.ip, &all), Some(fast.ip), "the adapter Windows would take without the VPN");
        assert_eq!(better(phone, fast.ip, &all), None, "already direct");
        assert_eq!(better(phone, slow.ip, &all), None, "the user prefers the other adapter");
        assert_eq!(better(ip("192.168.8.30"), vpn.ip, &all), None, "a phone elsewhere needs the VPN");
        assert_eq!(better(ip("100.64.0.9"), vpn.ip, &all), None, "so does one in it");
        assert!(!at("10.0.0.1", 0, 1).reaches(phone));
    }

    #[test]
    fn the_adapters_are_read_from_windows() {
        let all = adapters();
        assert!(all.iter().any(|a| a.ip.is_loopback() && a.prefix == 8), "{} found", all.len());
        assert_eq!(past_a_vpn(Ipv4Addr::LOCALHOST.into()), None);
    }

    fn run<T>(test: impl Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(test)
    }

    #[test]
    fn a_connection_starts_from_the_address_asked_for_and_answers_at_once() {
        run(async {
            let phone = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let from = ip("127.0.0.7");
            let stream = open(phone.local_addr().unwrap(), Some(from)).await.unwrap();
            assert_eq!(phone.accept().await.unwrap().1.ip(), from);
            assert!(stream.nodelay().unwrap());
            answer_at_once(&stream).expect("Windows takes the setting");
        });
    }

    /// Needs another machine or WSL, as Windows does not answer late to itself: run
    /// `python3 crates/link/fixtures/small_packets.py` there, and this with `MIRROR_PEER=<its IP>:5599`.
    #[test]
    #[ignore = "needs a peer, see above"]
    fn small_packets_do_not_come_in_bursts() {
        let peer = std::env::var("MIRROR_PEER").expect("MIRROR_PEER").parse().unwrap();
        let mut gaps = run(async {
            let mut stream = open(peer, None).await.unwrap();
            let (mut buffer, mut gaps, mut last) = ([0; 4096], Vec::new(), Instant::now());
            let mut feedback = tokio::time::interval(Duration::from_millis(50));
            loop {
                tokio::select! {
                    n = stream.read(&mut buffer) => {
                        if n.unwrap() == 0 {
                            break gaps;
                        }
                        gaps.push(std::mem::replace(&mut last, Instant::now()).elapsed());
                    }
                    _ = feedback.tick() => stream.write_all(&[0; 80]).await.unwrap(),
                }
            }
        });
        gaps.sort();
        let of = |percent: usize| gaps[gaps.len() * percent / 100];
        println!("{} reads, median {:.1?}, 95% {:.1?}", gaps.len(), of(50), of(95));
        assert!(of(50) < Duration::from_millis(20), "median {:?}", of(50));
    }
}
