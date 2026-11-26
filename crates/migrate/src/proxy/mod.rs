/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

mod error;
mod wire;

use std::fmt::Write as _;
use std::ops::RangeInclusive;
use std::time::{Duration, Instant};

use serde::Serialize;
use url::{Host, Url};
use vandelay_engine::logging::HttpCall;
use vandelay_engine::net::encode::{Percent, SafeSet};
use vandelay_engine::net::http::{
    AgentProfile, BodyExcerpt, ClientOptions, HttpCore, Methods, Redirects, TlsPolicy,
    TransportError,
};
use vandelay_engine::net::retry::{RetryAfter, RetryWait};
use vandelay_engine::net::token::Secret;

pub use error::ProxyError;
use wire::{DelayBody, ErrorReply, Existed, IdentifierBody, Kicked, MappingBody};
pub use wire::{Destination, Endpoint, EndpointTls, Health, HealthState, Resolution, Unmapped};

const PROTO: &str = "proxy";
const MAX_BODY: u64 = 1024 * 1024;
const LONG_RETRY_THRESHOLD: Duration = Duration::from_secs(10);
const ADMIN_IO_TIMEOUT: Duration = Duration::from_secs(15);
const ADMIN_BACKOFF_CAP: Duration = Duration::from_secs(5);
const ADMIN_MAX_RETRY_AFTER: Duration = Duration::from_secs(10);
const ADMIN_MAX_RETRIES: u32 = 2;
const HTTPS: &str = "https";
const HTTP: &str = "http";
const LOCALHOST: &str = "localhost";
const BEARER: &str = "Bearer ";
const PROFILE: AgentProfile = AgentProfile {
    redirects: Redirects::Manual,
    methods: Methods::Standard,
    max_body: MAX_BODY,
};
const UNAUTHORIZED: u16 = 401;
const TOO_MANY_REQUESTS: u16 = 429;
const BAD_REQUEST: u16 = 400;
const NOT_FOUND: u16 = 404;
const NOT_IMPLEMENTED: u16 = 501;
const REDIRECTION: RangeInclusive<u16> = 300..=399;
const REDIRECT_NOT_FOLLOWED: &str = "redirect not followed";
const UNKNOWN_DESTINATION: &str = "unknown_destination";
const LOOKUP: &str = "GET mappings/lookup";
const HEALTHZ: &str = "/healthz";
const API_PREFIX: &str = "/api/v1/";
const JSON: &str = "application/json";
const ROUTE_RESERVE: usize = 96;

