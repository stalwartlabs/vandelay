/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use serde::{Deserialize, Serialize};
use vandelay_engine::error::{Error, ExitStatus};

use super::task::TaskKind;

named_enum!(FailureKind {
    Usage => "usage",
    Connection => "connection",
    Account => "account",
    SourceChange => "sourceChange",
    Partial => "partial",
    Prune => "prune",
    Cancelled => "cancelled",
    Unsupported => "unsupported",
    Archive => "archive",
    Io => "io",
    TargetUnavailable => "targetUnavailable",
    TargetRejected => "targetRejected",
    Proxy => "proxy",
    ProxyLockout => "proxyLockout",
    Conflict => "conflict",
    MissingSecret => "missingSecret",
    MissingDependency => "missingDependency",
    Internal => "internal",
});

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Failure {
    pub during: TaskKind,
    pub kind: FailureKind,
    pub text: Box<str>,
    pub attempts: u16,
}

impl FailureKind {
    pub const fn retryable(self) -> bool {
        matches!(
            self,
            FailureKind::Connection
                | FailureKind::Partial
                | FailureKind::Io
                | FailureKind::TargetUnavailable
                | FailureKind::Proxy
                | FailureKind::Internal
        )
    }

    pub const fn exit_status(self) -> ExitStatus {
        match self {
            FailureKind::Usage
            | FailureKind::Unsupported
            | FailureKind::TargetRejected
            | FailureKind::Conflict
            | FailureKind::MissingSecret
            | FailureKind::MissingDependency => ExitStatus::Usage,
            FailureKind::Connection | FailureKind::TargetUnavailable | FailureKind::Proxy => {
                ExitStatus::Connection
            }
            FailureKind::Account | FailureKind::ProxyLockout => ExitStatus::Account,
            FailureKind::SourceChange => ExitStatus::SourceChange,
            FailureKind::Partial => ExitStatus::Partial,
            FailureKind::Prune => ExitStatus::PruneAborted,
            FailureKind::Cancelled => ExitStatus::Interrupted,
            FailureKind::Archive | FailureKind::Io | FailureKind::Internal => ExitStatus::Archive,
        }
    }
}

impl From<&Error> for FailureKind {
    fn from(error: &Error) -> FailureKind {
        match error {
            Error::Usage(_) => FailureKind::Usage,
            Error::Connection(_) => FailureKind::Connection,
            Error::Account(_) => FailureKind::Account,
            Error::SourceChange(_) => FailureKind::SourceChange,
            Error::Partial(_) => FailureKind::Partial,
            Error::PruneAborted | Error::PruneUnconfirmed => FailureKind::Prune,
            Error::Cancelled => FailureKind::Cancelled,
            Error::Db(_) => FailureKind::Archive,
            Error::Io(_) => FailureKind::Io,
        }
    }
}

impl Failure {
    pub fn new(during: TaskKind, kind: FailureKind, text: Box<str>, attempts: u16) -> Failure {
        Failure {
            during,
            kind,
            text,
            attempts,
        }
    }

    pub const fn retryable(&self) -> bool {
        self.kind.retryable()
    }

    pub fn from_engine(during: TaskKind, error: &Error, attempts: u16) -> Failure {
        Failure::new(
            during,
            FailureKind::from(error),
            error.to_string().into(),
            attempts,
        )
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/jobs/failure/tests.rs"]
mod tests;
