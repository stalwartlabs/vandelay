/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::borrow::Cow;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::Deserialize;

use crate::gmail::error::GmailError;
use crate::logging::{HttpCall, Logger};
use crate::net::budget::{Permit, ThrottleScope};
use crate::net::http::{
    AgentProfile, BodyExcerpt, ClientOptions, HttpCore, LoggedUrl, Methods, Redirects, RetryStats,
    TransportError,
};
use crate::net::retry::{RetryAfter, RetryWait};
use crate::net::token::{Secret, TokenSource};
use crate::sync::cancel::Cancel;

const PROTO: &str = "Gmail";
const METHOD: &str = "GET";
const MAX_BODY: u64 = 256 * 1024 * 1024;
const LONG_RETRY_THRESHOLD: Duration = Duration::from_secs(10);
const PROFILE: AgentProfile = AgentProfile {
    redirects: Redirects::Manual,
    methods: Methods::Standard,
    max_body: MAX_BODY,
};

const UNAUTHORIZED: u16 = 401;
const FORBIDDEN: u16 = 403;
const NOT_FOUND: u16 = 404;
const TOO_MANY_REQUESTS: u16 = 429;
const INTERNAL_SERVER_ERROR: u16 = 500;
const BAD_GATEWAY: u16 = 502;
const SERVICE_UNAVAILABLE: u16 = 503;
const GATEWAY_TIMEOUT: u16 = 504;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class {
    Success,
    Unauthorized,
    Refused,
    NotACalendarUser,
    Quota,
    NotFound,
    Throttle,
    Backoff,
    Fatal,
}

#[derive(Deserialize)]
struct ErrorBody<'a> {
    #[serde(borrow)]
    error: ErrorDetail<'a>,
}

#[derive(Deserialize)]
struct ErrorDetail<'a> {
    #[serde(borrow, default)]
    errors: Vec<ErrorReason<'a>>,
}

#[derive(Deserialize)]
struct ErrorReason<'a> {
    #[serde(borrow, default)]
    reason: Cow<'a, str>,
}

impl Class {
    fn of(status: u16, body: &[u8]) -> Class {
        match status {
            200..=299 => Class::Success,
            UNAUTHORIZED => Class::Unauthorized,
            FORBIDDEN => Class::of_forbidden(body),
            NOT_FOUND => Class::NotFound,
            TOO_MANY_REQUESTS | SERVICE_UNAVAILABLE => Class::Throttle,
            INTERNAL_SERVER_ERROR | BAD_GATEWAY | GATEWAY_TIMEOUT => Class::Backoff,
            _ => Class::Fatal,
        }
    }

    fn of_forbidden(body: &[u8]) -> Class {
        let Ok(body) = serde_json::from_slice::<ErrorBody<'_>>(body) else {
            return Class::Refused;
        };
        let mut class = Class::Refused;
        for error in &body.error.errors {
            match hashify::map!(error.reason.as_bytes(), Class,
                "rateLimitExceeded" => Class::Throttle,
                "userRateLimitExceeded" => Class::Throttle,
                "dailyLimitExceeded" => Class::Quota,
                "quotaExceeded" => Class::Throttle,
                "notACalendarUser" => Class::NotACalendarUser,
            ) {
                Some(Class::Quota) => return Class::Quota,
                Some(limit) => class = *limit,
                None => {}
            }
        }
        class
    }
}

struct Answer {
    status: u16,
    retry_after: Option<Duration>,
    body: Vec<u8>,
}

struct Retry {
    exhausted: fn(String) -> GmailError,
    cause: String,
    retry_after: Option<Duration>,
    wait: Duration,
}

struct Inner {
    core: HttpCore,
    bearer: TokenSource,
}

#[derive(Clone)]
pub struct GmailClient {
    inner: Arc<Inner>,
}

impl GmailClient {
    pub fn new(bearer: TokenSource, options: ClientOptions) -> GmailClient {
        GmailClient {
            inner: Arc::new(Inner {
                core: HttpCore::new(options, PROFILE).with_throttle(ThrottleScope::Innermost),
                bearer,
            }),
        }
    }

    pub fn logger(&self) -> &Logger {
        self.inner.core.logger()
    }

    pub fn cancel(&self) -> &Cancel {
        self.inner.core.cancel()
    }

    pub fn stats(&self) -> RetryStats {
        self.inner.core.stats().snapshot()
    }

    pub fn requests_observed(&self) -> u64 {
        self.inner.core.stats().requests()
    }

