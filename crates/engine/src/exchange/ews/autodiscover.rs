/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::{self, Write};
use std::mem;

use quick_xml::NsReader;
use quick_xml::events::Event;
use serde_json::Value;
use ureq::Body;
use ureq::http::Response;
use url::{Origin, Url};

use crate::exchange::ews::client::{HTTP_REDIRECTS, MAX_REDIRECTS};
use crate::exchange::ews::error::EwsError;
use crate::exchange::ews::srv::SrvRecord;
use crate::net::encode::{Percent, SafeSet};
use crate::net::http::{AgentProfile, ClientOptions, HttpCore, LoggedUrl, Methods, Redirects};
use crate::net::xml::{Entity, XmlEscape};

const V2_HOST: &str = "https://outlook.office365.com";
const POX_PATH: &str = "/autodiscover/autodiscover.xml";
const POX_REQ_NS: &str =
    "http://schemas.microsoft.com/exchange/autodiscover/outlook/requestschema/2006";
const POX_RESP_NS: &str =
    "http://schemas.microsoft.com/exchange/autodiscover/outlook/responseschema/2006a";
const POX_MAX_BODY: u64 = 2 * 1024 * 1024;
const HTTPS_PORT: u16 = 443;
const MAX_ADDRESS_REDIRECTS: u8 = 4;
const MAX_URL_REDIRECTS: u8 = 1;
const PROFILE: AgentProfile = AgentProfile {
    redirects: Redirects::Manual,
    methods: Methods::Standard,
    max_body: POX_MAX_BODY,
};

#[derive(Debug, Clone)]
pub struct DiscoveryResult {
    pub ews_url: String,
    pub source: DiscoverySource,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiscoverySource {
    V2,
    V1,
    SuppliedUrl,
}

impl fmt::Display for DiscoverySource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            DiscoverySource::V2 => "found by Autodiscover v2",
            DiscoverySource::V1 => "found by Autodiscover v1",
            DiscoverySource::SuppliedUrl => "from --url",
        })
    }
}

#[derive(Debug, Clone)]
enum PoxOutcome {
    EwsUrl(String),
    RedirectAddr(String),
    RedirectUrl(String),
    Refused(String),
    Failed,
}

enum Sent {
    Answer(Response<Body>),
    Refused(String),
}

