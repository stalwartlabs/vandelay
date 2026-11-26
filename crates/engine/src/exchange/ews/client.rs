/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::borrow::Cow;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use encodify::base64::STANDARD;
use ureq::http::HeaderMap;
use url::Url;
use zeroize::Zeroizing;

use crate::exchange::ews::error::EwsError;
use crate::exchange::ews::parse::{EnvelopeKind, SoapFault};
use crate::exchange::ews::retry::FaultDisposition;
use crate::exchange::ews::soap::{EnvelopeOptions, SoapAction};
use crate::exchange::ews::types::ServerVersion;
use crate::exchange::ews::xml::EwsRequest;
use crate::logging::{HttpCall, Level, Logger};
use crate::net::budget::Permit;
use crate::net::http::{
    AgentProfile, BodyExcerpt, ClientOptions, HttpCore, LoggedUrl, Methods, Redirects, RetryStats,
    TransportError,
};
use crate::net::retry::{Disposition, RetryAfter, RetryWait};
use crate::net::token::{Secret, TokenSource};
use crate::sync::cancel::Cancel;

const MAX_BODY: u64 = 2 * 1024 * 1024 * 1024;
const LONG_RETRY_THRESHOLD: Duration = Duration::from_secs(10);
const BASIC: &str = "Basic ";
const UNAUTHORIZED: u16 = 401;
const FORBIDDEN: u16 = 403;
const ACCOUNT_LOCKED: u16 = 456;
const AFFINITY_COOKIE: &str = "X-BackEndOverrideCookie=";
pub(super) const MAX_REDIRECTS: u8 = 4;
pub(super) const HTTP_REDIRECTS: [u16; 5] = [301, 302, 303, 307, 308];
const PROFILE: AgentProfile = AgentProfile {
    redirects: Redirects::Manual,
    methods: Methods::Standard,
    max_body: MAX_BODY,
};

#[derive(Debug)]
pub enum EwsCredential {
    Basic(Secret),
    Bearer(TokenSource),
}

enum Authorization<'a> {
    Basic(&'a Secret),
    Bearer(Arc<Secret>),
}

struct Inner {
    core: HttpCore,
    credential: EwsCredential,
    impersonated_smtp: Mutex<Option<String>>,
    anchor_mailbox: Mutex<Option<String>>,
    affinity_cookie: Mutex<Option<String>>,
    version: Mutex<VersionState>,
}

#[derive(Debug, Clone, Copy)]
struct VersionState {
    current: ServerVersion,
    accepted_ceiling: Option<ServerVersion>,
}

#[derive(Clone, Copy)]
struct Target<'a> {
    action: &'a str,
    url: &'a str,
}

#[derive(Clone)]
pub struct EwsClient {
    inner: Arc<Inner>,
}

#[derive(Debug, Clone)]
pub struct SoapResponse {
    pub body: Vec<u8>,
    pub server_version: Option<ServerVersion>,
}

enum Attempt {
    Response {
        status: u16,
        body: Vec<u8>,
        retry_after: Option<Duration>,
        location: Option<String>,
    },
    Transport(EwsError),
}

enum Step {
    Done(SoapResponse),
    Fail(EwsError),
    Sleep(Duration),
    Downgrade(ServerVersion),
}

impl EwsClient {
    pub fn new(credential: EwsCredential, options: ClientOptions) -> EwsClient {
        EwsClient {
            inner: Arc::new(Inner {
                core: HttpCore::new(options, PROFILE),
                credential,
                impersonated_smtp: Mutex::new(None),
                anchor_mailbox: Mutex::new(None),
                affinity_cookie: Mutex::new(None),
                version: Mutex::new(VersionState {
                    current: ServerVersion::default(),
                    accepted_ceiling: None,
                }),
            }),
        }
    }

    pub fn set_anchor_mailbox(&self, smtp: Option<String>) {
        if let Ok(mut g) = self.inner.anchor_mailbox.lock() {
            *g = smtp;
        }
    }

    pub fn set_impersonation(&self, smtp: Option<String>) {
        if let Ok(mut g) = self.inner.impersonated_smtp.lock() {
            *g = smtp;
        }
    }

    pub fn logger(&self) -> &Logger {
        self.inner.core.logger()
    }

    pub fn cancel(&self) -> &Cancel {
        self.inner.core.cancel()
    }

    pub fn set_server_version(&self, version: ServerVersion) {
        if let Ok(mut g) = self.inner.version.lock() {
            g.current = g.accepted_ceiling.map_or(version, |c| version.min(c));
        }
    }

    fn pin_accepted_version(&self, version: ServerVersion) {
        if let Ok(mut g) = self.inner.version.lock() {
            g.current = version;
            g.accepted_ceiling = Some(version);
        }
    }

