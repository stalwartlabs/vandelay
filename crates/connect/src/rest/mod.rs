/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

mod call;
mod error;

use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant};

use encodify::base64::STANDARD;
use smallvec::SmallVec;
use ureq::http::Response;
use ureq::typestate::WithBody;
use ureq::{Body, RequestBuilder};
use url::{Host, Url};
use vandelay_engine::exchange::oauth::{OAuthError, OAuthFailure};
use vandelay_engine::logging::{BodyTrace, HttpCall, Logger};
use vandelay_engine::net::budget::ThrottleScope;
use vandelay_engine::net::http::{
    AgentProfile, BodyExcerpt, ClientOptions, HttpCore, Methods, Redirects, RetryStats, TlsPolicy,
    TransportError,
};
use vandelay_engine::net::retry::{RetryAfter, RetryWait};
use vandelay_engine::net::token::{Secret, TokenSource};
use zeroize::Zeroizing;

pub use error::RestError;

const JSON: &str = "application/json";
const AUTHORIZATION: &str = "Authorization";
const BEARER: &str = "Bearer ";
const BASIC: &str = "Basic ";
const HTTPS: &str = "https";
const HTTP: &str = "http";
const LOCALHOST: &str = "localhost";
const LONG_RETRY_THRESHOLD: Duration = Duration::from_secs(10);
const UNAUTHORIZED: u16 = 401;
const FORBIDDEN: u16 = 403;
const NOT_FOUND: u16 = 404;
const TOO_MANY_REQUESTS: u16 = 429;
const BAD_GATEWAY: u16 = 502;
const SERVICE_UNAVAILABLE: u16 = 503;
const GATEWAY_TIMEOUT: u16 = 504;
const INLINE_HEADERS: usize = 2;
const ENCODED_DOT: &str = "%2E";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
    Put,
    Patch,
    Delete,
}

#[derive(Debug)]
pub enum RestAuth {
    Bearer(TokenSource),
    Header { name: &'static str, value: Secret },
    None,
}

#[derive(Debug, Clone, Copy)]
pub struct RestProfile {
    pub proto: &'static str,
    pub max_body: u64,
}

pub struct RestClient {
    core: HttpCore,
    base: Url,
    prefix: Box<str>,
    auth: RestAuth,
    proto: &'static str,
}

pub struct Call<'a> {
    client: &'a RestClient,
    method: Method,
    url: String,
    query: String,
    headers: SmallVec<[(&'static str, &'a str); INLINE_HEADERS]>,
    body: Payload,
    trace: BodyTrace,
    malformed: bool,
    accept: Option<u16>,
}

pub struct RestResponse {
    method: Method,
    url: String,
    status: u16,
    body: Zeroizing<Vec<u8>>,
    content_type: Option<Box<str>>,
    trace: BodyTrace,
}

enum Payload {
    Empty,
    Json(Zeroizing<Vec<u8>>),
    Invalid(Box<str>),
}

enum Authorization<'a> {
    Fixed {
        name: &'static str,
        value: &'a str,
    },
    Bearer {
        token: Arc<Secret>,
        header: Zeroizing<String>,
    },
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class {
    Success,
    Unauthorized,
    Forbidden,
    NotFound,
    Redirect,
    Throttled,
    Unavailable,
    Fatal,
}

struct Request<'r> {
    method: Method,
    url: &'r str,
    headers: &'r [(&'static str, &'r str)],
    body: Option<&'r [u8]>,
    trace: BodyTrace,
    accept: Option<u16>,
}

struct Received {
    status: u16,
    body: Zeroizing<Vec<u8>>,
    content_type: Option<Box<str>>,
}

enum Attempt {
    Response {
        received: Received,
        retry_after: Option<Duration>,
    },
    Transport(TransportError),
    BodyFailed(TransportError),
    Oversize,
}

impl Method {
    pub const fn as_str(self) -> &'static str {
        match self {
            Method::Get => "GET",
            Method::Post => "POST",
            Method::Put => "PUT",
            Method::Patch => "PATCH",
            Method::Delete => "DELETE",
        }
    }

    const fn idempotent(self) -> bool {
        matches!(self, Method::Get | Method::Put | Method::Delete)
    }

    fn label(self, url: &str) -> Box<str> {
        let url = label_url(url);
        let method = self.as_str();
        let mut label = String::with_capacity(method.len() + 1 + url.len());
        label.push_str(method);
        label.push(' ');
        label.push_str(url);
        label.into()
    }
}

