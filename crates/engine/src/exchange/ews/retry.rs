/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::time::Duration;

use crate::exchange::ews::types::ResponseCode;

#[derive(Debug, Clone)]
pub enum FaultDisposition {
    Fatal,
    Auth,
    VersionError,
    Retryable { delay: Option<Duration> },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemAction {
    Success,
    Vanished,
    Skip,
    Retryable,
    RetryDiscardSyncState,
}

impl ResponseCode {
    pub fn fault_disposition(&self) -> FaultDisposition {
        match self {
            ResponseCode::ServerBusy { back_off_ms } => FaultDisposition::Retryable {
                delay: back_off_ms.map(Duration::from_millis),
            },
            ResponseCode::TimeoutExpired
            | ResponseCode::InternalServerTransientError
            | ResponseCode::MailboxStoreUnavailable
            | ResponseCode::ConnectionFailed
            | ResponseCode::AdUnavailable
            | ResponseCode::BatchProcessingStopped => FaultDisposition::Retryable { delay: None },
            ResponseCode::AuthenticationRequired => FaultDisposition::Auth,
            ResponseCode::InvalidServerVersion
            | ResponseCode::IncorrectSchemaVersion
            | ResponseCode::InvalidRequest
            | ResponseCode::InvalidSchemaVersionForMailboxVersion => FaultDisposition::VersionError,
            _ => FaultDisposition::Fatal,
        }
    }

    pub fn item_action(&self) -> ItemAction {
        match self {
            ResponseCode::NoError => ItemAction::Success,
            ResponseCode::ItemNotFound | ResponseCode::AttachmentNotFound => ItemAction::Vanished,
            ResponseCode::ServerBusy { .. }
            | ResponseCode::TimeoutExpired
            | ResponseCode::InternalServerTransientError
            | ResponseCode::MailboxStoreUnavailable
            | ResponseCode::ConnectionFailed
            | ResponseCode::AdUnavailable
            | ResponseCode::BatchProcessingStopped => ItemAction::Retryable,
            ResponseCode::InvalidSyncStateData => ItemAction::RetryDiscardSyncState,
            ResponseCode::AccessDenied
            | ResponseCode::InvalidIdMalformed
            | ResponseCode::MimeContentConversionFailed
            | ResponseCode::ImpersonationFailed
            | ResponseCode::ImpersonateUserDenied
            | ResponseCode::AuthenticationRequired
            | ResponseCode::InvalidServerVersion
            | ResponseCode::IncorrectSchemaVersion
            | ResponseCode::InvalidRequest
            | ResponseCode::InvalidSchemaVersionForMailboxVersion
            | ResponseCode::FolderNotFound
            | ResponseCode::Other(_) => ItemAction::Skip,
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/exchange/ews/retry/tests.rs"]
mod tests;
