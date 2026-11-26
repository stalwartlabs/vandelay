/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

pub mod spki;

use std::fmt;
use std::io::{self, Read, Write};
use std::str::FromStr;
use std::sync::{Arc, OnceLock};

use self::spki::SubjectKey;
use crate::net::http::TlsPolicy;
use aws_lc_rs::digest::{SHA256, digest};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{
    CryptoProvider, WebPkiSupportedAlgorithms, verify_tls13_signature_with_raw_key,
};
use rustls::pki_types::{
    CertificateDer, ServerName, SignatureVerificationAlgorithm, SubjectPublicKeyInfoDer, UnixTime,
};
use rustls::{
    AlertDescription, CertificateError, ClientConfig, ClientConnection, DigitallySignedStruct,
    DistinguishedName, OtherError, PeerMisbehaved, SignatureScheme, StreamOwned,
};
use rustls_platform_verifier::Verifier;
use ureq::unversioned::transport::time::{Duration, Instant};
use ureq::unversioned::transport::{
    Buffers, ConnectionDetails, Connector, Either, LazyBuffers, NextTimeout, Transport,
    TransportAdapter,
};

const FINGERPRINT_LEN: usize = 32;
const HEX_RADIX: u32 = 16;
const SEPARATOR: u8 = b':';

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct CertFingerprint([u8; FINGERPRINT_LEN]);

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum FingerprintError {
    #[error("a SHA-256 fingerprint has exactly 64 hex digits")]
    Length,
    #[error("a SHA-256 fingerprint may contain only hex digits and colons")]
    Digit,
}

impl CertFingerprint {
    pub const fn new(bytes: [u8; FINGERPRINT_LEN]) -> CertFingerprint {
        CertFingerprint(bytes)
    }

    pub fn of(der: &[u8]) -> CertFingerprint {
        let mut bytes = [0; FINGERPRINT_LEN];
        bytes.copy_from_slice(digest(&SHA256, der).as_ref());
        CertFingerprint(bytes)
    }

    pub fn as_bytes(&self) -> &[u8; FINGERPRINT_LEN] {
        &self.0
    }

    fn nibble(byte: u8) -> Result<u8, FingerprintError> {
        char::from(byte)
            .to_digit(HEX_RADIX)
            .and_then(|digit| u8::try_from(digit).ok())
            .ok_or(FingerprintError::Digit)
    }
}

impl FromStr for CertFingerprint {
    type Err = FingerprintError;

    fn from_str(text: &str) -> Result<CertFingerprint, FingerprintError> {
        let mut nibbles = text
            .trim()
            .bytes()
            .filter(|&byte| byte != SEPARATOR)
            .map(CertFingerprint::nibble);
        let mut bytes = [0; FINGERPRINT_LEN];
        for byte in &mut bytes {
            let (Some(high), Some(low)) = (nibbles.next(), nibbles.next()) else {
                return Err(FingerprintError::Length);
            };
            *byte = (high? << 4) | low?;
        }
        match nibbles.next() {
            None => Ok(CertFingerprint(bytes)),
            Some(_) => Err(FingerprintError::Length),
        }
    }
}

impl fmt::Display for CertFingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut separator = "";
        for byte in &self.0 {
            write!(f, "{separator}{byte:02X}")?;
            separator = ":";
        }
        Ok(())
    }
}

impl fmt::Debug for CertFingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "CertFingerprint({self})")
    }
}

#[derive(Debug)]
pub struct PinnedVerifier {
    pin: CertFingerprint,
    algorithms: WebPkiSupportedAlgorithms,
}

impl PinnedVerifier {
    pub fn new(pin: CertFingerprint, provider: &CryptoProvider) -> PinnedVerifier {
        PinnedVerifier {
            pin,
            algorithms: provider.signature_verification_algorithms,
        }
    }

    pub fn client_config(pin: CertFingerprint) -> Result<ClientConfig, rustls::Error> {
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let verifier = Arc::new(PinnedVerifier::new(pin, &provider));
        Ok(ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()?
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_no_client_auth())
    }

