/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use serde_json::Value;
use ureq::ResponseExt;
use ureq::http::{HeaderMap, Uri};

use crate::jmap::error::{BarePayload, JmapError, SizeLimit};
use crate::jmap::inflight::{Permit, Semaphore};
use crate::jmap::session::Limits;
use crate::logging::{BodyTrace, HttpCall, Level, Logger};
use crate::net::auth::Auth;
use crate::net::budget::Permit as BudgetPermit;
use crate::net::http::{
    AgentProfile, BodyExcerpt, ClientOptions, HttpCore, LoggedUrl, Methods, Redirects, RetryStats,
    TransportError,
};
use crate::net::retry::{Disposition, RetryAfter, RetryPolicy, RetryWait};
use crate::sync::cancel::{Cancel, Cancelled};

const PROFILE: AgentProfile = AgentProfile {
    redirects: Redirects::Follow,
    methods: Methods::Standard,
    max_body: 512 * 1024 * 1024,
};

const LONG_RETRY_THRESHOLD: Duration = Duration::from_secs(10);

const STATUS_UNAUTHORIZED: u16 = 401;
const STATUS_FORBIDDEN: u16 = 403;
const STATUS_PAYLOAD_TOO_LARGE: u16 = 413;
const PROTO: &str = "JMAP";

struct Gates {
    requests: Semaphore,
    uploads: Semaphore,
}

struct Inner {
    core: HttpCore,
    auth: Auth,
    gates: OnceLock<Gates>,
    max_upload_bytes: AtomicU64,
    max_request_bytes: AtomicU64,
    upload_cap_lifted: AtomicBool,
}

#[derive(Debug, Clone, Copy)]
enum Lane {
    Api,
    Upload,
}

#[derive(Clone)]
pub struct JmapClient {
    inner: Arc<Inner>,
}

enum Attempt {
    Response {
        status: u16,
        body: Vec<u8>,
        retry_after: Option<Duration>,
        rate_headers: RateHeaders,
    },
    Transport(JmapError),
}

struct Exchange<'a> {
    method: &'a str,
    url: &'a str,
    body: Option<&'a [u8]>,
    content_type: Option<&'a str>,
    body_trace: BodyTrace,
    on_transport: OnTransport,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OnTransport {
    Retry,
    Fail,
}

impl JmapClient {
    pub fn new(auth: Auth, options: ClientOptions) -> JmapClient {
        JmapClient {
            inner: Arc::new(Inner {
                core: HttpCore::new(options, PROFILE),
                auth,
                gates: OnceLock::new(),
                max_upload_bytes: AtomicU64::new(0),
                max_request_bytes: AtomicU64::new(0),
                upload_cap_lifted: AtomicBool::new(false),
            }),
        }
    }

    pub fn set_limits(&self, limits: &Limits) {
        let _ = self.inner.gates.set(Gates {
            requests: Semaphore::new(limits.max_concurrent_requests),
            uploads: Semaphore::new(limits.max_concurrent_upload),
        });
        self.inner
            .max_upload_bytes
            .store(limits.max_size_upload, Ordering::Relaxed);
        self.inner
            .max_request_bytes
            .store(limits.max_size_request, Ordering::Relaxed);
    }

    pub fn lift_upload_cap(&self) {
        self.inner.upload_cap_lifted.store(true, Ordering::Relaxed);
    }

    pub fn stats(&self) -> RetryStats {
        self.inner.core.stats().snapshot()
    }

    pub fn auth(&self) -> &Auth {
        &self.inner.auth
    }

    pub fn retry(&self) -> &RetryPolicy {
        self.inner.core.retry()
    }

    pub fn throttle_level(&self) -> u32 {
        self.inner.core.throttle_level()
    }

    pub fn hold_off(&self, url: &str, delay: Duration) {
        self.inner.core.hold_off(url, delay);
    }

    pub fn sleep(&self, delay: Duration) -> Result<(), Cancelled> {
        self.inner.core.sleep(delay)
    }

    pub fn logger(&self) -> &Logger {
        self.inner.core.logger()
    }

    pub fn cancel(&self) -> &Cancel {
        self.inner.core.cancel()
    }

