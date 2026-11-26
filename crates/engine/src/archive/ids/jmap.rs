/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */
use rusqlite::{OptionalExtension, params};

use super::{TypeColumn, flat_id_table};
use crate::archive::LocalId;
use crate::types::ObjectType;

flat_id_table!(
    JmapIds,
    jmap_ids,
    "sync_id_jmap",
    "jmap_id",
    TypeColumn::JmapName,
    "INSERT OR REPLACE"
);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CardUidHolder {
    Source(LocalId),
    Foreign,
}

impl JmapIds<'_> {
    pub fn card_uid_holder(&self, uid: &str) -> rusqlite::Result<Option<CardUidHolder>> {
        self.conn
            .prepare_cached(
                "SELECT s.local_id FROM contact_cards AS c
                 LEFT JOIN sync_id_jmap AS s
                   ON s.local_id = c.id AND s.source_id = ?1 AND s.type_name = ?2
                 WHERE c.uid = ?3",
            )?
            .query_row(
                params![
                    self.source,
                    Self::TYPE_COLUMN.encode(ObjectType::ContactCard),
                    uid
                ],
                |row| {
                    Ok(match row.get::<_, Option<LocalId>>(0)? {
                        Some(local) => CardUidHolder::Source(local),
                        None => CardUidHolder::Foreign,
                    })
                },
            )
            .optional()
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/archive/ids/jmap/tests.rs"]
mod tests;
