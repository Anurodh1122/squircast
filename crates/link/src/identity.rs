//! Tests that only the paired iPhone is accepted. The check itself is in the patched `idevice`
//! (third_party/idevice/src/sni.rs); these run through its public API and our Wi-Fi search, so they
//! also fail if the patch is no longer used.

use idevice::{Idevice, IdeviceError, pairing_file::PairingFile};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
use rustls::{ServerConfig, SupportedProtocolVersion, crypto::ring, sign, version};
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio_rustls::TlsAcceptor;

macro_rules! file {
    ($name:literal) => {
        include_bytes!(concat!("../fixtures/tls/", $name)).as_slice()
    };
}
const PHONE: &[u8] = file!("phone.pem");
const PHONE_V1: &[u8] = file!("phone-v1.pem");
const PHONE_KEY: &[u8] = file!("phone.key");
const OTHER: &[u8] = file!("other.pem");
const OTHER_KEY: &[u8] = file!("other.key");

fn der(pem: &[u8]) -> CertificateDer<'static> {
    CertificateDer::from_pem_slice(pem).unwrap()
}

/// The pairing record of the phone with this certificate.
pub fn record(device: &[u8]) -> PairingFile {
    PairingFile {
        device_certificate: der(device),
        host_private_key: file!("host.key").to_vec(),
        host_certificate: der(file!("host.pem")),
        root_private_key: Vec::new(),
        root_certificate: der(file!("host.pem")),
        system_buid: "test".into(),
        host_id: "test".into(),
        escrow_bag: None,
        wifi_mac_address: "02:00:00:aa:bb:45".into(),
        udid: None,
    }
}

/// A TLS server that shows `cert` and signs with `key`, also when the two do not belong together.
#[allow(deprecated)] // ring alone, as in the app
fn server(cert: &[u8], key: &[u8], version: &'static SupportedProtocolVersion) -> TlsAcceptor {
    let key = ring::sign::any_supported_type(&PrivateKeyDer::from_pem_slice(key).unwrap()).unwrap();
    let shown = sign::SingleCertAndKey::from(sign::CertifiedKey::new(vec![der(cert)], key));
    let config = ServerConfig::builder_with_provider(Arc::new(ring::default_provider()))
        .with_protocol_versions(&[version])
        .unwrap()
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(shown));
    TlsAcceptor::from(Arc::new(config))
}

fn run<T>(test: impl Future<Output = T>) -> T {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    rt.block_on(async { tokio::time::timeout(std::time::Duration::from_secs(20), test).await.expect("hung") })
}

/// Why a device showing `cert` and signing with `key` is refused, if it is.
fn refusal(record: &PairingFile, cert: &[u8], key: &[u8], version: &'static SupportedProtocolVersion) -> Option<rustls::Error> {
    run(async {
        let (ours, theirs) = tokio::io::duplex(16384);
        let mut phone = Idevice::new(Box::new(ours), "test");
        let acceptor = server(cert, key, version);
        let (result, accepted) = tokio::join!(phone.start_session(record, false), acceptor.accept(theirs));
        match result {
            Ok(()) => {
                accepted.unwrap();
                None
            }
            Err(IdeviceError::Socket(e)) => Some(e.get_ref().and_then(|e| e.downcast_ref::<rustls::Error>()).expect("a TLS error").clone()),
            Err(IdeviceError::Rustls(e)) => Some(e),
            Err(e) => panic!("{e:?}"),
        }
    })
}

#[test]
fn only_the_key_in_the_pairing_record_is_accepted() {
    use rustls::CertificateError::{ApplicationVerificationFailure, BadSignature};
    for v in [&version::TLS12, &version::TLS13] {
        for paired in [PHONE, PHONE_V1] {
            let record = record(paired);
            // Issued again, or as X.509 v1: the key counts.
            for shown in [PHONE, PHONE_V1] {
                assert_eq!(refusal(&record, shown, PHONE_KEY, v), None, "{v:?}");
                // The phone's certificate is no secret. Without its private key it is worth nothing.
                assert_eq!(refusal(&record, shown, OTHER_KEY, v), Some(BadSignature.into()), "{v:?}");
            }
            // Issued by the same computer, as for a second phone paired with it.
            assert_eq!(refusal(&record, OTHER, OTHER_KEY, v), Some(ApplicationVerificationFailure.into()), "{v:?}");
        }
    }
}

#[test]
fn a_record_without_a_readable_device_key_connects_to_nothing() {
    let mut broken = record(PHONE);
    for bytes in [Vec::new(), vec![0x30, 0x84, 0xff, 0xff, 0xff, 0xff], der(PHONE)[..200].to_vec()] {
        broken.device_certificate = bytes.into();
        assert!(run(async {
            let (ours, _theirs) = tokio::io::duplex(16384);
            Idevice::new(Box::new(ours), "test").start_session(&broken, false).await
        })
        .is_err());
    }
}

async fn read(s: &mut (impl AsyncRead + Unpin)) -> std::io::Result<plist::Dictionary> {
    let mut body = vec![0; s.read_u32().await? as usize];
    s.read_exact(&mut body).await?;
    Ok(plist::from_bytes(&body).unwrap())
}

async fn answer(s: &mut (impl AsyncWrite + Unpin), key: &str, value: plist::Value) {
    let mut body = Vec::new();
    plist::to_writer_xml(&mut body, &plist::Dictionary::from_iter([(key.to_string(), value)])).unwrap();
    s.write_u32(body.len() as u32).await.unwrap();
    s.write_all(&body).await.unwrap();
    s.flush().await.unwrap();
}

/// Something at `ip` that speaks lockdown like an iPhone. Gives what it was asked inside TLS.
async fn fake_phone(listener: tokio::net::TcpListener, cert: &[u8], key: &[u8]) -> Vec<String> {
    let (mut s, _) = listener.accept().await.unwrap();
    loop {
        let ask = read(&mut s).await.unwrap();
        if ask["Request"].as_string() == Some("StartSession") {
            answer(&mut s, "EnableSessionSSL", true.into()).await;
            break;
        }
        answer(&mut s, "Value", "27.0".into()).await;
    }
    let mut asked = Vec::new();
    let Ok(mut s) = server(cert, key, &version::TLS13).accept(s).await else { return asked };
    while let Ok(ask) = read(&mut s).await {
        asked.push(ask["Key"].as_string().unwrap_or_default().to_string());
        answer(&mut s, "Value", "iPhone17,1".into()).await;
    }
    asked
}

#[test]
fn an_impostor_on_the_network_is_refused_and_told_nothing() {
    let search = |ip: [u8; 4], cert: &'static [u8], key: &'static [u8]| {
        run(async move {
            let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::from(ip), 62078)).await.unwrap();
            let record = record(PHONE);
            tokio::join!(async { crate::wifi::accepts(ip.into(), &record).await }, fake_phone(listener, cert, key))
        })
    };
    assert_eq!(search([127, 0, 77, 1], PHONE, PHONE_KEY), (true, vec!["ProductType".to_string()]));
    assert_eq!(search([127, 0, 77, 2], OTHER, OTHER_KEY), (false, vec![]));
    assert_eq!(search([127, 0, 77, 3], PHONE, OTHER_KEY), (false, vec![]));
}
