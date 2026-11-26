/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::HashMap;

use rusqlite::{Connection, OptionalExtension, params};

use crate::archive::{LocalId, SourceId, Store};
use crate::types::ObjectType;

const PURGE_CALENDAR_EVENTS: &str = "DELETE FROM calendar_events WHERE id IN
     (SELECT local_id FROM sync_id_dav WHERE source_id = ?1 AND type_name = ?2)";
const PURGE_CONTACT_CARDS: &str = "DELETE FROM contact_cards WHERE id IN
     (SELECT local_id FROM sync_id_dav WHERE source_id = ?1 AND type_name = ?2)";
const PURGE_CALENDARS: &str = "DELETE FROM calendars WHERE id IN
     (SELECT local_id FROM sync_id_dav WHERE source_id = ?1 AND type_name = ?2)";
const PURGE_ADDRESS_BOOKS: &str = "DELETE FROM address_books WHERE id IN
     (SELECT local_id FROM sync_id_dav WHERE source_id = ?1 AND type_name = ?2)";
const PURGE_LEAF_FILE_NODES: &str = "DELETE FROM file_nodes WHERE id IN
     (SELECT local_id FROM sync_id_dav WHERE source_id = ?1 AND type_name = ?2)
     AND NOT EXISTS (SELECT 1 FROM file_nodes AS child WHERE child.parent_id = file_nodes.id)";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DavItem {
    pub etag: String,
    pub local: LocalId,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UidHolder {
    Item { collection: String, item: String },
    Foreign,
}

#[derive(Clone, Copy)]
pub struct DavIds<'a> {
    conn: &'a Connection,
    source: SourceId,
}

impl<'a> Store<'a> {
    pub fn dav_ids(self, source: SourceId) -> DavIds<'a> {
        DavIds {
            conn: self.connection(),
            source,
        }
    }
}

impl DavIds<'_> {
    pub fn insert(
        &self,
        ty: ObjectType,
        collection: &str,
        item: &str,
        etag: &str,
        local: LocalId,
    ) -> rusqlite::Result<()> {
        self.conn
            .prepare_cached(
                "INSERT INTO sync_id_dav
                 (source_id, type_name, collection_href, item_href, etag, local_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )?
            .execute(params![
                self.source,
                ty.token(),
                collection,
                item,
                etag,
                local
            ])?;
        Ok(())
    }

    pub fn update_etag(&self, ty: ObjectType, item: &str, etag: &str) -> rusqlite::Result<()> {
        self.conn
            .prepare_cached(
                "UPDATE sync_id_dav SET etag = ?4
                 WHERE source_id = ?1 AND type_name = ?2 AND item_href = ?3",
            )?
            .execute(params![self.source, ty.token(), item, etag])?;
        Ok(())
    }

    pub fn local_id(&self, ty: ObjectType, item: &str) -> rusqlite::Result<Option<LocalId>> {
        self.conn
            .prepare_cached(
                "SELECT local_id FROM sync_id_dav
                 WHERE source_id = ?1 AND type_name = ?2 AND item_href = ?3",
            )?
            .query_row(params![self.source, ty.token(), item], |row| row.get(0))
            .optional()
    }

    pub fn collection_of(&self, ty: ObjectType, item: &str) -> rusqlite::Result<Option<String>> {
        self.conn
            .prepare_cached(
                "SELECT collection_href FROM sync_id_dav
                 WHERE source_id = ?1 AND type_name = ?2 AND item_href = ?3",
            )?
            .query_row(params![self.source, ty.token(), item], |row| row.get(0))
            .optional()
    }

    pub fn card_uid_holder(&self, uid: &str) -> rusqlite::Result<Option<UidHolder>> {
        self.conn
            .prepare_cached(
                "SELECT s.collection_href, s.item_href FROM contact_cards AS c
                 LEFT JOIN sync_id_dav AS s
                   ON s.local_id = c.id AND s.source_id = ?1 AND s.type_name = ?2
                 WHERE c.uid = ?3",
            )?
            .query_row(
                params![self.source, ObjectType::ContactCard.token(), uid],
                |row| {
                    Ok(match (row.get(0)?, row.get(1)?) {
                        (Some(collection), Some(item)) => UidHolder::Item { collection, item },
                        _ => UidHolder::Foreign,
                    })
                },
            )
            .optional()
    }

    pub fn item(&self, ty: ObjectType, item: &str) -> rusqlite::Result<Option<DavItem>> {
        self.conn
            .prepare_cached(
                "SELECT etag, local_id FROM sync_id_dav
                 WHERE source_id = ?1 AND type_name = ?2 AND item_href = ?3",
            )?
            .query_row(params![self.source, ty.token(), item], |row| {
                Ok(DavItem {
                    etag: row.get(0)?,
                    local: row.get(1)?,
                })
            })
            .optional()
    }

    pub fn items_in(
        &self,
        ty: ObjectType,
        collection: &str,
    ) -> rusqlite::Result<HashMap<String, DavItem>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT item_href, etag, local_id FROM sync_id_dav
             WHERE source_id = ?1 AND type_name = ?2 AND collection_href = ?3",
        )?;
        let rows = stmt.query_map(params![self.source, ty.token(), collection], |row| {
            Ok((
                row.get(0)?,
                DavItem {
                    etag: row.get(1)?,
                    local: row.get(2)?,
                },
            ))
        })?;
        rows.collect()
    }

    pub fn all(&self, ty: ObjectType) -> rusqlite::Result<HashMap<String, LocalId>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT item_href, local_id FROM sync_id_dav
             WHERE source_id = ?1 AND type_name = ?2",
        )?;
        let rows = stmt.query_map(params![self.source, ty.token()], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?;
        rows.collect()
    }

    pub fn delete(&self, ty: ObjectType, item: &str) -> rusqlite::Result<()> {
        self.conn
            .prepare_cached(
                "DELETE FROM sync_id_dav
                 WHERE source_id = ?1 AND type_name = ?2 AND item_href = ?3",
            )?
            .execute(params![self.source, ty.token(), item])?;
        Ok(())
    }

    pub fn delete_collection(&self, ty: ObjectType, collection: &str) -> rusqlite::Result<usize> {
        self.conn.execute(
            "DELETE FROM sync_id_dav
             WHERE source_id = ?1 AND type_name = ?2
               AND (item_href = ?3 OR collection_href = ?3)",
            params![self.source, ty.token(), collection],
        )
    }

    pub fn purge(&self, ty: ObjectType) -> rusqlite::Result<u64> {
        let sql = match ty {
            ObjectType::CalendarEvent => PURGE_CALENDAR_EVENTS,
            ObjectType::ContactCard => PURGE_CONTACT_CARDS,
            ObjectType::Calendar => PURGE_CALENDARS,
            ObjectType::AddressBook => PURGE_ADDRESS_BOOKS,
            ObjectType::FileNode => return self.purge_file_nodes(),
            _ => return Ok(0),
        };
        let removed = self.conn.execute(sql, params![self.source, ty.token()])?;
        Ok(removed as u64)
    }

    fn purge_file_nodes(&self) -> rusqlite::Result<u64> {
        let mut leaves = self.conn.prepare(PURGE_LEAF_FILE_NODES)?;
        let mut removed = 0;
        loop {
            let n = leaves.execute(params![self.source, ObjectType::FileNode.token()])?;
            if n == 0 {
                return Ok(removed);
            }
            removed += n as u64;
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/archive/ids/dav/tests.rs"]
mod tests;