    #[cold]
    fn unsupported_for_key(
        algorithms: &[&dyn SignatureVerificationAlgorithm],
        key: &SubjectKey<'_>,
    ) -> rustls::Error {
        rustls::Error::InvalidCertificate(
            CertificateError::UnsupportedSignatureAlgorithmForPublicKeyContext {
                signature_algorithm_id: algorithms
                    .first()
                    .map(|algorithm| algorithm.signature_alg_id().as_ref().to_vec())
                    .unwrap_or_default(),
                public_key_algorithm_id: key.algorithm.to_vec(),
            },
        )
    }

    #[cold]
    fn mismatch(&self, presented: CertFingerprint) -> rustls::Error {
        rustls::Error::InvalidCertificate(CertificateError::Other(OtherError(Arc::new(
            PinMismatch {
                presented,
                pinned: self.pin,
            },
        ))))
    }
}

#[derive(Debug, thiserror::Error)]
#[error("server certificate SHA-256 {presented} does not match the pinned {pinned}")]
struct PinMismatch {
    presented: CertFingerprint,
    pinned: CertFingerprint,
}

#[derive(Debug, thiserror::Error)]
#[error(
    "{} (the certificate is not trusted; to accept it, set its SHA-256 fingerprint {presented} as the certificate pin)",
    UntrustedCertificate::cause_text(cause)
)]
struct UntrustedCertificate {
    presented: CertFingerprint,
    cause: CertificateError,
}

impl UntrustedCertificate {
    fn cause_text(cause: &CertificateError) -> &dyn fmt::Display {
        match cause {
            CertificateError::Other(other) => &other.0,
            cause => cause,
        }
    }

    fn covers(cause: &CertificateError) -> bool {
        matches!(
            cause,
            CertificateError::UnknownIssuer
                | CertificateError::NotValidForName
                | CertificateError::NotValidForNameContext { .. }
                | CertificateError::Expired
                | CertificateError::ExpiredContext { .. }
                | CertificateError::NotValidYet
                | CertificateError::NotValidYetContext { .. }
                | CertificateError::UnhandledCriticalExtension
                | CertificateError::InvalidPurpose
                | CertificateError::InvalidPurposeContext { .. }
                | CertificateError::Other(_)
        )
    }

    #[cold]
    fn refusal(error: rustls::Error, leaf: &CertificateDer<'_>) -> rustls::Error {
        match error {
            rustls::Error::InvalidCertificate(cause) if UntrustedCertificate::covers(&cause) => {
                rustls::Error::InvalidCertificate(CertificateError::Other(OtherError(Arc::new(
                    UntrustedCertificate {
                        presented: CertFingerprint::of(leaf),
                        cause,
                    },
                ))))
            }
            error => error,
        }
    }
}

#[derive(Debug)]
pub struct FingerprintingVerifier<V> {
    inner: V,
}

impl<V: ServerCertVerifier> FingerprintingVerifier<V> {
    pub fn new(inner: V) -> FingerprintingVerifier<V> {
        FingerprintingVerifier { inner }
    }
}

impl FingerprintingVerifier<Verifier> {
    pub fn client_config(provider: Arc<CryptoProvider>) -> Result<ClientConfig, rustls::Error> {
        let verifier = Arc::new(FingerprintingVerifier::new(Verifier::new(
            provider.clone(),
        )?));
        Ok(ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()?
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_no_client_auth())
    }
}

impl<V: ServerCertVerifier> ServerCertVerifier for FingerprintingVerifier<V> {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        self.inner
            .verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now)
            .map_err(|error| UntrustedCertificate::refusal(error, end_entity))
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.inner.supported_verify_schemes()
    }

    fn requires_raw_public_keys(&self) -> bool {
        self.inner.requires_raw_public_keys()
    }

    fn root_hint_subjects(&self) -> Option<&[DistinguishedName]> {
        self.inner.root_hint_subjects()
    }
}

pub struct TlsRefusal<'a>(pub &'a rustls::Error);

