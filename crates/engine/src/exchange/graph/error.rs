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
pub enum GraphError {
    #[error("oauth error: {0}")]
    OAuth(String),

    #[error("graph http {status}: {body}")]
    HttpStatus { status: u16, body: String },

    #[error("graph auth failure: {reason}")]
    Auth { status: u16, reason: String },

    #[error("graph transport error: {0}")]
    Transport(String),

    #[error("graph connect error: {0}")]
    Connect(String),

    #[error("retries exhausted: {0}")]
    RetriesExhausted(String),

    #[error("retries exhausted: {message}")]
    StatusExhausted { status: u16, message: String },

    #[error("malformed graph response: {0}")]
    Malformed(String),

    #[error("graph item vanished")]
    Vanished,

    #[error("{0}")]
    Cancelled(#[from] Cancelled),
}

const TOO_MANY_REQUESTS: u16 = 429;

impl GraphError {
    pub fn is_throttled_out(&self) -> bool {
        matches!(
            self,
            GraphError::StatusExhausted {
                status: TOO_MANY_REQUESTS,
                ..
            }
        )
    }

    pub fn is_permanent(&self) -> bool {
        match self {
            GraphError::HttpStatus { status, .. } | GraphError::Auth { status, .. } => {
                HttpClass::is_permanent(*status)
            }
            GraphError::Malformed(_) => true,
            GraphError::OAuth(_)
            | GraphError::Transport(_)
            | GraphError::Connect(_)
            | GraphError::RetriesExhausted(_)
            | GraphError::StatusExhausted { .. }
            | GraphError::Vanished
            | GraphError::Cancelled(_) => false,
        }
    }
}

impl From<OAuthError> for GraphError {
    fn from(value: OAuthError) -> Self {
        match value.1 {
            OAuthFailure::Cancelled => GraphError::Cancelled(Cancelled),
            OAuthFailure::Refused | OAuthFailure::Transient { .. } => GraphError::OAuth(value.0),
        }
    }
}

impl From<TransportError> for GraphError {
    fn from(value: TransportError) -> Self {
        if value.is_connect() {
            GraphError::Connect(value.to_string())
        } else {
            GraphError::Transport(value.to_string())
        }
    }
}

impl From<GraphError> for Error {
    fn from(e: GraphError) -> Self {
        match e {
            GraphError::OAuth(m) => Error::Connection(format!("oauth: {m}")),
            GraphError::Auth { reason, .. } => Error::Connection(format!("auth: {reason}")),
            GraphError::Connect(m) => Error::Connection(m),
            GraphError::Transport(m) => Error::Connection(m),
            GraphError::RetriesExhausted(m) | GraphError::StatusExhausted { message: m, .. } => {
                Error::Connection(m)
            }
            GraphError::HttpStatus { status, body } => {
                Error::Connection(format!("http {status}: {body}"))
            }
            GraphError::Malformed(m) => Error::Partial(format!("malformed: {m}")),
            GraphError::Vanished => Error::Partial("graph item vanished".to_owned()),
            GraphError::Cancelled(_) => Error::Cancelled,
        }
    }
}
