/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::path::Path;

use rusqlite::Connection;

use crate::archive::{Archive, ArchiveError, BUSY_TIMEOUT};

pub(super) const SCHEMA_SQL: &str = include_str!("schema.sql");
pub(super) const SCHEMA_VERSION: i64 = 9;
pub(super) const MIN_COMPATIBLE: i64 = 3;

impl Archive {
    pub(super) fn connect(path: &Path) -> Result<Connection, ArchiveError> {
        if let Some(folder) = path
            .parent()
            .filter(|folder| !folder.as_os_str().is_empty() && !folder.is_dir())
        {
            return Err(ArchiveError::MissingFolder(folder.to_path_buf()));
        }
        let conn = Connection::open(path)?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        Archive::apply_pragmas(&conn)?;
        Archive::apply_schema(&conn)?;
        Ok(conn)
    }

    pub(super) fn apply_schema(conn: &Connection) -> Result<(), ArchiveError> {
        let tx = conn.unchecked_transaction()?;
        match SchemaState::of(&tx)? {
            SchemaState::Current => return Ok(()),
            SchemaState::Older | SchemaState::Fresh => {}
        }
        tx.execute_batch(SCHEMA_SQL)?;
        tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        tx.commit()?;
        Ok(())
    }

    pub(super) fn check_schema(&self) -> Result<(), ArchiveError> {
        match SchemaState::of(&self.conn)? {
            SchemaState::Current | SchemaState::Older => Ok(()),
            SchemaState::Fresh => Err(ArchiveError::Empty),
        }
    }

    fn apply_pragmas(conn: &Connection) -> Result<(), ArchiveError> {
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.pragma_update(None, "locking_mode", "EXCLUSIVE")?;
        Ok(())
    }
}

enum SchemaState {
    Current,
    Older,
    Fresh,
}

impl SchemaState {
    fn of(conn: &Connection) -> Result<SchemaState, ArchiveError> {
        let found: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        match found {
            SCHEMA_VERSION => Ok(SchemaState::Current),
            MIN_COMPATIBLE..SCHEMA_VERSION => Ok(SchemaState::Older),
            0 if SchemaState::has_no_tables(conn)? => Ok(SchemaState::Fresh),
            found if found > SCHEMA_VERSION => Err(ArchiveError::NewerSchema { found }),
            found => Err(ArchiveError::IncompatibleSchema { found }),
        }
    }

    fn has_no_tables(conn: &Connection) -> Result<bool, ArchiveError> {
        let tables: i64 = conn.query_row(
            "SELECT count(*) FROM sqlite_master WHERE type = 'table'",
            [],
            |row| row.get(0),
        )?;
        Ok(tables == 0)
    }
}
