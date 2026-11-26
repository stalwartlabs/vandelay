/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::Display;
use std::io;

use rusqlite::ErrorCode;

use crate::archive::ArchiveError;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Usage(String),

    #[error("connection failed: {0}")]
    Connection(String),

    #[error("account resolution failed: {0}")]
    Account(String),

    #[error("source-change protection: {0}")]
    SourceChange(String),

    #[error("partial failure: {0}")]
    Partial(String),

    #[error("aborted at prune confirmation")]
    PruneAborted,

    #[error("--prune needs --yes when stdin is not a terminal")]
    PruneUnconfirmed,

    #[error("interrupted")]
    Cancelled,

    #[error("archive: {0}")]
    Db(#[from] ArchiveError),

    #[error("i/o: {0}")]
    Io(#[from] io::Error),
}

impl From<rusqlite::Error> for Error {
    fn from(e: rusqlite::Error) -> Self {
        Error::Db(ArchiveError::Sqlite(e))
    }
}

impl Error {
    pub fn partial(e: impl Display) -> Error {
        Error::Partial(e.to_string())
    }

    pub fn connection(e: impl Display) -> Error {
        Error::Connection(e.to_string())
    }

    pub fn aborts_run(&self) -> bool {
        match self {
            Error::Partial(_) => false,
            Error::Usage(_)
            | Error::Connection(_)
            | Error::Account(_)
            | Error::SourceChange(_)
            | Error::PruneAborted
            | Error::PruneUnconfirmed
            | Error::Cancelled
            | Error::Db(_)
            | Error::Io(_) => true,
        }
    }

    pub fn is_busy(&self) -> bool {
        matches!(
            self,
            Error::Db(ArchiveError::Sqlite(error))
                if matches!(
                    error.sqlite_error_code(),
                    Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
                )
        )
    }

    pub fn exit_status(&self) -> ExitStatus {
        match self {
            Error::Usage(_) => ExitStatus::Usage,
            Error::Connection(_) => ExitStatus::Connection,
            Error::Account(_) => ExitStatus::Account,
            Error::SourceChange(_) => ExitStatus::SourceChange,
            Error::Partial(_) => ExitStatus::Partial,
            Error::PruneAborted | Error::PruneUnconfirmed => ExitStatus::PruneAborted,
            Error::Db(_) | Error::Io(_) => ExitStatus::Archive,
            Error::Cancelled => ExitStatus::Interrupted,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum ExitStatus {
    Ok = 0,
    Usage = 1,
    Connection = 2,
    Account = 3,
    SourceChange = 4,
    Partial = 5,
    PruneAborted = 6,
    Archive = 7,
    Interrupted = 8,
}

impl ExitStatus {
    pub fn code(self) -> i32 {
        self as i32
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../vandelay-tests/unit/engine/src/error/tests.rs"]
mod tests;
