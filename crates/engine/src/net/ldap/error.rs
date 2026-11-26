/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::io;

use crate::error::Error;
use crate::net::stream::StreamError;
use crate::net::tls::TlsRefusal;
use crate::sync::cancel::Cancelled;

use super::ber::BerError;
use super::proto::{LdapResult, ResultCode};

#[derive(Debug, thiserror::Error)]
pub enum LdapError {
    #[error("transport error: {0}")]
    Io(io::Error),

    #[error("{0}")]
    Stream(StreamError),

    #[error("protocol error: {0}")]
    Ber(#[from] BerError),

    #[error("protocol error: {0}")]
    Protocol(&'static str),

    #[error("protocol error: response to message {found} while waiting for {expected}")]
    UnexpectedId { expected: u32, found: u32 },

    #[error("{op} failed: {code}: {diagnostic}")]
    Result {
        op: &'static str,
        code: ResultCode,
        diagnostic: Box<str>,
    },

    #[error("server ended the session: {code}: {diagnostic}")]
    Disconnected {
        code: ResultCode,
        diagnostic: Box<str>,
    },

    #[error("server closed the connection")]
    Closed,

    #[error(
        "StartTLS refused: {code}: {diagnostic}; pass --allow-cleartext to permit credentials over an unencrypted socket"
    )]
    StartTlsRefused {
        code: ResultCode,
        diagnostic: Box<str>,
    },

    #[error("refusing a simple bind with an empty password (RFC 4513 section 5.1.2)")]
    EmptyPassword,

    #[error(
        "refusing to send the bind password over an unencrypted connection; pass --allow-cleartext to permit it"
    )]
    CleartextBind,

    #[error("{0}")]
    Cancelled(#[from] Cancelled),

    #[error("{0}")]
    Consumer(Box<Error>),
}

impl LdapError {
    pub fn result(op: &'static str, result: &LdapResult<'_>) -> LdapError {
        LdapError::Result {
            op,
            code: result.code,
            diagnostic: result.diagnostic_text(),
        }
    }

    pub fn is_auth_failed(&self) -> bool {
        matches!(self, LdapError::Result { code, .. } if code.is_auth_failure())
    }
}

impl From<io::Error> for LdapError {
    fn from(e: io::Error) -> LdapError {
        match TlsRefusal::of(&e) {
            Some(refusal) => LdapError::Stream(StreamError::Tls(refusal.to_string())),
            None => LdapError::Io(e),
        }
    }
}

impl From<StreamError> for LdapError {
    fn from(e: StreamError) -> LdapError {
        LdapError::Stream(e)
    }
}

impl From<LdapError> for Error {
    fn from(e: LdapError) -> Error {
        match e {
            LdapError::Consumer(inner) => *inner,
            LdapError::Cancelled(_) => Error::Cancelled,
            other => Error::Connection(other.to_string()),
        }
    }
}
