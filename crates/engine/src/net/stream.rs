/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt;
use std::io::{self, Read, Write};
use std::mem;
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::{Duration, Instant};

use flate2::{Compress, Compression, Decompress, FlushCompress, FlushDecompress};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, ClientConnection, DigitallySignedStruct, SignatureScheme, StreamOwned};
use url::{Host, Url};

use crate::error::Error;
use crate::net::http::{LoggedUrl, TlsPolicy};
use crate::net::tls::{FingerprintingVerifier, PinnedVerifier};

const SOCKET_TIMEOUT: Duration = Duration::from_secs(60);
const MIN_TIMEOUT: Duration = Duration::from_millis(1);
const INFLATE_CHUNK: usize = 8192;
const INFLATE_RATIO: usize = 8;
const DEFLATE_SLACK: usize = 256;

#[derive(Debug)]
pub enum StreamError {
    Io(io::Error),
    Tls(String),
    CompressedStartTls,
}

impl fmt::Display for StreamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StreamError::Io(e) => write!(f, "transport error: {e}"),
            StreamError::Tls(m) => write!(f, "tls error: {m}"),
            StreamError::CompressedStartTls => {
                f.write_str("protocol error: cannot STARTTLS after COMPRESS DEFLATE")
            }
        }
    }
}

impl From<io::Error> for StreamError {
    fn from(e: io::Error) -> StreamError {
        StreamError::Io(e)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectMode {
    ImplicitTls,
    Plain,
    StartTls,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cleartext {
    Forbid,
    Allow,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UrlTls {
    Implicit,
    Negotiated,
}

#[derive(Debug, Clone, Copy)]
pub struct Scheme {
    pub plain: &'static str,
    pub tls: &'static str,
    pub plain_port: u16,
    pub tls_port: u16,
}

#[derive(Debug, Clone)]
pub struct Endpoint {
    pub host: String,
    pub written_host: Box<str>,
    pub port: u16,
    pub tls: UrlTls,
}

impl Endpoint {
    pub fn parse(url: &str, scheme: &Scheme) -> Result<Endpoint, Error> {
        let parsed = Url::parse(url).map_err(|e| {
            Error::Usage(format!(
                "invalid --url {:?}: {e}",
                LoggedUrl(url).to_string()
            ))
        })?;
        let tls = match parsed.scheme() {
            s if s == scheme.tls => UrlTls::Implicit,
            s if s == scheme.plain => UrlTls::Negotiated,
            other => {
                return Err(Error::Usage(format!(
                    "--url scheme must be {} or {}, got {other}",
                    scheme.plain, scheme.tls
                )));
            }
        };
        let written = parsed
            .host_str()
            .ok_or_else(|| Error::Usage(format!("--url missing host: {}", LoggedUrl(url))))?;
        let host = Host::parse(written)
            .map_err(|e| Error::Usage(format!("invalid --url host {written:?}: {e}")))?
            .to_string();
        let port = parsed.port().unwrap_or(match tls {
            UrlTls::Implicit => scheme.tls_port,
            UrlTls::Negotiated => scheme.plain_port,
        });
        Ok(Endpoint {
            host,
            written_host: written.into(),
            port,
            tls,
        })
    }

    pub fn session_url(&self, scheme: &Scheme) -> String {
        let name = match self.tls {
            UrlTls::Implicit => scheme.tls,
            UrlTls::Negotiated => scheme.plain,
        };
        format!("{name}://{}:{}", self.written_host, self.port)
    }
}

pub struct Connector {
    config: Arc<ClientConfig>,
    pinned: Option<(TlsPolicy, Arc<ClientConfig>)>,
    timeouts: Option<Timeouts>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timeouts {
    pub connect: Duration,
    pub io: Duration,
}

impl Connector {
    pub fn new(tls: &TlsPolicy) -> Result<Connector, StreamError> {
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let builder = || {
            ClientConfig::builder_with_provider(provider.clone())
                .with_safe_default_protocol_versions()
                .map_err(|e| StreamError::Tls(format!("rustls protocol versions: {e}")))
        };
        let config = match tls {
            TlsPolicy::AcceptInvalid => builder()?
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(NoVerify))
                .with_no_client_auth(),
            TlsPolicy::Verify | TlsPolicy::Pinned { .. } => {
                FingerprintingVerifier::client_config(provider.clone())
                    .map_err(|e| StreamError::Tls(format!("rustls verified config: {e}")))?
            }
        };
        let pinned = match tls {
            TlsPolicy::Pinned { pin, .. } => {
                let verifier = Arc::new(PinnedVerifier::new(*pin, &provider));
                let config = builder()?
                    .dangerous()
                    .with_custom_certificate_verifier(verifier)
                    .with_no_client_auth();
                Some((tls.clone(), Arc::new(config)))
            }
            TlsPolicy::Verify | TlsPolicy::AcceptInvalid => None,
        };
        Ok(Connector {
            config: Arc::new(config),
            pinned,
            timeouts: None,
        })
    }

    pub fn with_timeouts(self, timeouts: Timeouts) -> Connector {
        Connector {
            timeouts: Some(Timeouts {
                connect: timeouts.connect.max(MIN_TIMEOUT),
                io: timeouts.io.max(MIN_TIMEOUT),
            }),
            ..self
        }
    }

    pub fn require_tls(&self, host: &str) -> Result<(), StreamError> {
        match self.pinned_config(host) {
            Some(_) => Err(Connector::plaintext_to_pinned(host)),
            None => Ok(()),
        }
    }

    pub fn connect_plain(&self, host: &str, port: u16) -> Result<Stream, StreamError> {
        self.require_tls(host)?;
        Ok(Stream::Tcp(self.tcp(host, port)?))
    }

    pub fn connect_starttls(&self, host: &str, port: u16) -> Result<Stream, StreamError> {
        Ok(Stream::Tcp(self.tcp(host, port)?))
    }

    pub fn connect_tls(&self, host: &str, port: u16) -> Result<Stream, StreamError> {
        let tcp = self.tcp(host, port)?;
        self.wrap_tls(tcp, host)
    }

    fn pinned_config(&self, host: &str) -> Option<&Arc<ClientConfig>> {
        self.pinned
            .as_ref()
            .filter(|(policy, _)| policy.pin_for(host).is_some())
            .map(|(_, config)| config)
    }

    #[cold]
    fn plaintext_to_pinned(host: &str) -> StreamError {
        StreamError::Tls(format!(
            "{host} has a pinned certificate and is reachable over TLS only"
        ))
    }

    fn tcp(&self, host: &str, port: u16) -> Result<TcpStream, StreamError> {
        let host = TlsPolicy::bare_host(host);
        let (tcp, io) = match self.timeouts {
            Some(timeouts) => (
                Connector::connect_within(host, port, timeouts.connect)?,
                timeouts.io,
            ),
            None => (TcpStream::connect((host, port))?, SOCKET_TIMEOUT),
        };
        tcp.set_read_timeout(Some(io))?;
        tcp.set_write_timeout(Some(io))?;
        tcp.set_nodelay(true)?;
        Ok(tcp)
    }

    pub fn connect_within(host: &str, port: u16, limit: Duration) -> io::Result<TcpStream> {
        let started = Instant::now();
        let mut last = None;
        for addr in (host, port).to_socket_addrs()? {
            let remaining = limit.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("connecting to {host} took longer than {limit:?}"),
                ));
            }
            match TcpStream::connect_timeout(&addr, remaining) {
                Ok(tcp) => return Ok(tcp),
                Err(e) => last = Some(e),
            }
        }
        Err(last.unwrap_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("{host} resolved to no address"),
            )
        }))
    }

    fn wrap_tls(&self, tcp: TcpStream, host: &str) -> Result<Stream, StreamError> {
        let server_name = ServerName::try_from(TlsPolicy::bare_host(host).to_owned())
            .map_err(|e| StreamError::Tls(format!("invalid server name {host}: {e}")))?;
        let config = self.pinned_config(host).unwrap_or(&self.config).clone();
        let conn = ClientConnection::new(config, server_name)
            .map_err(|e| StreamError::Tls(format!("rustls client: {e}")))?;
        Ok(Stream::Tls(Box::new(StreamOwned::new(conn, tcp))))
    }
}

