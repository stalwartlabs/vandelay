/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use crate::error::Error;
use crate::logging::Logger;
use crate::net::budget::{Budget, Permit};
use crate::net::http::ClientOptions;
use crate::net::sasl::{SaslAuth, SaslLogin, SaslPayload};
use crate::net::stream::{Cleartext, ConnectMode, Connector, Endpoint, Scheme, UrlTls};
use crate::sync::cancel::{Cancel, Cancelled};

use super::client::SieveClient;
use super::error::SieveError;

pub const SIEVE: Scheme = Scheme {
    plain: "sieve",
    tls: "sieves",
    plain_port: 4190,
    tls_port: 4190,
};

#[derive(Debug)]
enum AuthFailure {
    Refused(String),
    NoMechanism(String),
    Wire(SieveError),
}

pub struct SieveSession {
    connector: Connector,
    endpoint: Endpoint,
    mode: ConnectMode,
    cleartext: Cleartext,
    auth: SaslAuth,
    logger: Logger,
    budget: Budget,
    cancel: Cancel,
}

impl SieveSession {
    pub fn new(
        connector: Connector,
        endpoint: Endpoint,
        cleartext: Cleartext,
        auth: SaslAuth,
        options: ClientOptions,
    ) -> SieveSession {
        let mode = match endpoint.tls {
            UrlTls::Implicit => ConnectMode::ImplicitTls,
            UrlTls::Negotiated => ConnectMode::StartTls,
        };
        SieveSession {
            connector,
            endpoint,
            mode,
            cleartext,
            auth,
            logger: options.logger,
            budget: options.budget,
            cancel: options.cancel,
        }
    }

    pub fn session_url(&self) -> String {
        self.endpoint.session_url(&SIEVE)
    }

    pub fn account_id(&self) -> &str {
        self.auth.user()
    }

    pub fn logger(&self) -> &Logger {
        &self.logger
    }

    pub fn cancel(&self) -> &Cancel {
        &self.cancel
    }

    fn permit(&self) -> Result<Permit, Cancelled> {
        self.budget.connection(&self.cancel)
    }

    fn connect(&self, permit: Permit) -> Result<SieveClient, SieveError> {
        let mut client = SieveClient::connect(
            &self.connector,
            &self.endpoint.host,
            self.endpoint.port,
            self.mode,
            self.cleartext,
            self.logger.clone(),
        )?;
        client.hold(permit);
        Ok(client)
    }

    pub fn open(&self) -> Result<SieveClient, Error> {
        let login = self.auth.login()?;
        let permit = self.permit()?;
        let mut client = self.connect(permit).map_err(Error::connection)?;
        self.authenticate(&mut client, &login)
            .map_err(|e| match e {
                AuthFailure::Refused(text) => Error::Connection(login.refusal(&text)),
                AuthFailure::NoMechanism(text) => Error::Connection(text),
                AuthFailure::Wire(e) => Error::Connection(e.to_string()),
            })?;
        self.logger.progress(format_args!(
            "Authenticated as {} on {}",
            self.account_id(),
            self.session_url()
        ));
        self.refresh_capabilities(&mut client, "post-auth");
        Ok(client)
    }

    pub fn reopen(&self) -> Result<SieveClient, SieveError> {
        let mut renewed = false;
        let mut client = loop {
            let permit = self.permit()?;
            let login = self.auth.login().map_err(|e| {
                if e.is_cancelled() {
                    SieveError::Cancelled(Cancelled)
                } else {
                    SieveError::AuthFailed(format!("auth refused on reconnect: {e}"))
                }
            })?;
            let mut client = self.connect(permit)?;
            match self.authenticate(&mut client, &login) {
                Ok(()) => break client,
                Err(AuthFailure::Refused(text)) if !renewed && self.auth.renews_token() => {
                    self.logger.info(format_args!(
                        "The server refused the access token on reconnect, retrying with a new one: {text}"
                    ));
                    renewed = true;
                }
                Err(AuthFailure::Wire(e)) => return Err(e),
                Err(AuthFailure::Refused(text)) => {
                    return Err(SieveError::AuthFailed(format!(
                        "auth refused on reconnect: {text}"
                    )));
                }
                Err(AuthFailure::NoMechanism(text)) => return Err(SieveError::Unsupported(text)),
            }
        };
        self.refresh_capabilities(&mut client, "post-reconnect");
        Ok(client)
    }

