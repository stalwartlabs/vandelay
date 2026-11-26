/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use ureq::Agent;
use ureq::config::{Config, RedirectAuthHeaders};
use ureq::tls::{RootCerts, TlsConfig};
use ureq::unversioned::resolver::DefaultResolver;
use ureq::unversioned::transport::{ConnectProxyConnector, Connector, TcpConnector};
use url::Url;

use crate::logging::Logger;
use crate::net::budget::{Budget, Permit, ThrottleScope};
use crate::net::retry::{Jitter, RateLimit, RetryPolicy};
use crate::net::tls::{CertFingerprint, TlsConnector, TlsRefusal};
use crate::sync::cancel::{Cancel, Cancelled};

const USER_AGENT: &str = concat!("vandelay/", env!("CARGO_PKG_VERSION"));
const EXCERPT_LIMIT: usize = 512;
const ELLIPSIS: &str = "...";
const REPLACEMENT: &str = "\u{FFFD}";
const UNREADABLE_URL: &str = "<unreadable URL>";
const MALFORMED_LOCATION: &str = "location header is malformed";
const MISSING_URI_PART: &str = " is missing ";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TlsPolicy {
    Verify,
    AcceptInvalid,
    Pinned {
        host: Box<str>,
        pin: CertFingerprint,
    },
}

impl TlsPolicy {
    pub fn pinned(host: &str, pin: CertFingerprint) -> TlsPolicy {
        TlsPolicy::Pinned {
            host: TlsPolicy::bare_host(host)
                .to_ascii_lowercase()
                .into_boxed_str(),
            pin,
        }
    }

    pub fn pin_for(&self, host: &str) -> Option<CertFingerprint> {
        match self {
            TlsPolicy::Pinned { host: pinned, pin }
                if TlsPolicy::bare_host(host).eq_ignore_ascii_case(pinned) =>
            {
                Some(*pin)
            }
            TlsPolicy::Verify | TlsPolicy::AcceptInvalid | TlsPolicy::Pinned { .. } => None,
        }
    }

    pub fn bare_host(host: &str) -> &str {
        host.strip_prefix('[')
            .and_then(|inner| inner.strip_suffix(']'))
            .unwrap_or(host)
    }
}

#[derive(Debug, Clone)]
pub struct ClientOptions {
    pub retry: RetryPolicy,
    pub tls: TlsPolicy,
    pub logger: Logger,
    pub budget: Budget,
    pub cancel: Cancel,
}

