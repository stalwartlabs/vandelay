/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use rusqlite::{OptionalExtension, params};

use super::{SieveScripts, Write};
use crate::archive::{BlobId, LocalId, SourceId};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SieveScriptState {
    pub id: LocalId,
    pub hash: Option<[u8; 32]>,
    pub is_active: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct SieveScriptRecord<'r> {
    pub name: Option<&'r str>,
    pub is_active: bool,
    pub blob: BlobId,
}

impl SieveScripts<'_> {
    pub fn insert(&self, s: &SieveScriptRecord<'_>) -> rusqlite::Result<LocalId> {
        self.conn.execute(
            "INSERT INTO sieve_scripts (name, is_active, blob_id) VALUES (?1, ?2, ?3)",
            params![s.name, s.is_active, s.blob],
        )?;
        Ok(LocalId(self.conn.last_insert_rowid()))
    }

    pub fn update(&self, id: LocalId, s: &SieveScriptRecord<'_>) -> rusqlite::Result<Write> {
        self.conn
            .execute(
                "UPDATE sieve_scripts SET name = ?1, is_active = ?2, blob_id = ?3
                 WHERE id = ?4 AND (name IS NOT ?1 OR is_active IS NOT ?2 OR blob_id IS NOT ?3)",
                params![s.name, s.is_active, s.blob, id],
            )
            .map(Write::from_rows)
    }
}

impl SieveScripts<'_> {
    pub fn update_content(&self, id: LocalId, name: &str, blob: BlobId) -> rusqlite::Result<Write> {
        self.conn
            .execute(
                "UPDATE sieve_scripts SET name = ?1, blob_id = ?2
                 WHERE id = ?3 AND (name IS NOT ?1 OR blob_id IS NOT ?2)",
                params![name, blob, id],
            )
            .map(Write::from_rows)
    }

    pub fn release_name(&self, id: LocalId, keep: Option<&str>) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE sieve_scripts SET name = NULL
             WHERE id = ?1 AND name IS NOT NULL AND name IS NOT ?2",
            params![id, keep],
        )?;
        Ok(())
    }

    pub fn active(&self) -> rusqlite::Result<Option<LocalId>> {
        self.conn
            .query_row(
                "SELECT id FROM sieve_scripts WHERE is_active = 1",
                [],
                |r| r.get(0),
            )
            .optional()
    }

    pub fn set_active(&self, active: Option<LocalId>) -> rusqlite::Result<()> {
        let current = self.active()?;
        if current == active {
            return Ok(());
        }
        if current.is_some() {
            self.conn.execute(
                "UPDATE sieve_scripts SET is_active = 0 WHERE is_active = 1",
                [],
            )?;
        }
        if let Some(id) = active {
            self.conn
                .execute("UPDATE sieve_scripts SET is_active = 1 WHERE id = ?1", [id])?;
        }
        Ok(())
    }

    pub fn managesieve_states(&self, source: SourceId) -> rusqlite::Result<Vec<SieveScriptState>> {
        self.conn
            .prepare(
                "SELECT s.id, b.hash, s.is_active
                 FROM sieve_scripts s JOIN blobs b ON b.id = s.blob_id
                 JOIN sync_id_managesieve m ON m.local_id = s.id
                 WHERE m.source_id = ?1",
            )?
            .query_map([source], |r| {
                let hash: Vec<u8> = r.get(1)?;
                Ok(SieveScriptState {
                    id: r.get(0)?,
                    hash: <[u8; 32]>::try_from(hash.as_slice()).ok(),
                    is_active: r.get(2)?,
                })
            })?
            .collect()
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/archive/rows/sieve_scripts/tests.rs"]
mod tests;
