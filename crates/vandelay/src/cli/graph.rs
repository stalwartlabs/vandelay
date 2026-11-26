/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use clap::Args;

use super::Action;
use super::global::GlobalArgs;
use super::secret::Secret;
use vandelay_engine::archive::sources::SourceChange;
use vandelay_engine::error::Error;
use vandelay_engine::exchange::graph::types::{
    EventBodyFormat, MailboxKind as GraphMailboxKind, Surfaces,
};
use vandelay_engine::exchange::oauth::Authority;
use vandelay_engine::import::graph::coordinator::{MAX_GRAPH_CONNECTIONS, MAX_PAGE_SIZE};
use vandelay_engine::import::graph::{ContactPhotos, EventAttachments, GraphAuth, GraphImport};
use vandelay_engine::net::token::entra::AppCertificate;
use vandelay_engine::net::token::{AppCredential, Secret as EngineSecret};

#[derive(Args)]
pub struct ExchangeGraphImportArgs {
    #[arg(
        long,
        value_name = "UUID",
        help = "Entra app (client) id (required unless --access-token is given)"
    )]
    client_id: Option<String>,

    #[arg(
        long,
        value_name = "ID",
        default_value = "common",
        help = "Entra authority tenant (an app-only login needs the tenant id or domain)"
    )]
    tenant: String,

    #[arg(
        long,
        value_name = "SECRET",
        num_args = 0..=1,
        conflicts_with_all = ["access_token", "client_certificate"],
        requires = "user",
        help = "App-only login with this client secret. Resolves: flag value -> $VANDELAY_GRAPH_CLIENT_SECRET -> prompt."
    )]
    client_secret: Option<Option<String>>,

    #[arg(
        long,
        value_name = "PEM",
        conflicts_with = "access_token",
        requires = "user",
        help = "App-only login with this certificate (PEM file; may also hold the private key)"
    )]
    client_certificate: Option<PathBuf>,

    #[arg(
        long,
        value_name = "PEM",
        requires = "client_certificate",
        conflicts_with = "access_token",
        help = "Private key of --client-certificate (PKCS#8 or PKCS#1 PEM file, unencrypted; default: the certificate file)"
    )]
    client_key: Option<PathBuf>,

    #[arg(
        long,
        value_name = "UPN|UUID",
        help = "Target a different mailbox the signed-in account can read (required with an app-only login)"
    )]
    user: Option<String>,

    #[arg(
        long,
        value_name = "KIND",
        default_value = "primary",
        value_parser = GraphMailboxKind::parse,
        help = "Mailbox surface: primary (archive and public-folders are rejected: use exchange-ews)"
    )]
    mailbox_kind: GraphMailboxKind,

    #[arg(
        long,
        value_name = "TOKEN",
        num_args = 0..=1,
        help = "Pre-acquired bearer token (skip device-code flow). Resolves: flag value -> $VANDELAY_GRAPH_TOKEN -> prompt."
    )]
    access_token: Option<Option<String>>,

    #[arg(
        long,
        value_name = "LIST",
        help = "Comma-separated surface list: mail | calendar | contacts | files (default: all)"
    )]
    objects: Option<String>,

    #[arg(
        long,
        value_name = "FMT",
        default_value = "text",
        value_parser = EventBodyFormat::parse,
        help = "outlook.body-content-type for event GETs: text | html"
    )]
    event_body_format: EventBodyFormat,

    #[arg(
        long,
        value_name = "N",
        default_value_t = 4,
        help = "Parallel Graph worker connections (hard cap 16)"
    )]
    graph_connections: usize,

    #[arg(
        long,
        value_name = "N",
        default_value_t = 100,
        help = "Per-page size ($top query parameter, range [1, 1000])"
    )]
    top: usize,

    #[arg(
        long,
        value_name = "N",
        default_value_t = 5,
        help = "Years either side of today to scan for edited recurrence occurrences (max 5)",
        long_help = "Years either side of today to scan for edited recurrence occurrences.\n  \
            Graph reports a series exception only inside an expanded calendar view, and caps\n  \
            any single view at five years, so vandelay scans [today - N, today] and\n  \
            [today, today + N]. An occurrence edited outside that span imports with the\n  \
            series default instead of its edit."
    )]
    exception_window_years: i32,

    #[arg(
        long,
        help = "Skip contact photos (saves one request per contact on large address books)",
        long_help = "Skip contact photos.\n              Graph will not say which contacts have a photo: $expand=photo comes back empty\n              even when one exists, so the only way to find out is to ask for the bytes.\n              vandelay therefore spends one extra request per contact. Pass this to skip\n              photos entirely on a large address book."
    )]
    skip_contact_photos: bool,

    #[arg(
        long,
        help = "Skip event file attachments (they are stored as JSCalendar enclosure links)"
    )]
    skip_event_attachments: bool,

    #[arg(
        long,
        value_name = "URL",
        default_value = "https://graph.microsoft.com/v1.0",
        help = "Microsoft Graph API base URL (override for national clouds)",
        hide = true
    )]
    api_base: String,

    #[arg(
        long,
        help = "Permit importing when the archive records a different exchange_graph source"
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