    pub fn server_version(&self) -> ServerVersion {
        self.inner
            .version
            .lock()
            .map(|g| g.current)
            .unwrap_or_default()
    }

    pub fn stats(&self) -> RetryStats {
        self.inner.core.stats().snapshot()
    }

    pub fn soap_calls(&self) -> u64 {
        self.inner.core.stats().requests()
    }

    pub fn call(&self, url: &str, request: &EwsRequest<'_>) -> Result<SoapResponse, EwsError> {
        self.inner.core.stats().note_request();
        let action = SoapAction(request.operation()).to_string();
        let mut attempt: u32 = 0;
        let mut downgraded = false;
        let mut reauthorized = false;
        let mut current = Cow::Borrowed(url);
        let mut redirects: u8 = 0;
        loop {
            let url = current.as_ref();
            let sent_version = self.server_version();
            let envelope = self.wrap(request, sent_version);
            self.inner.credential.prepare()?;
            let (authorization, attempted) = {
                let permit = self.inner.core.permit()?;
                let authorization = self.inner.credential.authorize()?;
                let attempted = self.one_attempt(url, &envelope, &action, &authorization, &permit);
                (authorization, attempted)
            };
            let step = match attempted {
                Attempt::Response {
                    status,
                    location: Some(location),
                    ..
                } if HTTP_REDIRECTS.contains(&status) => {
                    redirects += 1;
                    current = Cow::Owned(EwsClient::same_origin(url, &location, redirects)?);
                    continue;
                }
                Attempt::Response { status, .. }
                    if status == UNAUTHORIZED
                        && !reauthorized
                        && let Authorization::Bearer(stale) = &authorization
                        && let EwsCredential::Bearer(source) = &self.inner.credential
                        && source.is_refreshing() =>
                {
                    reauthorized = true;
                    self.inner.core.logger().progress(format_args!(
                        "EWS {action}: http 401, renewing the access token"
                    ));
                    source.invalidate(stale);
                    continue;
                }
                Attempt::Response {
                    status,
                    body,
                    retry_after,
                    ..
                } => self.on_response(
                    status,
                    body,
                    retry_after,
                    sent_version,
                    Target {
                        action: &action,
                        url,
                    },
                    &mut attempt,
                ),
                Attempt::Transport(err) => self.on_transport(err, &mut attempt),
            };
            match step {
                Step::Done(response) => {
                    if downgraded {
                        self.pin_accepted_version(sent_version);
                    }
                    if let Some(v) = response.server_version {
                        self.set_server_version(v);
                    }
                    return Ok(response);
                }
                Step::Fail(e) => return Err(e),
                Step::Sleep(d) => self.inner.core.sleep(d)?,
                Step::Downgrade(v) => {
                    self.set_server_version(v);
                    downgraded = true;
                }
            }
        }
    }

    fn wrap(&self, request: &EwsRequest<'_>, version: ServerVersion) -> String {
        let smtp = self
            .inner
            .impersonated_smtp
            .lock()
            .ok()
            .and_then(|g| g.clone());
        EnvelopeOptions {
            version,
            impersonated_smtp: smtp.as_deref(),
        }
        .wrap(request)
    }

    fn anchor_header(&self) -> Option<String> {
        self.inner
            .anchor_mailbox
            .lock()
            .ok()
            .and_then(|g| g.clone())
    }

    fn affinity_cookie(&self) -> Option<String> {
        self.inner
            .affinity_cookie
            .lock()
            .ok()
            .and_then(|g| g.clone())
    }

    fn on_response(
        &self,
        status: u16,
        body: Vec<u8>,
        retry_after: Option<Duration>,
        sent_version: ServerVersion,
        target: Target<'_>,
        attempt: &mut u32,
    ) -> Step {
        let summary = EnvelopeKind::read(&body);
        if (200..300).contains(&status) {
            self.inner.core.on_success();
            return match summary {
                Ok(EnvelopeKind::Body { version }) => Step::Done(SoapResponse {
                    body,
                    server_version: version.to_server_version(),
                }),
                Ok(EnvelopeKind::Fault { fault, .. }) => {
                    self.on_fault(&fault, sent_version, target, attempt)
                }
                Err(e) => Step::Fail(e),
            };
        }
        if status != UNAUTHORIZED
            && status != FORBIDDEN
            && let Ok(EnvelopeKind::Fault { fault, .. }) = summary
        {
            return self.on_fault(&fault, sent_version, target, attempt);
        }
        match status {
            UNAUTHORIZED => Step::Fail(EwsError::Auth(format!(
                "server returned 401: {}",
                BodyExcerpt(&body)
            ))),
            ACCOUNT_LOCKED => Step::Fail(EwsError::Auth(format!(
                "account is locked (http 456); an administrator must unlock it: {}",
                BodyExcerpt(&body)
            ))),
            FORBIDDEN => Step::Fail(EwsError::HttpStatus {
                status,
                body: BodyExcerpt(&body).to_string(),
            }),
            _ => match Disposition::of_status(status) {
                Disposition::Fatal => Step::Fail(EwsError::HttpStatus {
                    status,
                    body: BodyExcerpt(&body).to_string(),
                }),
                Disposition::Retry => {
                    self.on_retryable_status(status, retry_after, target, attempt)
                }
            },
        }
    }

