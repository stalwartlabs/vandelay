/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::HashMap;

use rusqlite::{Connection, OptionalExtension, params};

use crate::archive::{LocalId, SourceId, Store};
use crate::types::ObjectType;

#[derive(Debug, Clone)]
pub struct ItemRow {
    pub item_id: String,
    pub change_key: String,
    pub local_id: LocalId,
}

#[derive(Debug, Clone)]
pub struct FolderRow {
    pub item_id: String,
    pub folder_id: String,
    pub change_key: String,
    pub local_id: LocalId,
}

#[derive(Clone, Copy)]
pub struct EwsIds<'a> {
    conn: &'a Connection,
    source: SourceId,
}

impl<'a> Store<'a> {
    pub fn ews_ids(self, source: SourceId) -> EwsIds<'a> {
        EwsIds {
            conn: self.connection(),
            source,
        }
    }
}

impl EwsIds<'_> {
    pub fn insert(
        &self,
        ty: ObjectType,
        folder_id: &str,
        item_id: &str,
        change_key: &str,
        local: LocalId,
    ) -> rusqlite::Result<()> {
        self.conn
            .prepare_cached(
                "INSERT INTO sync_id_exchange_ews
                 (source_id, type_name, folder_id, item_id, change_key, sync_state, local_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, '', ?6)",
            )?
            .execute(params![
                self.source,
                ty.token(),
                folder_id,
                item_id,
                change_key,
                local
            ])?;
        Ok(())
    }

    pub fn update_change_key(
        &self,
        ty: ObjectType,
        item_id: &str,
        change_key: &str,
    ) -> rusqlite::Result<()> {
        self.conn
            .prepare_cached(
                "UPDATE sync_id_exchange_ews SET change_key = ?4
                 WHERE source_id = ?1 AND type_name = ?2 AND item_id = ?3",
            )?
            .execute(params![self.source, ty.token(), item_id, change_key])?;
        Ok(())
    }

    pub fn delete(&self, ty: ObjectType, item_id: &str) -> rusqlite::Result<()> {
        self.conn
            .prepare_cached(
                "DELETE FROM sync_id_exchange_ews
                 WHERE source_id = ?1 AND type_name = ?2 AND item_id = ?3",
            )?
            .execute(params![self.source, ty.token(), item_id])?;
        Ok(())
    }

    pub fn local_id(&self, ty: ObjectType, item_id: &str) -> rusqlite::Result<Option<LocalId>> {
        self.conn
            .prepare_cached(
                "SELECT local_id FROM sync_id_exchange_ews
                 WHERE source_id = ?1 AND type_name = ?2 AND item_id = ?3",
            )?
            .query_row(params![self.source, ty.token(), item_id], |row| row.get(0))
            .optional()
    }

    pub fn items_in(&self, ty: ObjectType, folder_id: &str) -> rusqlite::Result<Vec<ItemRow>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT item_id, change_key, local_id FROM sync_id_exchange_ews
             WHERE source_id = ?1 AND type_name = ?2 AND folder_id = ?3",
        )?;
        let rows = stmt.query_map(params![self.source, ty.token(), folder_id], |row| {
            Ok(ItemRow {
                item_id: row.get(0)?,
                change_key: row.get(1)?,
                local_id: row.get(2)?,
            })
        })?;
        rows.collect()
    }

    pub fn all(&self, ty: ObjectType) -> rusqlite::Result<HashMap<String, FolderRow>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT item_id, folder_id, change_key, local_id FROM sync_id_exchange_ews
             WHERE source_id = ?1 AND type_name = ?2",
        )?;
        let rows = stmt.query_map(params![self.source, ty.token()], |row| {
            Ok(FolderRow {
                item_id: row.get(0)?,
                folder_id: row.get(1)?,
                change_key: row.get(2)?,
                local_id: row.get(3)?,
            })
        })?;
        rows.map(|row| row.map(|row| (row.item_id.clone(), row)))
            .collect()
    }

    pub fn sync_state(&self, ty: ObjectType, item_id: &str) -> rusqlite::Result<Option<String>> {
        self.conn
            .prepare_cached(
                "SELECT sync_state FROM sync_id_exchange_ews
                 WHERE source_id = ?1 AND type_name = ?2 AND item_id = ?3",
            )?
            .query_row(params![self.source, ty.token(), item_id], |row| row.get(0))
            .optional()
    }

    pub fn set_sync_state(
        &self,
        ty: ObjectType,
        item_id: &str,
        sync_state: &str,
    ) -> rusqlite::Result<()> {
        self.conn
            .prepare_cached(
                "UPDATE sync_id_exchange_ews SET sync_state = ?4
                 WHERE source_id = ?1 AND type_name = ?2 AND item_id = ?3",
            )?
            .execute(params![self.source, ty.token(), item_id, sync_state])?;
        Ok(())
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/archive/ids/ews/tests.rs"]
mod tests;
