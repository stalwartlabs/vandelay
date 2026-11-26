/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use crate::dav::parse::ParseError;
use crate::error::Error;
use crate::net::http::TransportError;
use crate::sync::cancel::Cancelled;

const NOT_IMPLEMENTED: u16 = 501;

#[derive(Debug, thiserror::Error)]
pub enum DavError {
    #[error("transport failure: {0}")]
    Transport(String),
    #[error("connection failure: {0}")]
    Connect(String),
    #[error("authentication rejected: {0}")]
    Auth(String),
    #[error("http status {status}: {body}")]
    HttpStatus { status: u16, body: String },
    #[error("retries exhausted: {0}")]
    RetriesExhausted(String),
    #[error("malformed jmap response: multistatus parse: {0}")]
    Multistatus(#[from] ParseError),
    #[error("credentials not sent to {0}; if you trust it, pass it as --url")]
    Refused(String),
    #[error("incomplete listing: {0}")]
    Incomplete(String),
    #[error("{0}")]
    Cancelled(#[from] Cancelled),
}

impl DavError {
    pub fn is_connect(&self) -> bool {
        matches!(self, DavError::Connect(_))
    }

    pub(crate) fn is_dead_end(&self) -> bool {
        match self {
            DavError::HttpStatus { status, .. } => (400..600).contains(status),
            DavError::RetriesExhausted(_) | DavError::Multistatus(_) | DavError::Incomplete(_) => {
                true
            }
            _ => false,
        }
    }

    pub(crate) fn is_temporary(&self) -> bool {
        match self {
            DavError::HttpStatus { status, .. } => {
                (500..600).contains(status) && *status != NOT_IMPLEMENTED
            }
            DavError::RetriesExhausted(_) => true,
            _ => false,
        }
    }
}

impl From<TransportError> for DavError {
    fn from(err: TransportError) -> DavError {
        if err.is_connect() {
            DavError::Connect(err.to_string())
        } else {
            DavError::Transport(err.to_string())
        }
    }
}

impl From<DavError> for Error {
    fn from(value: DavError) -> Error {
        match value {
            DavError::Connect(m) | DavError::Transport(m) => Error::Connection(m),
            reached @ (DavError::Auth(_)
            | DavError::HttpStatus { .. }
            | DavError::RetriesExhausted(_)) => Error::Connection(reached.to_string()),
            per_unit @ (DavError::Multistatus(_) | DavError::Incomplete(_)) => {
                Error::Partial(per_unit.to_string())
            }
            refused @ DavError::Refused(_) => Error::Usage(refused.to_string()),
            DavError::Cancelled(_) => Error::Cancelled,
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/dav/error/tests.rs"]
mod tests;
