/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::io;
use std::path::{Path, PathBuf};

use vandelay_engine::error::Error;

use crate::csv::CsvError;
use crate::dms::VolumeError;
use crate::dovecot::{OpendkimError, PasswdError, PostfixError};
use crate::exchange::ExchangeError;
use crate::host::HostError;
use crate::iredmail::SqlError;
use crate::mailcow::error::MailcowError;
use crate::mailinabox::MiabError;
use crate::mailu::error::MailuError;
use crate::rest::RestError;
use crate::sogo::SogoError;
use crate::zimbra::error::ZimbraError;

#[derive(Debug, thiserror::Error)]
pub enum ConnectError {
    #[error("unknown source system {0:?}")]
    UnknownSystem(Box<str>),

    #[error("secret: {0}")]
    Secret(Box<str>),

    #[error("{path}: {error}")]
    Csv { path: PathBuf, error: CsvError },

    #[error("{path}: {error}")]
    Io { path: PathBuf, error: Box<str> },

    #[cfg(feature = "synthetic")]
    #[error("synthetic source, {what}: {error}")]
    Synthetic { what: Box<str>, error: Box<str> },

    #[cfg(feature = "synthetic")]
    #[error("synthetic source: the plan names no domain")]
    SyntheticEmpty,

    #[error("{0} is not in the account list")]
    UnknownAccount(Box<str>),

    #[error(
        "{0} was disabled on the source after discovery; its mail is not copied; run discovery again to update it"
    )]
    DisabledSinceDiscovery(Box<str>),

    #[error(
        "{0} has a character in its address that mailcow's Dovecot does not accept in a login name, so nothing can sign in to it; its mail and Sieve scripts are not migrated"
    )]
    LoginNameRefused(Box<str>),

    #[error("{address} cannot be read over IMAP: {reason}; its mail is not copied")]
    NoMailAccess {
        address: Box<str>,
        reason: NoMailReason,
    },

    #[error("{0} has no password in the account list and no master user is configured")]
    NoCredential(Box<str>),

    #[error("the password hashes of {domain} could not be read on the host: {reason}")]
    HashUnread { domain: Box<str>, reason: Box<str> },

    #[error("the login {login:?} contains the master user separator {separator:?}")]
    SeparatorInLogin { login: Box<str>, separator: char },

    #[error("{0}: credentials do not belong in the URL; use the master user or the account list")]
    UrlCredentials(&'static str),

    #[error(
        "NAMESPACE failed ({0}); without it the folders of other users and shared folders cannot be told apart, so the account would not be imported; allow NAMESPACE for this login on the source server (for a master user, check its ACL and namespace configuration)"
    )]
    Namespace(Box<str>),

    #[error("{0} needs host access to the source server")]
    NeedsHostAccess(&'static str),

    #[error("{0:?} is neither a domain name nor an email address")]
    InvalidQuery(Box<str>),

    #[error("{path}: {error}")]
    Passwd { path: PathBuf, error: PasswdError },

    #[error("postfix: {0}")]
    Postfix(#[from] PostfixError),

    #[error("opendkim {path}: {error}")]
    Opendkim { path: PathBuf, error: OpendkimError },

    #[error(
        "{path}: the userdb path uses Dovecot variables, which are not supported; use a CSV userdb"
    )]
    UserdbVariables { path: PathBuf },

    #[error("{path}: {error}")]
    Dms { path: PathBuf, error: VolumeError },

    #[error("iRedMail vmail database: {0}")]
    Vmail(#[from] SqlError),

    #[error("Modoboa database: {0}")]
    Modoboa(SqlError),

    #[error(
        "the master user {0:?} is not the email of an active Modoboa account flagged master_user; Dovecot matches the master user by core_user.email, not by username"
    )]
    ModoboaMaster(Box<str>),

    #[error("host access: {0}")]
    Host(#[from] HostError),

    #[error("certificate {path} or its key: {error}")]
    Certificate { path: PathBuf, error: Box<str> },

    #[error("{0} has no mailbox in the Microsoft 365 tenant")]
    NoMailbox(Box<str>),

    #[error("{0}")]
    Rest(#[from] RestError),

    #[error("mailcow: {0}")]
    Mailcow(#[from] MailcowError),

    #[error("{system}: {error}")]
    Sogo {
        system: &'static str,
        error: SogoError,
    },

    #[error("Mail-in-a-Box: {0}")]
    MailInABox(#[from] MiabError),

    #[error("Mailu: {0}")]
    Mailu(#[from] MailuError),

    #[error("Zimbra: {0}")]
    Zimbra(#[from] ZimbraError),

    #[error("Exchange: {0}")]
    Exchange(#[from] ExchangeError),

    #[error("source {field}: {url} cannot be used as a server address")]
    SourceUrl { field: &'static str, url: Box<str> },

    #[error("{0}")]
    ServiceAccount(Box<str>),

    #[error("{0}")]
    Engine(#[from] Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum NoMailReason {
    #[error("it is a send-only mailbox, which the source refuses IMAP even to the master user")]
    SendOnly,
    #[error("it has no mailbox on the source")]
    NoMailbox,
    #[error("the account is closed on the source")]
    Closed,
    #[error("IMAP is turned off for it on the source")]
    ImapOff,
}

impl ConnectError {
    pub fn is_cancelled(&self) -> bool {
        matches!(
            self,
            ConnectError::Engine(Error::Cancelled)
                | ConnectError::Host(HostError::Cancelled { .. })
                | ConnectError::Rest(RestError::Cancelled)
        )
    }

    pub(crate) fn io(path: &Path, error: &io::Error) -> ConnectError {
        ConnectError::Io {
            path: path.to_path_buf(),
            error: error.to_string().into(),
        }
    }
}