    fn on_retryable_status(
        &self,
        status: u16,
        retry_after: Option<Duration>,
        target: Target<'_>,
        attempt: &mut u32,
    ) -> Step {
        let action = target.action;
        let core = &self.inner.core;
        let max_retries = core.retry().max_retries;
        let logger = core.logger();
        *attempt += 1;
        let chosen = core.throttle(target.url, retry_after);
        if *attempt > max_retries {
            return Step::Fail(EwsError::RetriesExhausted(format!(
                "{action} kept returning http {status}"
            )));
        }
        core.stats().note_retry();
        if retry_after.is_some() {
            core.stats().note_retry_after();
        }
        if chosen >= LONG_RETRY_THRESHOLD {
            logger.warn(format_args!(
                "EWS {action} rate-limited (http {status}); waiting {}",
                RetryWait(chosen)
            ));
        }
        logger.progress(format_args!(
            "retry {}/{max_retries} (http {status})",
            *attempt
        ));
        Step::Sleep(chosen)
    }

    fn on_transport(&self, err: EwsError, attempt: &mut u32) -> Step {
        let core = &self.inner.core;
        let max_retries = core.retry().max_retries;
        *attempt += 1;
        if *attempt > max_retries {
            return Step::Fail(err);
        }
        core.stats().note_retry();
        let delay = core.backoff(*attempt);
        if delay >= LONG_RETRY_THRESHOLD {
            core.logger().warn(format_args!(
                "transient transport failure ({err}); waiting {} before retry {}/{max_retries}",
                RetryWait(delay),
                *attempt
            ));
        }
        Step::Sleep(delay)
    }

    fn on_fault(
        &self,
        fault: &SoapFault,
        sent_version: ServerVersion,
        target: Target<'_>,
        attempt: &mut u32,
    ) -> Step {
        let action = target.action;
        let core = &self.inner.core;
        let logger = core.logger();
        match fault.response_code.fault_disposition() {
            FaultDisposition::Fatal => Step::Fail(EwsError::SoapFault {
                code: fault.response_code.clone(),
                reason: fault.fault_string.clone(),
            }),
            FaultDisposition::Auth => Step::Fail(EwsError::Auth(fault.fault_string.clone())),
            FaultDisposition::VersionError => match sent_version.lower() {
                Some(next) => {
                    logger.warn(format_args!(
                        "EWS rejected schema version {} ({}); retrying as {}",
                        sent_version.as_str(),
                        fault.response_code,
                        next.as_str()
                    ));
                    Step::Downgrade(next)
                }
                None => Step::Fail(EwsError::SoapFault {
                    code: fault.response_code.clone(),
                    reason: format!(
                        "server rejected every supported EWS schema version (last tried {}): {}",
                        sent_version.as_str(),
                        fault.fault_string
                    ),
                }),
            },
            FaultDisposition::Retryable { delay } => {
                let max_retries = core.retry().max_retries;
                *attempt += 1;
                let chosen = core.throttle(target.url, delay);
                if *attempt > max_retries {
                    return Step::Fail(EwsError::RetriesExhausted(format!(
                        "{action} kept returning {code}",
                        code = fault.response_code
                    )));
                }
                core.stats().note_retry();
                if chosen >= LONG_RETRY_THRESHOLD {
                    logger.warn(format_args!(
                        "EWS SOAP fault {} ({}); waiting {} before retry {}/{max_retries}",
                        fault.response_code,
                        fault.fault_string,
                        RetryWait(chosen),
                        *attempt
                    ));
                }
                if logger.enabled(Level::Bodies) {
                    logger.progress(format_args!(
                        "retry {}/{max_retries} {action} after {chosen:?} ({})",
                        *attempt, fault.response_code,
                    ));
                }
                Step::Sleep(chosen)
            }
        }
    }