    pub fn get(&self, url: &str) -> Result<Vec<u8>, GmailError> {
        let core = &self.inner.core;
        let logger = core.logger();
        let max_retries = core.retry().max_retries;
        let mut attempt: u32 = 0;
        let mut reauthorized = false;
        loop {
            core.stats().note_request();
            self.inner.bearer.prepare()?;
            let (bearer, attempted) = {
                let permit = core.permit()?;
                let bearer = self.inner.bearer.token()?;
                let attempted = self.one_attempt(url, &bearer, &permit);
                (bearer, attempted)
            };
            let retry = match attempted {
                Ok(Answer {
                    status,
                    retry_after,
                    body,
                }) => match Class::of(status, &body) {
                    Class::Success => {
                        core.on_success();
                        return Ok(body);
                    }
                    Class::Unauthorized if !reauthorized && self.inner.bearer.is_refreshing() => {
                        reauthorized = true;
                        logger.progress(format_args!(
                            "{METHOD} {}: http 401, renewing the access token",
                            LoggedUrl(url)
                        ));
                        self.inner.bearer.invalidate(&bearer);
                        continue;
                    }
                    Class::Unauthorized | Class::Refused => {
                        return Err(GmailError::Refused(format!(
                            "server returned {status}: {}",
                            BodyExcerpt(&body)
                        )));
                    }
                    Class::NotACalendarUser => {
                        return Err(GmailError::NotACalendarUser(format!(
                            "server returned {status}: {}",
                            BodyExcerpt(&body)
                        )));
                    }
                    Class::Quota => {
                        return Err(GmailError::Quota(BodyExcerpt(&body).to_string()));
                    }
                    Class::NotFound => return Err(GmailError::NotFound),
                    Class::Fatal => {
                        return Err(GmailError::HttpStatus {
                            status,
                            body: BodyExcerpt(&body).to_string(),
                        });
                    }
                    Class::Throttle => Retry {
                        exhausted: GmailError::Throttled,
                        cause: format!("http {status}"),
                        retry_after,
                        wait: core.throttle(url, retry_after),
                    },
                    Class::Backoff => Retry {
                        exhausted: GmailError::RetriesExhausted,
                        cause: format!("http {status}"),
                        retry_after,
                        wait: retry_after
                            .map_or_else(|| core.backoff(attempt + 1), RetryAfter::clamp),
                    },
                },
                Err(GmailError::Transport(cause)) => Retry {
                    exhausted: GmailError::RetriesExhausted,
                    cause,
                    retry_after: None,
                    wait: core.backoff(attempt + 1),
                },
                Err(err) => return Err(err),
            };
            attempt += 1;
            if attempt > max_retries {
                return Err((retry.exhausted)(format!(
                    "{METHOD} {}: {}",
                    LoggedUrl(url),
                    retry.cause
                )));
            }
            core.stats().note_retry();
            if retry.retry_after.is_some() {
                core.stats().note_retry_after();
            }
            if retry.wait >= LONG_RETRY_THRESHOLD {
                logger.warn(format_args!(
                    "Gmail call failed ({}); waiting {} before retry {attempt}/{max_retries} (shared level {})",
                    retry.cause,
                    RetryWait(retry.wait),
                    core.throttle_level(),
                ));
            } else {
                logger.progress(format_args!(
                    "retry {attempt}/{max_retries} ({})",
                    retry.cause
                ));
            }
            core.sleep(retry.wait)?;
        }
    }

    fn one_attempt(
        &self,
        url: &str,
        bearer: &Secret,
        permit: &Permit,
    ) -> Result<Answer, GmailError> {
        let core = &self.inner.core;
        let logger = core.logger();
        let started = Instant::now();
        let mut response = core
            .agent()
            .get(url)
            .header("Authorization", format!("Bearer {}", bearer.expose()))
            .header("Accept", "application/json")
            .header("User-Agent", core.user_agent())
            .call()
            .map_err(|err| {
                let err = GmailError::from(TransportError::from(err));
                logger.trace_http_error(PROTO, METHOD, url, &err.to_string(), started.elapsed());
                err
            })?;
        let status = response.status().as_u16();
        let headers = response.headers();
        let retry_after = headers
            .get("retry-after")
            .and_then(|value| value.to_str().ok())
            .and_then(RetryAfter::parse_now);
        let content_type = headers.get("content-type").cloned();
        let body = response
            .body_mut()
            .with_config()
            .limit(core.max_body())
            .read_to_vec()
            .map_err(|err| match err {
                ureq::Error::BodyExceedsLimit(limit) => {
                    GmailError::Malformed(format!("response is larger than {limit} bytes"))
                }
                err => GmailError::Transport(format!("reading response body: {err}")),
            })?;
        permit.read(u64::try_from(body.len()).unwrap_or(u64::MAX));
        logger.trace_http(&HttpCall {
            proto: PROTO,
            method: METHOD,
            url,
            status,
            elapsed: started.elapsed(),
            note: None,
            request: None,
            request_type: None,
            response: &body,
            response_type: content_type.as_ref().and_then(|value| value.to_str().ok()),
        });
        Ok(Answer {
            status,
            retry_after,
            body,
        })
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/gmail/client/tests.rs"]
mod tests;