    pub fn backoff(&self, attempt: u32) -> Duration {
        self.inner.core.backoff(attempt)
    }

    pub fn get(&self, url: &str) -> Result<String, JmapError> {
        let body = self.execute(
            Lane::Api,
            &Exchange {
                method: "GET",
                url,
                body: None,
                content_type: None,
                body_trace: BodyTrace::Show,
                on_transport: OnTransport::Retry,
            },
        )?;
        String::from_utf8(body).map_err(|e| JmapError::Malformed(format!("non-utf8 body: {e}")))
    }

    pub fn post_json(&self, url: &str, body: &Value) -> Result<Value, JmapError> {
        self.post_payload(url, &serde_json::to_vec(body)?)
    }

    pub fn post_payload(&self, url: &str, payload: &[u8]) -> Result<Value, JmapError> {
        self.post_payload_as(url, payload, BodyTrace::Show)
    }

    pub fn post_payload_as(
        &self,
        url: &str,
        payload: &[u8],
        body_trace: BodyTrace,
    ) -> Result<Value, JmapError> {
        let raw = self.execute(
            Lane::Api,
            &Exchange {
                method: "POST",
                url,
                body: Some(payload),
                content_type: Some("application/json"),
                body_trace,
                on_transport: OnTransport::Retry,
            },
        )?;
        serde_json::from_slice(&raw)
            .map_err(|e| JmapError::Malformed(format!("response is not valid json: {e}")))
    }

    pub fn upload(
        &self,
        upload_url: &str,
        content_type: &str,
        bytes: &[u8],
    ) -> Result<Value, JmapError> {
        let cap = self.inner.max_upload_bytes.load(Ordering::Relaxed);
        let above_cap = cap > 0 && u64::try_from(bytes.len()).unwrap_or(u64::MAX) > cap;
        if above_cap && !self.inner.upload_cap_lifted.load(Ordering::Relaxed) {
            return Err(JmapError::SingleObjectTooLarge(format!(
                "blob upload of {} bytes exceeds maxSizeUpload ({cap})",
                bytes.len()
            )));
        }
        let sent = self.execute(
            Lane::Upload,
            &Exchange {
                method: "POST",
                url: upload_url,
                body: Some(bytes),
                content_type: Some(content_type),
                body_trace: BodyTrace::Show,
                on_transport: if above_cap {
                    OnTransport::Fail
                } else {
                    OnTransport::Retry
                },
            },
        );
        let raw = match sent {
            Err(JmapError::Transport(e)) if above_cap => {
                return Err(JmapError::Transport(format!(
                    "blob upload of {} bytes above the advertised maxSizeUpload ({cap}) failed, a proxy body limit may be rejecting it: {e}",
                    bytes.len()
                )));
            }
            sent => sent?,
        };
        serde_json::from_slice(&raw)
            .map_err(|e| JmapError::Malformed(format!("upload response is not valid json: {e}")))
    }

    pub fn download(&self, url: &str) -> Result<Vec<u8>, JmapError> {
        self.execute(
            Lane::Api,
            &Exchange {
                method: "GET",
                url,
                body: None,
                content_type: None,
                body_trace: BodyTrace::Show,
                on_transport: OnTransport::Retry,
            },
        )
    }

    fn permits(&self, lane: Lane) -> Result<(Option<Permit<'_>>, Option<Permit<'_>>), Cancelled> {
        let Some(gates) = self.inner.gates.get() else {
            return Ok((None, None));
        };
        let cancel = self.inner.core.cancel();
        let uploads = match lane {
            Lane::Api => None,
            Lane::Upload => Some(gates.uploads.acquire(cancel)?),
        };
        Ok((Some(gates.requests.acquire(cancel)?), uploads))
    }

    fn bare_payload(&self, lane: Lane, exchange: &Exchange<'_>) -> BarePayload {
        let size = exchange.body.map_or(0, <[u8]>::len);
        let (limit, advertised, lifted) = match lane {
            Lane::Api => (
                SizeLimit::Request,
                self.inner.max_request_bytes.load(Ordering::Relaxed),
                false,
            ),
            Lane::Upload => (
                SizeLimit::Upload,
                self.inner.max_upload_bytes.load(Ordering::Relaxed),
                self.inner.upload_cap_lifted.load(Ordering::Relaxed),
            ),
        };
        BarePayload {
            limit,
            size: u64::try_from(size).unwrap_or(u64::MAX),
            advertised,
            lifted,
        }
    }

