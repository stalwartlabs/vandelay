/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fs;
use std::path::{Path, PathBuf};

use clap::builder::NonEmptyStringValueParser;
use clap::{ArgAction, Args};

use super::global::GlobalArgs;
use super::secret::Secret;
use super::{Action, FolderFilter};
use vandelay_engine::archive::sources::SourceChange;
use vandelay_engine::error::Error;
use vandelay_engine::imap::automap::Automap;
use vandelay_engine::imap::session::Compress;
use vandelay_engine::import::imap::pool::MAX_IMAP_CONNECTIONS;
use vandelay_engine::import::imap::{
    DeletedMessages, FolderScope, ImapImport, MimeKeywords, Namespaces,
};
use vandelay_engine::net::sasl::{SaslAuth, SaslCredential};
use vandelay_engine::net::stream::Cleartext;
use vandelay_engine::net::token::google::ServiceAccount;
use vandelay_engine::net::token::{Secret as EngineSecret, TokenSource};

#[derive(Args)]
#[command(group(clap::ArgGroup::new("auth").required(true).args(["auth_basic", "auth_bearer", "auth_service_account"])))]
pub(super) struct ImapImportArgs {
    #[arg(
        long,
        value_name = "URL",
        help = "imap://host[:port] or imaps://host[:port]"
    )]
    url: String,

    #[arg(
        long,
        value_name = "USER",
        help = "PLAIN (preferred) with LOGIN fallback"
    )]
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
        help = "Bearer token for XOAUTH2 (value optional: falls back to $VANDELAY_TOKEN or prompt)"
    )]
    auth_bearer: Option<Option<String>>,

    #[arg(
        long,
        value_name = "FILE",
        help = "Google service-account key (JSON) with domain-wide delegation: XOAUTH2 as --auth-user with the gmail.imap_admin scope"
    )]
    auth_service_account: Option<PathBuf>,

    #[arg(
        long,
        value_name = "USER",
        help = "XOAUTH2 identity (required with --auth-bearer and --auth-service-account)"
    )]
    auth_user: Option<String>,

    #[arg(
        long,
        value_name = "USER",
        value_parser = NonEmptyStringValueParser::new(),
        help = "Act as this user, authenticating with the --auth-basic credentials (SASL PLAIN authorization identity, e.g. a master user). The server must honour it: one that ignores it logs in as the --auth-basic user"
    )]
    auth_as: Option<String>,

    #[arg(long, help = "Permit credentials on imap:// without STARTTLS")]
    allow_cleartext: bool,

    #[arg(long, help = "Enable COMPRESS=DEFLATE post-auth (off by default)")]
    compress: bool,

    #[arg(
        long,
        value_name = "REGEX",
        action = ArgAction::Append,
        help = "Folder include filter (repeatable)"
    )]
    include: Vec<String>,

    #[arg(
        long,
        value_name = "REGEX",
        action = ArgAction::Append,
        help = "Folder exclude filter (repeatable)"
    )]
    exclude: Vec<String>,

    #[arg(
        long,
        value_name = "ROLE",
        action = ArgAction::Append,
        help = "Drop folders matching a role (repeatable)"
    )]
    exclude_special: Vec<String>,

    #[arg(
        long,
        value_name = "NAME",
        action = ArgAction::Append,
        help = "Exact include; mutually exclusive with --include/--exclude"
    )]
    folder: Vec<String>,

    #[arg(long, help = "Keep only folders returned by LSUB")]
    subscribed_only: bool,

    #[arg(long, help = "Disable SPECIAL-USE name-heuristic fallback")]
    noautomap: bool,

    #[arg(long, help = "Import \\Deleted messages with the $deleted keyword")]
    include_deleted: bool,

    #[arg(
        long,
        help = "Add the phrases of each message's Keywords: header (Exchange categories) as JMAP keywords"
    )]
    mime_keywords: bool,

    #[arg(
        long,
        value_name = "N",
        default_value_t = 256,
        help = "UIDs per metadata FETCH chunk"
    )]
    fetch_batch: usize,

    #[arg(
        long,
        value_name = "N",
        help = "Parallel IMAP connections for body fetch (1..=8). Default: min(--threads, 8)"
    )]
    imap_connections: Option<usize>,

    #[arg(
        long,
        help = "Permit importing when the archive records a different IMAP source"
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