    fn one_attempt(
        &self,
        url: &str,
        body: &str,
        action: &str,
        authorization: &Authorization<'_>,
        permit: &Permit,
    ) -> Attempt {
        let core = &self.inner.core;
        let mut req = core
            .agent()
            .post(url)
            .header("Authorization", authorization.header_value().as_ref())
            .header("Content-Type", "text/xml; charset=utf-8")
            .header("Accept", "text/xml, application/soap+xml, application/xml")
            .header("Accept-Encoding", "gzip")
            .header("SOAPAction", action)
            .header("User-Agent", core.user_agent())
            .header("X-PreferServerAffinity", "True");
        if let Some(anchor) = self.anchor_header() {
            req = req.header("X-AnchorMailbox", anchor);
        }
        if let Some(cookie) = self.affinity_cookie() {
            req = req.header("X-BackEndOverrideCookie", cookie);
        }
        let logger = core.logger();
        let started = Instant::now();
        match req.send(body.as_bytes()) {
            Ok(mut resp) => {
                let status = resp.status().as_u16();
                let response_type = resp
                    .headers()
                    .get("content-type")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);
                let retry_after = resp
                    .headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok())
                    .and_then(RetryAfter::parse_now);
                let location = HTTP_REDIRECTS
                    .contains(&status)
                    .then(|| resp.headers().get("location"))
                    .flatten()
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);
                if let Some(cookie) = EwsClient::affinity_cookie_of(resp.headers())
                    && let Ok(mut g) = self.inner.affinity_cookie.lock()
                {
                    *g = Some(cookie);
                }
                match resp.body_mut().with_config().limit(MAX_BODY).read_to_vec() {
                    Ok(bytes) => {
                        permit.read(bytes.len() as u64);
                        logger.trace_http(&HttpCall {
                            proto: "EWS",
                            method: action,
                            url,
                            status,
                            elapsed: started.elapsed(),
                            note: None,
                            request: Some(body.as_bytes()),
                            request_type: Some("text/xml"),
                            response: &bytes,
                            response_type: response_type.as_deref(),
                        });
                        Attempt::Response {
                            status,
                            body: bytes,
                            retry_after,
                            location,
                        }
                    }
                    Err(e) => Attempt::Transport(EwsError::Transport(format!(
                        "reading response body: {e}"
                    ))),
                }
            }
            Err(e) => {
                let err = EwsError::from(TransportError::from(e));
                logger.trace_http_error("EWS", action, url, &err.to_string(), started.elapsed());
                Attempt::Transport(err)
            }
        }
    }

    fn same_origin(current: &str, location: &str, redirects: u8) -> Result<String, EwsError> {
        let from = Url::parse(current)
            .map_err(|e| EwsError::Connect(format!("{}: {e}", LoggedUrl(current))))?;
        let origin = from.origin().ascii_serialization();
        let next = from.join(location).map_err(|e| {
            EwsError::Connect(format!(
                "{origin} redirected to an unreadable Location: {e}"
            ))
        })?;
        if next.origin() != from.origin() {
            return Err(EwsError::Connect(format!(
                "{origin} redirected to another origin, {}; not followed",
                next.origin().ascii_serialization()
            )));
        }
        if redirects > MAX_REDIRECTS {
            return Err(EwsError::Connect(format!(
                "{origin} redirected more than {MAX_REDIRECTS} times"
            )));
        }
        Ok(next.into())
    }

    fn affinity_cookie_of(headers: &HeaderMap) -> Option<String> {
        headers
            .get_all("set-cookie")
            .iter()
            .filter_map(|value| value.to_str().ok())
            .filter_map(|cookie| cookie.trim_start().strip_prefix(AFFINITY_COOKIE))
            .map(|rest| rest.split_once(';').map_or(rest, |(value, _)| value).trim())
            .find(|value| !value.is_empty())
            .map(str::to_owned)
    }
}

impl EwsCredential {
    pub fn basic(user: &str, password: &Secret) -> EwsCredential {
        let password = password.expose();
        let mut credentials =
            Zeroizing::new(String::with_capacity(user.len() + 1 + password.len()));
        credentials.push_str(user);
        credentials.push(':');
        credentials.push_str(password);
        let mut header =
            String::with_capacity(BASIC.len() + STANDARD.encoded_len(credentials.len()));
        header.push_str(BASIC);
        STANDARD.encode_append(credentials.as_str(), &mut header);
        EwsCredential::Basic(Secret::new(header))
    }

    fn prepare(&self) -> Result<(), EwsError> {
        match self {
            EwsCredential::Basic(_) => Ok(()),
            EwsCredential::Bearer(source) => Ok(source.prepare()?),
        }
    }

    fn authorize(&self) -> Result<Authorization<'_>, EwsError> {
        match self {
            EwsCredential::Basic(header) => Ok(Authorization::Basic(header)),
            EwsCredential::Bearer(source) => Ok(Authorization::Bearer(source.token()?)),
        }
    }
}

impl Authorization<'_> {
    fn header_value(&self) -> Cow<'_, str> {
        match self {
            Authorization::Basic(header) => Cow::Borrowed(header.expose()),
            Authorization::Bearer(token) => Cow::Owned(format!("Bearer {}", token.expose())),
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/exchange/ews/client/tests.rs"]
mod tests;
