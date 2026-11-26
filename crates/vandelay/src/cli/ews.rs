/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::env;
use std::path::PathBuf;

use clap::Args;

use super::Action;
use super::global::GlobalArgs;
use super::secret::Secret;
use vandelay_engine::archive::sources::SourceChange;
use vandelay_engine::error::Error;
use vandelay_engine::exchange::ews::types::MailboxKind;
use vandelay_engine::exchange::oauth::Authority;
use vandelay_engine::import::ews::items::MAX_EWS_CONNECTIONS;
use vandelay_engine::import::ews::{EwsAccess, EwsAuth, EwsImport, ItemEnumeration};
use vandelay_engine::net::token::{AppCredential, Secret as EngineSecret};

const COMMON_TENANT: &str = "common";

#[derive(Args)]
#[command(group(clap::ArgGroup::new("ews_auth").required(true).args([
    "auth_basic", "auth_bearer",
])))]
pub struct ExchangeEwsImportArgs {
    #[arg(long, value_name = "URL", help = "Fully-qualified EWS endpoint URL")]
    url: Option<String>,

    #[arg(
        long,
        value_name = "EMAIL",
        help = "Mailbox to import when it is not the signed-in account's own (delegate access; impersonated with --ews-client-secret, otherwise see --impersonate)"
    )]
    mailbox: Option<String>,

    #[arg(
        long,
        value_name = "EMAIL",
        conflicts_with = "mailbox",
        help = "Mailbox to import through ExchangeImpersonation (needs the ApplicationImpersonation role on-prem)"
    )]
    impersonate: Option<String>,

    #[arg(
        long,
        value_name = "KIND",
        default_value = "primary",
        help = "Mailbox surface: primary | archive | public-folders"
    )]
    mailbox_kind: String,

    #[arg(long, value_name = "USER", help = "Basic auth user (on-prem only)")]
    auth_basic: Option<String>,

    #[arg(
        long,
        value_name = "PASS",
        help = "Basic password (prefer $VANDELAY_PASSWORD or prompt)"
    )]
    auth_password: Option<String>,

    #[arg(
        long,
        value_name = "TOKEN",
        num_args = 0..=1,
        help = "Bearer token (value optional: $VANDELAY_TOKEN or device-code flow)"
    )]
    auth_bearer: Option<Option<String>>,

    #[arg(
        long,
        value_name = "TENANT",
        help = "Entra tenant id or .onmicrosoft.com short name"
    )]
    ews_tenant: Option<String>,

    #[arg(long, value_name = "ID", help = "Entra app (client) id")]
    ews_client_id: Option<String>,

    #[arg(
        long,
        value_name = "SECRET",
        help = "OAuth client secret (app-only flow; prefer $VANDELAY_EWS_CLIENT_SECRET)"
    )]
    ews_client_secret: Option<String>,

    #[arg(long, help = "Use the OAuth device-code interactive flow")]
    ews_device_code: bool,

    #[arg(
        long,
        value_name = "N",
        default_value_t = 4,
        help = "Parallel EWS worker connections (hard cap 8)"
    )]
    ews_connections: usize,

    #[arg(
        long,
        value_name = "N",
        default_value_t = 20,
        help = "ItemIds per GetItem batch"
    )]
    ews_getitem_batch: usize,

    #[arg(
        long,
        value_name = "N",
        default_value_t = 5,
        help = "AttachmentIds per GetAttachment batch"
    )]
    ews_attachment_batch: usize,

    #[arg(long, help = "Force FindItem even when SyncFolderItems would work")]
    ews_no_syncfolderitems: bool,

    #[arg(
        long,
        help = "Permit importing when the archive records a different EWS source"
    )]
    allow_source_change: bool,

    #[command(flatten)]
    global: GlobalArgs,

    #[arg(
        value_name = "ARCHIVE",
        help = "Local SQLite archive (created if absent)"
    )]
    archive: PathBuf,
}

