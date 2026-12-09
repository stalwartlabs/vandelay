/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

const INVALID_REQUEST: &str = "service.INVALID_REQUEST";
const UNKNOWN_ATTRIBUTE: &str = "invalid request: requested attribute ";
const NOT_ON_ACCOUNT: &str = " is not on account";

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

impl ZimbraError {
    pub fn unknown_account_attribute(&self) -> Option<&str> {
        match self {
            ZimbraError::Fault { code, reason, .. } if &**code == INVALID_REQUEST => reason
                .strip_prefix(UNKNOWN_ATTRIBUTE)?
                .strip_suffix(NOT_ON_ACCOUNT),
            _ => None,
        }
    }
}
