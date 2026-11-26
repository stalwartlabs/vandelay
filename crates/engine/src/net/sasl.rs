/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::sync::Arc;

use encodify::base64::STANDARD;

use crate::error::Error;
use crate::exchange::oauth::{OAuthError, OAuthFailure};
use crate::net::http::ClientOptions;
use crate::net::token::google::{SCOPE_IMAP_ADMIN, ServiceAccount};
use crate::net::token::{Grant, Secret, TokenCache, TokenSource};

pub const SIGN_IN_REFUSED: &str = "the server refused the sign-in as ";
const BEARER: &str = "auth=Bearer ";
const SEP: char = '\x01';

#[derive(Debug)]
pub enum SaslAuth {
    Basic {
        user: String,
        password: Secret,
    },
    Proxy {
        authzid: String,
        authcid: String,
        password: Secret,
    },
    Bearer {
        user: String,
        token: TokenSource,
    },
}

#[derive(Debug)]
pub enum SaslCredential {
    Direct(SaslAuth),
    GoogleServiceAccount {
        user: String,
        account: ServiceAccount,
    },
}

pub enum SaslLogin<'a> {
    Basic {
        user: &'a str,
        password: &'a str,
    },
    Proxy {
        authzid: &'a str,
        authcid: &'a str,
        password: &'a str,
    },
    Bearer {
        user: &'a str,
        token: Arc<Secret>,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum SaslError {
    #[error("access token: {0}")]
    Token(OAuthError),
    #[error("the {0} contains a NUL character, which SASL PLAIN cannot carry")]
    Nul(&'static str),
}

impl SaslCredential {
    pub fn sign_in(self, options: &ClientOptions) -> Result<SaslAuth, Error> {
        match self {
            SaslCredential::Direct(auth) => Ok(auth),
            SaslCredential::GoogleServiceAccount { user, account } => {
                let account = Arc::new(account);
                let grant = Grant::GoogleJwt {
                    account: account.clone(),
                    subject: user.as_str().into(),
                    scope: SCOPE_IMAP_ADMIN.into(),
                };
                let (cache, _) =
                    TokenCache::start(grant, options.clone()).map_err(SaslError::Token)?;
                options.logger.progress(format_args!(
                    "Service account {} signed in for {user}",
                    account.client_email()
                ));
                Ok(SaslAuth::Bearer {
                    user,
                    token: TokenSource::Refreshing(Arc::new(cache)),
                })
            }
        }
    }
}

impl From<SaslAuth> for SaslCredential {
    fn from(auth: SaslAuth) -> SaslCredential {
        SaslCredential::Direct(auth)
    }
}

impl SaslAuth {
    pub fn user(&self) -> &str {
        match self {
            SaslAuth::Basic { user, .. }
            | SaslAuth::Proxy { authzid: user, .. }
            | SaslAuth::Bearer { user, .. } => user,
        }
    }

    pub fn login(&self) -> Result<SaslLogin<'_>, SaslError> {
        match self {
            SaslAuth::Basic { user, password } => Ok(SaslLogin::Basic {
                user: no_nul(user, "user")?,
                password: no_nul(password.expose(), "password")?,
            }),
            SaslAuth::Proxy {
                authzid,
                authcid,
                password,
            } => Ok(SaslLogin::Proxy {
                authzid: no_nul(authzid, "authorization identity")?,
                authcid: no_nul(authcid, "user")?,
                password: no_nul(password.expose(), "password")?,
            }),
            SaslAuth::Bearer { user, token } => Ok(SaslLogin::Bearer {
                user,
                token: token.token().map_err(SaslError::Token)?,
            }),
        }
    }

    pub fn renews_token(&self) -> bool {
        matches!(self, SaslAuth::Bearer { token, .. } if token.is_refreshing())
    }

    pub fn refused(&self, login: &SaslLogin<'_>) {
        if let (SaslAuth::Bearer { token: source, .. }, SaslLogin::Bearer { token, .. }) =
            (self, login)
        {
            source.invalidate(token);
        }
    }
}

impl SaslLogin<'_> {
    pub fn refusal(&self, reason: &str) -> String {
        match self {
            SaslLogin::Basic { user, .. } | SaslLogin::Bearer { user, .. } => {
                format!("{SIGN_IN_REFUSED}{user}: {reason}")
            }
            SaslLogin::Proxy {
                authzid, authcid, ..
            } => format!("{SIGN_IN_REFUSED}{authcid} for {authzid}: {reason}"),
        }
    }
}

impl SaslError {
    pub fn is_cancelled(&self) -> bool {
        matches!(
            self,
            SaslError::Token(OAuthError(_, OAuthFailure::Cancelled))
        )
    }
}

impl From<SaslError> for Error {
    fn from(e: SaslError) -> Error {
        if e.is_cancelled() {
            Error::Cancelled
        } else {
            Error::Connection(e.to_string())
        }
    }
}

fn no_nul<'a>(value: &'a str, field: &'static str) -> Result<&'a str, SaslError> {
    if value.contains('\0') {
        Err(SaslError::Nul(field))
    } else {
        Ok(value)
    }
}

#[derive(Clone, Copy)]
pub enum SaslPayload<'a> {
    Plain {
        authzid: &'a str,
        authcid: &'a str,
        password: &'a str,
    },
    XOauth2 {
        user: &'a str,
        token: &'a str,
    },
    OAuthBearer {
        user: &'a str,
        token: &'a str,
    },
}

impl SaslPayload<'_> {
    pub fn mechanism(self) -> &'static str {
        match self {
            SaslPayload::Plain { .. } => "PLAIN",
            SaslPayload::XOauth2 { .. } => "XOAUTH2",
            SaslPayload::OAuthBearer { .. } => "OAUTHBEARER",
        }
    }

    pub fn challenge_reply(self) -> &'static str {
        match self {
            SaslPayload::Plain { .. } => "*",
            SaslPayload::XOauth2 { .. } => "",
            SaslPayload::OAuthBearer { .. } => "AQ==",
        }
    }

    pub fn bytes(self) -> Vec<u8> {
        match self {
            SaslPayload::Plain {
                authzid,
                authcid,
                password,
            } => {
                let mut out =
                    Vec::with_capacity(authzid.len() + authcid.len() + password.len() + 2);
                out.extend_from_slice(authzid.as_bytes());
                out.push(0);
                out.extend_from_slice(authcid.as_bytes());
                out.push(0);
                out.extend_from_slice(password.as_bytes());
                out
            }
            SaslPayload::XOauth2 { user, token } => {
                let mut out = String::with_capacity(user.len() + token.len() + 32);
                out.push_str("user=");
                out.push_str(user);
                out.push(SEP);
                out.push_str(BEARER);
                out.push_str(token);
                out.push(SEP);
                out.push(SEP);
                out.into_bytes()
            }
            SaslPayload::OAuthBearer { user, token } => {
                let mut out = String::with_capacity(user.len() + token.len() + 32);
                out.push_str("n,a=");
                for c in user.chars() {
                    match c {
                        ',' => out.push_str("=2C"),
                        '=' => out.push_str("=3D"),
                        c => out.push(c),
                    }
                }
                out.push(',');
                out.push(SEP);
                out.push_str(BEARER);
                out.push_str(token);
                out.push(SEP);
                out.push(SEP);
                out.into_bytes()
            }
        }
    }

    pub fn base64(self) -> String {
        STANDARD.encode(self.bytes())
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/net/sasl/tests.rs"]
mod tests;
