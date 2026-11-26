/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use rusqlite::Connection;

use super::{Cell, Flags, PageError, Record, page};
use crate::flow::id::TableId;
use crate::flow::table::{Page, Row, TableQuery};
use crate::flow::view::Datum;

const CONFLICTS_PAGE: &str = "SELECT id, kind, key, reason, detail FROM conflicts ORDER BY id";

struct Conflict {
    id: i64,
    kind: Box<str>,
    key: Box<str>,
    reason: Box<str>,
    detail: Option<Box<str>>,
}

impl Record for Conflict {
    const TABLE: TableId = TableId::Conflicts;
    const FLAGS: Flags = Flags::NONE;
    type Cells<'a> = [Cell<'a>; 4];

    fn cells(&self) -> [Cell<'_>; 4] {
        [
            Cell::Code(&self.kind),
            Cell::Text(&self.key),
            Cell::Code(&self.reason),
            self.detail.as_deref().map_or(Cell::Absent, Cell::Text),
        ]
    }

    fn flags(&self) -> Flags {
        Flags::NONE
    }

    fn into_row(self) -> Row {
        Row {
            id: self.id.cast_unsigned(),
            selected: false,
            cells: Box::new([
                Datum::Text(self.kind),
                Datum::Text(self.key),
                Datum::Text(self.reason),
                self.detail.map_or(Datum::Absent, Datum::Text),
            ]),
        }
    }
}

pub fn conflicts(conn: &Connection, query: &TableQuery) -> Result<Page, PageError> {
    let mut select = conn.prepare_cached(CONFLICTS_PAGE)?;
    let mut rows = select.query([])?;
    let mut records = Vec::new();
    while let Some(row) = rows.next()? {
        records.push(Conflict {
            id: row.get(0)?,
            kind: row.get(1)?,
            key: row.get(2)?,
            reason: row.get(3)?,
            detail: row.get(4)?,
        });
    }
    page(records, query)
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/migrate/src/state/page/conflicts/tests.rs"]
mod tests;