impl ClientOptions {
    pub fn ungated(&self) -> ClientOptions {
        ClientOptions {
            budget: Budget::default(),
            ..self.clone()
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Redirects {
    Follow,
    Manual,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Methods {
    Standard,
    Extended,
}

#[derive(Debug, Clone, Copy)]
pub struct AgentProfile {
    pub redirects: Redirects,
    pub methods: Methods,
    pub max_body: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RetryStats {
    pub retries_observed: u64,
    pub retry_after_sleeps: u64,
}

#[derive(Debug, Default)]
pub struct TransferStats {
    retries: AtomicU64,
    retry_after_sleeps: AtomicU64,
    requests: AtomicU64,
}

impl TransferStats {
    pub fn snapshot(&self) -> RetryStats {
        RetryStats {
            retries_observed: self.retries.load(Ordering::Relaxed),
            retry_after_sleeps: self.retry_after_sleeps.load(Ordering::Relaxed),
        }
    }

    pub fn requests(&self) -> u64 {
        self.requests.load(Ordering::Relaxed)
    }

    pub fn note_request(&self) {
        self.requests.fetch_add(1, Ordering::Relaxed);
    }

    pub fn note_retry(&self) {
        self.retries.fetch_add(1, Ordering::Relaxed);
    }

    pub fn note_retry_after(&self) {
        self.retry_after_sleeps.fetch_add(1, Ordering::Relaxed);
    }
}

pub struct HttpCore {
    agent: Agent,
    retry: RetryPolicy,
    tls: TlsPolicy,
    max_body: u64,
    scope: ThrottleScope,
    rate_limit: RateLimit,
    jitter: Jitter,
    stats: TransferStats,
    logger: Logger,
    budget: Budget,
    cancel: Cancel,
}

impl HttpCore {
    pub fn new(options: ClientOptions, profile: AgentProfile) -> HttpCore {
        let mut builder = options
            .retry
            .apply_timeouts(Config::builder())
            .http_status_as_error(false)
            .redirect_auth_headers(RedirectAuthHeaders::SameHost)
            .tls_config(
                TlsConfig::builder()
                    .unversioned_rustls_crypto_provider(Arc::new(
                        rustls::crypto::aws_lc_rs::default_provider(),
                    ))
                    .root_certs(RootCerts::PlatformVerifier)
                    .disable_verification(options.tls == TlsPolicy::AcceptInvalid)
                    .build(),
            );
        if profile.methods == Methods::Extended {
            builder = builder.allow_non_standard_methods(true);
        }
        if profile.redirects == Redirects::Manual {
            builder = builder.max_redirects(0);
        }
        let config = builder.build();
        let agent = match TlsConnector::new(&options.tls) {
            Some(tls) => Agent::with_parts(
                config,
                ().chain(ConnectProxyConnector::default())
                    .chain(TcpConnector::default())
                    .chain(tls),
                DefaultResolver::default(),
            ),
            None => config.new_agent(),
        };
        HttpCore {
            agent,
            retry: options.retry,
            tls: options.tls,
            max_body: profile.max_body,
            scope: ThrottleScope::Host,
            rate_limit: RateLimit::new(),
            jitter: Jitter::new(),
            stats: TransferStats::default(),
            logger: options.logger,
            budget: options.budget,
            cancel: options.cancel,
        }
    }

    pub fn with_throttle(mut self, scope: ThrottleScope) -> HttpCore {
        self.scope = scope;
        self
    }

    pub fn agent(&self) -> &Agent {
        &self.agent
    }

    pub fn retry(&self) -> &RetryPolicy {
        &self.retry
    }

    pub fn tls(&self) -> &TlsPolicy {
        &self.tls
    }

    pub fn max_body(&self) -> u64 {
        self.max_body
    }

    fn rate_limit(&self) -> &RateLimit {
        self.budget.rate(self.scope).unwrap_or(&self.rate_limit)
    }

    fn cooldown(&self) -> Result<(), Cancelled> {
        if self.budget.is_gated() {
            self.budget.cooldown(&self.cancel)
        } else {
            self.rate_limit.cooldown().wait(&self.cancel)
        }
    }

    pub(crate) fn cooling(&self) -> bool {
        if self.budget.is_gated() {
            self.budget.cooling()
        } else {
            self.rate_limit.cooldown().remaining().is_some()
        }
    }

    pub fn hold_off(&self, url: &str, delay: Duration) {
        self.rate_limit().cooldown().arm(delay);
        self.report_throttle(url, delay);
    }

    pub fn on_success(&self) {
        self.rate_limit().on_success();
    }

    pub fn throttle_level(&self) -> u32 {
        self.rate_limit().level()
    }

    pub fn sleep(&self, delay: Duration) -> Result<(), Cancelled> {
        self.cancel.sleep(delay)
    }

    pub fn logger(&self) -> &Logger {
        &self.logger
    }

    pub fn permit(&self) -> Result<Permit, Cancelled> {
        loop {
            self.cooldown()?;
            let permit = self.budget.request(&self.cancel)?;
            if !self.cooling() {
                return Ok(permit);
            }
        }
    }

    pub fn cancel(&self) -> &Cancel {
        &self.cancel
    }

    pub fn stats(&self) -> &TransferStats {
        &self.stats
    }

    pub fn user_agent(&self) -> &'static str {
        USER_AGENT
    }

    pub fn backoff(&self, attempt: u32) -> Duration {
        self.retry.backoff(attempt, &self.jitter)
    }

    pub fn throttle(&self, url: &str, retry_after: Option<Duration>) -> Duration {
        let wait = self
            .rate_limit()
            .on_throttle(&self.retry, &self.jitter, retry_after);
        self.report_throttle(url, wait);
        wait
    }

    fn report_throttle(&self, url: &str, wait: Duration) {
        if self.logger.has_channel() {
            let host = Url::parse(url).ok();
            self.logger.throttled(
                host.as_ref().and_then(Url::host_str).unwrap_or_default(),
                wait,
            );
        }
    }

    pub fn is_cross_host(requested: &str, landed: &str) -> bool {
        match (Url::parse(requested), Url::parse(landed)) {
            (Ok(a), Ok(b)) => {
                a.host_str() != b.host_str()
                    || a.port_or_known_default() != b.port_or_known_default()
            }
            _ => false,
        }
    }
}

#[derive(Debug)]
pub enum TransportError {
    Io(io::Error),
    Timeout(ureq::Timeout),
    HostNotFound,
    ConnectionFailed,
    BodyStalled,
    Tls(&'static str),
    Handshake(rustls::Error),
    TooManyRedirects,
    RedirectFailed,
    TlsRequired,
    Other(ureq::Error),
}

impl TransportError {
    pub fn is_connect(&self) -> bool {
        matches!(
            self,
            TransportError::Handshake(_)
                | TransportError::Tls(_)
                | TransportError::TooManyRedirects
                | TransportError::RedirectFailed
                | TransportError::TlsRequired
                | TransportError::Other(_)
        )
    }
}

impl From<ureq::Error> for TransportError {
    fn from(err: ureq::Error) -> TransportError {
        match err {
            ureq::Error::Io(e) => match TlsRefusal::of(&e) {
                Some(TlsRefusal(tls)) => TransportError::Handshake(tls.clone()),
                None => TransportError::Io(e),
            },
            ureq::Error::Rustls(tls) => TransportError::Handshake(tls),
            ureq::Error::Timeout(t) => TransportError::Timeout(t),
            ureq::Error::HostNotFound => TransportError::HostNotFound,
            ureq::Error::ConnectionFailed => TransportError::ConnectionFailed,
            ureq::Error::BodyStalled => TransportError::BodyStalled,
            ureq::Error::Tls(m) => TransportError::Tls(m),
            ureq::Error::TooManyRedirects => TransportError::TooManyRedirects,
            ureq::Error::RedirectFailed => TransportError::RedirectFailed,
            ureq::Error::TlsRequired => TransportError::TlsRequired,
            other => TransportError::Other(other),
        }
    }
}

impl fmt::Display for TransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TransportError::Io(e) => write!(f, "io: {e}"),
            TransportError::Timeout(t) => write!(f, "timeout: {t}"),
            TransportError::HostNotFound => f.write_str("host not found"),
            TransportError::ConnectionFailed => f.write_str("connection failed"),
            TransportError::BodyStalled => f.write_str("body stalled"),
            TransportError::Tls(m) => write!(f, "tls: {m}"),
            TransportError::Handshake(e) => write!(f, "tls: {}", TlsRefusal(e)),
            TransportError::TooManyRedirects => f.write_str("too many redirects"),
            TransportError::RedirectFailed => f.write_str("redirect failed"),
            TransportError::TlsRequired => {
                f.write_str("server requires TLS but transport is unsecured")
            }
            TransportError::Other(e) => UreqFailure(e).fmt(f),
        }
    }
}

pub(crate) struct UreqFailure<'a>(pub(crate) &'a ureq::Error);

impl fmt::Display for UreqFailure<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            ureq::Error::BadUri(reason) => match reason.rsplit_once(MISSING_URI_PART) {
                Some((_, part)) => write!(f, "bad uri: missing {part}"),
                None => self.0.fmt(f),
            },
            ureq::Error::Protocol(e) if e.to_string().starts_with(MALFORMED_LOCATION) => {
                write!(f, "protocol: {MALFORMED_LOCATION}")
            }
            other => other.fmt(f),
        }
    }
}

