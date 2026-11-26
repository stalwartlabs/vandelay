/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt;
use std::io;

use crate::net::stream::StreamError;
use crate::net::tls::TlsRefusal;
use crate::sync::cancel::Cancelled;

#[derive(Debug, thiserror::Error)]
pub enum SieveError {
    #[error("transport error: {0}")]
    Io(io::Error),

    #[error("tls error: {0}")]
    Tls(String),

    #[error("protocol error: {0}")]
    Protocol(String),

    #[error("response parse error: {0}")]
    Parse(String),

    #[error("server said NO: {0}")]
    No(NoError),

    #[error("server closed connection: {0}")]
    Bye(String),

    #[error("unsupported by server: {0}")]
    Unsupported(String),

    #[error("referral not supported: {0}")]
    Referral(String),

    #[error("{0}")]
    AuthFailed(String),

    #[error("{0}")]
    Cancelled(#[from] Cancelled),
}

const TRANSIENT_MARKERS: &[&str] = &[
    "temp",
    "try again",
    "try later",
    "unavailable",
    "throttle",
    "rate limit",
    "too many",
];

impl From<StreamError> for SieveError {
    fn from(e: StreamError) -> SieveError {
        match e {
            StreamError::Io(e) => SieveError::from(e),
            StreamError::Tls(m) => SieveError::Tls(m),
            StreamError::CompressedStartTls => {
                SieveError::Protocol("cannot STARTTLS after COMPRESS DEFLATE".into())
            }
        }
    }
}

impl From<io::Error> for SieveError {
    fn from(e: io::Error) -> SieveError {
        match TlsRefusal::of(&e) {
            Some(refusal) => SieveError::Tls(refusal.to_string()),
            None => SieveError::Io(e),
        }
    }
}

#[derive(Debug, Clone)]
pub struct NoError {
    pub text: String,
    pub code: Option<String>,
}

impl NoError {
    pub fn new(text: impl Into<String>, code: Option<String>) -> Self {
        Self {
            text: text.into(),
            code,
        }
    }

    pub fn is_transient(&self) -> bool {
        if let Some(code) = &self.code {
            if code.eq_ignore_ascii_case("TRYLATER") {
                return true;
            }
            if hashify::set_ignore_case!(
                code.as_bytes(),
                "QUOTA",
                "QUOTA/MAXSCRIPTS",
                "AUTH-TOO-WEAK",
                "ENCRYPT-NEEDED",
                "TRANSITION-NEEDED",
                "NONEXISTENT",
                "ALREADYEXISTS",
                "ACTIVE",
                "SASL",
                "TAG",
                "WARNINGS",
            ) {
                return false;
            }
        }
        let lower = self.text.to_ascii_lowercase();
        TRANSIENT_MARKERS.iter().any(|m| lower.contains(m))
    }

    pub fn is_referral(&self) -> bool {
        self.code
            .as_deref()
            .is_some_and(|c| c.eq_ignore_ascii_case("REFERRAL"))
    }
}

impl fmt::Display for NoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.code {
            Some(code) => write!(f, "({code}) {}", self.text),
            None => f.write_str(&self.text),
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/managesieve/error/tests.rs"]
mod tests;
