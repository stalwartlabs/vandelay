/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use rusqlite::params;

use super::{TypeColumn, flat_id_table};
use crate::types::ObjectType;

flat_id_table!(
    TakeoutIds,
    takeout_ids,
    "sync_id_takeout",
    "source_obj_id",
    TypeColumn::Token,
    "INSERT"
);

impl TakeoutIds<'_> {
    pub fn count(&self, ty: ObjectType) -> rusqlite::Result<u64> {
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM sync_id_takeout WHERE source_id = ?1 AND type_name = ?2",
            params![self.source, Self::TYPE_COLUMN.encode(ty)],
            |row| row.get(0),
        )?;
        Ok(count.unsigned_abs())
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/archive/ids/takeout/tests.rs"]
mod tests;