pub struct LoggedUrl<'a>(pub &'a str);

impl fmt::Display for LoggedUrl<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if !self.0.contains(['@', '?', '#']) {
            return f.write_str(self.0);
        }
        let parsed = Url::parse(self.0).ok();
        let Some((url, host)) = parsed
            .as_ref()
            .and_then(|url| url.host_str().map(|host| (url, host)))
        else {
            return f.write_str(UNREADABLE_URL);
        };
        write!(f, "{}://{host}", url.scheme())?;
        if let Some(port) = url.port() {
            write!(f, ":{port}")?;
        }
        f.write_str(url.path())
    }
}

#[derive(Debug, Clone, Copy)]
pub struct BodyExcerpt<'a>(pub &'a [u8]);

impl fmt::Display for BodyExcerpt<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut budget = EXCERPT_LIMIT;
        for chunk in self.0.utf8_chunks() {
            let valid = chunk.valid();
            if valid.len() > budget {
                let cut = valid.floor_char_boundary(budget);
                f.write_str(valid.get(..cut).unwrap_or_default())?;
                return f.write_str(ELLIPSIS);
            }
            f.write_str(valid)?;
            budget -= valid.len();
            if !chunk.invalid().is_empty() {
                if REPLACEMENT.len() > budget {
                    return f.write_str(ELLIPSIS);
                }
                f.write_str(REPLACEMENT)?;
                budget -= REPLACEMENT.len();
            }
        }
        Ok(())
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/net/http/tests.rs"]
mod tests;
