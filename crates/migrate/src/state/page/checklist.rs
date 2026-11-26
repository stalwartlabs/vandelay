/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::time::Duration;

use rusqlite::Connection;
use time::OffsetDateTime;

use super::{Cell, Flags, PageError, Record, page};
use crate::flow::id::TableId;
use crate::flow::table::{Page, Row, TableQuery};
use crate::scheduler::{self, ChecklistRow};

impl Record for ChecklistRow {
    const TABLE: TableId = TableId::DomainChecklist;
    const FLAGS: Flags = Flags::NONE;
    type Cells<'a> = [Cell<'a>; 4];

    fn cells(&self) -> [Cell<'_>; 4] {
        [
            Cell::Text(&self.domain),
            Cell::Text(&self.address),
            self.last_delta.map_or(Cell::Absent, |at| {
                Cell::Number(u64::try_from(at.unix_timestamp()).unwrap_or(0))
            }),
            Cell::Code(self.status.name()),
        ]
    }

    fn flags(&self) -> Flags {
        Flags::NONE
    }

    fn into_row(self) -> Row {
        Row::from(self)
    }
}

pub fn domain_checklist(
    conn: &Connection,
    domain: Option<&str>,
    query: &TableQuery,
    now: OffsetDateTime,
    max_delta_age: Duration,
) -> Result<Page, PageError> {
    page(
        scheduler::domain_checklist(conn, domain, now, max_delta_age)?,
        query,
    )
}