pub enum Stream {
    Tcp(TcpStream),
    Tls(Box<StreamOwned<ClientConnection, TcpStream>>),
    Deflate(Box<Deflate>),
    Closed,
    #[cfg(all(test, vandelay_tests))]
    Mock(Box<test_support::MockStream>),
}

impl Stream {
    pub fn is_tls(&self) -> bool {
        match self {
            Stream::Tls(_) => true,
            Stream::Deflate(deflate) => deflate.inner.is_tls(),
            Stream::Tcp(_) | Stream::Closed => false,
            #[cfg(all(test, vandelay_tests))]
            Stream::Mock(_) => false,
        }
    }

    pub fn take(&mut self) -> Stream {
        mem::replace(self, Stream::Closed)
    }

    pub fn upgrade_tls(self, connector: &Connector, host: &str) -> Result<Stream, StreamError> {
        match self {
            Stream::Tcp(tcp) => connector.wrap_tls(tcp, host),
            Stream::Deflate(_) => Err(StreamError::CompressedStartTls),
            other => Ok(other),
        }
    }

    pub fn compress(self, primer: &[u8]) -> Stream {
        Stream::Deflate(Box::new(Deflate {
            inner: self,
            decompress: Decompress::new(false),
            compress: Compress::new(Compression::default(), false),
            rx_raw: primer.to_vec(),
            rx_raw_pos: 0,
            rx_decoded: Vec::new(),
            rx_decoded_pos: 0,
            tx: Vec::new(),
        }))
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Stream::Tcp(tcp) => tcp.read(buf),
            Stream::Tls(tls) => tls.read(buf),
            Stream::Deflate(deflate) => deflate.read(buf),
            Stream::Closed => Ok(0),
            #[cfg(all(test, vandelay_tests))]
            Stream::Mock(mock) => mock.read(buf),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Stream::Tcp(tcp) => tcp.write(buf),
            Stream::Tls(tls) => tls.write(buf),
            Stream::Deflate(deflate) => deflate.write(buf),
            Stream::Closed => Ok(buf.len()),
            #[cfg(all(test, vandelay_tests))]
            Stream::Mock(mock) => mock.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Stream::Tcp(tcp) => tcp.flush(),
            Stream::Tls(tls) => tls.flush(),
            Stream::Deflate(deflate) => deflate.inner.flush(),
            Stream::Closed => Ok(()),
            #[cfg(all(test, vandelay_tests))]
            Stream::Mock(_) => Ok(()),
        }
    }
}