    fn execute(&self, lane: Lane, exchange: &Exchange<'_>) -> Result<Vec<u8>, JmapError> {
        if let Auth::Header { name, .. } = &self.inner.auth {
            return Err(JmapError::HeaderCredential(name.clone()));
        }
        let core = &self.inner.core;
        let max_retries = core.retry().max_retries;
        let logger = core.logger();
        let mut attempt: u32 = 0;
        loop {
            let outcome = {
                let budget = core.permit()?;
                let _permits = self.permits(lane)?;
                if core.cooling() {
                    continue;
                }
                self.one_attempt(exchange, &budget)
            };
            match outcome {
                Attempt::Response { status, body, .. } if (200..300).contains(&status) => {
                    core.on_success();
                    return Ok(body);
                }
                Attempt::Response {
                    status,
                    body,
                    retry_after,
                    rate_headers,
                } => {
                    let problem = serde_json::from_slice::<Value>(&body).ok();
                    match StatusOutcome::classify(status, problem.as_ref()) {
                        StatusOutcome::Auth => {
                            return Err(JmapError::Auth(format!(
                                "server returned {status}: {}",
                                ErrorBody(&body, exchange.body_trace)
                            )));
                        }
                        StatusOutcome::RequestTooLarge => return Err(JmapError::RequestTooLarge),
                        StatusOutcome::PayloadTooLarge => {
                            return Err(JmapError::PayloadTooLarge(
                                self.bare_payload(lane, exchange),
                            ));
                        }
                        StatusOutcome::Fatal => {
                            return Err(JmapError::HttpStatus {
                                status,
                                body: ErrorBody(&body, exchange.body_trace).to_string(),
                            });
                        }
                        StatusOutcome::Retryable => {}
                    }
                    attempt += 1;
                    let delay = core.throttle(exchange.url, retry_after);
                    let reason = RetryReason {
                        status,
                        problem: problem
                            .as_ref()
                            .filter(|_| exchange.body_trace == BodyTrace::Show),
                        rate_headers: &rate_headers,
                    }
                    .to_string();
                    if attempt > max_retries {
                        return Err(JmapError::RetriesExhausted(format!(
                            "{} {} kept returning {reason}",
                            exchange.method,
                            LoggedUrl(exchange.url)
                        )));
                    }
                    core.stats().note_retry();
                    if retry_after.is_some() {
                        core.stats().note_retry_after();
                    }
                    if delay >= LONG_RETRY_THRESHOLD {
                        logger.warn(format_args!(
                            "server rate-limited ({reason}); waiting {} before retry {attempt}/{max_retries} (shared level {})",
                            RetryWait(delay),
                            core.throttle_level(),
                        ));
                    }
                    self.log_retry(exchange, attempt, delay, &reason, &body);
                    core.sleep(delay)?;
                }
                Attempt::Transport(err) => {
                    if matches!(err, JmapError::Connect(_))
                        || exchange.on_transport == OnTransport::Fail
                    {
                        return Err(err);
                    }
                    attempt += 1;
                    if attempt > max_retries {
                        return Err(JmapError::RetriesExhausted(format!(
                            "{} {}: {err}",
                            exchange.method,
                            LoggedUrl(exchange.url)
                        )));
                    }
                    core.stats().note_retry();
                    let delay = core.backoff(attempt);
                    if delay >= LONG_RETRY_THRESHOLD {
                        logger.warn(format_args!(
                            "transient transport failure ({err}); waiting {} before retry {attempt}/{max_retries}",
                            RetryWait(delay),
                        ));
                    }
                    self.log_retry(exchange, attempt, delay, &err.to_string(), &[]);
                    core.sleep(delay)?;
                }
            }
        }
    }

