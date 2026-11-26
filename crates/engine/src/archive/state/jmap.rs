/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use rusqlite::{Connection, OptionalExtension, params};

use crate::archive::{SourceId, Store};
use crate::types::ObjectType;

#[derive(Clone, Copy)]
pub struct JmapState<'a> {
    conn: &'a Connection,
    source: SourceId,
}

impl<'a> Store<'a> {
    pub fn jmap_state(self, source: SourceId) -> JmapState<'a> {
        JmapState {
            conn: self.connection(),
            source,
        }
    }
}

impl JmapState<'_> {
    pub fn get(&self, ty: ObjectType) -> rusqlite::Result<Option<String>> {
        self.conn
            .prepare_cached(
                "SELECT state FROM sync_state_jmap WHERE source_id = ?1 AND type_name = ?2",
            )?
            .query_row(params![self.source, ty.jmap_name()], |row| row.get(0))
            .optional()
    }

    pub fn upsert(&self, ty: ObjectType, state: &str) -> rusqlite::Result<()> {
        self.conn
            .prepare_cached(
                "INSERT INTO sync_state_jmap (source_id, type_name, state)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT (source_id, type_name)
                 DO UPDATE SET state = excluded.state",
            )?
            .execute(params![self.source, ty.jmap_name(), state])?;
        Ok(())
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/archive/state/jmap/tests.rs"]
mod tests;
