/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::sync::Arc;
use std::time::Duration;

use serde::de::IgnoredAny;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use url::Url;
use vandelay_engine::net::http::ClientOptions;
use vandelay_engine::net::token::Secret;
use vandelay_engine::net::token::registry::SessionToken;
use vandelay_engine::zimbra::soap::{
    Content, Envelope, FAULT_STATUS, PERM_DENIED, Service, SoapError, is_token_fault,
};

pub use vandelay_engine::zimbra::soap::{
    AUTH, By, DELEGATE_AUTH, GET_ACCOUNT, GET_ALL_DOMAINS, GET_ALL_MAILBOXES, GET_ALL_SERVERS,
    GET_DISTRIBUTION_LIST, GET_FOLDER, GET_TAG, NO_OP, Op, Route, SEARCH_DIRECTORY,
};

use super::api::NoArguments;
use super::error::ZimbraError;
use crate::error::ConnectError;
use crate::rest::{RestAuth, RestClient, RestProfile};

const PROTO: &str = "zimbra";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Validity {
    Valid,
    Expired,
}

fn answer<'a, T: Deserialize<'a>>(op: Op, status: u16, body: &'a [u8]) -> Result<T, ZimbraError> {
    op.answer(status, body)
        .map_err(|error| ZimbraError::from_soap(op, error))
}

impl ZimbraError {
    fn from_soap(op: Op, error: SoapError) -> ZimbraError {
        match error {
            SoapError::Fault {
                request,
                code,
                reason,
            } if op == AUTH => ZimbraError::SignIn {
                request,
                code,
                reason,
            },
            SoapError::Fault {
                request,
                code,
                reason,
            } if &*code == PERM_DENIED => ZimbraError::PermissionDenied { request, reason },
            SoapError::Fault {
                request,
                code,
                reason,
            } => ZimbraError::Fault {
                request,
                code,
                reason,
            },
            SoapError::Malformed { request, error } => ZimbraError::Malformed { request, error },
            SoapError::Status { request, status } => ZimbraError::Status { request, status },
        }
    }
}

#[derive(Serialize)]
struct Credentials<'a> {
    name: &'a str,
    password: &'a str,
}

#[derive(Deserialize)]
struct Signed<'a> {
    #[serde(rename = "authToken", borrow)]
    tokens: Vec<Content<'a>>,
    #[serde(default, borrow)]
    lifetime: Option<&'a RawValue>,
}

pub struct Soap {
    admin_api: RestClient,
    mail_api: RestClient,
    admin: Box<str>,
    password: Secret,
    session: Arc<SessionToken>,
}

#[derive(Debug, Clone, Copy)]
pub struct Endpoints<'a> {
    pub admin: &'a Url,
    pub mail: &'a Url,
}

impl Soap {
    pub fn open(
        endpoints: Endpoints<'_>,
        admin: &str,
        password: Secret,
        session: Arc<SessionToken>,
        options: ClientOptions,
        max_body: u64,
    ) -> Result<Soap, ConnectError> {
        let profile = RestProfile {
            proto: PROTO,
            max_body,
        };
        let admin_api = RestClient::new(endpoints.admin, RestAuth::None, options.clone(), profile)?;
        let mail_api = RestClient::new(endpoints.mail, RestAuth::None, options, profile)?;
        Ok(Soap {
            admin_api,
            mail_api,
            admin: admin.into(),
            password,
            session,
        })
    }

    pub fn sign_in(
        endpoints: Endpoints<'_>,
        admin: &str,
        password: &Secret,
        options: ClientOptions,
        max_body: u64,
    ) -> Result<Soap, ConnectError> {
        let soap = Soap::open(
            endpoints,
            admin,
            Secret::from(password.expose()),
            Arc::default(),
            options,
            max_body,
        )?;
        soap.ready()?;
        Ok(soap)
    }

    pub fn ready(&self) -> Result<(), ConnectError> {
        self.token().map(drop)
    }

    pub fn call<B, T>(&self, op: Op, payload: &B, route: Route<'_>) -> Result<T, ConnectError>
    where
        B: Serialize,
        T: for<'de> Deserialize<'de>,
    {
        let token = self.token()?;
        match self.send(op, payload, &token, route) {
            Err(ConnectError::Zimbra(ZimbraError::Fault { code, .. })) if is_token_fault(&code) => {
                self.session.invalidate(&token);
                self.send(op, payload, &*self.token()?, route)
            }
            answered => answered,
        }
    }

    pub fn validity(&self, token: &Secret) -> Result<Validity, ConnectError> {
        match self.send::<_, IgnoredAny>(NO_OP, &NoArguments {}, token, Route::Any) {
            Ok(_) => Ok(Validity::Valid),
            Err(ConnectError::Zimbra(ZimbraError::Fault { code, .. })) if is_token_fault(&code) => {
                Ok(Validity::Expired)
            }
            Err(error) => Err(error),
        }
    }

    fn api(&self, service: Service) -> &RestClient {
        match service {
            Service::Admin => &self.admin_api,
            Service::Mail => &self.mail_api,
        }
    }

    pub fn token(&self) -> Result<Arc<Secret>, ConnectError> {
        self.session.token(|| self.authenticate())
    }

    fn send<B, T>(
        &self,
        op: Op,
        payload: &B,
        token: &Secret,
        route: Route<'_>,
    ) -> Result<T, ConnectError>
    where
        B: Serialize,
        T: for<'de> Deserialize<'de>,
    {
        let response = self
            .api(op.service)
            .post(op.service.path())
            .json(&Envelope::new(op, payload, Some(token.expose()), route))
            .redacted()
            .accept(FAULT_STATUS)
            .send()?;
        Ok(answer(op, response.status(), response.body())?)
    }

    fn authenticate(&self) -> Result<(Secret, Option<Duration>), ConnectError> {
        let credentials = Credentials {
            name: &self.admin,
            password: self.password.expose(),
        };
        let response = self
            .api(AUTH.service)
            .post(AUTH.service.path())
            .json(&Envelope::new(AUTH, &credentials, None, Route::Any))
            .redacted()
            .accept(FAULT_STATUS)
            .send()?;
        let signed: Signed<'_> = answer(AUTH, response.status(), response.body())?;
        let token = signed
            .tokens
            .first()
            .map(|token| &*token.value)
            .filter(|token| !token.is_empty())
            .ok_or_else(|| ZimbraError::Malformed {
                request: AUTH.request,
                error: "no authToken".into(),
            })?;
        let lifetime = signed
            .lifetime
            .and_then(|raw| raw.get().parse().ok())
            .map(Duration::from_millis);
        Ok((Secret::from(token), lifetime))
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/connect/src/zimbra/soap/tests.rs"]
mod tests;
