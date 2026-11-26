/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use vandelay_engine::sync::cancel::Cancelled;

#[derive(Debug, thiserror::Error)]
pub enum RestError {
    #[error("{0}: the API must be reached over https (http only on a loopback address)")]
    Cleartext(Box<str>),

    #[error("{0} is not a valid API URL")]
    Url(Box<str>),

    #[error("{next} is not on the API origin {base}; credentials are sent only to {base}")]
    CrossOrigin { base: Box<str>, next: Box<str> },

    #[error("{request}: the API refused the credentials (http {status})")]
    Unauthorized { request: Box<str>, status: u16 },

    #[error("{request}: the API key or token lacks the permission (http 403){body}")]
    Forbidden { request: Box<str>, body: Box<str> },

    #[error("{request}: not found (http 404)")]
    NotFound { request: Box<str> },

    #[error("{request}: redirected (http {status}); point the source URL at the final API address")]
    Redirected { request: Box<str>, status: u16 },

    #[error("{request}: http {status}{body}")]
    Status {
        request: Box<str>,
        status: u16,
        body: Box<str>,
    },

    #[error("{request}: {error}")]
    Connect { request: Box<str>, error: Box<str> },

    #[error("{request}: {error}")]
    Transport { request: Box<str>, error: Box<str> },

    #[error("{request}: the answer is larger than {limit} bytes")]
    Oversize { request: Box<str>, limit: u64 },

    #[error("{request}: unexpected answer: {error}")]
    Malformed { request: Box<str>, error: Box<str> },

    #[error("{request}: request body: {error}")]
    Body { request: Box<str>, error: Box<str> },

    #[error("{request}: access token: {error}")]
    Token { request: Box<str>, error: Box<str> },

    #[error("the API credential {0}")]
    Credential(&'static str),

    #[error("interrupted")]
    Cancelled,
}

impl RestError {
    pub fn is_auth_failed(&self) -> bool {
        matches!(
            self,
            RestError::Unauthorized { .. }
                | RestError::Forbidden { .. }
                | RestError::Token { .. }
                | RestError::Credential(_)
        )
    }

    pub fn is_unreachable(&self) -> bool {
        matches!(
            self,
            RestError::Connect { .. } | RestError::Transport { .. }
        )
    }
}

impl From<Cancelled> for RestError {
    fn from(_: Cancelled) -> RestError {
        RestError::Cancelled
    }
}
