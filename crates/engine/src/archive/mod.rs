/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

pub mod blobs;
mod defaults;
pub mod ids;
mod init;
pub mod rows;
pub mod sources;
pub mod state;

use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::types::{FromSql, FromSqlResult, ToSql, ToSqlOutput, ValueRef};
use rusqlite::{Connection, OpenFlags, Transaction};

use crate::types::ObjectType;

#[derive(Debug, thiserror::Error)]
pub enum ArchiveError {
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error(
        "archive was written by an incompatible vandelay version (schema {found}, expected {expected}); import into a new archive",
        expected = init::SCHEMA_VERSION
    )]
    IncompatibleSchema { found: i64 },

    #[error(
        "archive was written by a newer vandelay version (schema {found}, this version reads up to {expected}); upgrade vandelay",
        expected = init::SCHEMA_VERSION
    )]
    NewerSchema { found: i64 },

    #[error("archive is empty: nothing has been imported into it")]
    Empty,

    #[error(
        "the folder {} of the archive does not exist; create it first, or give an archive path in an existing folder",
        .0.display()
    )]
    MissingFolder(PathBuf),
}

macro_rules! row_id {
    ($($name:ident),+) => {
        $(
            #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
            pub struct $name(i64);

            impl $name {
                pub fn get(self) -> i64 {
                    self.0
                }
            }

            impl ToSql for $name {
                fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
                    Ok(ToSqlOutput::from(self.0))
                }
            }

            impl FromSql for $name {
                fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
                    i64::column_result(value).map($name)
                }
            }

            impl fmt::Display for $name {
                fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    self.0.fmt(f)
                }
            }
        )+
    };
}

row_id!(SourceId, LocalId, BlobId);

impl LocalId {
    pub fn from_raw(raw: i64) -> LocalId {
        LocalId(raw)
    }
}

impl BlobId {
    pub fn from_raw(raw: i64) -> BlobId {
        BlobId(raw)
    }
}

const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

pub struct Archive {
    conn: Connection,
}

impl Archive {
    pub fn open(path: impl AsRef<Path>) -> Result<Archive, ArchiveError> {
        Archive::open_inner(path.as_ref())
    }

    fn open_inner(path: &Path) -> Result<Archive, ArchiveError> {
        Ok(Archive {
            conn: Archive::connect(path)?,
        })
    }

    pub fn open_read_only(path: impl AsRef<Path>) -> Result<Archive, ArchiveError> {
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let archive = Archive {
            conn: Connection::open_with_flags(path.as_ref(), flags)?,
        };
        archive.conn.busy_timeout(BUSY_TIMEOUT)?;
        archive.check_schema()?;
        Ok(archive)
    }

    pub fn open_in_memory() -> Result<Archive, ArchiveError> {
        let conn = Connection::open_in_memory()?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        Archive::apply_schema(&conn)?;
        Ok(Archive { conn })
    }

    pub fn store(&self) -> Store<'_> {
        Store { conn: &self.conn }
    }

    pub fn transaction(&mut self) -> rusqlite::Result<Tx<'_>> {
        self.conn.transaction().map(Tx)
    }

    pub fn connection(&self) -> &Connection {
        &self.conn
    }
}

pub struct Tx<'a>(Transaction<'a>);

impl Tx<'_> {
    pub fn store(&self) -> Store<'_> {
        Store { conn: &self.0 }
    }

    pub fn commit(self) -> rusqlite::Result<()> {
        self.0.commit()
    }
}

#[derive(Clone, Copy)]
pub struct Store<'a> {
    conn: &'a Connection,
}

impl<'a> Store<'a> {
    pub(crate) fn new(conn: &'a Connection) -> Store<'a> {
        Store { conn }
    }

    pub fn begin(self) -> rusqlite::Result<Tx<'a>> {
        self.conn.unchecked_transaction().map(Tx)
    }

    pub fn connection(self) -> &'a Connection {
        self.conn
    }

    pub fn count(self, ty: ObjectType) -> rusqlite::Result<u64> {
        self.conn
            .prepare(&format!("SELECT count(*) FROM {}", ty.table()))?
            .query_row([], |row| row.get::<_, i64>(0))
            .map(i64::unsigned_abs)
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/archive/tests.rs"]
mod tests;
