/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use crate::error::Error;
use crate::exchange::graph::retry::HttpClass;
use crate::exchange::oauth::{OAuthError, OAuthFailure};
use crate::net::http::TransportError;
use crate::sync::cancel::Cancelled;

#[derive(Debug, thiserror::Error)]
pub enum GmailError {
    #[error("oauth: {0}")]
    Token(String),

    #[error("auth: {0}")]
    Refused(String),

    #[error("Google Calendar is not available to this user: {0}")]
    NotACalendarUser(String),

    #[error("gmail quota exhausted: {0}")]
    Quota(String),

    #[error("gmail keeps throttling: {0}")]
    Throttled(String),

    #[error("gmail connect error: {0}")]
    Connect(String),

    #[error("no gmail mailbox for {0}")]
    NoMailbox(String),

    #[error("gmail resource not found")]
    NotFound,

    #[error("gmail http {status}: {body}")]
    HttpStatus { status: u16, body: String },

    #[error("gmail transport error: {0}")]
    Transport(String),

    #[error("retries exhausted: {0}")]
    RetriesExhausted(String),

    #[error("malformed gmail response: {0}")]
    Malformed(String),

    #[error("{0}")]
    Cancelled(#[from] Cancelled),
}

impl GmailError {
    pub fn stops_fetch(&self) -> bool {
        match self {
            GmailError::Token(_)
            | GmailError::Refused(_)
            | GmailError::NotACalendarUser(_)
            | GmailError::Quota(_)
            | GmailError::Throttled(_)
            | GmailError::Connect(_)
            | GmailError::NoMailbox(_)
            | GmailError::Cancelled(_) => true,
            GmailError::NotFound
            | GmailError::HttpStatus { .. }
            | GmailError::Transport(_)
            | GmailError::RetriesExhausted(_)
            | GmailError::Malformed(_) => false,
        }
    }

    pub fn is_permanent(&self) -> bool {
        match self {
            GmailError::HttpStatus { status, .. } => HttpClass::is_permanent(*status),
            GmailError::Refused(_)
            | GmailError::NotACalendarUser(_)
            | GmailError::NoMailbox(_)
            | GmailError::NotFound
            | GmailError::Malformed(_) => true,
            GmailError::Token(_)
            | GmailError::Quota(_)
            | GmailError::Throttled(_)
            | GmailError::Connect(_)
            | GmailError::Transport(_)
            | GmailError::RetriesExhausted(_)
            | GmailError::Cancelled(_) => false,
        }
    }
}

impl From<OAuthError> for GmailError {
    fn from(value: OAuthError) -> Self {
        match value.1 {
            OAuthFailure::Cancelled => GmailError::Cancelled(Cancelled),
            OAuthFailure::Refused | OAuthFailure::Transient { .. } => GmailError::Token(value.0),
        }
    }
}

impl From<TransportError> for GmailError {
    fn from(value: TransportError) -> Self {
        if value.is_connect() {
            GmailError::Connect(value.to_string())
        } else {
            GmailError::Transport(value.to_string())
        }
    }
}

impl From<GmailError> for Error {
    fn from(err: GmailError) -> Self {
        match err {
            GmailError::Cancelled(_) => Error::Cancelled,
            GmailError::NoMailbox(_) => Error::Account(err.to_string()),
            GmailError::Token(_)
            | GmailError::Refused(_)
            | GmailError::NotACalendarUser(_)
            | GmailError::Quota(_)
            | GmailError::Throttled(_)
            | GmailError::Connect(_)
            | GmailError::NotFound
            | GmailError::HttpStatus { .. }
            | GmailError::Transport(_)
            | GmailError::RetriesExhausted(_)
            | GmailError::Malformed(_) => Error::Connection(err.to_string()),
        }
    }
}