impl RestAuth {
    pub fn bearer(source: TokenSource) -> RestAuth {
        RestAuth::Bearer(source)
    }

    pub fn header(name: &'static str, value: Secret) -> RestAuth {
        RestAuth::Header { name, value }
    }

    pub fn scheme(scheme: &str, credential: &Secret) -> RestAuth {
        let credential = credential.expose();
        let mut value = Zeroizing::new(String::with_capacity(scheme.len() + 1 + credential.len()));
        value.push_str(scheme);
        value.push(' ');
        value.push_str(credential);
        RestAuth::Header {
            name: AUTHORIZATION,
            value: Secret::from(value.as_str()),
        }
    }

    pub fn basic(user: &str, password: &Secret) -> Result<RestAuth, RestError> {
        if user.contains(':') {
            return Err(RestError::Credential("user name contains a colon"));
        }
        let password = password.expose();
        let mut credentials =
            Zeroizing::new(String::with_capacity(user.len() + 1 + password.len()));
        credentials.push_str(user);
        credentials.push(':');
        credentials.push_str(password);
        let mut value = Zeroizing::new(String::with_capacity(
            BASIC.len() + STANDARD.encoded_len(credentials.len()),
        ));
        value.push_str(BASIC);
        STANDARD.encode_append(credentials.as_str(), &mut *value);
        Ok(RestAuth::Header {
            name: AUTHORIZATION,
            value: Secret::from(value.as_str()),
        })
    }

    fn authorization(&self, request: &Request<'_>) -> Result<Authorization<'_>, RestError> {
        match self {
            RestAuth::Header { name, value } => Ok(Authorization::Fixed {
                name,
                value: value.expose(),
            }),
            RestAuth::Bearer(source) => {
                let token = source.token().map_err(|error| request.token_error(error))?;
                if !header_safe(token.expose()) {
                    return Err(RestError::Token {
                        request: request.label(),
                        error: "the access token contains control characters".into(),
                    });
                }
                let mut header =
                    Zeroizing::new(String::with_capacity(BEARER.len() + token.expose().len()));
                header.push_str(BEARER);
                header.push_str(token.expose());
                Ok(Authorization::Bearer { token, header })
            }
            RestAuth::None => Ok(Authorization::None),
        }
    }

    fn renews(&self) -> bool {
        matches!(self, RestAuth::Bearer(source) if source.is_refreshing())
    }
}

impl Authorization<'_> {
    fn pair(&self) -> Option<(&'static str, &str)> {
        match self {
            Authorization::Fixed { name, value } => Some((name, value)),
            Authorization::Bearer { header, .. } => Some((AUTHORIZATION, header.as_str())),
            Authorization::None => None,
        }
    }
}

impl Class {
    fn of(status: u16) -> Class {
        match status {
            200..=299 => Class::Success,
            300..=399 => Class::Redirect,
            UNAUTHORIZED => Class::Unauthorized,
            FORBIDDEN => Class::Forbidden,
            NOT_FOUND => Class::NotFound,
            TOO_MANY_REQUESTS => Class::Throttled,
            BAD_GATEWAY | SERVICE_UNAVAILABLE | GATEWAY_TIMEOUT => Class::Unavailable,
            _ => Class::Fatal,
        }
    }
}

