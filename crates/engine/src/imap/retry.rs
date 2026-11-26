/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use super::error::ImapError;
use crate::net::backoff::{Fault, Retryable};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Disposition {
    TransportDrop,
    Transient,
    Permanent,
    FeatureNegotiation,
    AuthFailed,
}

impl ImapError {
    pub fn disposition(&self) -> Disposition {
        match self {
            ImapError::Io(_) | ImapError::Disconnected | ImapError::Bye(_) => {
                Disposition::TransportDrop
            }
            ImapError::AuthFailed(_) => Disposition::AuthFailed,
            ImapError::Bad(_) => Disposition::FeatureNegotiation,
            ImapError::No(no) if no.is_auth_failed() => Disposition::AuthFailed,
            ImapError::No(no) if no.is_transient() => Disposition::Transient,
            ImapError::No(_)
            | ImapError::Tls(_)
            | ImapError::Protocol(_)
            | ImapError::Parse(_)
            | ImapError::Unsupported(_)
            | ImapError::UidValidity { .. }
            | ImapError::Cancelled(_) => Disposition::Permanent,
        }
    }

    pub fn is_negotiation_failure(&self) -> bool {
        match self {
            ImapError::Bad(_) | ImapError::Unsupported(_) => true,
            ImapError::No(no) => !no.is_transient(),
            _ => false,
        }
    }
}

impl Retryable for ImapError {
    fn fault(&self) -> Fault {
        match self.disposition() {
            Disposition::TransportDrop => Fault::TransportDrop,
            Disposition::Transient => Fault::Transient,
            Disposition::Permanent | Disposition::FeatureNegotiation | Disposition::AuthFailed => {
                Fault::Fatal
            }
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/imap/retry/tests.rs"]
mod tests;