#[derive(Debug, Clone, Copy)]
enum Route<'a> {
    Health,
    Destinations,
    Lookup(&'a str),
    Mapping(&'a str),
    MappingsReload,
    Invalidate,
    Delay(&'a str),
    Kick,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Method {
    Get,
    Put,
    Post,
    Delete,
}

pub struct ProxyAdmin {
    core: HttpCore,
    base: Box<str>,
    bearer: Secret,
}

enum Attempt {
    Response {
        status: u16,
        body: Vec<u8>,
        retry_after: Option<Duration>,
    },
    Transport(TransportError),
    BodyFailed(TransportError),
    Oversize,
}

impl Route<'_> {
    fn write_path(self, url: &mut String) {
        let (path, item) = match self {
            Route::Health => {
                url.push_str(HEALTHZ);
                return;
            }
            Route::Destinations => ("destinations", None),
            Route::Lookup(identifier) => ("mappings/lookup?identifier=", Some(identifier)),
            Route::Mapping(identifier) => ("mappings/", Some(identifier)),
            Route::MappingsReload => ("mappings/reload", None),
            Route::Invalidate => ("cache/invalidate", None),
            Route::Delay(identifier) => ("delays/", Some(identifier)),
            Route::Kick => ("connections/kick", None),
        };
        url.push_str(API_PREFIX);
        url.push_str(path);
        let Some(item) = item else {
            return;
        };
        if let Route::Mapping(_) = self
            && hashify::set!(item.as_bytes(), "lookup", "import", "reload")
            && let Some((first, rest)) = item.split_at_checked(1)
        {
            for byte in first.bytes() {
                let _ = write!(url, "%{byte:02X}");
            }
            url.push_str(rest);
            return;
        }
        Percent::encode_into(url, item, SafeSet::Unreserved);
    }
}

impl Method {
    const fn as_str(self) -> &'static str {
        match self {
            Method::Get => "GET",
            Method::Put => "PUT",
            Method::Post => "POST",
            Method::Delete => "DELETE",
        }
    }
}

impl ProxyAdmin {
    pub fn new(
        admin_url: &Url,
        token: &Secret,
        tls: TlsPolicy,
        mut options: ClientOptions,
    ) -> Result<ProxyAdmin, ProxyError> {
        if !ProxyAdmin::encrypted(admin_url) {
            return Err(ProxyError::Cleartext);
        }
        options.tls = match tls {
            TlsPolicy::AcceptInvalid => TlsPolicy::Verify,
            tls => tls,
        };
        let retry = &mut options.retry;
        retry.io_timeout = ADMIN_IO_TIMEOUT;
        retry.cap = retry.cap.min(ADMIN_BACKOFF_CAP);
        retry.max_retries = retry.max_retries.min(ADMIN_MAX_RETRIES);
        let mut base = admin_url.clone();
        base.set_query(None);
        base.set_fragment(None);
        let mut bearer = String::with_capacity(BEARER.len() + token.expose().len());
        bearer.push_str(BEARER);
        bearer.push_str(token.expose());
        Ok(ProxyAdmin {
            core: HttpCore::new(options, PROFILE),
            base: base.as_str().trim_end_matches('/').into(),
            bearer: Secret::new(bearer),
        })
    }

    fn encrypted(admin_url: &Url) -> bool {
        match admin_url.scheme() {
            HTTPS => true,
            HTTP => match admin_url.host() {
                Some(Host::Ipv4(ip)) => ip.is_loopback(),
                Some(Host::Ipv6(ip)) => ip.is_loopback(),
                Some(Host::Domain(name)) => name.eq_ignore_ascii_case(LOCALHOST),
                None => false,
            },
            _ => false,
        }
    }

    pub fn mapping_url(&self, identifier: &str) -> String {
        self.url(Route::Mapping(identifier))
    }

    pub fn health(&self) -> Result<(), ProxyError> {
        self.call(Method::Get, Route::Health, None).map(drop)
    }

    pub fn destinations(&self) -> Result<Vec<Destination>, ProxyError> {
        let body = self.call(Method::Get, Route::Destinations, None)?;
        serde_json::from_slice(&body).map_err(|e| malformed("GET destinations", &e))
    }

    pub fn resolve(&self, identifier: &str) -> Result<Resolution, ProxyError> {
        let body = self.call(Method::Get, Route::Lookup(identifier), None)?;
        match serde_json::from_slice::<Resolution>(&body) {
            Ok(resolution) if resolution.store_error => Err(ProxyError::Transport(
                format!("{LOOKUP}: mapping store error").into(),
            )),
            Ok(resolution) => Ok(resolution),
            Err(e) => Err(malformed(LOOKUP, &e)),
        }
    }

    pub fn map(&self, identifier: &str, destination: &str) -> Result<(), ProxyError> {
        let body = json(&MappingBody { destination })?;
        self.call(Method::Put, Route::Mapping(identifier), Some(&body))
            .map(drop)
    }

    pub fn unmap(&self, identifier: &str) -> Result<Unmapped, ProxyError> {
        let body = self.call(Method::Delete, Route::Mapping(identifier), None)?;
        match serde_json::from_slice::<Existed>(&body) {
            Ok(Existed { existed: true }) => Ok(Unmapped::Removed),
            Ok(Existed { existed: false }) => Ok(Unmapped::Absent),
            Err(e) => Err(malformed("DELETE mappings", &e)),
        }
    }

    pub fn reload_mappings(&self) -> Result<(), ProxyError> {
        self.call(Method::Post, Route::MappingsReload, None)
            .map(drop)
    }

    pub fn invalidate(&self, identifier: Option<&str>) -> Result<(), ProxyError> {
        let body = match identifier {
            Some(identifier) => Some(json(&IdentifierBody { identifier })?),
            None => None,
        };
        self.call(Method::Post, Route::Invalidate, body.as_deref())
            .map(drop)
    }

    pub fn delay(&self, identifier: &str, seconds: u32) -> Result<(), ProxyError> {
        let body = json(&DelayBody { seconds })?;
        self.call(Method::Put, Route::Delay(identifier), Some(&body))
            .map(drop)
    }

    pub fn kick(&self, identifier: &str) -> Result<u32, ProxyError> {
        let request = json(&IdentifierBody { identifier })?;
        let body = self.call(Method::Post, Route::Kick, Some(&request))?;
        serde_json::from_slice::<Kicked>(&body)
            .map(|answer| answer.kicked)
            .map_err(|e| malformed("POST connections/kick", &e))
    }

    fn url(&self, route: Route<'_>) -> String {
        let mut url = String::with_capacity(self.base.len() + ROUTE_RESERVE);
        url.push_str(&self.base);
        route.write_path(&mut url);
        url
    }

    fn call(
        &self,
        method: Method,
        route: Route<'_>,
        body: Option<&[u8]>,
    ) -> Result<Vec<u8>, ProxyError> {
        let url = self.url(route);
        let core = &self.core;
        let logger = core.logger();
        let max_retries = core.retry().max_retries;
        let mut attempt: u32 = 0;
        loop {
            core.stats().note_request();
            let outcome = {
                let permit = core.permit()?;
                let outcome = self.attempt(method, &url, body);
                if let Attempt::Response { body, .. } = &outcome {
                    permit.read(body.len() as u64);
                }
                outcome
            };
            let (reason, delay) = match outcome {
                Attempt::Response { status, body, .. } if (200..300).contains(&status) => {
                    core.on_success();
                    return Ok(body);
                }
                Attempt::Response {
                    status,
                    body,
                    retry_after,
                } => match ProxyAdmin::classify(status, &body, retry_after) {
                    Some(error) => return Err(error),
                    None => {
                        let delay = retry_after
                            .map(|after| after.min(ADMIN_MAX_RETRY_AFTER))
                            .unwrap_or_else(|| core.backoff(attempt + 1));
                        (format!("http {status}"), delay)
                    }
                },
                Attempt::Transport(error) if error.is_connect() => {
                    return Err(ProxyError::Connect(
                        format!("{} {url}: {error}", method.as_str()).into(),
                    ));
                }
                Attempt::Transport(error) | Attempt::BodyFailed(error) => {
                    (error.to_string(), core.backoff(attempt + 1))
                }
                Attempt::Oversize => {
                    return Err(ProxyError::Malformed(
                        format!(
                            "{} {url} answered more than {MAX_BODY} bytes",
                            method.as_str()
                        )
                        .into(),
                    ));
                }
            };
            attempt += 1;
            if attempt > max_retries {
                return Err(ProxyError::Transport(
                    format!("{} {url}: {reason}", method.as_str()).into(),
                ));
            }
            core.stats().note_retry();
            if delay >= LONG_RETRY_THRESHOLD {
                logger.warn(format_args!(
                    "proxy admin API failed ({reason}); waiting {} before retry {attempt}/{max_retries}",
                    RetryWait(delay),
                ));
            } else {
                logger.progress(format_args!(
                    "retry {attempt}/{max_retries} {} {url} ({reason})",
                    method.as_str()
                ));
            }
            core.sleep(delay)?;
        }
    }

    fn classify(status: u16, body: &[u8], retry_after: Option<Duration>) -> Option<ProxyError> {
        match status {
            UNAUTHORIZED => Some(ProxyError::Unauthorized),
            TOO_MANY_REQUESTS => Some(ProxyError::LockedOut { retry: retry_after }),
            NOT_IMPLEMENTED => Some(ProxyError::ReadOnlyStore),
            BAD_REQUEST if ErrorReply::has_code(body, UNKNOWN_DESTINATION) => {
                Some(ProxyError::UnknownDestination)
            }
            NOT_FOUND if !ErrorReply::is_reply(body) => Some(ProxyError::PreV2),
            500..=599 => None,
            _ if REDIRECTION.contains(&status) => Some(ProxyError::Status {
                status,
                body: REDIRECT_NOT_FOLLOWED.into(),
            }),
            _ => Some(ProxyError::Status {
                status,
                body: BodyExcerpt(body).to_string().into(),
            }),
        }
    }

    fn attempt(&self, method: Method, url: &str, payload: Option<&[u8]>) -> Attempt {
        let core = &self.core;
        let agent = core.agent();
        let auth = self.bearer.expose();
        let user_agent = core.user_agent();
        let started = Instant::now();
        let result = match method {
            Method::Get => agent
                .get(url)
                .header("Authorization", auth)
                .header("User-Agent", user_agent)
                .call(),
            Method::Delete => agent
                .delete(url)
                .header("Authorization", auth)
                .header("User-Agent", user_agent)
                .call(),
            Method::Put | Method::Post => {
                let request = match method {
                    Method::Put => agent.put(url),
                    _ => agent.post(url),
                }
                .header("Authorization", auth)
                .header("User-Agent", user_agent);
                match payload {
                    Some(payload) => request.header("Content-Type", JSON).send(payload),
                    None => request.send_empty(),
                }
            }
        };
        let logger = core.logger();
        let mut response = match result {
            Ok(response) => response,
            Err(error) => {
                let error = TransportError::from(error);
                logger.trace_http_error(
                    PROTO,
                    method.as_str(),
                    url,
                    &error.to_string(),
                    started.elapsed(),
                );
                return Attempt::Transport(error);
            }
        };
        let status = response.status().as_u16();
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(RetryAfter::parse_now);
        match response
            .body_mut()
            .with_config()
            .limit(MAX_BODY)
            .read_to_vec()
        {
            Ok(body) => {
                let shown: &[u8] = if REDIRECTION.contains(&status) {
                    &[]
                } else {
                    &body
                };
                logger.trace_http(&HttpCall {
                    proto: PROTO,
                    method: method.as_str(),
                    url,
                    status,
                    elapsed: started.elapsed(),
                    note: None,
                    request: payload,
                    request_type: payload.map(|_| JSON),
                    response: shown,
                    response_type: None,
                });
                Attempt::Response {
                    status,
                    body,
                    retry_after,
                }
            }
            Err(ureq::Error::BodyExceedsLimit(limit)) => {
                logger.trace_http_error(
                    PROTO,
                    method.as_str(),
                    url,
                    &format!("body exceeds {limit} bytes"),
                    started.elapsed(),
                );
                Attempt::Oversize
            }
            Err(error) => {
                let error = TransportError::from(error);
                logger.trace_http_error(
                    PROTO,
                    method.as_str(),
                    url,
                    &error.to_string(),
                    started.elapsed(),
                );
                Attempt::BodyFailed(error)
            }
        }
    }
}

fn malformed(what: &str, error: &serde_json::Error) -> ProxyError {
    ProxyError::Malformed(format!("{what}: {error}").into())
}

fn json<T: Serialize>(value: &T) -> Result<Vec<u8>, ProxyError> {
    serde_json::to_vec(value).map_err(|e| malformed("request body", &e))
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/proxy/tests.rs"]
mod tests;
