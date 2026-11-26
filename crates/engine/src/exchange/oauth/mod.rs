/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

pub mod token;

use std::fmt;
use std::time::{Duration, Instant};

use serde_json::Value;
use ureq::Body;
use ureq::http::Response;

use crate::net::encode::FormBody;
use crate::net::http::{ClientOptions, UreqFailure};
use crate::net::token::endpoint::TokenEndpoint;
use crate::sync::cancel::{Cancel, Cancelled};

pub use token::{AcquiredToken, DeviceCodeResponse, JwtClaims, TokenResponse, app_roles};

const LOGIN_HOST: &str = "https://login.microsoftonline.com";
const DEVICE_CODE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";
const CLIENT_ASSERTION_TYPE: &str = "urn:ietf:params:oauth:client-assertion-type:jwt-bearer";
const SLOW_DOWN_STEP: Duration = Duration::from_secs(5);
const REQUEST_TIMEOUT: u16 = 408;
const TOO_MANY_REQUESTS: u16 = 429;
const SERVER_ERROR: u16 = 500;
const REFRESH_BACKOFF_START: Duration = Duration::from_millis(500);
const REFRESH_BACKOFF_CAP: Duration = Duration::from_secs(8);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OAuthFailure {
    Refused,
    Transient { retry_after: Option<Duration> },
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OAuthError(pub String, pub OAuthFailure);

impl OAuthFailure {
    pub fn of_response(status: u16, body: &Value, retry_after: Option<Duration>) -> OAuthFailure {
        let transient_code = body
            .get("error")
            .and_then(Value::as_str)
            .is_some_and(|code| {
                hashify::set!(code.as_bytes(), "temporarily_unavailable", "server_error")
            });
        if status == REQUEST_TIMEOUT
            || status == TOO_MANY_REQUESTS
            || status >= SERVER_ERROR
            || !body.is_object()
            || transient_code
        {
            OAuthFailure::Transient { retry_after }
        } else {
            OAuthFailure::Refused
        }
    }
}

impl OAuthError {
    pub fn refused(text: impl Into<String>) -> OAuthError {
        OAuthError(text.into(), OAuthFailure::Refused)
    }

    pub fn transient(text: impl Into<String>) -> OAuthError {
        OAuthError(text.into(), OAuthFailure::Transient { retry_after: None })
    }

    pub fn is_transient(&self) -> bool {
        matches!(self.1, OAuthFailure::Transient { .. })
    }
}

impl From<Cancelled> for OAuthError {
    fn from(e: Cancelled) -> OAuthError {
        OAuthError(e.to_string(), OAuthFailure::Cancelled)
    }
}

impl fmt::Display for OAuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dialect {
    Ews,
    Graph,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Authority(String);

#[derive(Debug, Clone, Copy)]
pub struct Pace {
    pub interval: Duration,
    pub slow_down: Duration,
}

#[derive(Debug)]
pub enum PollFailure {
    DeadlinePassed,
    Transport(String),
    Body(String),
    Refused { status: u16, payload: Value },
    Cancelled(Cancelled),
}

impl From<Cancelled> for PollFailure {
    fn from(e: Cancelled) -> PollFailure {
        PollFailure::Cancelled(e)
    }
}

pub struct DeviceCodeFlow<'a> {
    pub response: &'a DeviceCodeResponse,
    pub client_id: &'a str,
    pub token_endpoint: &'a str,
    pub pace: Pace,
    pub cancel: &'a Cancel,
}

pub struct OAuthClient<'a> {
    endpoint: TokenEndpoint,
    authority: &'a Authority,
    client_id: &'a str,
    scope: &'static str,
    dialect: Dialect,
}

impl Authority {
    pub fn for_tenant(tenant: &str) -> Authority {
        Authority(format!("{LOGIN_HOST}/{tenant}"))
    }

    pub fn new(authority: String) -> Authority {
        Authority(authority)
    }

    pub fn is_shared_tenant(tenant: &str) -> bool {
        hashify::set_ignore_case!(tenant.as_bytes(), "common", "organizations", "consumers")
    }

