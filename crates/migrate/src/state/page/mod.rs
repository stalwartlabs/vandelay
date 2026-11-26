/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

mod accounts;
mod checklist;
mod conflicts;
mod dashboard;
mod detections;
mod domains;
pub mod filter;
mod lists;
mod losses;
mod switch;
mod verify;

use std::cmp::Ordering;

use rusqlite::Connection;
use time::OffsetDateTime;

use crate::flow::id::TableId;
use crate::flow::table::{Page, Row, SortDir, TableQuery};
use crate::plan::Plan;
use crate::project::ProjectError;
use crate::runner::view::Views;

pub use self::accounts::accounts;
pub use self::checklist::domain_checklist;
pub use self::conflicts::conflicts;
pub use self::dashboard::{DASHBOARD_LISTED, dashboard};
pub use self::detections::detections;
pub use self::domains::domains;
pub use self::filter::{Cell, Filter, FilterError, FilterRefusal, Flag, Flags};
pub use self::lists::lists;
pub use self::losses::losses;
pub use self::switch::switch;
pub use self::verify::verify;

#[derive(Debug, thiserror::Error)]
pub enum PageError {
    #[error(transparent)]
    Filter(#[from] FilterError),
    #[error("column {column} of the {table} table cannot be sorted")]
    Sort { table: TableId, column: u8 },
    #[error(transparent)]
    State(#[from] ProjectError),
}

impl From<rusqlite::Error> for PageError {
    fn from(error: rusqlite::Error) -> PageError {
        PageError::State(ProjectError::State(error))
    }
}

pub fn read(
    conn: &Connection,
    plan: &Plan,
    table: TableId,
    query: &TableQuery,
    live: Option<&Views>,
) -> Option<Result<Page, PageError>> {
    Some(match table {
        TableId::Accounts => accounts(conn, query),
        TableId::DomainChecklist => domain_checklist(
            conn,
            None,
            query,
            OffsetDateTime::now_utc(),
            plan.cutover.max_delta_age.duration(),
        ),
        TableId::Dashboard => dashboard(conn, query, live),
        TableId::Switch => switch(conn, query, OffsetDateTime::now_utc()),
        TableId::Verify => verify(conn, query),
        TableId::Losses => losses(conn, query),
        TableId::Domains => domains(conn, query, plan),
        TableId::Lists => lists(conn, query),
        TableId::Conflicts => conflicts(conn, query),
        TableId::Detections => detections(conn, query),
        TableId::Preflight => return None,
    })
}

trait Record {
    const TABLE: TableId;
    const FLAGS: Flags;
    type Cells<'a>: AsRef<[Cell<'a>]>
    where
        Self: 'a;

    fn cells(&self) -> Self::Cells<'_>;
    fn flags(&self) -> Flags;
    fn into_row(self) -> Row;
}

fn page<R: Record>(mut records: Vec<R>, query: &TableQuery) -> Result<Page, PageError> {
    let columns = R::TABLE.columns();
    if let Some(text) = query.filter.as_deref() {
        let filter = Filter::parse(text, columns, R::FLAGS)?;
        if !filter.is_empty() {
            records.retain(|record| filter.matches(record.cells().as_ref(), record.flags()));
        }
    }
    if let Some(sort) = query.sort {
        let column = usize::from(sort.column);
        if !columns.get(column).is_some_and(|spec| spec.sortable) {
            return Err(PageError::Sort {
                table: R::TABLE,
                column: sort.column,
            });
        }
        records.sort_by(|a, b| {
            let order = order(
                a.cells().as_ref().get(column),
                b.cells().as_ref().get(column),
            );
            match sort.dir {
                SortDir::Asc => order,
                SortDir::Desc => order.reverse(),
            }
        });
    }
    let total = u64::try_from(records.len()).unwrap_or(u64::MAX);
    let (offset, rows) = match query.page.map(|page| page.clamped()) {
        None => (0, records.into_iter().map(R::into_row).collect()),
        Some(page) => (
            page.offset,
            records
                .into_iter()
                .skip(usize::try_from(page.offset).unwrap_or(usize::MAX))
                .take(usize::from(page.size))
                .map(R::into_row)
                .collect(),
        ),
    };
    Ok(Page {
        table: R::TABLE,
        total,
        offset,
        rows,
    })
}

fn order(a: Option<&Cell<'_>>, b: Option<&Cell<'_>>) -> Ordering {
    match (a, b) {
        (Some(Cell::Text(a) | Cell::Code(a)), Some(Cell::Text(b) | Cell::Code(b))) => a
            .chars()
            .flat_map(char::to_lowercase)
            .cmp(b.chars().flat_map(char::to_lowercase)),
        (Some(Cell::Number(a)), Some(Cell::Number(b))) => a.cmp(b),
        (None | Some(Cell::Absent), None | Some(Cell::Absent)) => Ordering::Equal,
        (None | Some(Cell::Absent), _) => Ordering::Greater,
        (_, None | Some(Cell::Absent)) => Ordering::Less,
        (Some(Cell::Number(_)), Some(_)) => Ordering::Less,
        (Some(_), Some(Cell::Number(_))) => Ordering::Greater,
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/migrate/src/state/page/tests.rs"]
mod tests;
