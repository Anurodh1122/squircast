// Changed for SquirCast (see SQUIRCAST.md). Upstream 0.1.68 accepted every certificate and every
// handshake signature here. Adapted from https://github.com/Derrors/idevice, tag v0.1.68-9 (MIT).
//
// A lockdown certificate has no DNS name, may be X.509 v1 and may be issued again. What identifies
// a paired device is its public key: the one in the pairing record's DeviceCertificate.

use rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, Error, PeerMisbehaved, SignatureScheme,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::{WebPkiSupportedAlgorithms, verify_tls13_signature_with_raw_key},
    pki_types::{
        CertificateDer, PrivateKeyDer, ServerName, SubjectPublicKeyInfoDer, UnixTime,
        pem::PemObject,
    },
};
use std::sync::Arc;

use crate::{IdeviceError, pairing_file::PairingFile};

const INTEGER: u8 = 0x02;
const BIT_STRING: u8 = 0x03;
const SEQUENCE: u8 = 0x30;
const VERSION: u8 = 0xa0;

/// One DER element.
struct Tlv<'a> {
    full: &'a [u8],
    value: &'a [u8],
    rest: &'a [u8],
}

/// Reads the element at the front of `input`, which must have this tag and a strict DER length.
fn read(input: &[u8], tag: u8) -> Option<Tlv<'_>> {
    let (&found, after) = input.split_first()?;
    let (&first, after) = after.split_first()?;
    if found != tag {
        return None;
    }
    let (len, body) = if first < 0x80 {
        (usize::from(first), after)
    } else {
        let count = usize::from(first & 0x7f);
        if !(1..=4).contains(&count) || after.len() < count {
            return None;
        }
        let (octets, body) = after.split_at(count);
        let len = octets
            .iter()
            .fold(0u64, |len, &b| len << 8 | u64::from(b));
        // DER takes the shortest form only.
        if octets[0] == 0 || len < 0x80 {
            return None;
        }
        (usize::try_from(len).ok()?, body)
    };
    if body.len() < len {
        return None;
    }
    let (value, rest) = body.split_at(len);
    Some(Tlv {
        full: &input[..input.len() - rest.len()],
        value,
        rest,
    })
}

/// The SubjectPublicKeyInfo of a certificate.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PublicKey {
    /// The whole element: algorithm, parameters and key. This is what is compared.
    spki: Vec<u8>,
    /// The inside of its AlgorithmIdentifier.
    algorithm: Vec<u8>,
    /// The key itself.
    key: Vec<u8>,
}

impl PublicKey {
    /// Also takes X.509 v1 and v2, which webpki refuses.
    fn of(cert: &[u8]) -> Option<Self> {
        let cert = read(cert, SEQUENCE).filter(|c| c.rest.is_empty())?;
        let tbs = read(cert.value, SEQUENCE)?;
        let mut at = tbs.value;
        // The version is left out in v1.
        if at.first() == Some(&VERSION) {
            at = read(at, VERSION)?.rest;
        }
        // Serial number, signature algorithm, issuer, validity, subject.
        for tag in [INTEGER, SEQUENCE, SEQUENCE, SEQUENCE, SEQUENCE] {
            at = read(at, tag)?.rest;
        }
        let spki = read(at, SEQUENCE)?;
        let algorithm = read(spki.value, SEQUENCE)?;
        let key = read(algorithm.rest, BIT_STRING).filter(|k| k.rest.is_empty())?;
        // The first octet counts unused bits: none in a key.
        let (0, key) = key.value.split_first().map(|(n, k)| (*n, k))? else {
            return None;
        };
        (!key.is_empty()).then(|| Self {
            spki: spki.full.to_vec(),
            algorithm: algorithm.value.to_vec(),
            key: key.to_vec(),
        })
    }
}

/// Accepts only the paired device: its certificate must carry the public key from the pairing
/// record, and the handshake must be signed with the private key that belongs to it.
#[derive(Debug)]
struct PairedDeviceVerifier {
    device: PublicKey,
    algorithms: WebPkiSupportedAlgorithms,
}

impl PairedDeviceVerifier {
    fn check(&self, cert: &CertificateDer<'_>) -> Result<(), Error> {
        match PublicKey::of(cert) {
            Some(key) if key == self.device => Ok(()),
            _ => Err(CertificateError::ApplicationVerificationFailure.into()),
        }
    }
}

impl ServerCertVerifier for PairedDeviceVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        self.check(end_entity)?;
        Ok(ServerCertVerified::assertion())
    }

    // Not rustls' verify_tls12_signature: it parses the certificate with webpki, which refuses v1.
    // The signature itself is checked by the same algorithms.
    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.check(cert)?;
        let (_, algorithms) = self
            .algorithms
            .mapping
            .iter()
            .find(|(scheme, _)| *scheme == dss.scheme)
            .ok_or(PeerMisbehaved::SignedHandshakeWithUnadvertisedSigScheme)?;
        let signed = algorithms
            .iter()
            .filter(|a| a.public_key_alg_id().as_ref() == self.device.algorithm)
            .any(|a| {
                a.verify_signature(&self.device.key, message, dss.signature())
                    .is_ok()
            });
        if signed {
            Ok(HandshakeSignatureValid::assertion())
        } else {
            Err(CertificateError::BadSignature.into())
        }
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.check(cert)?;
        let spki = SubjectPublicKeyInfoDer::from(self.device.spki.as_slice());
        verify_tls13_signature_with_raw_key(message, &spki, dss, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

pub fn create_client_config(pairing_file: &PairingFile) -> Result<ClientConfig, IdeviceError> {
    // A record without a readable device key cannot identify the device: no connection.
    let device = PublicKey::of(&pairing_file.device_certificate)
        .ok_or(Error::from(CertificateError::BadEncoding))?;
    let private_key = PrivateKeyDer::from_pem_slice(&pairing_file.host_private_key)?;
    let builder = ClientConfig::builder();
    let algorithms = builder.crypto_provider().signature_verification_algorithms;
    Ok(builder
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(PairedDeviceVerifier { device, algorithms }))
        .with_client_auth_cert(vec![pairing_file.host_certificate.clone()], private_key)?)
}