    pub fn names_shared_tenant(authority: &str) -> bool {
        authority
            .trim_end_matches('/')
            .rsplit_once('/')
            .is_some_and(|(_, tenant)| Authority::is_shared_tenant(tenant))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn into_string(self) -> String {
        self.0
    }

    pub fn token_endpoint(&self) -> String {
        format!("{}/oauth2/v2.0/token", self.0)
    }

    pub fn device_code_endpoint(&self) -> String {
        format!("{}/oauth2/v2.0/devicecode", self.0)
    }
}

impl Pace {
    pub fn of(response: &DeviceCodeResponse) -> Pace {
        Pace {
            interval: Duration::from_secs(response.interval),
            slow_down: SLOW_DOWN_STEP,
        }
    }
}

impl Dialect {
    pub fn poll_error(self, failure: PollFailure) -> OAuthError {
        let kind = match failure {
            PollFailure::Transport(_) | PollFailure::Body(_) => {
                OAuthFailure::Transient { retry_after: None }
            }
            PollFailure::DeadlinePassed | PollFailure::Refused { .. } => OAuthFailure::Refused,
            PollFailure::Cancelled(_) => OAuthFailure::Cancelled,
        };
        let text = match (self, failure) {
            (Dialect::Ews, PollFailure::DeadlinePassed) => {
                "device code expired before the user completed sign-in".to_owned()
            }
            (Dialect::Graph, PollFailure::DeadlinePassed) => {
                "device code expired before user completed sign-in".to_owned()
            }
            (_, PollFailure::Transport(e)) => format!("device code polling: {e}"),
            (_, PollFailure::Body(e)) => format!("token body: {e}"),
            (_, PollFailure::Cancelled(e)) => e.to_string(),
            (Dialect::Ews, PollFailure::Refused { status, payload }) => {
                Dialect::ews_refusal(status, &payload)
            }
            (Dialect::Graph, PollFailure::Refused { status, payload }) => {
                match TokenResponse::parse(status, &payload) {
                    TokenResponse::Expired => "device code expired; restart the import".to_owned(),
                    TokenResponse::Declined => {
                        "the user declined the device-code sign-in request".to_owned()
                    }
                    TokenResponse::BadCode => "device code rejected".to_owned(),
                    TokenResponse::Other { error, description } => {
                        format!("device code polling: {error}: {description}")
                    }
                    other => format!("device code polling: {other:?}"),
                }
            }
        };
        OAuthError(text, kind)
    }

    fn ews_refusal(status: u16, payload: &Value) -> String {
        if (200..300).contains(&status) {
            return "access_token missing".to_owned();
        }
        if let TokenResponse::Expired = TokenResponse::parse(status, payload) {
            return "device code expired; restart the import".to_owned();
        }
        let error = payload
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if error.is_empty() {
            return format!("device code polling: http {status}");
        }
        let desc = payload
            .get("error_description")
            .and_then(Value::as_str)
            .unwrap_or_default();
        format!("device code polling: {error}: {desc}")
    }
}

impl DeviceCodeFlow<'_> {
    pub fn poll(
        &self,
        mut step: impl FnMut(&str, &FormBody) -> Result<(u16, Value), PollFailure>,
    ) -> Result<AcquiredToken, PollFailure> {
        let deadline = Instant::now() + Duration::from_secs(self.response.expires_in);
        let form = FormBody::from_pairs(&[
            ("client_id", self.client_id),
            ("grant_type", DEVICE_CODE_GRANT),
            ("device_code", &self.response.device_code),
        ]);
        let mut delay = self.pace.interval;
        loop {
            self.cancel.sleep(delay)?;
            if Instant::now() >= deadline {
                return Err(PollFailure::DeadlinePassed);
            }
            let (status, payload) = step(self.token_endpoint, &form)?;
            match TokenResponse::parse(status, &payload) {
                TokenResponse::Ok(token) => return Ok(token),
                TokenResponse::Pending => {}
                TokenResponse::SlowDown => delay = delay.saturating_add(self.pace.slow_down),
                _ => return Err(PollFailure::Refused { status, payload }),
            }
        }
    }
}

