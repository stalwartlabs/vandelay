/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::borrow::Cow;

use serde::Deserialize;

use crate::error::Error;
use crate::jmap::account::AccountSelector;
use crate::jmap::error::JmapError;
use crate::jmap::http::JmapClient;
use crate::jmap::session::{Limits, Session, SessionUrl};
use crate::logging::Initial;
use crate::net::auth::Auth;
use crate::types::ObjectType;

#[derive(Debug, Clone)]
pub struct ConnectConfig {
    pub url: String,
    pub auth: Auth,
    pub account: AccountSelector,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Grants {
    pub unlimited_requests: bool,
    pub unlimited_uploads: bool,
}

#[derive(Clone, Copy)]
enum Grant {
    Requests,
    Uploads,
}

#[derive(Deserialize)]
pub struct AccountDocument<'a> {
    #[serde(borrow)]
    pub permissions: Vec<Cow<'a, str>>,
    #[serde(default, borrow)]
    pub edition: Option<Cow<'a, str>>,
}

impl<'a> AccountDocument<'a> {
    pub const PATH: &'static str = "/api/account";

    pub fn parse(body: &'a str) -> Result<AccountDocument<'a>, JmapError> {
        serde_json::from_str(body)
            .map_err(|e| JmapError::malformed(format!("account document: {e}")))
    }
}

impl Grants {
    pub(crate) fn parse(body: &str) -> Result<Grants, JmapError> {
        Ok(AccountDocument::parse(body)?.permissions.iter().fold(
            Grants::default(),
            |mut grants, name| {
                match hashify::map!(name.as_bytes(), Grant,
                    "unlimitedRequests" => Grant::Requests,
                    "unlimitedUploads" => Grant::Uploads,
                ) {
                    Some(Grant::Requests) => grants.unlimited_requests = true,
                    Some(Grant::Uploads) => grants.unlimited_uploads = true,
                    None => {}
                }
                grants
            },
        ))
    }

    fn fetch(client: &JmapClient, session: &Session) -> Result<Option<Grants>, Error> {
        if !session.is_stalwart() {
            return Ok(Some(Grants::default()));
        }
        let url = SessionUrl(&session.api_url).resolve(AccountDocument::PATH);
        match client.get(&url).and_then(|body| Grants::parse(&body)) {
            Ok(grants) => Ok(Some(grants)),
            Err(JmapError::Cancelled(cancelled)) => Err(cancelled.into()),
            Err(e) => {
                client.logger().note(format_args!(
                    "Stalwart account permissions unavailable ({e}); keeping the advertised limits"
                ));
                Ok(None)
            }
        }
    }

    pub(crate) fn lift(self, mut limits: Limits) -> Limits {
        if self.unlimited_requests {
            limits.max_concurrent_requests = u64::MAX;
            limits.max_concurrent_upload = u64::MAX;
        }
        limits
    }
}

#[derive(Clone)]
pub struct JmapAccount {
    client: JmapClient,
    session: Session,
    account_id: String,
    limits: Limits,
    grants: Grants,
    supported: Vec<ObjectType>,
}

impl JmapAccount {
    pub fn server_limits(
        client: &JmapClient,
        url: &str,
    ) -> Result<(Session, Limits, Option<Grants>), Error> {
        let session = Session::discover(client, url)?;
        for mismatch in session.origin_mismatches(url) {
            client.logger().warn(format_args!("{mismatch}"));
        }
        let limits = session.core_limits()?;
        let grants = Grants::fetch(client, &session)?;
        Ok((session, grants.unwrap_or_default().lift(limits), grants))
    }

    pub fn connect(client: JmapClient, connect: &ConnectConfig) -> Result<JmapAccount, Error> {
        let (session, limits, grants) = JmapAccount::server_limits(&client, &connect.url)?;
        let grants = grants.unwrap_or_default();
        let logger = client.logger();
        client.set_limits(&limits);
        if grants.unlimited_uploads {
            client.lift_upload_cap();
        }
        let account_id = connect.account.resolve(&session, &client)?;

        let known = session.account(&account_id).is_some();
        if !known && !matches!(connect.account, AccountSelector::Name(_)) {
            logger.progress(format_args!(
                "account {account_id} is not listed in this login's session, as usual for an administrator login; every selected type is tried"
            ));
        }

        let mut supported = Vec::with_capacity(ObjectType::ALL.len());
        for ty in ObjectType::ALL {
            let urn = ty.capability_urn();
            if !known || session.supports(&account_id, urn) {
                supported.push(ty);
            } else if ty != ObjectType::MailRule {
                logger.warn(format_args!(
                    "the target account does not advertise {urn}; skipping {}",
                    Initial::Lower(ty.label())
                ));
            }
        }

        Ok(JmapAccount {
            client,
            session,
            account_id,
            limits,
            grants,
            supported,
        })
    }

    pub fn from_parts(
        client: JmapClient,
        session: Session,
        account_id: String,
        limits: Limits,
    ) -> JmapAccount {
        JmapAccount {
            client,
            session,
            account_id,
            limits,
            grants: Grants::default(),
            supported: ObjectType::ALL.to_vec(),
        }
    }

    pub fn client(&self) -> &JmapClient {
        &self.client
    }

    pub fn session(&self) -> &Session {
        &self.session
    }

    pub fn account_id(&self) -> &str {
        &self.account_id
    }

    pub fn api_url(&self) -> &str {
        &self.session.api_url
    }

    pub fn limits(&self) -> &Limits {
        &self.limits
    }

    pub fn grants(&self) -> Grants {
        self.grants
    }

    pub fn supports(&self, ty: ObjectType) -> bool {
        self.supported.contains(&ty)
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/jmap/connect/tests.rs"]
mod tests;
