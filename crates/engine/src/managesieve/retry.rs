/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use crate::net::backoff::{Fault, Retryable};

use super::error::SieveError;

impl SieveError {
    pub fn is_referral(&self) -> bool {
        match self {
            SieveError::No(no) => no.is_referral(),
            SieveError::Referral(_) => true,
            _ => false,
        }
    }

    pub fn is_negotiation_failure(&self) -> bool {
        match self {
            SieveError::No(no) => !no.is_transient() && !no.is_referral(),
            SieveError::Unsupported(_) | SieveError::AuthFailed(_) => true,
            _ => false,
        }
    }
}

impl Retryable for SieveError {
    fn fault(&self) -> Fault {
        match self {
            SieveError::Io(_) | SieveError::Bye(_) => Fault::TransportDrop,
            SieveError::No(no) if !no.is_referral() && no.is_transient() => Fault::Transient,
            _ => Fault::Fatal,
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/managesieve/retry/tests.rs"]
mod tests;