struct Trusted {
    origins: Vec<Origin>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PoxElement {
    Protocol,
    Type,
    EwsUrl,
    Action,
    RedirectAddr,
    RedirectUrl,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PoxField {
    Type,
    EwsUrl,
    Action,
    RedirectAddr,
    RedirectUrl,
}

pub struct Autodiscover {
    core: HttpCore,
}

impl Autodiscover {
    pub fn new(options: ClientOptions) -> Autodiscover {
        Autodiscover {
            core: HttpCore::new(options.ungated(), PROFILE),
        }
    }

    pub fn discover(&self, email: Option<&str>) -> Result<DiscoveryResult, EwsError> {
        let Some(email) = email else {
            return Err(EwsError::AutodiscoverFailed(
                "either --url or --mailbox is required".to_owned(),
            ));
        };
        let mut refused = Vec::new();
        let first = Autodiscover::pox_candidates(Autodiscover::domain(email)?);
        match self.v2(V2_HOST, &Trusted::of(V2_HOST, &first), email) {
            Ok(PoxOutcome::EwsUrl(url)) => {
                return Ok(DiscoveryResult {
                    ews_url: url,
                    source: DiscoverySource::V2,
                });
            }
            Ok(PoxOutcome::Refused(origin)) => refused.push(origin),
            _ => {}
        }
        let mut tried: usize = 0;
        let mut redirects: u8 = 0;
        let mut url_redirects: u8 = 0;
        let mut current_email = email.to_owned();
        'outer: loop {
            let candidates = Autodiscover::pox_candidates(Autodiscover::domain(&current_email)?);
            let trusted = Trusted::of(V2_HOST, &candidates);
            for candidate in &candidates {
                tried += 1;
                match self.v1(&trusted, candidate, &current_email) {
                    Ok(PoxOutcome::EwsUrl(url)) => {
                        return Ok(DiscoveryResult {
                            ews_url: url,
                            source: DiscoverySource::V1,
                        });
                    }
                    Ok(PoxOutcome::RedirectAddr(addr)) => {
                        if redirects >= MAX_ADDRESS_REDIRECTS {
                            return Err(EwsError::AutodiscoverLoop);
                        }
                        redirects += 1;
                        current_email = addr;
                        continue 'outer;
                    }
                    Ok(PoxOutcome::RedirectUrl(url)) => {
                        if url_redirects >= MAX_URL_REDIRECTS {
                            return Err(EwsError::AutodiscoverLoop);
                        }
                        url_redirects += 1;
                        tried += 1;
                        match self.v1(&trusted, &url, &current_email) {
                            Ok(PoxOutcome::EwsUrl(u)) => {
                                return Ok(DiscoveryResult {
                                    ews_url: u,
                                    source: DiscoverySource::V1,
                                });
                            }
                            Ok(PoxOutcome::Refused(origin)) => refused.push(origin),
                            _ => {}
                        }
                    }
                    Ok(PoxOutcome::Refused(origin)) => refused.push(origin),
                    Err(_) | Ok(PoxOutcome::Failed) => {}
                }
            }
            break;
        }
        if let Ok(domain) = Autodiscover::domain(&current_email) {
            refused.extend(Autodiscover::srv_origins(SrvRecord::lookup(&format!(
                "_autodiscover._tcp.{domain}"
            ))));
        }
        if refused.is_empty() {
            return Err(EwsError::AutodiscoverFailed(format!(
                "tried {tried} candidate(s), none returned a v1 EwsUrl"
            )));
        }
        refused.sort_unstable();
        refused.dedup();
        Err(EwsError::AutodiscoverFailed(format!(
            "tried {tried} candidate(s), none returned a v1 EwsUrl; not asked: {}; pass --url",
            refused.join(", ")
        )))
    }

    fn domain(email: &str) -> Result<&str, EwsError> {
        email
            .split('@')
            .nth(1)
            .ok_or_else(|| EwsError::AutodiscoverFailed("--mailbox is not an email".to_owned()))
    }

    fn send(&self, trusted: &Trusted, url: &str, post: Option<&[u8]>) -> Result<Sent, EwsError> {
        let mut current = Url::parse(url)
            .map_err(|e| EwsError::AutodiscoverFailed(format!("{}: {e}", LoggedUrl(url))))?;
        for _ in 0..=MAX_REDIRECTS {
            if !trusted.allows(&current) {
                return Ok(Sent::Refused(current.origin().ascii_serialization()));
            }
            let agent = self.core.agent();
            let resp = match post {
                Some(body) => agent
                    .post(current.as_str())
                    .header("Content-Type", "text/xml; charset=utf-8")
                    .send(body),
                None => agent
                    .get(current.as_str())
                    .header("Accept", "application/json")
                    .call(),
            }
            .map_err(|e| EwsError::Transport(format!("autodiscover: {e}")))?;
            if !HTTP_REDIRECTS.contains(&resp.status().as_u16()) {
                return Ok(Sent::Answer(resp));
            }
            current = resp
                .headers()
                .get("location")
                .and_then(|value| value.to_str().ok())
                .and_then(|location| current.join(location).ok())
                .ok_or_else(|| {
                    EwsError::AutodiscoverFailed(format!(
                        "{} redirected without a usable Location",
                        current.origin().ascii_serialization()
                    ))
                })?;
        }
        Err(EwsError::AutodiscoverLoop)
    }

    fn v2(&self, base: &str, trusted: &Trusted, email: &str) -> Result<PoxOutcome, EwsError> {
        let mut url = format!("{base}/autodiscover/autodiscover.json?Email=");
        Percent::encode_into(&mut url, email, SafeSet::Unreserved);
        url.push_str("&Protocol=Ews");
        let mut resp = match self.send(trusted, &url, None)? {
            Sent::Answer(resp) => resp,
            Sent::Refused(origin) => return Ok(PoxOutcome::Refused(origin)),
        };
        let status = resp.status().as_u16();
        if !(200..300).contains(&status) {
            return Err(EwsError::AutodiscoverFailed(format!(
                "v2 returned http {status}"
            )));
        }
        let body: Value = resp
            .body_mut()
            .read_json()
            .map_err(|e| EwsError::Malformed(format!("v2 body: {e}")))?;
        let protocol = body
            .get("Protocol")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !protocol.eq_ignore_ascii_case("Ews") {
            return Err(EwsError::AutodiscoverFailed(format!(
                "v2 returned protocol {protocol:?}"
            )));
        }
        body.get("Url")
            .and_then(Value::as_str)
            .map(|url| PoxOutcome::EwsUrl(url.to_owned()))
            .ok_or_else(|| EwsError::AutodiscoverFailed("v2 missing Url".to_owned()))
    }

    fn pox_candidates(domain: &str) -> [String; 2] {
        [
            format!("https://autodiscover.{domain}{POX_PATH}"),
            format!("https://{domain}{POX_PATH}"),
        ]
    }

    fn srv_origins(records: Vec<SrvRecord>) -> impl Iterator<Item = String> {
        records
            .into_iter()
            .filter_map(|SrvRecord { target, port, .. }| {
                let mut url = format!("https://{}", target.trim_end_matches('.'));
                if port != HTTPS_PORT {
                    let _ = write!(url, ":{port}");
                }
                Url::parse(&url)
                    .ok()
                    .map(|url| url.origin().ascii_serialization())
            })
    }

    fn v1(&self, trusted: &Trusted, url: &str, email: &str) -> Result<PoxOutcome, EwsError> {
        let body = format!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
             <Autodiscover xmlns=\"{POX_REQ_NS}\">\
             <Request><EMailAddress>{}</EMailAddress>\
             <AcceptableResponseSchema>{POX_RESP_NS}</AcceptableResponseSchema>\
             </Request></Autodiscover>",
            XmlEscape(email)
        );
        let mut resp = match self.send(trusted, url, Some(body.as_bytes()))? {
            Sent::Answer(resp) => resp,
            Sent::Refused(origin) => return Ok(PoxOutcome::Refused(origin)),
        };
        let status = resp.status().as_u16();
        if !(200..300).contains(&status) {
            return Err(EwsError::AutodiscoverFailed(format!(
                "{url} returned http {status}"
            )));
        }
        let bytes = resp
            .body_mut()
            .with_config()
            .limit(POX_MAX_BODY)
            .read_to_vec()
            .map_err(|e| EwsError::Malformed(format!("v1 body: {e}")))?;
        PoxOutcome::parse(&bytes)
    }
}