impl fmt::Display for TlsRefusal<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            rustls::Error::InvalidCertificate(CertificateError::Other(other)) => {
                write!(f, "invalid peer certificate: {}", other.0)
            }
            tls => tls.fmt(f),
        }
    }
}

impl<'a> TlsRefusal<'a> {
    pub fn of(err: &'a io::Error) -> Option<TlsRefusal<'a>> {
        err.get_ref()
            .and_then(|inner| inner.downcast_ref::<rustls::Error>())
            .filter(|tls| TlsRefusal::covers(tls))
            .map(TlsRefusal)
    }

    pub fn covers(tls: &rustls::Error) -> bool {
        match tls {
            rustls::Error::InvalidCertificate(_)
            | rustls::Error::NoCertificatesPresented
            | rustls::Error::PeerIncompatible(_) => true,
            rustls::Error::AlertReceived(alert) => matches!(
                alert,
                AlertDescription::HandshakeFailure
                    | AlertDescription::ProtocolVersion
                    | AlertDescription::InsufficientSecurity
                    | AlertDescription::BadCertificate
                    | AlertDescription::UnsupportedCertificate
                    | AlertDescription::CertificateRevoked
                    | AlertDescription::CertificateExpired
                    | AlertDescription::CertificateUnknown
                    | AlertDescription::UnknownCA
                    | AlertDescription::AccessDenied
                    | AlertDescription::UnrecognisedName
                    | AlertDescription::NoApplicationProtocol
                    | AlertDescription::CertificateRequired
            ),
            _ => false,
        }
    }
}

impl ServerCertVerifier for PinnedVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let presented = CertFingerprint::of(end_entity);
        if presented == self.pin {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(self.mismatch(presented))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        if !matches!(
            dss.scheme,
            SignatureScheme::RSA_PKCS1_SHA1
                | SignatureScheme::RSA_PKCS1_SHA256
                | SignatureScheme::RSA_PKCS1_SHA384
                | SignatureScheme::RSA_PKCS1_SHA512
                | SignatureScheme::RSA_PSS_SHA256
                | SignatureScheme::RSA_PSS_SHA384
                | SignatureScheme::RSA_PSS_SHA512
                | SignatureScheme::ECDSA_SHA1_Legacy
                | SignatureScheme::ECDSA_NISTP256_SHA256
                | SignatureScheme::ECDSA_NISTP384_SHA384
                | SignatureScheme::ECDSA_NISTP521_SHA512
                | SignatureScheme::ED25519
                | SignatureScheme::ED448
        ) {
            return Err(PeerMisbehaved::SignedHandshakeWithUnadvertisedSigScheme.into());
        }
        let algorithms = self
            .algorithms
            .mapping
            .iter()
            .find(|(scheme, _)| *scheme == dss.scheme)
            .map(|(_, algorithms)| *algorithms)
            .ok_or(PeerMisbehaved::SignedHandshakeWithUnadvertisedSigScheme)?;
        let key = SubjectKey::of(cert)?;
        let algorithm = algorithms
            .iter()
            .find(|algorithm| algorithm.public_key_alg_id().as_ref() == key.algorithm)
            .ok_or_else(|| PinnedVerifier::unsupported_for_key(algorithms, &key))?;
        algorithm
            .verify_signature(key.key, message, dss.signature())
            .map_err(|_| CertificateError::BadSignature)?;
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        let key = SubjectKey::of(cert)?;
        verify_tls13_signature_with_raw_key(
            message,
            &SubjectPublicKeyInfoDer::from(key.info),
            dss,
            &self.algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

pub struct TlsConnector {
    pinned: Option<(TlsPolicy, Result<Arc<ClientConfig>, rustls::Error>)>,
    verified: OnceLock<Result<Arc<ClientConfig>, rustls::Error>>,
}

impl TlsConnector {
    pub fn new(policy: &TlsPolicy) -> Option<TlsConnector> {
        let pinned = match policy {
            TlsPolicy::AcceptInvalid => return None,
            TlsPolicy::Verify => None,
            TlsPolicy::Pinned { pin, .. } => Some((
                policy.clone(),
                PinnedVerifier::client_config(*pin).map(Arc::new),
            )),
        };
        Some(TlsConnector {
            pinned,
            verified: OnceLock::new(),
        })
    }

    fn pinned_config(&self, host: &str) -> Option<&Result<Arc<ClientConfig>, rustls::Error>> {
        self.pinned
            .as_ref()
            .filter(|(policy, _)| policy.pin_for(host).is_some())
            .map(|(_, config)| config)
    }

    fn verified_config(&self) -> &Result<Arc<ClientConfig>, rustls::Error> {
        self.verified.get_or_init(|| {
            FingerprintingVerifier::client_config(Arc::new(
                rustls::crypto::aws_lc_rs::default_provider(),
            ))
            .map(Arc::new)
        })
    }

    fn server_name(host: &str) -> Result<ServerName<'static>, ureq::Error> {
        ServerName::try_from(TlsPolicy::bare_host(host))
            .map(|name| name.to_owned())
            .map_err(|_| ureq::Error::Tls("invalid server name for TLS"))
    }

    fn remaining(after: Duration, started: Instant, now: Instant) -> Duration {
        match (after, started, now) {
            (Duration::Exact(limit), Instant::Exact(started), Instant::Exact(now)) => {
                Duration::Exact(limit.saturating_sub(now.saturating_duration_since(started)))
            }
            (after, _, _) => after,
        }
    }
}

impl fmt::Debug for TlsConnector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TlsConnector")
    }
}