impl ImapImportArgs {
    pub(super) fn resolve(mut self) -> Result<Action, Error> {
        let auth = match self.auth_service_account.take() {
            Some(key_file) => self.service_account(&key_file)?,
            None => SaslAuthFlags {
                basic: self.auth_basic.as_deref(),
                password: self.auth_password.as_deref(),
                bearer: self.auth_bearer.as_ref().map(Option::as_deref),
                user: self.auth_user.as_deref(),
                authzid: self.auth_as.as_deref(),
            }
            .resolve()?
            .into(),
        };
        let common = self.global.common_config(self.archive, Some(&self.url))?;
        if !self.folder.is_empty() && (!self.include.is_empty() || !self.exclude.is_empty()) {
            return Err(Error::Usage(
                "--folder is mutually exclusive with --include/--exclude".to_owned(),
            ));
        }
        let include = FolderFilter::Include.compile(&self.include)?;
        let exclude = FolderFilter::Exclude.compile(&self.exclude)?;
        let imap_connections = self
            .imap_connections
            .unwrap_or(common.threads)
            .clamp(1, MAX_IMAP_CONNECTIONS);

        Ok(Action::import(
            common,
            ImapImport {
                url: self.url,
                auth,
                cleartext: if self.allow_cleartext {
                    Cleartext::Allow
                } else {
                    Cleartext::Forbid
                },
                compress: if self.compress {
                    Compress::Requested
                } else {
                    Compress::Off
                },
                include,
                exclude,
                exclude_special: self.exclude_special,
                folder: self.folder,
                scope: if self.subscribed_only {
                    FolderScope::Subscribed
                } else {
                    FolderScope::All
                },
                namespaces: Namespaces::All,
                automap: if self.noautomap {
                    Automap::Disabled
                } else {
                    Automap::Enabled
                },
                deleted: if self.include_deleted {
                    DeletedMessages::Keep
                } else {
                    DeletedMessages::Skip
                },
                mime_keywords: if self.mime_keywords {
                    MimeKeywords::Extract
                } else {
                    MimeKeywords::Skip
                },
                fetch_batch: self.fetch_batch,
                imap_connections,
                source_change: if self.allow_source_change {
                    SourceChange::Allow
                } else {
                    SourceChange::Reject
                },
            },
        ))
    }

    fn service_account(&mut self, key_file: &Path) -> Result<SaslCredential, Error> {
        if self.auth_password.is_some() || self.auth_as.is_some() {
            return Err(Error::Usage(
                "--auth-password and --auth-as are only valid together with --auth-basic"
                    .to_owned(),
            ));
        }
        let user = self.auth_user.take().ok_or_else(|| {
            Error::Usage("--auth-user is required with --auth-service-account".to_owned())
        })?;
        let json = fs::read_to_string(key_file)
            .map(EngineSecret::new)
            .map_err(|e| Error::Usage(format!("{}: {e}", key_file.display())))?;
        let account = ServiceAccount::from_json(json.expose().as_bytes())
            .map_err(|e| Error::Usage(format!("--auth-service-account: {e}")))?;
        Ok(SaslCredential::GoogleServiceAccount { user, account })
    }
}

#[derive(Clone, Copy)]
pub(super) struct SaslAuthFlags<'a> {
    pub(super) basic: Option<&'a str>,
    pub(super) password: Option<&'a str>,
    pub(super) bearer: Option<Option<&'a str>>,
    pub(super) user: Option<&'a str>,
    pub(super) authzid: Option<&'a str>,
}

impl SaslAuthFlags<'_> {
    pub(super) fn resolve(self) -> Result<SaslAuth, Error> {
        if let Some(user) = self.basic {
            if self.user.is_some() {
                return Err(Error::Usage(
                    "--auth-user is only valid with --auth-bearer".to_owned(),
                ));
            }
            let password = EngineSecret::new(
                Secret::resolve(self.password, "VANDELAY_PASSWORD", "password")?.into_inner(),
            );
            return Ok(match self.authzid {
                Some(authzid) => SaslAuth::Proxy {
                    authzid: authzid.to_owned(),
                    authcid: user.to_owned(),
                    password,
                },
                None => SaslAuth::Basic {
                    user: user.to_owned(),
                    password,
                },
            });
        }
        if self.authzid.is_some() {
            return Err(Error::Usage(
                "--auth-as is only valid together with --auth-basic".to_owned(),
            ));
        }
        if self.password.is_some() {
            return Err(Error::Usage(
                "--auth-password is only valid together with --auth-basic".to_owned(),
            ));
        }
        let bearer = self.bearer.ok_or_else(|| {
            Error::Usage("exactly one of --auth-basic / --auth-bearer is required".to_owned())
        })?;
        let user = self
            .user
            .ok_or_else(|| Error::Usage("--auth-user is required with --auth-bearer".to_owned()))?
            .to_owned();
        let token = Secret::resolve(bearer, "VANDELAY_TOKEN", "bearer token")?.into_inner();
        Ok(SaslAuth::Bearer {
            user,
            token: TokenSource::fixed(token),
        })
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/vandelay/src/cli/imap/tests.rs"]
mod tests;
