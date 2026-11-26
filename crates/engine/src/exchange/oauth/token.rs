/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt;
use std::time::Duration;

use encodify::base64::{Base64, Padding, URL_SAFE};
use serde_json::Value;

use crate::exchange::oauth::OAuthError;
use crate::logging::AuthPrompt;

const JWT_SEGMENT: Base64 = URL_SAFE.with_padding(Padding::Optional).any_alphabet();
const REDACTED: &str = "<redacted>";
const DEFAULT_USER_CODE: &str = "?";
const DEFAULT_VERIFICATION_URI: &str = "https://microsoft.com/devicelogin";
const DEFAULT_INTERVAL_SECS: u64 = 5;
const DEFAULT_DEVICE_CODE_LIFETIME_SECS: u64 = 900;

#[derive(Debug, Clone, Default)]
pub struct JwtClaims {
    pub tenant_id: Option<String>,
    pub upn: Option<String>,
    pub name: Option<String>,
    pub exp: Option<u64>,
}

#[derive(Clone)]
pub struct AcquiredToken {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_in: Option<u64>,
    pub tenant_id: Option<String>,
    pub upn: Option<String>,
    pub name: Option<String>,
}

#[derive(Debug, Clone)]
pub enum TokenResponse {
    Ok(AcquiredToken),
    Pending,
    SlowDown,
    Expired,
    Declined,
    BadCode,
    Other { error: String, description: String },
}

#[derive(Clone)]
pub struct DeviceCodeResponse {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub interval: u64,
    pub expires_in: u64,
    pub message: Option<String>,
}

impl fmt::Debug for AcquiredToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AcquiredToken")
            .field("access_token", &REDACTED)
            .field(
                "refresh_token",
                &self.refresh_token.as_ref().map(|_| REDACTED),
            )
            .field("expires_in", &self.expires_in)
            .field("tenant_id", &self.tenant_id)
            .field("upn", &self.upn)
            .field("name", &self.name)
            .finish()
    }
}

impl fmt::Debug for DeviceCodeResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceCodeResponse")
            .field("device_code", &REDACTED)
            .field("user_code", &self.user_code)
            .field("verification_uri", &self.verification_uri)
            .field("interval", &self.interval)
            .field("expires_in", &self.expires_in)
            .field("message", &self.message)
            .finish()
    }
}

impl JwtClaims {
    pub fn decode(token: &str) -> Option<JwtClaims> {
        let value = payload(token)?;
        Some(JwtClaims {
            tenant_id: value.get("tid").and_then(Value::as_str).map(str::to_owned),
            upn: value
                .get("upn")
                .and_then(Value::as_str)
                .or_else(|| value.get("preferred_username").and_then(Value::as_str))
                .map(str::to_owned),
            name: value.get("name").and_then(Value::as_str).map(str::to_owned),
            exp: value.get("exp").and_then(Value::as_u64),
        })
    }
}

pub fn app_roles(token: &str) -> Option<Vec<Box<str>>> {
    let Value::Array(roles) = payload(token)?.get_mut("roles").map(Value::take)? else {
        return None;
    };
    Some(
        roles
            .into_iter()
            .filter_map(|role| match role {
                Value::String(role) => Some(role.into_boxed_str()),
                _ => None,
            })
            .collect(),
    )
}

fn payload(token: &str) -> Option<Value> {
    let mut parts = token.split('.');
    let _header = parts.next()?;
    let bytes = JWT_SEGMENT.decode(parts.next()?).ok()?;
    serde_json::from_slice(&bytes).ok()
}

impl AcquiredToken {
    pub fn from_bearer(token: String) -> AcquiredToken {
        AcquiredToken::with_claims(token, None, None)
    }

    fn with_claims(
        access_token: String,
        refresh_token: Option<String>,
        expires_in: Option<u64>,
    ) -> AcquiredToken {
        let claims = JwtClaims::decode(&access_token).unwrap_or_default();
        AcquiredToken {
            access_token,
            refresh_token,
            expires_in,
            tenant_id: claims.tenant_id,
            upn: claims.upn,
            name: claims.name,
        }
    }

    pub fn from_json(json: &Value) -> Option<AcquiredToken> {
        let access = json.get("access_token").and_then(Value::as_str)?;
        Some(AcquiredToken::with_claims(
            access.to_owned(),
            json.get("refresh_token")
                .and_then(Value::as_str)
                .map(str::to_owned),
            json.get("expires_in").and_then(Value::as_u64),
        ))
    }

    pub fn deadline_unix(&self, now: u64) -> Option<u64> {
        match self.expires_in {
            Some(expires_in) => Some(now.saturating_add(expires_in)),
            None => JwtClaims::decode(&self.access_token).and_then(|c| c.exp),
        }
    }
}

impl TokenResponse {
    pub fn parse(status: u16, json: &Value) -> TokenResponse {
        if (200..300).contains(&status) {
            return AcquiredToken::from_json(json).map_or_else(
                || TokenResponse::Other {
                    error: "missing_access_token".to_owned(),
                    description: String::new(),
                },
                TokenResponse::Ok,
            );
        }
        let error = json
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or_default();
        hashify::map!(
            error.as_bytes(),
            TokenResponse,
            "authorization_pending" => TokenResponse::Pending,
            "slow_down" => TokenResponse::SlowDown,
            "expired_token" => TokenResponse::Expired,
            "authorization_declined" => TokenResponse::Declined,
            "bad_verification_code" => TokenResponse::BadCode,
        )
        .cloned()
        .unwrap_or_else(|| TokenResponse::Other {
            error: error.to_owned(),
            description: json
                .get("error_description")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
        })
    }
}

impl DeviceCodeResponse {
    pub fn parse(json: &Value) -> Result<DeviceCodeResponse, OAuthError> {
        let text = |key: &str, default: &str| {
            json.get(key)
                .and_then(Value::as_str)
                .unwrap_or(default)
                .to_owned()
        };
        let device_code = json
            .get("device_code")
            .and_then(Value::as_str)
            .ok_or_else(|| OAuthError::refused("device_code missing"))?
            .to_owned();
        Ok(DeviceCodeResponse {
            device_code,
            user_code: text("user_code", DEFAULT_USER_CODE),
            verification_uri: text("verification_uri", DEFAULT_VERIFICATION_URI),
            interval: json
                .get("interval")
                .and_then(Value::as_u64)
                .unwrap_or(DEFAULT_INTERVAL_SECS),
            expires_in: json
                .get("expires_in")
                .and_then(Value::as_u64)
                .unwrap_or(DEFAULT_DEVICE_CODE_LIFETIME_SECS),
            message: json
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_owned),
        })
    }

    pub fn prompt(&self) -> AuthPrompt {
        AuthPrompt::DeviceCode {
            url: self.verification_uri.as_str().into(),
            code: self.user_code.as_str().into(),
            expires_in: Duration::from_secs(self.expires_in),
            message: self.message.as_deref().map(Box::from),
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/exchange/oauth/token/tests.rs"]
mod tests;