impl RestClient {
    pub fn new(
        base: &Url,
        auth: RestAuth,
        mut options: ClientOptions,
        profile: RestProfile,
    ) -> Result<RestClient, RestError> {
        if base.cannot_be_a_base() || base.host().is_none() {
            return Err(RestError::Url(label_url(base.as_str()).into()));
        }
        if !RestClient::encrypted(base) {
            return Err(RestError::Cleartext(
                base.origin().ascii_serialization().into(),
            ));
        }
        if !base.username().is_empty() || base.password().is_some() {
            return Err(RestError::Url(base.origin().ascii_serialization().into()));
        }
        if let RestAuth::Header { value, .. } = &auth
            && !header_safe(value.expose())
        {
            return Err(RestError::Credential("contains control characters"));
        }
        options.tls = match options.tls {
            TlsPolicy::AcceptInvalid => TlsPolicy::Verify,
            tls => tls,
        };
        let mut base = base.clone();
        base.set_query(None);
        base.set_fragment(None);
        let prefix = base.as_str().trim_end_matches('/').into();
        Ok(RestClient {
            core: HttpCore::new(
                options,
                AgentProfile {
                    redirects: Redirects::Manual,
                    methods: Methods::Standard,
                    max_body: profile.max_body,
                },
            ),
            base,
            prefix,
            auth,
            proto: profile.proto,
        })
    }

    pub(crate) fn encrypted(url: &Url) -> bool {
        match url.scheme() {
            HTTPS => true,
            HTTP => match url.host() {
                Some(Host::Ipv4(ip)) => ip.is_loopback(),
                Some(Host::Ipv6(ip)) => ip.is_loopback(),
                Some(Host::Domain(name)) => name.eq_ignore_ascii_case(LOCALHOST),
                None => false,
            },
            _ => false,
        }
    }

    pub fn with_throttle(mut self, scope: ThrottleScope) -> RestClient {
        self.core = self.core.with_throttle(scope);
        self
    }

    pub fn base(&self) -> &Url {
        &self.base
    }

    pub fn logger(&self) -> &Logger {
        self.core.logger()
    }

    pub fn stats(&self) -> RetryStats {
        self.core.stats().snapshot()
    }

    pub fn requests_observed(&self) -> u64 {
        self.core.stats().requests()
    }

