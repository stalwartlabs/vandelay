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

const LISTS_PAGE: &str = "SELECT p.id, p.address, p.kind, \
     (SELECT count(*) FROM members m WHERE m.principal = p.id) \
     FROM principals p WHERE p.kind IN ('group', 'list') \
     AND p.seen_at = (SELECT max(seen_at) FROM principals) \
     AND NOT EXISTS (SELECT 1 FROM accounts c WHERE c.principal = p.id) ORDER BY p.id";

struct List {
    id: i64,
    address: Box<str>,
    kind: Box<str>,
    members: u64,
}

impl Record for List {
    const TABLE: TableId = TableId::Lists;
    const FLAGS: Flags = Flags::NONE;
    type Cells<'a> = [Cell<'a>; 3];

    fn cells(&self) -> [Cell<'_>; 3] {
        [
            Cell::Text(&self.address),
            Cell::Code(&self.kind),
            Cell::Number(self.members),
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
                Datum::Text(self.address),
                Datum::Text(self.kind),
                Datum::Count(self.members),
            ]),
        }
    }
}

pub fn lists(conn: &Connection, query: &TableQuery) -> Result<Page, PageError> {
    let mut select = conn.prepare_cached(LISTS_PAGE)?;
    let mut rows = select.query([])?;
    let mut records = Vec::new();
    while let Some(row) = rows.next()? {
        records.push(List {
            id: row.get(0)?,
            address: row.get(1)?,
            kind: row.get(2)?,
            members: u64::try_from(row.get::<_, i64>(3)?).unwrap_or(0),
        });
    }
    page(records, query)
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/migrate/src/state/page/lists/tests.rs"]
mod tests;