pub struct Deflate {
    inner: Stream,
    decompress: Decompress,
    compress: Compress,
    rx_raw: Vec<u8>,
    rx_raw_pos: usize,
    rx_decoded: Vec<u8>,
    rx_decoded_pos: usize,
    tx: Vec<u8>,
}

impl Read for Deflate {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        loop {
            if let Some(mut avail) = self.rx_decoded.get(self.rx_decoded_pos..)
                && !avail.is_empty()
            {
                let n = avail.read(out)?;
                self.rx_decoded_pos += n;
                return Ok(n);
            }
            if self.rx_raw_pos >= self.rx_raw.len() {
                self.rx_raw.clear();
                self.rx_raw_pos = 0;
                self.rx_raw.resize(INFLATE_CHUNK, 0);
                let n = self.inner.read(&mut self.rx_raw)?;
                if n == 0 {
                    return Ok(0);
                }
                self.rx_raw.truncate(n);
            }
            self.rx_decoded.clear();
            self.rx_decoded_pos = 0;
            self.rx_decoded
                .resize(out.len().max(INFLATE_CHUNK) * INFLATE_RATIO, 0);
            let in_before = self.decompress.total_in();
            let out_before = self.decompress.total_out();
            self.decompress
                .decompress(
                    self.rx_raw.get(self.rx_raw_pos..).unwrap_or_default(),
                    &mut self.rx_decoded,
                    FlushDecompress::None,
                )
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            let consumed = (self.decompress.total_in() - in_before) as usize;
            let produced = (self.decompress.total_out() - out_before) as usize;
            self.rx_raw_pos += consumed;
            self.rx_decoded.truncate(produced);
            if produced == 0 && consumed == 0 {
                self.rx_raw.clear();
                self.rx_raw_pos = 0;
            }
        }
    }
}

impl Write for Deflate {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.tx.clear();
        self.tx.resize(buf.len() + DEFLATE_SLACK, 0);
        let in_before = self.compress.total_in();
        let out_before = self.compress.total_out();
        self.compress
            .compress(buf, &mut self.tx, FlushCompress::Sync)
            .map_err(io::Error::other)?;
        let consumed = (self.compress.total_in() - in_before) as usize;
        let produced = (self.compress.total_out() - out_before) as usize;
        self.inner
            .write_all(self.tx.get(..produced).unwrap_or_default())?;
        Ok(consumed)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

#[derive(Debug)]
struct NoVerify;

impl ServerCertVerifier for NoVerify {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![
            SignatureScheme::RSA_PKCS1_SHA256,
            SignatureScheme::RSA_PKCS1_SHA384,
            SignatureScheme::RSA_PKCS1_SHA512,
            SignatureScheme::ECDSA_NISTP256_SHA256,
            SignatureScheme::ECDSA_NISTP384_SHA384,
            SignatureScheme::ECDSA_NISTP521_SHA512,
            SignatureScheme::RSA_PSS_SHA256,
            SignatureScheme::RSA_PSS_SHA384,
            SignatureScheme::RSA_PSS_SHA512,
            SignatureScheme::ED25519,
        ]
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/net/stream/test_support.rs"]
pub mod test_support;

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/net/stream/tests.rs"]
mod tests;
