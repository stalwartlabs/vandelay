/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use super::client::{Capability, ImapClient};
use super::error::ImapError;
use super::name::NameEncoding;
use crate::error::Error;
use crate::logging::Logger;
use crate::net::budget::{Budget, Permit};
use crate::net::http::ClientOptions;
use crate::net::sasl::{SaslAuth, SaslLogin, SaslPayload};
use crate::net::stream::{Cleartext, ConnectMode, Connector, Endpoint, Scheme, UrlTls};
use crate::sync::cancel::{Cancel, Cancelled};

pub const IMAP: Scheme = Scheme {
    plain: "imap",
    tls: "imaps",
    plain_port: 143,
    tls_port: 993,
};

const UTF8_ACCEPT: &[&str] = &["UTF8=ACCEPT"];

enum AuthError {
    Refused(String),
    Failed(String),
}

impl From<AuthError> for Error {
    fn from(e: AuthError) -> Error {
        match e {
            AuthError::Refused(message) | AuthError::Failed(message) => Error::Connection(message),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compress {
    Requested,
    Off,
}

pub struct ImapSession {
    connector: Connector,
    endpoint: Endpoint,
    mode: ConnectMode,
    auth: SaslAuth,
    compress: Compress,
    logger: Logger,
    budget: Budget,
    cancel: Cancel,
}

impl ImapSession {
    pub fn new(
        connector: Connector,
        endpoint: Endpoint,
        cleartext: Cleartext,
        auth: SaslAuth,
        compress: Compress,
        options: ClientOptions,
    ) -> ImapSession {
        let mode = match (endpoint.tls, cleartext) {
            (UrlTls::Implicit, _) => ConnectMode::ImplicitTls,
            (UrlTls::Negotiated, Cleartext::Allow) => ConnectMode::Plain,
            (UrlTls::Negotiated, Cleartext::Forbid) => ConnectMode::StartTls,
        };
        ImapSession {
            connector,
            endpoint,
            mode,
            auth,
            compress,
            logger: options.logger,
            budget: options.budget,
            cancel: options.cancel,
        }
    }

    pub fn session_url(&self) -> String {
        self.endpoint.session_url(&IMAP)
    }

    pub fn logger(&self) -> &Logger {
        &self.logger
    }

    pub fn cancel(&self) -> &Cancel {
        &self.cancel
    }

    pub(crate) fn permit(&self) -> Result<Permit, Cancelled> {
        self.budget.connection(&self.cancel)
    }

    pub fn try_permit(&self) -> Option<Permit> {
        self.budget.try_connection()
    }

    fn connect(&self) -> Result<ImapClient, ImapError> {
        ImapClient::connect(
            &self.connector,
            &self.endpoint.host,
            self.endpoint.port,
            self.mode,
            self.logger.clone(),
        )
    }

    pub fn open(&self) -> Result<(ImapClient, String), Error> {
        let logger = &self.logger;
        let permit = self.permit()?;
        let login = self.auth.login()?;
        let mut client = self.connect().map_err(Error::connection)?;
        client.hold(permit);
        let account_id = self.authenticate(&mut client, &login)?;
        logger.progress(format_args!(
            "Authenticated as {account_id} on {}",
            self.session_url()
        ));
        client
            .refresh_capabilities()
            .map_err(|e| Error::Connection(format!("post-auth CAPABILITY: {e}")))?;
        if self.compress == Compress::Requested {
            if client.has(Capability::CompressDeflate) {
                client
                    .compress_deflate()
                    .map_err(|e| Error::Connection(format!("COMPRESS DEFLATE: {e}")))?;
                logger.progress(format_args!("COMPRESS DEFLATE enabled"));
            } else {
                logger.progress(format_args!(
                    "The server does not advertise COMPRESS=DEFLATE; --compress is ignored"
                ));
            }
        }
        if client.has(Capability::Enable) && client.has(Capability::Utf8Accept) {
            match client.enable(UTF8_ACCEPT) {
                Ok(_) => logger.progress(format_args!("UTF8=ACCEPT enabled")),
                Err(e) => logger.progress(format_args!(
                    "ENABLE UTF8=ACCEPT failed ({e}); using modified UTF-7"
                )),
            }
        }
        Ok((client, account_id))
    }

    pub(crate) fn reconnect(&self, client: &mut ImapClient) -> Result<(), ImapError> {
        let held = client.take_permit();
        client.abandon();
        let permit = match held {
            Some(permit) => permit,
            None => self.permit()?,
        };
        let mut fresh = match self.reopen() {
            Ok(fresh) => fresh,
            Err(error) => {
                client.hold(permit);
                return Err(error);
            }
        };
        fresh.hold(permit);
        *client = fresh;
        Ok(())
    }

    pub fn reopen(&self) -> Result<ImapClient, ImapError> {
        let mut renewed = false;
        let mut client = loop {
            let login = self.auth.login().map_err(|e| {
                if e.is_cancelled() {
                    ImapError::Cancelled(Cancelled)
                } else {
                    ImapError::AuthFailed(e.to_string())
                }
            })?;
            let mut client = self.connect()?;
            match self.authenticate(&mut client, &login) {
                Ok(_) => break client,
                Err(AuthError::Refused(message)) if !renewed && self.auth.renews_token() => {
                    self.logger.info(format_args!(
                        "The server refused the access token on reconnect, retrying with a new one: {message}"
                    ));
                    renewed = true;
                }
                Err(e) => return Err(ImapError::AuthFailed(Error::from(e).to_string())),
            }
        };
        let _ = client.refresh_capabilities();
        if self.compress == Compress::Requested && client.has(Capability::CompressDeflate) {
            client.compress_deflate()?;
        }
        if client.has(Capability::Enable) && client.has(Capability::Utf8Accept) {
            let _ = client.enable(UTF8_ACCEPT);
        }
        Ok(client)
    }

    fn authenticate(
        &self,
        client: &mut ImapClient,
        login: &SaslLogin<'_>,
    ) -> Result<String, AuthError> {
        let refused = |e: ImapError| {
            self.auth.refused(login);
            AuthError::Refused(match e.into_auth_failure() {
                ImapError::AuthFailed(reason) => login.refusal(&reason),
                other => login.refusal(&other.to_string()),
            })
        };
        match *login {
            SaslLogin::Basic { user, password } => {
                if client.has(Capability::AuthPlain) {
                    match client.authenticate(SaslPayload::Plain {
                        authzid: "",
                        authcid: user,
                        password,
                    }) {
                        Ok(()) => return Ok(user.to_owned()),
                        Err(e) if e.is_auth_failed() => return Err(refused(e)),
                        Err(e) if e.is_negotiation_failure() => {}
                        Err(e) => return Err(AuthError::Failed(e.to_string())),
                    }
                }
                match client.login(user, password) {
                    Ok(()) => Ok(user.to_owned()),
                    Err(e) if e.is_auth_failed() => Err(refused(e)),
                    Err(e) => Err(AuthError::Failed(format!("LOGIN failed: {e}"))),
                }
            }
            SaslLogin::Proxy {
                authzid,
                authcid,
                password,
            } => {
                if !client.has(Capability::AuthPlain) {
                    return Err(AuthError::Failed(
                        "server does not advertise AUTH=PLAIN, which a login with an authorization identity needs".into(),
                    ));
                }
                match client.authenticate(SaslPayload::Plain {
                    authzid,
                    authcid,
                    password,
                }) {
                    Ok(()) => Ok(authzid.to_owned()),
                    Err(e) if e.is_auth_failed() => Err(refused(e)),
                    Err(e) => Err(AuthError::Failed(format!("PLAIN failed: {e}"))),
                }
            }
            SaslLogin::Bearer { user, ref token } => {
                let token = token.expose();
                let has_xoauth2 = client.has(Capability::AuthXoauth2);
                let has_oauthbearer = client.has(Capability::AuthOauthBearer);
                if !has_xoauth2 && !has_oauthbearer {
                    return Err(AuthError::Failed(
                        "server does not advertise AUTH=XOAUTH2 or AUTH=OAUTHBEARER".into(),
                    ));
                }
                if has_xoauth2 {
                    match client.authenticate(SaslPayload::XOauth2 { user, token }) {
                        Ok(()) => return Ok(user.to_owned()),
                        Err(e) if e.is_auth_failed() => return Err(refused(e)),
                        Err(e) if e.is_negotiation_failure() && has_oauthbearer => {}
                        Err(e) => return Err(AuthError::Failed(format!("XOAUTH2 failed: {e}"))),
                    }
                }
                match client.authenticate(SaslPayload::OAuthBearer { user, token }) {
                    Ok(()) => Ok(user.to_owned()),
                    Err(e) if e.is_auth_failed() => Err(refused(e)),
                    Err(e) => Err(AuthError::Failed(format!("OAUTHBEARER failed: {e}"))),
                }
            }
        }
    }
}

impl ImapClient {
    pub fn name_encoding(&self) -> NameEncoding {
        if self.utf8_accept() {
            NameEncoding::Utf8
        } else {
            NameEncoding::ModifiedUtf7
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/imap/session/tests.rs"]
mod tests;
