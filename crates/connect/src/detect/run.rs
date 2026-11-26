/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::Write as _;
use std::time::{Duration, Instant};

use smallvec::SmallVec;
use url::Url;
use vandelay_engine::imap::session::IMAP;
use vandelay_engine::managesieve::session::SIEVE;
use vandelay_engine::net::stream::{ConnectMode, Scheme, Timeouts};
use vandelay_engine::sync::cancel::Cancelled;

use super::autoconfig::{Socket, TcpServer};
use super::classify::Hint;
use super::dns::{DnsError, Resolver, Service, Srv};
use super::http::{Fetched, HttpProber, MICROSOFT_AUTHORITY, PROBE_DEADLINE, WellKnown};
use super::report::{DetectedField, Detection, FieldValue, Outcome, ProbeLine, Query, Side};
use super::{Confidence, Evidence, Probe, SystemGuess, sanitised};
use crate::Cx;

mod lookup;
mod mail;
mod web;

const SPF_PREFIX: &str = "v=spf1";
const UNSUPPORTED: &str = "unsupported on this platform";
const NO_RECORDS: &str = "no records";
const NOT_OFFERED: &str = "service not offered";
const NO_GREETING: &str = "no greeting text";
const NO_IMPLEMENTATION: &str = "no IMPLEMENTATION capability";
const NO_MAIL_HOST: &str = "no IMAP server answered";
const NO_FINGERPRINT: &str = "no product fingerprint";
const NOT_FOUND: &str = "not found";
const NO_SERVERS: &str = "no usable server";
const REDIRECT_NOT_FOLLOWED: &str = "redirect not followed";
const PUBLISHED: &str = "autoconfig named the IMAP server";
const AUTOCONFIG_HOST: &str = "autoconfig.";
const AUTODISCOVER_HOST: &str = "autodiscover.";
const AUTOCONFIG_PATH: &str = "mail/config-v1.1.xml";
const AUTOCONFIG_ADDRESS: &str = "emailaddress";
const WELL_KNOWN_AUTOCONFIG: &str = ".well-known/autoconfig/mail/config-v1.1.xml";
const AUTODISCOVER_XML: &str = "autodiscover/autodiscover.xml";
const AUTODISCOVER_JSON: [&str; 3] = ["autodiscover", "autodiscover.json", "v1.0"];
const AUTODISCOVER_PROTOCOL: (&str, &str) = ("Protocol", "AutodiscoverV1");
const HOST_PREFIXES: [&str; 2] = ["mail.", "imap."];
const SUBMISSION_PORT: u16 = 587;
const NO_BANNER: &str = "no banner text";
const NO_SUBMISSION: &str = "no SMTP submission banner";
const MAX_HOSTS: usize = 5;
const SOURCE_SERVICES: [Service; 4] = [
    Service::Imaps,
    Service::Jmap,
    Service::Caldavs,
    Service::Carddavs,
];
const TARGET_SERVICES: [Service; 1] = [Service::Jmap];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WebBase {
    pub scheme: &'static str,
    pub host: Option<&'static str>,
    pub port: Option<u16>,
}

#[derive(Debug, Clone)]
pub struct Endpoints {
    pub imaps_port: u16,
    pub imap_port: u16,
    pub sieve_port: u16,
    pub smtp_port: u16,
    pub web: WebBase,
    pub microsoft: Option<Url>,
    pub deadline: Duration,
}

pub struct Detector {
    resolver: Result<Resolver, DnsError>,
    endpoints: Endpoints,
}

pub fn run(
    query: &Query,
    side: Side,
    cx: &Cx<'_>,
    on_line: &mut dyn FnMut(&ProbeLine),
) -> Detection {
    Detector::new(Resolver::system(), Endpoints::default()).run(query, side, cx, on_line)
}

impl WebBase {
    pub const HTTPS: WebBase = WebBase {
        scheme: "https",
        host: None,
        port: None,
    };

    fn url(self, host: &str, port: Option<u16>) -> Option<Url> {
        let host = self.host.unwrap_or(host);
        let mut text = String::with_capacity(self.scheme.len() + host.len() + 10);
        let _ = write!(text, "{}://{host}", self.scheme);
        if let Some(port) = port.or(self.port) {
            let _ = write!(text, ":{port}");
        }
        text.push('/');
        Url::parse(&text).ok()
    }
}

impl Default for Endpoints {
    fn default() -> Endpoints {
        Endpoints {
            imaps_port: IMAP.tls_port,
            imap_port: IMAP.plain_port,
            sieve_port: SIEVE.plain_port,
            smtp_port: SUBMISSION_PORT,
            web: WebBase::HTTPS,
            microsoft: Url::parse(MICROSOFT_AUTHORITY).ok(),
            deadline: PROBE_DEADLINE,
        }
    }
}