    fn one_attempt(&self, exchange: &Exchange<'_>, budget: &BudgetPermit) -> Attempt {
        let core = &self.inner.core;
        let auth = self.inner.auth.header_value();
        let logger = core.logger();
        let traced = if logger.enabled(Level::Method) {
            LoggedUrl(exchange.url).to_string()
        } else {
            String::new()
        };
        let started = Instant::now();
        let result = match exchange.body {
            Some(payload) => {
                let mut req = core
                    .agent()
                    .post(exchange.url)
                    .header("Authorization", auth)
                    .header("Accept", "application/json");
                if let Some(ct) = exchange.content_type {
                    req = req.header("Content-Type", ct);
                }
                req.send(payload)
            }
            None => core
                .agent()
                .get(exchange.url)
                .header("Authorization", auth)
                .header("Accept", "application/json")
                .call(),
        };
        let mut resp = match result {
            Ok(resp) => resp,
            Err(e) => {
                let err = JmapError::from(TransportError::from(e));
                logger.trace_http_error(
                    PROTO,
                    exchange.method,
                    &traced,
                    &err.to_string(),
                    started.elapsed(),
                );
                return Attempt::Transport(err);
            }
        };
        let status = resp.status().as_u16();
        let final_uri = resp.get_uri().clone();
        let headers = resp.headers();
        let response_type = logger
            .enabled(Level::Bodies)
            .then(|| {
                headers
                    .get("content-type")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned)
            })
            .flatten();
        let retry_after = headers
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(RetryAfter::parse_now);
        let rate_headers = if (200..300).contains(&status) {
            RateHeaders::default()
        } else {
            RateHeaders::collect(headers)
        };
        match resp
            .body_mut()
            .with_config()
            .limit(PROFILE.max_body)
            .read_to_vec()
        {
            Ok(bytes) => {
                budget.read(bytes.len() as u64);
                self.warn_on_redirect(exchange, &final_uri);
                logger.trace_http_as(
                    &HttpCall {
                        proto: PROTO,
                        method: exchange.method,
                        url: &traced,
                        status,
                        elapsed: started.elapsed(),
                        note: None,
                        request: exchange.body,
                        request_type: exchange.content_type,
                        response: &bytes,
                        response_type: response_type.as_deref(),
                    },
                    exchange.body_trace,
                );
                Attempt::Response {
                    status,
                    body: bytes,
                    retry_after,
                    rate_headers,
                }
            }
            Err(e) => {
                Attempt::Transport(JmapError::Transport(format!("reading response body: {e}")))
            }
        }
    }

    fn warn_on_redirect(&self, exchange: &Exchange<'_>, final_uri: &Uri) {
        if final_uri == exchange.url {
            return;
        }
        let landed = final_uri.to_string();
        if HttpCore::is_cross_host(exchange.url, &landed) {
            self.logger().warn(format_args!(
                "{} {} was redirected across hosts to {}; a \
                JMAP endpoint must not redirect: verify the server's advertised base \
                URL and that the request host matches its configured hostname",
                exchange.method,
                LoggedUrl(exchange.url),
                LoggedUrl(&landed)
            ));
        }
    }

    fn log_retry(
        &self,
        exchange: &Exchange<'_>,
        attempt: u32,
        delay: Duration,
        reason: &str,
        body: &[u8],
    ) {
        let logger = self.logger();
        let max_retries = self.retry().max_retries;
        if logger.enabled(Level::Bodies) {
            let (sep, excerpt) = if body.is_empty() || exchange.body_trace == BodyTrace::Redact {
                ("", BodyExcerpt(&[]))
            } else {
                (" body=", BodyExcerpt(body))
            };
            logger.info(format_args!(
                "retry {attempt}/{max_retries} {} {} after {delay:?} ({reason}){sep}{excerpt}",
                exchange.method,
                LoggedUrl(exchange.url),
            ));
        } else {
            logger.progress(format_args!("retry {attempt}/{max_retries} ({reason})"));
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StatusOutcome {
    Retryable,
    Fatal,
    Auth,
    RequestTooLarge,
    PayloadTooLarge,
}

impl StatusOutcome {
    fn classify(status: u16, problem: Option<&Value>) -> StatusOutcome {
        if status == STATUS_UNAUTHORIZED || status == STATUS_FORBIDDEN {
            return StatusOutcome::Auth;
        }
        let outcome = problem.and_then(StatusOutcome::of_problem);
        if status == STATUS_PAYLOAD_TOO_LARGE {
            return match outcome {
                Some(StatusOutcome::RequestTooLarge) => StatusOutcome::RequestTooLarge,
                _ => StatusOutcome::PayloadTooLarge,
            };
        }
        if let Some(outcome) = outcome {
            return outcome;
        }
        match Disposition::of_status(status) {
            Disposition::Retry => StatusOutcome::Retryable,
            Disposition::Fatal => StatusOutcome::Fatal,
        }
    }

    fn of_problem(problem: &Value) -> Option<StatusOutcome> {
        let kind = problem.get("type").and_then(Value::as_str)?;
        if kind.ends_with(":requestTooLarge") {
            return Some(StatusOutcome::RequestTooLarge);
        }
        if !kind.ends_with(":limit") {
            return None;
        }
        let which = problem
            .get("limit")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if let Some(outcome) = hashify::map!(
            which.as_bytes(),
            StatusOutcome,
            "maxSizeRequest" => StatusOutcome::RequestTooLarge,
            "maxSizeUpload" => StatusOutcome::RequestTooLarge,
            "maxConcurrentRequests" => StatusOutcome::Retryable,
            "maxConcurrentUpload" => StatusOutcome::Retryable,
        ) {
            return Some(*outcome);
        }
        (problem.get("subType").and_then(Value::as_str) == Some("rateLimit"))
            .then_some(StatusOutcome::Retryable)
    }
}

#[derive(Default)]
struct RateHeaders(Vec<String>);

impl RateHeaders {
    fn collect(headers: &HeaderMap) -> RateHeaders {
        let mut pairs: Vec<String> = headers
            .iter()
            .filter(|(name, _)| {
                hashify::set!(
                    name.as_str().as_bytes(),
                    "retry-after",
                    "ratelimit",
                    "ratelimit-policy",
                )
            })
            .filter_map(|(name, value)| {
                value
                    .to_str()
                    .ok()
                    .map(|value| format!("{}={value}", name.as_str()))
            })
            .collect();
        pairs.sort_unstable();
        RateHeaders(pairs)
    }
}

impl fmt::Display for RateHeaders {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut parts = self.0.iter();
        if let Some(first) = parts.next() {
            f.write_str(first)?;
        }
        for part in parts {
            f.write_str("; ")?;
            f.write_str(part)?;
        }
        Ok(())
    }
}

struct ProblemDetail<'a>(&'a Value);

