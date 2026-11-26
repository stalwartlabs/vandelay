/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::Serialize;
use serde::de::DeserializeOwned;
use url::Url;
use zeroize::Zeroizing;

use crate::logging::{HttpCall, Logger};
use crate::net::budget::{Permit, ThrottleScope};
use crate::net::http::{
    AgentProfile, BodyExcerpt, ClientOptions, HttpCore, LoggedUrl, Methods, Redirects, RetryStats,
    TransportError,
};
use crate::net::retry::{RetryAfter, RetryWait};
use crate::net::token::Secret;
use crate::sync::cancel::Cancel;
use crate::zimbra::error::ZimbraError;
use crate::zimbra::soap::{Envelope, Op, PERM_DENIED, Route, SoapError, is_token_fault};

const PROTO: &str = "Zimbra";
const POST: &str = "POST";
const GET: &str = "GET";
const HOME: &str = "home";
const ID: &str = "id";
const JSON: &str = "application/json";
const ADMIN_COOKIE: &str = "ZM_ADMIN_AUTH_TOKEN=";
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
    Answered,
    Refused,
    NotFound,
    Throttle,
    Backoff,
    Fatal,
}

#[derive(Clone, Copy)]
enum Request<'a> {
    Soap { body: &'a [u8] },
    Rest { cookie: &'a str },
}

impl Request<'_> {
    const fn method(&self) -> &'static str {
        match self {
            Request::Soap { .. } => POST,
            Request::Rest { .. } => GET,
        }
    }
}

impl Class {
    fn of(status: u16, request: Request<'_>, body: &[u8]) -> Class {
        match (status, request) {
            (200..=299, _) => Class::Answered,
            (INTERNAL_SERVER_ERROR, Request::Soap { .. }) if is_json(body) => Class::Answered,
            (UNAUTHORIZED | FORBIDDEN, _) => Class::Refused,
            (NOT_FOUND, Request::Rest { .. }) => Class::NotFound,
            (TOO_MANY_REQUESTS | SERVICE_UNAVAILABLE, _) => Class::Throttle,
            (INTERNAL_SERVER_ERROR | BAD_GATEWAY | GATEWAY_TIMEOUT, _) => Class::Backoff,
            _ => Class::Fatal,
        }
    }
}

fn is_json(body: &[u8]) -> bool {
    body.iter()
        .find(|byte| !byte.is_ascii_whitespace())
        .is_some_and(|byte| *byte == b'{')
}

struct Answer {
    status: u16,
    retry_after: Option<Duration>,
    body: Vec<u8>,
}

