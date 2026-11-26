/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use crate::error::Error;
use crate::net::http::TransportError;
use crate::sync::cancel::Cancelled;
use crate::zimbra::soap::SoapError;

#[derive(Debug, thiserror::Error)]
pub enum ZimbraError {
    #[error("Zimbra refused the admin token ({0}); rerun to sign in again")]
    Refused(String),

    #[error("Zimbra item not found")]
    NotFound,

    #[error("Zimbra: {0}")]
    Soap(#[from] SoapError),

    #[error("Zimbra http {status}: {body}")]
    HttpStatus { status: u16, body: String },

    #[error("Zimbra keeps throttling: {0}")]
    Throttled(String),

    #[error("Zimbra connect error: {0}")]
    Connect(String),

    #[error("Zimbra transport error: {0}")]
    Transport(String),

    #[error("retries exhausted: {0}")]
    RetriesExhausted(String),

    #[error("malformed Zimbra response: {0}")]
    Malformed(String),

    #[error("{0}")]
    Cancelled(#[from] Cancelled),
}

impl ZimbraError {
    pub fn stops_fetch(&self) -> bool {
        match self {
            ZimbraError::Refused(_)
            | ZimbraError::Throttled(_)
            | ZimbraError::Connect(_)
            | ZimbraError::Cancelled(_) => true,
            ZimbraError::NotFound
            | ZimbraError::Soap(_)
            | ZimbraError::HttpStatus { .. }
            | ZimbraError::Transport(_)
            | ZimbraError::RetriesExhausted(_)
            | ZimbraError::Malformed(_) => false,
        }
    }
}

impl From<TransportError> for ZimbraError {
    fn from(value: TransportError) -> Self {
        if value.is_connect() {
            ZimbraError::Connect(value.to_string())
        } else {
            ZimbraError::Transport(value.to_string())
        }
    }
}

impl From<ZimbraError> for Error {
    fn from(err: ZimbraError) -> Self {
        match err {
            ZimbraError::Cancelled(_) => Error::Cancelled,
            ZimbraError::Refused(_)
            | ZimbraError::NotFound
            | ZimbraError::Soap(_)
            | ZimbraError::HttpStatus { .. }
            | ZimbraError::Throttled(_)
            | ZimbraError::Connect(_)
            | ZimbraError::Transport(_)
            | ZimbraError::RetriesExhausted(_)
            | ZimbraError::Malformed(_) => Error::Connection(err.to_string()),
        }
    }
}