    pub fn get(&self, path: &str) -> Call<'_> {
        self.request(Method::Get, path)
    }

    pub fn post(&self, path: &str) -> Call<'_> {
        self.request(Method::Post, path)
    }

    pub fn put(&self, path: &str) -> Call<'_> {
        self.request(Method::Put, path)
    }

    pub fn patch(&self, path: &str) -> Call<'_> {
        self.request(Method::Patch, path)
    }

    pub fn delete(&self, path: &str) -> Call<'_> {
        self.request(Method::Delete, path)
    }

    pub fn request(&self, method: Method, path: &str) -> Call<'_> {
        let path = path.trim_start_matches('/');
        let mut url = String::with_capacity(self.prefix.len() + 1 + path.len());
        url.push_str(&self.prefix);
        if !path.is_empty() {
            url.push('/');
            url.push_str(path);
        }
        Call::new(self, method, url, String::new())
    }

    pub fn follow(&self, next: &str) -> Result<Call<'_>, RestError> {
        let mut parsed = Url::parse(next).map_err(|_| RestError::Url(label_url(next).into()))?;
        if parsed.origin() != self.base.origin()
            || !parsed.username().is_empty()
            || parsed.password().is_some()
        {
            return Err(RestError::CrossOrigin {
                base: self.base.origin().ascii_serialization().into(),
                next: parsed.origin().ascii_serialization().into(),
            });
        }
        parsed.set_fragment(None);
        let query = parsed.query().unwrap_or_default().to_owned();
        parsed.set_query(None);
        Ok(Call::new(self, Method::Get, parsed.into(), query))
    }

    fn execute(&self, request: &Request<'_>) -> Result<Received, RestError> {
        let core = &self.core;
        let logger = core.logger();
        let method = request.method;
        let max_retries = core.retry().max_retries;
        let mut attempt: u32 = 0;
        let mut renewed = false;
        loop {
            core.cancel().poll()?;
            core.stats().note_request();
            let authorization = self.auth.authorization(request)?;
            let outcome = {
                let permit = core.permit()?;
                let outcome = self.attempt(request, authorization.pair());
                if let Attempt::Response { received, .. } = &outcome {
                    permit.read(received.body.len() as u64);
                }
                outcome
            };
            let (reason, delay) = match outcome {
                Attempt::Response { received, .. } if request.accept == Some(received.status) => {
                    return Ok(received);
                }
                Attempt::Response {
                    received,
                    retry_after,
                } => match Class::of(received.status) {
                    Class::Success => {
                        core.on_success();
                        return Ok(received);
                    }
                    Class::Unauthorized if !renewed && self.auth.renews() => {
                        renewed = true;
                        if let (RestAuth::Bearer(source), Authorization::Bearer { token, .. }) =
                            (&self.auth, &authorization)
                        {
                            source.invalidate(token);
                        }
                        logger.progress(format_args!(
                            "{} {}: http 401, renewing the access token",
                            method.as_str(),
                            label_url(request.url)
                        ));
                        continue;
                    }
                    Class::Unauthorized => {
                        return Err(RestError::Unauthorized {
                            request: request.label(),
                            status: received.status,
                        });
                    }
                    Class::Forbidden => {
                        return Err(RestError::Forbidden {
                            request: request.label(),
                            body: excerpt(request.trace, &received.body),
                        });
                    }
                    Class::NotFound => {
                        return Err(RestError::NotFound {
                            request: request.label(),
                        });
                    }
                    Class::Redirect => {
                        return Err(RestError::Redirected {
                            request: request.label(),
                            status: received.status,
                        });
                    }
                    Class::Throttled => (
                        Reason::Status {
                            status: received.status,
                            retry_after,
                        },
                        core.throttle(request.url, retry_after),
                    ),
                    Class::Unavailable if method.idempotent() => (
                        Reason::Status {
                            status: received.status,
                            retry_after,
                        },
                        match retry_after {
                            Some(_) => core.throttle(request.url, retry_after),
                            None => core.backoff(attempt + 1),
                        },
                    ),
                    Class::Unavailable | Class::Fatal => {
                        return Err(RestError::Status {
                            request: request.label(),
                            status: received.status,
                            body: excerpt(request.trace, &received.body),
                        });
                    }
                },
                Attempt::Transport(error) if error.is_connect() => {
                    return Err(RestError::Connect {
                        request: request.label(),
                        error: error.to_string().into(),
                    });
                }
                Attempt::Transport(error) | Attempt::BodyFailed(error) if method.idempotent() => {
                    (Reason::Transport(error), core.backoff(attempt + 1))
                }
                Attempt::Transport(error) | Attempt::BodyFailed(error) => {
                    return Err(RestError::Transport {
                        request: request.label(),
                        error: error.to_string().into(),
                    });
                }
                Attempt::Oversize => {
                    return Err(RestError::Oversize {
                        request: request.label(),
                        limit: core.max_body(),
                    });
                }
            };
            attempt += 1;
            if attempt > max_retries {
                return Err(RestError::Transport {
                    request: request.label(),
                    error: reason.exhausted(max_retries).into(),
                });
            }
            core.stats().note_retry();
            if reason.had_retry_after() {
                core.stats().note_retry_after();
            }
            if delay >= LONG_RETRY_THRESHOLD {
                logger.warn(format_args!(
                    "{} API {} ({reason}); waiting {} before retry {attempt}/{max_retries}",
                    self.proto,
                    label_url(request.url),
                    RetryWait(delay),
                ));
            } else {
                logger.progress(format_args!(
                    "retry {attempt}/{max_retries} {} {} ({reason})",
                    method.as_str(),
                    label_url(request.url)
                ));
            }
            core.sleep(delay)?;
        }
    }

    fn attempt(
        &self,
        request: &Request<'_>,
        authorization: Option<(&'static str, &str)>,
    ) -> Attempt {
        let core = &self.core;
        let agent = core.agent();
        let url = request.url;
        let traced = match request.trace {
            BodyTrace::Show => url,
            BodyTrace::Redact => label_url(url),
        };
        let started = Instant::now();
        let result = match request.method {
            Method::Get => self.headers(agent.get(url), request, authorization).call(),
            Method::Delete => self
                .headers(agent.delete(url), request, authorization)
                .call(),
            Method::Post => request.send(self.headers(agent.post(url), request, authorization)),
            Method::Put => request.send(self.headers(agent.put(url), request, authorization)),
            Method::Patch => request.send(self.headers(agent.patch(url), request, authorization)),
        };
        let logger = core.logger();
        let mut response = match result {
            Ok(response) => response,
            Err(error) => {
                let error = TransportError::from(error);
                logger.trace_http_error(
                    self.proto,
                    request.method.as_str(),
                    traced,
                    &error.to_string(),
                    started.elapsed(),
                );
                return Attempt::Transport(error);
            }
        };
        let status = response.status().as_u16();
        let headers = response.headers();
        let retry_after = headers
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(RetryAfter::parse_now);
        let content_type = headers
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .map(Box::from);
        match response
            .body_mut()
            .with_config()
            .limit(core.max_body())
            .read_to_vec()
        {
            Ok(body) => {
                let body = Zeroizing::new(body);
                let shown: &[u8] = match Class::of(status) {
                    Class::Redirect => &[],
                    _ => &body,
                };
                logger.trace_http_as(
                    &HttpCall {
                        proto: self.proto,
                        method: request.method.as_str(),
                        url: traced,
                        status,
                        elapsed: started.elapsed(),
                        note: None,
                        request: request.body,
                        request_type: request.body.map(|_| JSON),
                        response: shown,
                        response_type: content_type.as_deref(),
                    },
                    request.trace,
                );
                Attempt::Response {
                    received: Received {
                        status,
                        body,
                        content_type,
                    },
                    retry_after,
                }
            }
            Err(ureq::Error::BodyExceedsLimit(limit)) => {
                logger.trace_http_error(
                    self.proto,
                    request.method.as_str(),
                    traced,
                    &format!("body exceeds {limit} bytes"),
                    started.elapsed(),
                );
                Attempt::Oversize
            }
            Err(error) => {
                let error = TransportError::from(error);
                logger.trace_http_error(
                    self.proto,
                    request.method.as_str(),
                    traced,
                    &error.to_string(),
                    started.elapsed(),
                );
                Attempt::BodyFailed(error)
            }
        }
    }

    fn headers<B>(
        &self,
        mut builder: RequestBuilder<B>,
        request: &Request<'_>,
        authorization: Option<(&'static str, &str)>,
    ) -> RequestBuilder<B> {
        if let Some((name, value)) = authorization {
            builder = builder.header(name, value);
        }
        builder = builder
            .header("Accept", JSON)
            .header("User-Agent", self.core.user_agent());
        for (name, value) in request.headers {
            builder = builder.header(*name, *value);
        }
        builder
    }
}

impl Request<'_> {
    fn send(&self, builder: RequestBuilder<WithBody>) -> Result<Response<Body>, ureq::Error> {
        match self.body {
            Some(body) => builder.header("Content-Type", JSON).send(body),
            None => builder.send_empty(),
        }
    }

    fn label(&self) -> Box<str> {
        self.method.label(self.url)
    }

    fn token_error(&self, error: OAuthError) -> RestError {
        match error.1 {
            OAuthFailure::Cancelled => RestError::Cancelled,
            OAuthFailure::Refused | OAuthFailure::Transient { .. } => RestError::Token {
                request: self.label(),
                error: error.0.into(),
            },
        }
    }
}

enum Reason {
    Status {
        status: u16,
        retry_after: Option<Duration>,
    },
    Transport(TransportError),
}

impl Reason {
    fn had_retry_after(&self) -> bool {
        matches!(
            self,
            Reason::Status {
                retry_after: Some(_),
                ..
            }
        )
    }

    fn exhausted(&self, retries: u32) -> String {
        format!("{self} after {retries} retries")
    }
}

impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Reason::Status { status, .. } => write!(f, "http {status}"),
            Reason::Transport(error) => error.fmt(f),
        }
    }
}

fn header_safe(value: &str) -> bool {
    !value
        .bytes()
        .any(|byte| byte.is_ascii_control() && byte != b'\t')
}

fn label_url(url: &str) -> &str {
    url.split_once('?').map_or(url, |(path, _)| path)
}

fn excerpt(trace: BodyTrace, body: &[u8]) -> Box<str> {
    match trace {
        BodyTrace::Show if !body.trim_ascii().is_empty() => {
            format!(": {}", BodyExcerpt(body.trim_ascii())).into()
        }
        BodyTrace::Show | BodyTrace::Redact => Box::default(),
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/connect/src/rest/tests.rs"]
mod tests;