impl Endpoints {
    fn greeting_timeouts(&self) -> Timeouts {
        Timeouts {
            connect: self.deadline,
            io: self.deadline,
        }
    }
}

impl Detector {
    pub fn new(resolver: Result<Resolver, DnsError>, endpoints: Endpoints) -> Detector {
        Detector {
            resolver,
            endpoints,
        }
    }

    pub fn run(
        &self,
        query: &Query,
        side: Side,
        cx: &Cx<'_>,
        on_line: &mut dyn FnMut(&ProbeLine),
    ) -> Detection {
        let mut run = Run {
            endpoints: &self.endpoints,
            cx,
            lines: Vec::new(),
            on_line,
            hints: Vec::new(),
            fields: Vec::new(),
            migration_proxy: None,
        };
        let _ = run.probe(&self.resolver, query, side);
        let guess = SystemGuess::conclude(run.hints);
        let mut fields = run.fields;
        if let Some(guess) = guess
            .as_ref()
            .filter(|guess| guess.confidence == Confidence::High)
        {
            fields.retain(|value| value.field.used_by(guess.system));
        }
        Detection {
            guess,
            fields,
            migration_proxy: run.migration_proxy,
            log: run.lines,
        }
    }
}

#[derive(Default)]
struct Dns {
    mx: Option<(Box<str>, u16)>,
    cloud: bool,
    imaps: Option<(Srv, u16)>,
    jmap: Option<(Srv, u16)>,
    caldavs: Option<(Srv, u16)>,
    carddavs: Option<(Srv, u16)>,
}

struct Candidate {
    host: Box<str>,
    endpoint: Option<(u16, Socket)>,
    confidence: Confidence,
    evidence: Option<u16>,
}

#[derive(Default)]
struct Published {
    imap: Option<(TcpServer, u16)>,
    sieve: Option<(TcpServer, u16)>,
}

type Indices = SmallVec<[u16; 2]>;

struct Run<'a> {
    endpoints: &'a Endpoints,
    cx: &'a Cx<'a>,
    lines: Vec<ProbeLine>,
    on_line: &'a mut dyn FnMut(&ProbeLine),
    hints: Vec<Hint>,
    fields: Vec<FieldValue>,
    migration_proxy: Option<Evidence>,
}

impl Dns {
    fn slot(&mut self, service: Service) -> Option<&mut Option<(Srv, u16)>> {
        match service {
            Service::Imaps => Some(&mut self.imaps),
            Service::Jmap => Some(&mut self.jmap),
            Service::Caldavs => Some(&mut self.caldavs),
            Service::Carddavs => Some(&mut self.carddavs),
            Service::Submissions => None,
        }
    }
}

impl Run<'_> {
    fn probe(
        &mut self,
        resolver: &Result<Resolver, DnsError>,
        query: &Query,
        side: Side,
    ) -> Result<(), Cancelled> {
        let domain = query.domain().as_str();
        let dns = self.dns(resolver, domain, side)?;
        let prober = HttpProber::with_deadline(
            self.cx.tls.clone(),
            self.cx.logger.clone(),
            self.cx.cancel.clone(),
            self.endpoints.deadline,
        );
        if side == Side::Target {
            return self.well_known(
                &prober,
                WellKnown::Jmap,
                DetectedField::TargetJmapSessionUrl,
                domain,
                dns.jmap.as_ref(),
            );
        }
        let mut published = Published::default();
        self.autoconfig(&prober, query, domain, &mut published)?;
        self.autodiscover(&prober, query, domain, &mut published)?;
        let mail_host = self.imap(domain, &dns, published.imap.as_ref())?;
        match (published.sieve, &mail_host) {
            (Some((server, index)), _) => {
                self.sieve(&server.host, server.port, server.socket, Some(index))?;
            }
            (None, Some(host)) => {
                self.sieve(host, self.endpoints.sieve_port, Socket::Plain, None)?;
            }
            (None, None) => {
                self.record(
                    Probe::SieveImplementation,
                    domain,
                    Instant::now(),
                    Outcome::skipped(NO_MAIL_HOST),
                );
            }
        }
        for (kind, field, srv) in [
            (WellKnown::Jmap, DetectedField::JmapSessionUrl, &dns.jmap),
            (WellKnown::Caldav, DetectedField::CaldavUrl, &dns.caldavs),
            (WellKnown::Carddav, DetectedField::CarddavUrl, &dns.carddavs),
        ] {
            self.well_known(&prober, kind, field, domain, srv.as_ref())?;
        }
        if !dns.cloud {
            let smtp_host = mail_host
                .as_deref()
                .or(dns.mx.as_ref().map(|(host, _)| &**host))
                .unwrap_or(domain);
            self.smtp(smtp_host)?;
        }
        self.fingerprints(&prober, mail_host.as_deref().unwrap_or(domain))?;
        self.microsoft(&prober, domain)
    }

    fn field(
        &mut self,
        field: DetectedField,
        value: Box<str>,
        confidence: Confidence,
        evidence: Indices,
    ) {
        self.fields.push(FieldValue {
            field,
            value,
            confidence,
            evidence: evidence.into_iter().collect(),
        });
    }

    fn record(&mut self, probe: Probe, target: &str, started: Instant, outcome: Outcome) -> u16 {
        let index = u16::try_from(self.lines.len()).unwrap_or(u16::MAX);
        let line = ProbeLine {
            index,
            probe,
            target: sanitised(target),
            outcome,
            millis: u32::try_from(started.elapsed().as_millis()).unwrap_or(u32::MAX),
        };
        (self.on_line)(&line);
        self.lines.push(line);
        index
    }
}

