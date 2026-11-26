/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::HashMap;

use rusqlite::params;

use super::folder_id_table;
use crate::archive::LocalId;

folder_id_table!(
    ImapIds,
    imap_ids,
    "sync_id_imap",
    "INSERT OR REPLACE",
    (u32, u32),
    uidvalidity: u32 => u32 = "0",
    uid: u32 => u32 = "0"
);

impl ImapIds<'_> {
    pub fn uids_at_validity(&self, folder: &str, uidvalidity: u32) -> rusqlite::Result<Vec<u32>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT uid FROM sync_id_imap
             WHERE source_id = ?1 AND type_name = ?2 AND folder = ?3
               AND uidvalidity = ?4
             ORDER BY uid",
        )?;
        let rows = stmt.query_map(
            params![self.source, Self::ITEM, folder, uidvalidity],
            |row| row.get(0),
        )?;
        rows.collect()
    }

    pub fn items_at_validity(
        &self,
        folder: &str,
        uidvalidity: u32,
    ) -> rusqlite::Result<HashMap<u32, LocalId>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT uid, local_id FROM sync_id_imap
             WHERE source_id = ?1 AND type_name = ?2 AND folder = ?3
               AND uidvalidity = ?4",
        )?;
        let rows = stmt.query_map(
            params![self.source, Self::ITEM, folder, uidvalidity],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        rows.collect()
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/archive/ids/imap/tests.rs"]
mod tests;
