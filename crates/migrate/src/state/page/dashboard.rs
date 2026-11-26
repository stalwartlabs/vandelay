/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::Write;

use rusqlite::{Connection, Error as SqlError};
use time::OffsetDateTime;

use super::{Cell, Flags, PageError, Record, page};
use crate::flow::event::ProgressView;
use crate::flow::id::TableId;
use crate::flow::msg::{Arg, Msg};
use crate::flow::table::{Page, Row, TableQuery};
use crate::flow::view::Datum;
use crate::flow::wire::PhaseView;
use crate::jobs::{AccountId, FailureKind, JobState};
use crate::project::ProjectError;
use crate::runner::view::Views;

macro_rules! listed {
    () => {
        "a.state <> 'discovered' AND NOT (a.state IN ('skipped.operator', 'skipped.disabled', \
         'skipped.empty') AND NOT EXISTS (SELECT 1 FROM transitions t WHERE t.account = a.id \
         AND t.from_state NOT IN ('discovered', 'selected', 'skipped.operator', 'skipped.disabled', \
         'skipped.empty')))"
    };
}

pub const DASHBOARD_LISTED: &str = concat!("SELECT count(*) FROM accounts a WHERE ", listed!());
const DASHBOARD_PAGE: &str = concat!(
    "SELECT a.id, a.target_address, a.state, a.last_delta_at, \
     json_extract(a.failure, '$.kind'), p.disabled FROM accounts a \
     JOIN principals p ON p.id = a.principal WHERE ",
    listed!(),
    " ORDER BY a.id"
);

struct DashboardRow {
    id: i64,
    address: Box<str>,
    state: JobState,
    disabled: bool,
    phase: Option<ShownPhase>,
    progress: Option<ProgressView>,
    last_delta: Option<i64>,
    failure: Option<FailureKind>,
}

struct ShownPhase {
    code: Box<str>,
    view: PhaseView,
}

impl ShownPhase {
    fn new(view: PhaseView) -> ShownPhase {
        let ty = view.ty.token();
        let name = view.phase.as_str();
        let mut code = String::with_capacity(ty.len() + 1 + name.len());
        let _ = write!(code, "{ty}.{name}");
        ShownPhase {
            code: code.into_boxed_str(),
            view,
        }
    }

    fn into_datum(self) -> Datum {
        let ty = self.view.ty.0.label();
        let name = self.view.phase.as_str();
        let mut text = self.code.into_string();
        text.clear();
        let _ = write!(text, "{ty}: {name}");
        Datum::Text(text.into_boxed_str())
    }
}

fn progress_datum(progress: ProgressView) -> Datum {
    match progress.total {
        Some(total) => Datum::Msg {
            msg: Msg::SummaryCopiedOf,
            args: Box::new([Arg::Count(progress.done), Arg::Count(total)]),
        },
        None => Datum::Count(progress.done),
    }
}

impl Record for DashboardRow {
    const TABLE: TableId = TableId::Dashboard;
    const FLAGS: Flags = Flags::NONE;
    type Cells<'a> = [Cell<'a>; 6];

    fn cells(&self) -> [Cell<'_>; 6] {
        [
            Cell::Text(&self.address),
            Cell::Code(self.state.name()),
            self.phase
                .as_ref()
                .map_or(Cell::Absent, |phase| Cell::Code(&phase.code)),
            self.progress
                .map_or(Cell::Absent, |progress| Cell::Number(progress.done)),
            self.last_delta
                .and_then(|at| u64::try_from(at).ok())
                .map_or(Cell::Absent, Cell::Number),
            self.failure
                .map_or(Cell::Absent, |failure| Cell::Code(failure.as_str())),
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
                match self.disabled {
                    true => Datum::Msg {
                        msg: Msg::StateDisabledOnSource,
                        args: Box::new([Arg::Msg(self.state.label())]),
                    },
                    false => Datum::Msg {
                        msg: self.state.label(),
                        args: Box::default(),
                    },
                },
                self.phase.map_or(Datum::Absent, ShownPhase::into_datum),
                self.progress.map_or(Datum::Absent, progress_datum),
                self.last_delta
                    .and_then(|at| OffsetDateTime::from_unix_timestamp(at).ok())
                    .map_or(Datum::Absent, Datum::Time),
                self.failure.map_or(Datum::Absent, |failure| {
                    Datum::Text(failure.as_str().into())
                }),
            ]),
        }
    }
}

pub fn dashboard(
    conn: &Connection,
    query: &TableQuery,
    live: Option<&Views>,
) -> Result<Page, PageError> {
    let mut select = conn.prepare_cached(DASHBOARD_PAGE)?;
    let mut rows = select.query([])?;
    let mut records = Vec::new();
    while let Some(row) = rows.next()? {
        let id: i64 = row.get(0)?;
        let state = JobState::parse(&row.get::<_, String>(2)?).map_err(|_| {
            ProjectError::StateMalformed {
                what: "accounts.state",
            }
        })?;
        let view = live.and_then(|views| views.get(AccountId::new(id)));
        records.push(DashboardRow {
            id,
            address: row.get::<_, String>(1)?.into_boxed_str(),
            state,
            disabled: row.get(5)?,
            phase: view.and_then(|view| view.phase).map(ShownPhase::new),
            progress: view.and_then(|view| view.progress),
            last_delta: row.get(3)?,
            failure: row
                .get_ref(4)?
                .as_str_or_null()
                .map_err(SqlError::from)?
                .map(|kind| {
                    FailureKind::parse(kind).ok_or(ProjectError::StateMalformed {
                        what: "accounts.failure",
                    })
                })
                .transpose()?,
        });
    }
    page(records, query)
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/migrate/src/state/page/dashboard/tests.rs"]
mod tests;
