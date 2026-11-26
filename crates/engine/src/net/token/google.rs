/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::Write;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use zeroize::Zeroizing;

use crate::exchange::oauth::{AcquiredToken, OAuthError, OAuthFailure};
use crate::net::encode::FormBody;
use crate::net::http::UreqFailure;
use crate::net::jwt::{JwsAlgorithm, JwtError, KeyId, RsaSigner};
use crate::net::token::endpoint::TokenEndpoint;

pub const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
pub const SCOPE_IMAP_ADMIN: &str = "https://www.googleapis.com/auth/gmail.imap_admin";
pub const SCOPE_MAIL: &str = "https://mail.google.com/";
const JWT_BEARER_GRANT: &str = "urn:ietf:params:oauth:grant-type:jwt-bearer";
const ASSERTION_LIFETIME_SECS: u64 = 3600;
const CLOCK_SKEW_SECS: u64 = 10;
const SERVICE_ACCOUNT_TYPE: &str = "service_account";

#[derive(Debug, thiserror::Error)]
pub enum KeyFileError {
    #[error("service account key file: {0}")]
    Json(#[from] serde_json::Error),
    #[error("service account key file has type {0:?}, expected \"service_account\"")]
    WrongType(String),
    #[error("service account key file: {0}")]
    Key(#[from] JwtError),
}

#[derive(Debug)]
pub struct ServiceAccount {
    client_email: Box<str>,
    key_id: Option<Box<str>>,
    signer: RsaSigner,
    token_url: Box<str>,
}

#[derive(Deserialize)]
struct KeyFile {
    #[serde(rename = "type")]
    kind: String,
    client_email: String,
    private_key: String,
    #[serde(default)]
    private_key_id: Option<String>,
}

#[derive(Serialize)]
struct AssertionClaims<'a> {
    iss: &'a str,
    sub: &'a str,
    scope: &'a str,
    aud: &'static str,
    iat: u64,
    exp: u64,
}

impl ServiceAccount {
    pub fn from_json(json: &[u8]) -> Result<ServiceAccount, KeyFileError> {
        let file: KeyFile = serde_json::from_slice(json)?;
        let private_key = Zeroizing::new(file.private_key);
        if file.kind != SERVICE_ACCOUNT_TYPE {
            return Err(KeyFileError::WrongType(file.kind));
        }
        Ok(ServiceAccount {
            client_email: file.client_email.into_boxed_str(),
            key_id: file.private_key_id.map(String::into_boxed_str),
            signer: RsaSigner::from_pem(private_key.as_bytes())?,
            token_url: TOKEN_URL.into(),
        })
    }

    pub fn with_token_url(mut self, url: &str) -> ServiceAccount {
        self.token_url = url.into();
        self
    }

    pub fn client_email(&self) -> &str {
        &self.client_email
    }

    pub fn assertion(&self, subject: &str, scope: &str, now: u64) -> Result<String, JwtError> {
        let claims = AssertionClaims {
            iss: &self.client_email,
            sub: subject,
            scope,
            aud: TOKEN_URL,
            iat: now.saturating_sub(CLOCK_SKEW_SECS),
            exp: now
                .saturating_sub(CLOCK_SKEW_SECS)
                .saturating_add(ASSERTION_LIFETIME_SECS),
        };
        let key_id = self.key_id.as_deref().map_or(KeyId::Omitted, KeyId::Kid);
        self.signer.compact(JwsAlgorithm::Rs256, key_id, &claims)
    }

    pub fn exchange(
        &self,
        endpoint: &TokenEndpoint,
        subject: &str,
        scope: &str,
        now: u64,
    ) -> Result<AcquiredToken, OAuthError> {
        let assertion = self
            .assertion(subject, scope, now)
            .map_err(|e| OAuthError::refused(e.to_string()))?;
        let form =
            FormBody::from_pairs(&[("grant_type", JWT_BEARER_GRANT), ("assertion", &assertion)]);
        let mut resp = endpoint.post(&self.token_url, &form).map_err(|e| {
            OAuthError::transient(format!("Google token endpoint: {}", UreqFailure(&e)))
        })?;
        let status = resp.status().as_u16();
        if resp.status().is_success() {
            let json = endpoint
                .read_json(&mut resp)
                .map_err(|e| OAuthError::transient(format!("Google token body: {e}")))?;
            return AcquiredToken::from_json(&json).ok_or_else(|| {
                OAuthError::transient("Google token endpoint: access_token missing")
            });
        }
        let retry_after = TokenEndpoint::retry_after(&resp);
        let json = endpoint.json(&mut resp);
        let kind = OAuthFailure::of_response(status, &json, retry_after);
        Err(Refusal::of(&json).into_error(status, subject, kind))
    }
}

struct Refusal<'a> {
    error: &'a str,
    description: &'a str,
}

impl<'a> Refusal<'a> {
    fn of(json: &'a Value) -> Refusal<'a> {
        let text = |key| json.get(key).and_then(Value::as_str).unwrap_or_default();
        Refusal {
            error: text("error"),
            description: text("error_description"),
        }
    }

    fn into_error(self, status: u16, subject: &str, kind: OAuthFailure) -> OAuthError {
        let mut text = match kind {
            OAuthFailure::Refused => format!("Google token for {subject} refused (http {status})"),
            OAuthFailure::Transient { .. } | OAuthFailure::Cancelled => {
                format!("Google token endpoint unavailable for {subject} (http {status})")
            }
        };
        if !self.error.is_empty() {
            let _ = write!(text, ": {}", self.error);
            if !self.description.is_empty() {
                let _ = write!(text, ": {}", self.description);
            }
        }
        if let Some(hint) = hashify::map!(
            self.error.as_bytes(),
            &'static str,
            "unauthorized_client" => "; domain-wide delegation is not granted to this service account's numeric client id for the requested scopes, or the grant has not propagated yet",
            "access_denied" => "; a requested scope is not authorised for this service account in the Admin console",
            "admin_policy_enforced" => "; a Workspace policy blocks the requested scope",
            "invalid_grant" => "; check the impersonated user, the key and the system clock",
        ) {
            text.push_str(hint);
        }
        OAuthError(text, kind)
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/net/token/google/tests.rs"]
mod tests;
