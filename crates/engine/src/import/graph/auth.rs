/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::borrow::Cow;
use std::sync::Arc;

use crate::error::Error;
use crate::exchange::graph::error::GraphError;
use crate::exchange::graph::oauth::{APP_SCOPE, SCOPES};
use crate::exchange::oauth::{Authority, Dialect, JwtClaims};
use crate::net::http::ClientOptions;
use crate::net::token::{AppCredential, EntraApp, Grant, Secret, TokenCache, TokenSource};

#[derive(Debug)]
pub enum GraphAuth {
    PreAcquired {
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

pub(super) struct SignedIn {
    pub(super) token: TokenSource,
    pub(super) upn: Option<String>,
    pub(super) tenant_id: Option<String>,
}

impl GraphAuth {
    pub(super) fn sign_in(&self, options: &ClientOptions) -> Result<SignedIn, Error> {
        let grant = match self {
            GraphAuth::PreAcquired { token } => {
                let claims = JwtClaims::decode(token.expose()).unwrap_or_default();
                return Ok(SignedIn {
                    token: TokenSource::fixed(token.expose()),
                    upn: claims.upn,
                    tenant_id: claims.tenant_id,
                });
            }
            GraphAuth::Shared { token, .. } => {
                let current = token.token().map_err(GraphError::from)?;
                let claims = JwtClaims::decode(current.expose()).unwrap_or_default();
                return Ok(SignedIn {
                    token: token.clone(),
                    upn: claims.upn,
                    tenant_id: claims.tenant_id,
                });
            }
            GraphAuth::DeviceCode {
                authority,
                client_id,
            } => Grant::DeviceCode {
                app: EntraApp {
                    authority: Authority::new(authority.clone()),
                    client_id: client_id.as_str().into(),
                    scope: SCOPES,
                    dialect: Dialect::Graph,
                },
            },
            GraphAuth::App {
                authority,
                client_id,
                credential,
            } => {
                let app = EntraApp {
                    authority: Authority::new(authority.clone()),
                    client_id: client_id.as_str().into(),
                    scope: APP_SCOPE,
                    dialect: Dialect::Graph,
                };
                credential.grant(app)
            }
        };
        let (cache, identity) =
            TokenCache::start(grant, options.clone()).map_err(GraphError::from)?;
        Ok(SignedIn {
            token: TokenSource::Refreshing(Arc::new(cache)),
            upn: identity.upn,
            tenant_id: identity.tenant_id,
        })
    }

    pub(super) fn source_authority(&self, tenant_id: Option<&str>) -> Cow<'_, str> {
        if let Some(tenant_id) = tenant_id {
            return Cow::Owned(Authority::for_tenant(tenant_id).into_string());
        }
        match self {
            GraphAuth::DeviceCode { authority, .. }
            | GraphAuth::App { authority, .. }
            | GraphAuth::Shared { authority, .. } => Cow::Borrowed(authority),
            GraphAuth::PreAcquired { .. } => {
                Cow::Owned(Authority::for_tenant("common").into_string())
            }
        }
    }

    pub(super) fn check_app_target(&self, user_target: Option<&str>) -> Result<(), Error> {
        let (GraphAuth::App { authority, .. } | GraphAuth::Shared { authority, .. }) = self else {
            return Ok(());
        };
        if Authority::names_shared_tenant(authority) {
            return Err(Error::Usage(format!(
                "an app-only Graph login needs the tenant id or domain, not the shared authority {authority}"
            )));
        }
        if user_target.is_none() {
            return Err(Error::Usage(
                "an app-only Graph login needs a target user (--user)".to_owned(),
            ));
        }
        Ok(())
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/import/graph/auth/tests.rs"]
mod tests;