impl ExchangeGraphImportArgs {
    pub(super) fn resolve(self) -> Result<Action, Error> {
        let common = self.global.common_config(self.archive.clone(), None)?;
        let mailbox_kind = self.mailbox_kind;
        let event_body_format = self.event_body_format;
        let auth = self.auth()?;
        let surfaces = self
            .objects
            .as_deref()
            .map(Surfaces::parse_list)
            .transpose()?
            .unwrap_or_default();
        let top = self.top.clamp(1, MAX_PAGE_SIZE);
        let graph_connections = self
            .graph_connections
            .clamp(1, MAX_GRAPH_CONNECTIONS)
            .min(common.threads.max(1));
        Ok(Action::import(
            common,
            GraphImport {
                auth,
                api_base: self.api_base,
                user_target: self.user,
                mailbox_kind,
                surfaces,
                event_body_format,
                graph_connections,
                top,
                exception_window_years: self.exception_window_years,
                contact_photos: if self.skip_contact_photos {
                    ContactPhotos::Skip
                } else {
                    ContactPhotos::Fetch
                },
                event_attachments: if self.skip_event_attachments {
                    EventAttachments::Skip
                } else {
                    EventAttachments::Fetch
                },
                source_change: if self.allow_source_change {
                    SourceChange::Allow
                } else {
                    SourceChange::Reject
                },
            },
        ))
    }

    fn auth(&self) -> Result<GraphAuth, Error> {
        if let Some(slot) = &self.access_token {
            let token = Secret::resolve(slot.as_deref(), "VANDELAY_GRAPH_TOKEN", "bearer token")?
                .into_inner();
            return Ok(GraphAuth::PreAcquired {
                token: EngineSecret::new(token),
            });
        }
        let client_id = self.client_id.clone().ok_or_else(|| {
            Error::Usage(
                "--client-id is required for exchange-graph (unless --access-token is given)"
                    .to_owned(),
            )
        })?;
        if self.client_secret.is_some() || self.client_certificate.is_some() {
            if Authority::is_shared_tenant(&self.tenant) {
                return Err(Error::Usage(format!(
                    "an app-only login needs --tenant set to the tenant id or domain, not {}",
                    self.tenant
                )));
            }
            return Ok(GraphAuth::App {
                authority: Authority::for_tenant(&self.tenant).into_string(),
                client_id,
                credential: self.app_credential()?,
            });
        }
        Ok(GraphAuth::DeviceCode {
            authority: Authority::for_tenant(&self.tenant).into_string(),
            client_id,
        })
    }

    fn app_credential(&self) -> Result<AppCredential, Error> {
        if let Some(slot) = &self.client_secret {
            let secret = Secret::resolve(
                slot.as_deref(),
                "VANDELAY_GRAPH_CLIENT_SECRET",
                "client secret",
            )?;
            return Ok(AppCredential::Secret(EngineSecret::new(
                secret.into_inner(),
            )));
        }
        let Some(certificate) = self.client_certificate.as_deref() else {
            return Err(Error::Usage(
                "an app-only login needs --client-secret or --client-certificate".to_owned(),
            ));
        };
        let certificate_pem = read_pem(certificate)?;
        let key_pem = self.client_key.as_deref().map(read_pem).transpose()?;
        AppCertificate::from_pem(
            key_pem
                .as_ref()
                .unwrap_or(&certificate_pem)
                .expose()
                .as_bytes(),
            certificate_pem.expose().as_bytes(),
        )
        .map(|certificate| AppCredential::Certificate(Arc::new(certificate)))
        .map_err(|e| Error::Usage(format!("--client-certificate: {e}")))
    }
}

fn read_pem(path: &Path) -> Result<EngineSecret, Error> {
    fs::read_to_string(path)
        .map(EngineSecret::new)
        .map_err(|e| Error::Usage(format!("{}: {e}", path.display())))
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/vandelay/src/cli/graph/tests.rs"]
mod tests;