    fn refresh_capabilities(&self, client: &mut SieveClient, when: &str) {
        if !client.had_fresh_post_auth_caps()
            && let Err(e) = client.refresh_capabilities()
        {
            self.logger.warn(format_args!(
                "{when} CAPABILITY refresh failed: {e}; continuing"
            ));
        }
    }

    fn authenticate(
        &self,
        client: &mut SieveClient,
        login: &SaslLogin<'_>,
    ) -> Result<(), AuthFailure> {
        let result = self.negotiate(client, login);
        if let Err(AuthFailure::Refused(_)) = result {
            self.auth.refused(login);
        }
        result
    }

    fn negotiate(
        &self,
        client: &mut SieveClient,
        login: &SaslLogin<'_>,
    ) -> Result<(), AuthFailure> {
        match *login {
            SaslLogin::Basic { user, password } => {
                let plain = client.capabilities().has_sasl("PLAIN");
                let login = client.capabilities().has_sasl("LOGIN");
                let mut plain_error: Option<String> = None;
                if plain {
                    match client.authenticate(SaslPayload::Plain {
                        authzid: "",
                        authcid: user,
                        password,
                    }) {
                        Ok(()) => return Ok(()),
                        Err(e) if e.is_negotiation_failure() => plain_error = Some(e.to_string()),
                        Err(e) => return Err(AuthFailure::Wire(e)),
                    }
                }
                if login {
                    return match client.authenticate_login(user, password) {
                        Ok(()) => Ok(()),
                        Err(e) if e.is_negotiation_failure() => {
                            Err(AuthFailure::Refused(match plain_error {
                                Some(p) => format!("LOGIN: {e}; PLAIN: {p}"),
                                None => format!("LOGIN: {e}"),
                            }))
                        }
                        Err(e) => Err(AuthFailure::Wire(e)),
                    };
                }
                Err(match plain_error {
                    Some(p) => AuthFailure::Refused(format!("PLAIN: {p}")),
                    None => AuthFailure::NoMechanism(format!(
                        "server SASL list lacks PLAIN and LOGIN (advertised: {:?})",
                        client.capabilities().sasl
                    )),
                })
            }
            SaslLogin::Proxy {
                authzid,
                authcid,
                password,
            } => {
                if !client.capabilities().has_sasl("PLAIN") {
                    return Err(AuthFailure::NoMechanism(format!(
                        "server does not advertise PLAIN, which a login with an authorization identity needs (advertised: {:?})",
                        client.capabilities().sasl
                    )));
                }
                match client.authenticate(SaslPayload::Plain {
                    authzid,
                    authcid,
                    password,
                }) {
                    Ok(()) => Ok(()),
                    Err(e) if e.is_negotiation_failure() => {
                        Err(AuthFailure::Refused(format!("PLAIN: {e}")))
                    }
                    Err(e) => Err(AuthFailure::Wire(e)),
                }
            }
            SaslLogin::Bearer { user, ref token } => {
                let token = token.expose();
                if !client.capabilities().has_sasl("OAUTHBEARER") {
                    return Err(AuthFailure::NoMechanism(format!(
                        "server does not advertise OAUTHBEARER (advertised: {:?})",
                        client.capabilities().sasl
                    )));
                }
                match client.authenticate(SaslPayload::OAuthBearer { user, token }) {
                    Ok(()) => Ok(()),
                    Err(e) if e.is_negotiation_failure() => {
                        Err(AuthFailure::Refused(format!("OAUTHBEARER: {e}")))
                    }
                    Err(e) => Err(AuthFailure::Wire(e)),
                }
            }
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/managesieve/session/tests.rs"]
mod tests;
