/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

#[derive(Debug, thiserror::Error)]
pub enum ZimbraError {
    #[error(
        "{request}: Zimbra refused the admin sign-in ({code}: {reason}); check the admin account name and password, and that it is an active global administrator"
    )]
    SignIn {
        request: &'static str,
        code: Box<str>,
        reason: Box<str>,
    },

    #[error(
        "{request}: the admin account lacks the right ({reason}); discovery needs a global administrator (zimbraIsAdminAccount TRUE), not a delegated one"
    )]
    PermissionDenied {
        request: &'static str,
        reason: Box<str>,
    },

    #[error("{request}: {code}: {reason}")]
    Fault {
        request: &'static str,
        code: Box<str>,
        reason: Box<str>,
    },

    #[error("{request}: unexpected answer: {error}")]
    Malformed {
        request: &'static str,
        error: Box<str>,
    },

    #[error("{request}: http {status} without a SOAP answer")]
    Status { request: &'static str, status: u16 },

    #[error("source.admin is empty; name the Zimbra global administrator account")]
    NoAdmin,

    #[error(
        "the DKIM key of {domain} could not be read on the host ({reason}); to go on without it, set this domain's DKIM to generate or skip"
    )]
    DkimUnread { domain: Box<str>, reason: Box<str> },
}
