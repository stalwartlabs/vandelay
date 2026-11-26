/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use rusqlite::{Connection, OptionalExtension, params};

use super::{BlobId, Store};

#[derive(Clone, Copy)]
pub struct Blobs<'a> {
    conn: &'a Connection,
}

impl<'a> Store<'a> {
    pub fn blobs(self) -> Blobs<'a> {
        Blobs { conn: self.conn }
    }
}

impl Blobs<'_> {
    pub fn intern(&self, bytes: &[u8]) -> rusqlite::Result<BlobId> {
        let hash = blake3::hash(bytes);
        let hash_bytes = hash.as_bytes().as_slice();
        self.conn.execute(
            "INSERT OR IGNORE INTO blobs (hash, data) VALUES (?1, ?2)",
            params![hash_bytes, bytes],
        )?;
        self.conn.query_row(
            "SELECT id FROM blobs WHERE hash = ?1",
            params![hash_bytes],
            |row| row.get(0),
        )
    }

    pub fn bytes(&self, id: BlobId) -> rusqlite::Result<Option<Vec<u8>>> {
        self.conn
            .query_row("SELECT data FROM blobs WHERE id = ?1", [id], |row| {
                row.get(0)
            })
            .optional()
    }

    pub fn len(&self, id: BlobId) -> rusqlite::Result<Option<u64>> {
        self.conn
            .query_row(
                "SELECT length(data) FROM blobs WHERE id = ?1",
                [id],
                |row| {
                    let len: i64 = row.get(0)?;
                    Ok(u64::try_from(len).unwrap_or(0))
                },
            )
            .optional()
    }

    pub fn gc_orphans(&self) -> rusqlite::Result<usize> {
        self.conn.execute(
            "DELETE FROM blobs WHERE id NOT IN (
                 SELECT blob_id FROM emails
                 UNION SELECT blob_id FROM sieve_scripts
                 UNION SELECT blob_id FROM file_nodes WHERE blob_id IS NOT NULL
                 UNION SELECT json_tree.atom FROM contact_cards, json_tree(contact_cards.data)
                       WHERE json_tree.key = '@blob'
                 UNION SELECT json_tree.atom FROM calendar_events, json_tree(calendar_events.data)
                       WHERE json_tree.key = '@blob')",
            [],
        )
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/archive/blobs/tests.rs"]
mod tests;
