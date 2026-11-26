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

const LOSSES_PAGE: &str = "SELECT l.id, c.target_address, l.category, l.detail \
     FROM losses l LEFT JOIN accounts c ON c.id = l.account ORDER BY l.id";

struct Loss {
    id: i64,
    address: Option<Box<str>>,
    kind: Box<str>,
    detail: Box<str>,
}

impl Record for Loss {
    const TABLE: TableId = TableId::Losses;
    const FLAGS: Flags = Flags::NONE;
    type Cells<'a> = [Cell<'a>; 3];

    fn cells(&self) -> [Cell<'_>; 3] {
        [
            self.address.as_deref().map_or(Cell::Absent, Cell::Text),
            Cell::Code(&self.kind),
            Cell::Text(&self.detail),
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
                self.address.map_or(Datum::Absent, Datum::Text),
                Datum::Text(self.kind),
                Datum::Text(self.detail),
            ]),
        }
    }
}

pub fn losses(conn: &Connection, query: &TableQuery) -> Result<Page, PageError> {
    let mut select = conn.prepare_cached(LOSSES_PAGE)?;
    let mut rows = select.query([])?;
    let mut records = Vec::new();
    while let Some(row) = rows.next()? {
        records.push(Loss {
            id: row.get(0)?,
            address: row.get::<_, Option<String>>(1)?.map(String::into_boxed_str),
            kind: row.get::<_, String>(2)?.into_boxed_str(),
            detail: row.get::<_, String>(3)?.into_boxed_str(),
        });
    }
    page(records, query)
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/migrate/src/state/page/losses/tests.rs"]
mod tests;
