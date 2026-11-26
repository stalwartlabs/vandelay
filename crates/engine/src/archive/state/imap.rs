/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use rusqlite::{Connection, OptionalExtension, params};

use crate::archive::{SourceId, Store};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderState {
    pub uidvalidity: u32,
    pub uidnext: u32,
    pub last_seen: String,
}

#[derive(Clone, Copy)]
pub struct ImapFolderState<'a> {
    conn: &'a Connection,
    source: SourceId,
}

impl<'a> Store<'a> {
    pub fn imap_folder_state(self, source: SourceId) -> ImapFolderState<'a> {
        ImapFolderState {
            conn: self.connection(),
            source,
        }
    }
}

impl ImapFolderState<'_> {
    pub fn get(&self, folder: &str) -> rusqlite::Result<Option<FolderState>> {
        self.conn
            .prepare_cached(
                "SELECT uidvalidity, uidnext, last_seen FROM imap_folder_state
                 WHERE source_id = ?1 AND folder = ?2",
            )?
            .query_row(params![self.source, folder], |row| {
                Ok(FolderState {
                    uidvalidity: row.get(0)?,
                    uidnext: row.get(1)?,
                    last_seen: row.get(2)?,
                })
            })
            .optional()
    }

    pub fn upsert(&self, folder: &str, state: &FolderState) -> rusqlite::Result<()> {
        self.conn
            .prepare_cached(
                "INSERT INTO imap_folder_state (source_id, folder, uidvalidity, uidnext, last_seen)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT (source_id, folder)
                 DO UPDATE SET uidvalidity = excluded.uidvalidity,
                               uidnext     = excluded.uidnext,
                               last_seen   = excluded.last_seen",
            )?
            .execute(params![
                self.source,
                folder,
                state.uidvalidity,
                state.uidnext,
                state.last_seen
            ])?;
        Ok(())
    }

    pub fn delete(&self, folder: &str) -> rusqlite::Result<()> {
        self.conn.execute(
            "DELETE FROM imap_folder_state WHERE source_id = ?1 AND folder = ?2",
            params![self.source, folder],
        )?;
        Ok(())
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/archive/state/imap/tests.rs"]
mod tests;