impl<In: Transport> Connector<In> for TlsConnector {
    type Out = Either<In, TlsTransport>;

    fn connect(
        &self,
        details: &ConnectionDetails<'_>,
        chained: Option<In>,
    ) -> Result<Option<Self::Out>, ureq::Error> {
        let Some(transport) = chained else {
            return Ok(None);
        };
        let host = details.uri.host().ok_or(ureq::Error::HostNotFound)?;
        let pinned = self.pinned_config(host);
        if !details.needs_tls() || transport.is_tls() {
            return match pinned {
                Some(_) => Err(ureq::Error::Tls(
                    "a pinned host is reachable over pinned TLS only",
                )),
                None => Ok(Some(Either::A(transport))),
            };
        }
        let config = pinned
            .unwrap_or_else(|| self.verified_config())
            .as_ref()
            .map_err(|e| e.clone())?
            .clone();
        let mut conn = ClientConnection::new(config, TlsConnector::server_name(host)?)?;
        let mut sock = TransportAdapter::new(transport.boxed(), details.current_time.clone());
        let mut timeout = details.timeout;
        timeout.after =
            TlsConnector::remaining(timeout.after, details.now, (details.current_time)());
        sock.set_timeout(timeout);
        conn.complete_io(&mut sock)?;
        Ok(Some(Either::B(TlsTransport {
            buffers: LazyBuffers::new(
                details.config.input_buffer_size(),
                details.config.output_buffer_size(),
            ),
            stream: StreamOwned { conn, sock },
        })))
    }
}

pub struct TlsTransport {
    buffers: LazyBuffers,
    stream: StreamOwned<ClientConnection, TransportAdapter>,
}

impl fmt::Debug for TlsTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TlsTransport")
    }
}

impl Transport for TlsTransport {
    fn buffers(&mut self) -> &mut dyn Buffers {
        &mut self.buffers
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), ureq::Error> {
        self.stream.get_mut().set_timeout(timeout);
        let output = self
            .buffers
            .output()
            .get(..amount)
            .ok_or(ureq::Error::Tls("output beyond the transport buffer"))?;
        self.stream.write_all(output)?;
        Ok(())
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, ureq::Error> {
        self.stream.get_mut().set_timeout(timeout);
        let amount = self.stream.read(self.buffers.input_append_buf())?;
        self.buffers.input_appended(amount);
        Ok(amount > 0)
    }

    fn is_open(&mut self) -> bool {
        self.stream.get_mut().get_mut().is_open()
    }

    fn is_tls(&self) -> bool {
        true
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/net/tls/tests.rs"]
mod tests;