impl ExchangeEwsImportArgs {
    pub(super) fn resolve(self) -> Result<Action, Error> {
        let archive = self.archive.clone();
        let common = self.global.common_config(archive, self.url.as_deref())?;
        let mailbox_kind = MailboxKind::parse(&self.mailbox_kind).ok_or_else(|| {
            Error::Usage(format!(
                "--mailbox-kind must be primary | archive | public-folders, got {:?}",
                self.mailbox_kind
            ))
        })?;
        let auth = self.auth()?;
        let access = self.access(&auth);
        let ews_connections = self
            .ews_connections
            .clamp(1, MAX_EWS_CONNECTIONS)
            .min(common.threads.max(1));
        let config = EwsImport {
            url: self.url,
            access,
            mailbox_kind,
            auth,
            ews_connections,
            getitem_batch: self.ews_getitem_batch.max(1),
            attachment_batch: self.ews_attachment_batch.max(1),
            enumeration: if self.ews_no_syncfolderitems {
                ItemEnumeration::FindItem
            } else {
                ItemEnumeration::SyncFolderItems
            },
            source_change: if self.allow_source_change {
                SourceChange::Allow
            } else {
                SourceChange::Reject
            },
        };
        Ok(Action::import(common, config))
    }

    fn access(&self, auth: &EwsAuth) -> EwsAccess {
        if let Some(smtp) = self.impersonate.as_deref() {
            return EwsAccess::Impersonate(smtp.into());
        }
        match (self.mailbox.as_deref(), auth) {
            (Some(smtp), EwsAuth::App { .. }) => EwsAccess::Impersonate(smtp.into()),
            (Some(smtp), _) => EwsAccess::Mailbox(smtp.into()),
            (None, _) => EwsAccess::Own,
        }
    }

    fn auth(&self) -> Result<EwsAuth, Error> {
        if let Some(user) = self.auth_basic.as_deref() {
            let password = Secret::resolve(
                self.auth_password.as_deref(),
                "VANDELAY_PASSWORD",
                "password",
            )?;
            return Ok(EwsAuth::Basic {
                user: user.to_owned(),
                password: EngineSecret::new(password.into_inner()),
            });
        }
        if self.auth_password.is_some() {
            return Err(Error::Usage(
                "--auth-password is only valid with --auth-basic".to_owned(),
            ));
        }
        let Some(bearer) = self.auth_bearer.as_ref() else {
            return Err(Error::Usage(
                "exactly one of --auth-basic / --auth-bearer is required".to_owned(),
            ));
        };
        if let Some(token) = bearer.as_deref() {
            return Ok(EwsAuth::Bearer {
                token: token.into(),
            });
        }
        let tenant = self.ews_tenant.as_deref().unwrap_or(COMMON_TENANT);
        let required_client_id = || {
            self.ews_client_id.clone().ok_or_else(|| {
                Error::Usage(
                    "--ews-client-id is required with --ews-device-code or --ews-client-secret"
                        .to_owned(),
                )
            })
        };
        if self.ews_device_code {
            return Ok(EwsAuth::DeviceCode {
                authority: Authority::for_tenant(tenant).into_string(),
                client_id: required_client_id()?,
            });
        }
        if let Some(secret) = self.ews_client_secret.as_deref() {
            return ExchangeEwsImportArgs::app(tenant, required_client_id()?, secret.to_owned());
        }
        if let Ok(token) = env::var("VANDELAY_TOKEN")
            && !token.is_empty()
        {
            return Ok(EwsAuth::Bearer {
                token: token.into(),
            });
        }
        if let Some(client_id) = self.ews_client_id.clone()
            && let Ok(client_secret) = env::var("VANDELAY_EWS_CLIENT_SECRET")
            && !client_secret.is_empty()
        {
            return ExchangeEwsImportArgs::app(tenant, client_id, client_secret);
        }
        let token = Secret::resolve(None, "VANDELAY_TOKEN", "bearer token")?.into_inner();
        Ok(EwsAuth::Bearer {
            token: token.into(),
        })
    }

    fn app(tenant: &str, client_id: String, secret: String) -> Result<EwsAuth, Error> {
        if Authority::is_shared_tenant(tenant) {
            return Err(Error::Usage(format!(
                "an app-only EWS login needs --ews-tenant set to the tenant id or domain, not {tenant}"
            )));
        }
        Ok(EwsAuth::App {
            authority: Authority::for_tenant(tenant).into_string(),
            client_id,
            credential: AppCredential::Secret(EngineSecret::new(secret)),
        })
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/vandelay/src/cli/ews/tests.rs"]
mod tests;
