/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */
use std::time::Duration;

use thiserror::Error;
use vandelay_engine::sync::cancel::Cancelled;

use crate::jobs::FailureKind;

#[derive(Debug, Error)]
pub enum ProxyError {
    #[error("proxy admin API unreachable: {0}")]
    Transport(Box<str>),
    #[error("proxy admin API connection could not be set up: {0}")]
    Connect(Box<str>),
    #[error("proxy admin URL must use https unless its host is loopback")]
    Cleartext,
    #[error("proxy admin API refused the token")]
    Unauthorized,
    #[error(
        "proxy admin API locked this address out after failed authentications; check the token and wait out the proxy's lockout_duration (5 minutes by default)"
    )]
    LockedOut { retry: Option<Duration> },
    #[error("proxy mapping store is read-only")]
    ReadOnlyStore,
    #[error("proxy does not know the destination")]
    UnknownDestination,
    #[error("proxy admin API has no /api/v1 routes: Stalwart proxy 2.0 or later is required")]
    PreV2,
    #[error("proxy admin API returned http {status}: {body}")]
    Status { status: u16, body: Box<str> },
    #[error("proxy admin API answered unexpectedly: {0}")]
    Malformed(Box<str>),
    #[error("cancelled")]
    Cancelled,
}

impl From<Cancelled> for ProxyError {
    fn from(_: Cancelled) -> ProxyError {
        ProxyError::Cancelled
    }
}

impl ProxyError {
    pub const fn failure_kind(&self) -> FailureKind {
        match self {
            ProxyError::Unauthorized | ProxyError::LockedOut { .. } => FailureKind::ProxyLockout,
            ProxyError::Connect(_)
            | ProxyError::Cleartext
            | ProxyError::ReadOnlyStore
            | ProxyError::UnknownDestination
            | ProxyError::PreV2
            | ProxyError::Status { .. } => FailureKind::Usage,
            ProxyError::Malformed(_) => FailureKind::Unsupported,
            ProxyError::Cancelled => FailureKind::Cancelled,
            ProxyError::Transport(_) => FailureKind::Proxy,
        }
    }
}