impl<'a> OAuthClient<'a> {
    pub fn new(
        options: ClientOptions,
        authority: &'a Authority,
        client_id: &'a str,
        scope: &'static str,
        dialect: Dialect,
    ) -> OAuthClient<'a> {
        OAuthClient {
            endpoint: TokenEndpoint::new(options),
            authority,
            client_id,
            scope,
            dialect,
        }
    }

    pub fn device_code(&self) -> Result<AcquiredToken, OAuthError> {
        let form = FormBody::from_pairs(&[("client_id", self.client_id), ("scope", self.scope)]);
        let mut resp = self
            .endpoint
            .post(&self.authority.device_code_endpoint(), &form)
            .map_err(|e| {
                OAuthError::transient(format!("device code endpoint: {}", UreqFailure(&e)))
            })?;
        let json = self
            .endpoint
            .read_json(&mut resp)
            .map_err(|e| OAuthError::transient(format!("device code body: {e}")))?;
        let response = DeviceCodeResponse::parse(&json)?;
        self.endpoint.logger().prompt(response.prompt());
        let token_endpoint = self.authority.token_endpoint();
        let acquired = DeviceCodeFlow {
            response: &response,
            client_id: self.client_id,
            token_endpoint: &token_endpoint,
            pace: Pace::of(&response),
            cancel: self.endpoint.cancel(),
        }
        .poll(|url, form| {
            let mut resp = self
                .endpoint
                .post(url, form)
                .map_err(|e| PollFailure::Transport(UreqFailure(&e).to_string()))?;
            let payload = match self.dialect {
                Dialect::Ews if resp.status().is_success() => self
                    .endpoint
                    .read_json(&mut resp)
                    .map_err(|e| PollFailure::Body(e.to_string()))?,
                Dialect::Ews | Dialect::Graph => self.endpoint.json(&mut resp),
            };
            Ok((resp.status().as_u16(), payload))
        })
        .map_err(|failure| self.dialect.poll_error(failure));
        self.endpoint.logger().prompt_done();
        acquired
    }

    pub fn client_credentials(&self, secret: &str) -> Result<AcquiredToken, OAuthError> {
        let form = FormBody::from_pairs(&[
            ("client_id", self.client_id),
            ("client_secret", secret),
            ("scope", self.scope),
            ("grant_type", "client_credentials"),
        ]);
        let resp = self
            .endpoint
            .post(&self.authority.token_endpoint(), &form)
            .map_err(|e| OAuthError::transient(format!("token endpoint: {}", UreqFailure(&e))))?;
        self.strict_token(resp)
    }

    pub fn client_assertion(&self, assertion: &str) -> Result<AcquiredToken, OAuthError> {
        let form = FormBody::from_pairs(&[
            ("client_id", self.client_id),
            ("client_assertion_type", CLIENT_ASSERTION_TYPE),
            ("client_assertion", assertion),
            ("scope", self.scope),
            ("grant_type", "client_credentials"),
        ]);
        let resp = self
            .endpoint
            .post(&self.authority.token_endpoint(), &form)
            .map_err(|e| OAuthError::transient(format!("token endpoint: {}", UreqFailure(&e))))?;
        self.strict_token(resp)
    }

    pub fn refresh(&self, refresh_token: &str, attempts: u32) -> Result<AcquiredToken, OAuthError> {
        let form = FormBody::from_pairs(&[
            ("client_id", self.client_id),
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
            ("scope", self.scope),
        ]);
        let endpoint = self.authority.token_endpoint();
        match self.dialect {
            Dialect::Ews => {
                let resp = self.endpoint.post(&endpoint, &form).map_err(|e| {
                    OAuthError::transient(format!("refresh token endpoint: {}", UreqFailure(&e)))
                })?;
                self.strict_token(resp)
            }
            Dialect::Graph => self.refresh_with_retries(&endpoint, &form, attempts),
        }
    }

    fn refresh_with_retries(
        &self,
        endpoint: &str,
        form: &FormBody,
        attempts: u32,
    ) -> Result<AcquiredToken, OAuthError> {
        let mut delay = REFRESH_BACKOFF_START;
        let mut attempt: u32 = 0;
        loop {
            attempt += 1;
            let mut resp = match self.endpoint.post(endpoint, form) {
                Ok(r) => r,
                Err(e) if attempt < attempts => {
                    self.endpoint.cancel().sleep(delay)?;
                    delay = (delay * 2).min(REFRESH_BACKOFF_CAP);
                    self.endpoint.logger().info(format_args!(
                        "Retrying the Graph token refresh after a transport error: {}",
                        UreqFailure(&e)
                    ));
                    continue;
                }
                Err(e) => {
                    return Err(OAuthError::transient(format!(
                        "refresh endpoint: {}",
                        UreqFailure(&e)
                    )));
                }
            };
            let status = resp.status().as_u16();
            let retry_after = TokenEndpoint::retry_after(&resp);
            let payload = self.endpoint.json(&mut resp);
            if resp.status().is_server_error() && attempt < attempts {
                self.endpoint.cancel().sleep(delay)?;
                delay = (delay * 2).min(REFRESH_BACKOFF_CAP);
                continue;
            }
            return match TokenResponse::parse(status, &payload) {
                TokenResponse::Ok(t) => Ok(t),
                other => Err(OAuthError(
                    format!("refresh failed (http {status}): {other:?}"),
                    OAuthFailure::of_response(status, &payload, retry_after),
                )),
            };
        }
    }

    fn strict_token(&self, mut resp: Response<Body>) -> Result<AcquiredToken, OAuthError> {
        let status = resp.status().as_u16();
        let retry_after = TokenEndpoint::retry_after(&resp);
        let json = self.endpoint.read_json(&mut resp).map_err(|e| {
            OAuthError(
                format!("token body (http {status}): {e}"),
                OAuthFailure::Transient { retry_after },
            )
        })?;
        if !(200..300).contains(&status) {
            let desc = json
                .get("error_description")
                .and_then(Value::as_str)
                .unwrap_or("(no error_description)");
            return Err(OAuthError(
                format!("http {status}: {desc}"),
                OAuthFailure::of_response(status, &json, retry_after),
            ));
        }
        AcquiredToken::from_json(&json).ok_or_else(|| OAuthError::transient("access_token missing"))
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/exchange/oauth/tests.rs"]
mod tests;
