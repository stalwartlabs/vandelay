/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::HashMap;

use rusqlite::{Connection, OptionalExtension, params};

use crate::archive::{LocalId, SourceId, Store};

#[derive(Clone, Copy)]
pub struct SieveIds<'a> {
    conn: &'a Connection,
    source: SourceId,
}

impl<'a> Store<'a> {
    pub fn sieve_ids(self, source: SourceId) -> SieveIds<'a> {
        SieveIds {
            conn: self.connection(),
            source,
        }
    }
}

impl SieveIds<'_> {
    pub fn insert(&self, name: &str, local: LocalId) -> rusqlite::Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO sync_id_managesieve (source_id, name, local_id)
             VALUES (?1, ?2, ?3)",
            params![self.source, name, local],
        )?;
        Ok(())
    }

    pub fn local_id(&self, name: &str) -> rusqlite::Result<Option<LocalId>> {
        self.conn
            .query_row(
                "SELECT local_id FROM sync_id_managesieve WHERE source_id = ?1 AND name = ?2",
                params![self.source, name],
                |row| row.get(0),
            )
            .optional()
    }

    pub fn all(&self) -> rusqlite::Result<HashMap<String, LocalId>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT name, local_id FROM sync_id_managesieve WHERE source_id = ?1",
        )?;
        let rows = stmt.query_map([self.source], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect()
    }

    pub fn delete(&self, name: &str) -> rusqlite::Result<()> {
        self.conn.execute(
            "DELETE FROM sync_id_managesieve WHERE source_id = ?1 AND name = ?2",
            params![self.source, name],
        )?;
        Ok(())
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/archive/ids/sieve/tests.rs"]
mod tests;
