/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::sync::Arc;

use crate::error::Error;
use crate::exchange::ews::client::EwsCredential;
use crate::exchange::ews::error::EwsError;
use crate::exchange::ews::oauth::{SCOPE_APP_ONLY, SCOPE_DELEGATED};
use crate::exchange::oauth::{Authority, Dialect};
use crate::net::http::{ClientOptions, LoggedUrl};
use crate::net::token::{
    AppCredential, EntraApp, Grant, Secret, TokenCache, TokenIdentity, TokenSource,
};

const BASIC_AUTH_BLOCKED_HOSTS: [&str; 4] = [
    "outlook.office365.com",
    "outlook.office.com",
    "outlook.office365.us",
    "office365.us",
];

#[derive(Debug)]
pub enum EwsAuth {
    Basic {
        user: String,
        password: Secret,
    },
    Bearer {
        token: Secret,
    },
    DeviceCode {
        authority: String,
        client_id: String,
    },
    App {
        authority: String,
        client_id: String,
        credential: AppCredential,
    },
    Shared {
        authority: String,
        token: TokenSource,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EwsAccess {
    Own,
    Impersonate(Box<str>),
    Mailbox(Box<str>),
}

pub(super) struct SignedIn {
    pub(super) credential: EwsCredential,
    pub(super) identity: TokenIdentity,
}

impl EwsAuth {
    pub(super) fn sign_in(&self, options: &ClientOptions) -> Result<SignedIn, Error> {
        let grant = match self {
            EwsAuth::Basic { user, password } => {
                return Ok(SignedIn {
                    credential: EwsCredential::basic(user, password),
                    identity: TokenIdentity::default(),
                });
            }
            EwsAuth::Bearer { token } => {
                return Ok(SignedIn {
                    credential: EwsCredential::Bearer(TokenSource::fixed(token.expose())),
                    identity: TokenIdentity::decode(token),
                });
            }
            EwsAuth::Shared { token, .. } => {
                let current = token.token().map_err(EwsError::from)?;
                return Ok(SignedIn {
                    credential: EwsCredential::Bearer(token.clone()),
                    identity: TokenIdentity::decode(&current),
                });
            }
            EwsAuth::DeviceCode {
                authority,
                client_id,
            } => Grant::DeviceCode {
                app: EntraApp {
                    authority: Authority::new(authority.clone()),
                    client_id: client_id.as_str().into(),
                    scope: SCOPE_DELEGATED,
                    dialect: Dialect::Ews,
                },
            },
            EwsAuth::App {
                authority,
                client_id,
                credential,
            } => credential.grant(EntraApp {
                authority: Authority::new(authority.clone()),
                client_id: client_id.as_str().into(),
                scope: SCOPE_APP_ONLY,
                dialect: Dialect::Ews,
            }),
        };
        let (cache, identity) =
            TokenCache::start(grant, options.clone()).map_err(EwsError::from)?;
        Ok(SignedIn {
            credential: EwsCredential::Bearer(TokenSource::Refreshing(Arc::new(cache))),
            identity,
        })
    }

    pub(super) fn basic_user(&self) -> Option<&str> {
        match self {
            EwsAuth::Basic { user, .. } => Some(user),
            EwsAuth::Bearer { .. }
            | EwsAuth::DeviceCode { .. }
            | EwsAuth::App { .. }
            | EwsAuth::Shared { .. } => None,
        }
    }

    pub(super) fn check_app_access(&self, access: &EwsAccess) -> Result<(), Error> {
        let (EwsAuth::App { authority, .. } | EwsAuth::Shared { authority, .. }) = self else {
            return Ok(());
        };
        if Authority::names_shared_tenant(authority) {
            return Err(Error::Usage(format!(
                "an app-only EWS login needs the tenant id or domain, not the shared authority {authority}"
            )));
        }
        if access.impersonated().is_none() {
            return Err(Error::Usage(
                "an app-only EWS login needs a mailbox to impersonate (--mailbox or --impersonate)"
                    .to_owned(),
            ));
        }
        Ok(())
    }

    pub(super) fn check_endpoint(&self, url: &str) -> Result<(), Error> {
        let parsed = url::Url::parse(url).map_err(|e| {
            Error::Usage(format!(
                "invalid EWS URL {:?}: {e}",
                LoggedUrl(url).to_string()
            ))
        })?;
        if parsed.scheme() != "https" {
            return Err(Error::Connection(format!(
                "EWS requires https://, refused to send the credential to {}",
                parsed.origin().ascii_serialization()
            )));
        }
        let EwsAuth::Basic { .. } = self else {
            return Ok(());
        };
        let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
        if BASIC_AUTH_BLOCKED_HOSTS
            .iter()
            .any(|blocked| host.ends_with(blocked))
        {
            return Err(Error::Connection(
                "Basic auth is disabled on Exchange Online; use --auth-bearer".to_owned(),
            ));
        }
        Ok(())
    }
}

impl EwsAccess {
    pub fn target(&self) -> Option<&str> {
        match self {
            EwsAccess::Own => None,
            EwsAccess::Impersonate(smtp) | EwsAccess::Mailbox(smtp) => Some(smtp),
        }
    }

    pub fn impersonated(&self) -> Option<&str> {
        match self {
            EwsAccess::Impersonate(smtp) => Some(smtp),
            EwsAccess::Own | EwsAccess::Mailbox(_) => None,
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/import/ews/auth/tests.rs"]
mod tests;
