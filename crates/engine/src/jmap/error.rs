/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt;

use crate::archive::{ArchiveError, BlobId};
use crate::error::Error;
use crate::jmap::blob::BlobWalkError;
use crate::net::http::TransportError;
use crate::sync::cancel::Cancelled;

#[derive(Debug, thiserror::Error)]
pub enum JmapError {
    #[error("transport failure: {0}")]
    Transport(String),

    #[error("connection failure: {0}")]
    Connect(String),

    #[error("authentication rejected: {0}")]
    Auth(String),

    #[error(
        "a fixed {0} header credential is not accepted for JMAP: redirects would carry it to other hosts"
    )]
    HeaderCredential(Box<str>),

    #[error("http status {status}: {body}")]
    HttpStatus { status: u16, body: String },

    #[error("retries exhausted: {0}")]
    RetriesExhausted(String),

    #[error("request too large")]
    RequestTooLarge,

    #[error("single object exceeds the server size limit and cannot be split: {0}")]
    SingleObjectTooLarge(String),

    #[error("http 413 without a JMAP size-limit problem for {0}")]
    PayloadTooLarge(BarePayload),

    #[error("query anchor not found")]
    AnchorNotFound,

    #[error("server cannot calculate changes from the stored state")]
    CannotCalculateChanges,

    #[error("server does not implement the requested method")]
    UnknownMethod,

    #[error("jmap method error in call {call_id}: {error_type}{}", .description.as_deref().map(|d| format!(" ({d})")).unwrap_or_default())]
    Method {
        call_id: String,
        error_type: String,
        description: Option<String>,
    },

    #[error("malformed jmap response: {0}")]
    Malformed(String),

    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("blob walk error: {0}")]
    Blob(#[from] BlobWalkError),

    #[error("{0}")]
    Cancelled(#[from] Cancelled),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SizeLimit {
    Request,
    Upload,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BarePayload {
    pub limit: SizeLimit,
    pub size: u64,
    pub advertised: u64,
    pub lifted: bool,
}

impl BarePayload {
    pub fn exceeds_limit(&self) -> bool {
        !self.lifted && self.advertised > 0 && self.size > self.advertised
    }
}

impl fmt::Display for BarePayload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (what, name) = match self.limit {
            SizeLimit::Request => ("request", "maxSizeRequest"),
            SizeLimit::Upload => ("blob upload", "maxSizeUpload"),
        };
        write!(f, "a {}-byte {what}, ", self.size)?;
        match self.advertised {
            0 => write!(f, "no {name} advertised")?,
            limit if self.size > limit => write!(f, "above the advertised {name} ({limit})")?,
            limit => write!(f, "within the advertised {name} ({limit})")?,
        }
        if self.lifted {
            f.write_str(", lifted by unlimitedUploads")?;
        }
        if !self.exceeds_limit() {
            f.write_str("; something in front of the target refused it")?;
        }
        Ok(())
    }
}

impl From<TransportError> for JmapError {
    fn from(e: TransportError) -> JmapError {
        if e.is_connect() {
            JmapError::Connect(e.to_string())
        } else {
            JmapError::Transport(e.to_string())
        }
    }
}

impl JmapError {
    pub fn malformed(context: impl Into<String>) -> JmapError {
        JmapError::Malformed(context.into())
    }

    #[cold]
    pub(crate) fn missing_blob(blob: BlobId) -> JmapError {
        JmapError::malformed(format!("blob local id {blob} missing"))
    }

    pub(crate) fn is_over_size(&self) -> bool {
        match self {
            JmapError::RequestTooLarge | JmapError::SingleObjectTooLarge(_) => true,
            JmapError::PayloadTooLarge(bare) => bare.exceeds_limit(),
            _ => false,
        }
    }
}

impl From<JmapError> for Error {
    fn from(value: JmapError) -> Self {
        match value {
            JmapError::Connect(m) | JmapError::Transport(m) => Error::Connection(m),
            JmapError::Auth(m) => Error::Connection(format!("authentication rejected: {m}")),
            refused @ JmapError::HeaderCredential(_) => Error::Usage(refused.to_string()),
            JmapError::Sqlite(e) => Error::Db(ArchiveError::Sqlite(e)),
            JmapError::Cancelled(_) => Error::Cancelled,
            reached @ (JmapError::HttpStatus { .. } | JmapError::RetriesExhausted(_)) => {
                Error::Connection(reached.to_string())
            }
            per_unit => Error::Partial(per_unit.to_string()),
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/jmap/error/tests.rs"]
mod tests;
