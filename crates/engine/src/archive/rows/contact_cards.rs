/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use rusqlite::{OptionalExtension, params};

use super::{ContactCards, LocalIdArray, Write};
use crate::archive::LocalId;

#[derive(Debug, Clone, Copy)]
pub struct ContactCardRecord<'r> {
    pub uid: &'r str,
    pub address_books: &'r [LocalId],
    pub data: &'r str,
}

impl ContactCards<'_> {
    pub fn insert(&self, c: &ContactCardRecord<'_>) -> rusqlite::Result<LocalId> {
        self.conn.execute(
            "INSERT INTO contact_cards (uid, address_book_ids, data) VALUES (?1, ?2, ?3)",
            params![c.uid, LocalIdArray(c.address_books), c.data],
        )?;
        Ok(LocalId(self.conn.last_insert_rowid()))
    }

    pub fn update(&self, id: LocalId, c: &ContactCardRecord<'_>) -> rusqlite::Result<Write> {
        self.conn
            .execute(
                "UPDATE contact_cards SET uid = ?1, address_book_ids = ?2, data = ?3
                 WHERE id = ?4 AND (uid IS NOT ?1 OR address_book_ids IS NOT ?2 OR data IS NOT ?3)",
                params![c.uid, LocalIdArray(c.address_books), c.data, id],
            )
            .map(Write::from_rows)
    }

    pub fn kept_uid(
        &self,
        id: LocalId,
        uid: &str,
        derived: &str,
    ) -> rusqlite::Result<Option<String>> {
        self.conn
            .prepare_cached("SELECT uid FROM contact_cards WHERE id = ?1 AND uid IN (?2, ?3)")?
            .query_row(params![id, uid, derived], |row| row.get(0))
            .optional()
    }

    pub fn data(&self, id: LocalId) -> rusqlite::Result<Option<String>> {
        self.conn
            .query_row(
                "SELECT data FROM contact_cards WHERE id = ?1",
                [id],
                |row| row.get(0),
            )
            .optional()
    }

    pub fn uri_less_services(&self) -> rusqlite::Result<Vec<UriLessService>> {
        let mut stmt = self.conn.prepare(URI_LESS_SERVICES)?;
        let rows = stmt.query_map([], |row| {
            Ok(UriLessService {
                contact: row.get::<_, String>(0)?.into_boxed_str(),
                user: row.get::<_, String>(1)?.into_boxed_str(),
            })
        })?;
        rows.collect()
    }
}

const URI_LESS_SERVICES: &str = "SELECT coalesce(nullif(json_extract(c.data, '$.name.full'), ''), c.uid), \
     json_extract(s.value, '$.user') FROM contact_cards c, json_each(c.data, '$.onlineServices') s \
     WHERE json_type(s.value, '$.uri') IS NULL AND json_type(s.value, '$.user') = 'text' \
     ORDER BY c.id, s.key";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UriLessService {
    pub contact: Box<str>,
    pub user: Box<str>,
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/archive/rows/contact_cards/tests.rs"]
mod tests;