impl ProblemDetail<'_> {
    fn of(problem: Option<&Value>) -> Option<ProblemDetail<'_>> {
        let problem = problem?;
        (problem.get("title").and_then(Value::as_str).is_some()
            || problem.get("detail").and_then(Value::as_str).is_some())
        .then_some(ProblemDetail(problem))
    }
}

impl fmt::Display for ProblemDetail<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let title = self.0.get("title").and_then(Value::as_str);
        let detail = self.0.get("detail").and_then(Value::as_str);
        match (title, detail) {
            (Some(t), Some(d)) => write!(f, "{t}: {d}"),
            (Some(t), None) => f.write_str(t),
            (None, Some(d)) => f.write_str(d),
            (None, None) => Ok(()),
        }
    }
}

struct ErrorBody<'a>(&'a [u8], BodyTrace);

impl fmt::Display for ErrorBody<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.1 {
            BodyTrace::Show => BodyExcerpt(self.0).fmt(f),
            BodyTrace::Redact => write!(f, "<{} bytes redacted>", self.0.len()),
        }
    }
}

struct RetryReason<'a> {
    status: u16,
    problem: Option<&'a Value>,
    rate_headers: &'a RateHeaders,
}

impl fmt::Display for RetryReason<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "http {}", self.status)?;
        if let Some(detail) = ProblemDetail::of(self.problem) {
            write!(f, ": {detail}")?;
        }
        if !self.rate_headers.0.is_empty() {
            write!(f, " [{}]", self.rate_headers)?;
        }
        Ok(())
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/jmap/http/tests.rs"]
mod tests;