impl Trusted {
    fn of(v2: &str, candidates: &[String]) -> Trusted {
        Trusted {
            origins: [v2]
                .into_iter()
                .chain(candidates.iter().map(String::as_str))
                .filter_map(|url| Url::parse(url).ok())
                .map(|url| url.origin())
                .collect(),
        }
    }

    fn allows(&self, url: &Url) -> bool {
        self.origins.contains(&url.origin())
    }
}

impl PoxElement {
    fn of(local: &str) -> Option<PoxElement> {
        hashify::map_ignore_case!(
            local.as_bytes(),
            PoxElement,
            "Protocol" => PoxElement::Protocol,
            "Type" => PoxElement::Type,
            "EwsUrl" => PoxElement::EwsUrl,
            "Action" => PoxElement::Action,
            "RedirectAddr" => PoxElement::RedirectAddr,
            "RedirectUrl" => PoxElement::RedirectUrl,
        )
        .copied()
    }
}

impl PoxOutcome {
    fn parse(body: &[u8]) -> Result<PoxOutcome, EwsError> {
        let mut xml = NsReader::from_reader(body);
        xml.config_mut().trim_text(true);
        let mut buf = Vec::new();
        let mut current: Option<PoxField> = None;
        let mut current_type: Option<String> = None;
        let mut ews_url: Option<String> = None;
        let mut redirect_addr: Option<String> = None;
        let mut redirect_url: Option<String> = None;
        let mut action: Option<String> = None;
        let mut cur = String::new();
        loop {
            buf.clear();
            let (_, ev) = xml.read_resolved_event_into(&mut buf)?;
            match ev {
                Event::Start(e) => {
                    cur.clear();
                    current = match PoxElement::of(e.local_name().into_inner()) {
                        Some(PoxElement::Protocol) => {
                            current_type = None;
                            None
                        }
                        Some(PoxElement::Type) => Some(PoxField::Type),
                        Some(PoxElement::EwsUrl) => {
                            matches!(current_type.as_deref(), Some("EXPR" | "EXCH"))
                                .then_some(PoxField::EwsUrl)
                        }
                        Some(PoxElement::Action) => Some(PoxField::Action),
                        Some(PoxElement::RedirectAddr) => Some(PoxField::RedirectAddr),
                        Some(PoxElement::RedirectUrl) => Some(PoxField::RedirectUrl),
                        None => None,
                    };
                }
                Event::End(e) => {
                    if let Some(field) = current.take() {
                        let text = Some(mem::take(&mut cur));
                        match field {
                            PoxField::Type => current_type = text,
                            PoxField::EwsUrl => ews_url = text,
                            PoxField::Action => action = text,
                            PoxField::RedirectAddr => redirect_addr = text,
                            PoxField::RedirectUrl => redirect_url = text,
                        }
                    }
                    cur.clear();
                    if PoxElement::of(e.local_name().into_inner()) == Some(PoxElement::Protocol) {
                        current_type = None;
                    }
                }
                Event::Text(t) => cur.push_str(&t),
                Event::CData(c) => cur.push_str(&c),
                Event::GeneralRef(g) => {
                    if let Some(c) = Entity::from_ref(&g) {
                        cur.push(c);
                    }
                }
                Event::Eof => break,
                _ => {}
            }
        }
        if let Some(addr) = redirect_addr.filter(|_| action.as_deref() == Some("redirectAddr")) {
            return Ok(PoxOutcome::RedirectAddr(addr));
        }
        if let Some(url) = redirect_url.filter(|_| action.as_deref() == Some("redirectUrl")) {
            return Ok(PoxOutcome::RedirectUrl(url));
        }
        Ok(ews_url.map_or(PoxOutcome::Failed, PoxOutcome::EwsUrl))
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/exchange/ews/autodiscover/tests.rs"]
mod tests;