#[derive(Clone, Copy)]
enum Secure {
    Implicit,
    Negotiated,
}

impl Secure {
    const fn of(mode: ConnectMode) -> Secure {
        match mode {
            ConnectMode::ImplicitTls => Secure::Implicit,
            ConnectMode::Plain | ConnectMode::StartTls => Secure::Negotiated,
        }
    }

    fn service_url(self, scheme: &Scheme, host: &str, port: u16) -> Option<Box<str>> {
        let (name, default) = match self {
            Secure::Implicit => (scheme.tls, scheme.tls_port),
            Secure::Negotiated => (scheme.plain, scheme.plain_port),
        };
        let mut text = String::with_capacity(name.len() + host.len() + 10);
        let _ = write!(text, "{name}://{host}");
        if port != default {
            let _ = write!(text, ":{port}");
        }
        Url::parse(&text).ok().map(|url| url.as_str().into())
    }
}

impl Candidate {
    fn guessed(host: Box<str>, evidence: Option<u16>) -> Candidate {
        Candidate {
            host,
            endpoint: None,
            confidence: Confidence::Medium,
            evidence,
        }
    }

    fn push_unique(self, candidates: &mut SmallVec<[Candidate; MAX_HOSTS]>) {
        if candidates
            .iter()
            .all(|known| !known.host.eq_ignore_ascii_case(&self.host))
        {
            candidates.push(self);
        }
    }
}

fn prefixed(prefix: &str, domain: &str) -> String {
    let mut host = String::with_capacity(prefix.len() + domain.len());
    host.push_str(prefix);
    host.push_str(domain);
    host
}

fn autodiscover_v2_url(base: &Url, address: &str) -> Option<Url> {
    let mut url = base.clone();
    url.path_segments_mut()
        .ok()?
        .clear()
        .extend(AUTODISCOVER_JSON)
        .push(address);
    url.query_pairs_mut()
        .append_pair(AUTODISCOVER_PROTOCOL.0, AUTODISCOVER_PROTOCOL.1);
    Some(url)
}

fn push_item(detail: &mut String) -> &mut String {
    if !detail.is_empty() {
        detail.push_str(", ");
    }
    detail
}

fn host_name(name: &str) -> &str {
    name.strip_suffix('.').unwrap_or(name)
}

impl Outcome {
    fn missed<T>(fetched: &Fetched<T>) -> Outcome {
        match fetched {
            Fetched::Found(_) => Outcome::absent(NO_SERVERS),
            Fetched::Missing => Outcome::absent(NOT_FOUND),
            Fetched::Redirected(None) => Outcome::absent(REDIRECT_NOT_FOLLOWED),
            Fetched::Redirected(Some(host)) => {
                let mut detail =
                    String::with_capacity(REDIRECT_NOT_FOLLOWED.len() + host.len() + 5);
                let _ = write!(detail, "redirect to {host} not followed");
                Outcome::absent(&detail)
            }
        }
    }

    fn ok_or(detail: &str, empty: &str) -> Outcome {
        Outcome::ok(match detail.is_empty() {
            true => empty,
            false => detail,
        })
    }

    fn ok_or_absent(detail: &str, absent: &str) -> Outcome {
        match detail.is_empty() {
            true => Outcome::absent(absent),
            false => Outcome::ok(detail),
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/connect/src/detect/run/tests.rs"]
mod tests;