struct Retry {
    exhausted: fn(String) -> ZimbraError,
    cause: String,
    retry_after: Option<Duration>,
    wait: Duration,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoints {
    pub mail: Url,
    pub admin: Url,
}

struct Inner {
    core: HttpCore,
    endpoints: Endpoints,
    token: Arc<Secret>,
}

#[derive(Clone)]
pub struct ZimbraClient {
    inner: Arc<Inner>,
}

impl ZimbraClient {
    pub fn new(endpoints: Endpoints, token: Arc<Secret>, options: ClientOptions) -> ZimbraClient {
        ZimbraClient {
            inner: Arc::new(Inner {
                core: HttpCore::new(options, PROFILE).with_throttle(ThrottleScope::Innermost),
                endpoints,
                token,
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

    pub fn soap<P: Serialize, T: DeserializeOwned>(
        &self,
        op: Op,
        payload: &P,
        account: &str,
    ) -> Result<T, ZimbraError> {
        let url = url_in(
            &self.inner.endpoints.mail,
            op.service.path().split('/'),
            None,
        )?;
        let body = Zeroizing::new(
            serde_json::to_vec(&Envelope::new(
                op,
                payload,
                Some(self.inner.token.expose()),
                Route::Account(account),
            ))
            .map_err(|error| ZimbraError::Malformed(format!("{}: {error}", op.request)))?,
        );
        let Answer { status, body, .. } = self.call(url.as_str(), Request::Soap { body: &body })?;
        op.answer(status, &body).map_err(|error| match &error {
            SoapError::Fault { code, .. } if is_token_fault(code) || &**code == PERM_DENIED => {
                ZimbraError::Refused(error.to_string())
            }
            _ => ZimbraError::Soap(error),
        })
    }

    pub fn raw(&self, account: &str, id: &str) -> Result<Vec<u8>, ZimbraError> {
        let url = url_in(
            &self.inner.endpoints.admin,
            [HOME, account, ""].into_iter(),
            Some(id),
        )?;
        let token = self.inner.token.expose();
        let mut cookie = Zeroizing::new(String::with_capacity(ADMIN_COOKIE.len() + token.len()));
        cookie.push_str(ADMIN_COOKIE);
        cookie.push_str(token);
        self.call(url.as_str(), Request::Rest { cookie: &cookie })
            .map(|answer| answer.body)
    }

    fn call(&self, url: &str, request: Request<'_>) -> Result<Answer, ZimbraError> {
        let core = &self.inner.core;
        let logger = core.logger();
        let method = request.method();
        let max_retries = core.retry().max_retries;
        let mut attempt: u32 = 0;
        loop {
            core.stats().note_request();
            let attempted = {
                let permit = core.permit()?;
                self.one_attempt(url, request, &permit)
            };
            let retry = match attempted {
                Ok(answer) => match Class::of(answer.status, request, &answer.body) {
                    Class::Answered => {
                        core.on_success();
                        return Ok(answer);
                    }
                    Class::Refused => {
                        return Err(ZimbraError::Refused(format!(
                            "server returned {}: {}",
                            answer.status,
                            BodyExcerpt(&answer.body)
                        )));
                    }
                    Class::NotFound => return Err(ZimbraError::NotFound),
                    Class::Fatal => {
                        return Err(ZimbraError::HttpStatus {
                            status: answer.status,
                            body: BodyExcerpt(&answer.body).to_string(),
                        });
                    }
                    Class::Throttle => Retry {
                        exhausted: ZimbraError::Throttled,
                        cause: format!("http {}", answer.status),
                        retry_after: answer.retry_after,
                        wait: core.throttle(url, answer.retry_after),
                    },
                    Class::Backoff => Retry {
                        exhausted: ZimbraError::RetriesExhausted,
                        cause: format!("http {}", answer.status),
                        retry_after: answer.retry_after,
                        wait: answer
                            .retry_after
                            .map_or_else(|| core.backoff(attempt + 1), RetryAfter::clamp),
                    },
                },
                Err(ZimbraError::Transport(cause)) => Retry {
                    exhausted: ZimbraError::RetriesExhausted,
                    cause,
                    retry_after: None,
                    wait: core.backoff(attempt + 1),
                },
                Err(err) => return Err(err),
            };
            attempt += 1;
            if attempt > max_retries {
                return Err((retry.exhausted)(format!(
                    "{method} {}: {}",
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
                    "Zimbra call failed ({}); waiting {} before retry {attempt}/{max_retries} (shared level {})",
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
        request: Request<'_>,
        permit: &Permit,
    ) -> Result<Answer, ZimbraError> {
        let core = &self.inner.core;
        let logger = core.logger();
        let method = request.method();
        let started = Instant::now();
        let sent = match request {
            Request::Soap { body } => core
                .agent()
                .post(url)
                .header("Content-Type", JSON)
                .header("Accept", JSON)
                .header("User-Agent", core.user_agent())
                .send(body),
            Request::Rest { cookie } => core
                .agent()
                .get(url)
                .header("Cookie", cookie)
                .header("User-Agent", core.user_agent())
                .call(),
        };
        let mut response = sent.map_err(|err| {
            let err = ZimbraError::from(TransportError::from(err));
            logger.trace_http_error(PROTO, method, url, &err.to_string(), started.elapsed());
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
                    ZimbraError::Malformed(format!("response is larger than {limit} bytes"))
                }
                err => ZimbraError::Transport(format!("reading response body: {err}")),
            })?;
        permit.read(u64::try_from(body.len()).unwrap_or(u64::MAX));
        logger.trace_http(&HttpCall {
            proto: PROTO,
            method,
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

fn url_in<'a>(
    base: &Url,
    segments: impl Iterator<Item = &'a str>,
    id: Option<&str>,
) -> Result<Url, ZimbraError> {
    let mut url = base.clone();
    url.set_query(None);
    url.set_fragment(None);
    url.path_segments_mut()
        .map_err(|()| ZimbraError::Malformed(format!("{base} cannot carry a path")))?
        .pop_if_empty()
        .extend(segments);
    if let Some(id) = id {
        url.query_pairs_mut().append_pair(ID, id);
    }
    Ok(url)
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/zimbra/client/tests.rs"]
mod tests;
