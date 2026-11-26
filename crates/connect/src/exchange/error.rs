/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::path::PathBuf;

use crate::csv::MAX_FIELD;

#[derive(Debug, thiserror::Error)]
pub enum ExchangeError {
    #[error(
        "source ews {0}: the EWS URL must be an https:// address without user info, query or fragment"
    )]
    Url(Box<str>),

    #[error(
        "source user: the service account name is empty, longer than {MAX_FIELD} bytes or contains a colon or a control character"
    )]
    ServiceUser,

    #[error("the service account password is empty")]
    EmptyPassword,

    #[error(
        "{path}: line {line}: the {column} column is not used for Exchange, because every mailbox is read by impersonation as the service account; remove it"
    )]
    AccountColumn {
        path: PathBuf,
        line: u64,
        column: &'static str,
    },

    #[error(
        "the service account may not impersonate this mailbox; add the mailbox to the management scope of the service account's ApplicationImpersonation role, or remove it from the account list"
    )]
    ImpersonationRefused(Box<str>),

    #[error("set exactly one of accounts (the account list) or ldap (the Active Directory)")]
    AccountsOrDirectory,

    #[error(
        "source ldap url {0}: the directory URL must be an ldaps:// or ldap:// address without user info, path, query or fragment"
    )]
    DirectoryUrl(Box<str>),

    #[error("source ldap base: the search base (for example DC=contoso,DC=com) is empty")]
    DirectoryBase,

    #[error(
        "Active Directory refused the service account's sign-in; check the source user and password"
    )]
    DirectoryBind,

    #[error("Active Directory lists more than {0} recipients; use an account list instead")]
    DirectorySize(usize),
}
