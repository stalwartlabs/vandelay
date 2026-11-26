/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use rusqlite::Connection;
use time::OffsetDateTime;

use super::{Cell, Flags, PageError, Record, page};
use crate::flow::id::TableId;
use crate::flow::table::{Page, Row, TableQuery};
use crate::flow::view::Datum;
use crate::jobs::{Decision, Hold, JobState};
use crate::project::ProjectError;

const SWITCH_PAGE: &str = "SELECT c.id, c.target_address, c.state, c.hold, s.flow || '.' || s.step, s.at, \
     coalesce((SELECT min(x.at) FROM switch_steps x WHERE x.account_id = c.id AND x.run = s.run \
     AND x.at >= c.switch_started_at), r.first) FROM (SELECT account_id, max(id) AS last FROM switch_steps GROUP BY account_id) m \
     JOIN accounts c ON c.id = m.account_id JOIN switch_steps s ON s.id = m.last \
     JOIN (SELECT account_id, run, min(at) AS first FROM switch_steps GROUP BY account_id, run) r \
     ON r.account_id = m.account_id AND r.run = s.run ORDER BY c.id";

struct SwitchRow {
    id: i64,
    address: Box<str>,
    step: Box<str>,
    window: u64,
    hold: Option<&'static str>,
    decision: Option<&'static str>,
}

impl Hold {
    const fn code(self, state: JobState, now: OffsetDateTime) -> Option<&'static str> {
        if state.holds_logins() {
            Some("logins")
        } else if self.paused {
            Some("paused")
        } else if self.source_gone {
            Some("sourceGone")
        } else if let Some(suspended) = self.suspended
            && suspended.until.unix_timestamp() > now.unix_timestamp()
        {
            Some("suspended")
        } else {
            None
        }
    }
}

impl Decision {
    const fn code(self) -> &'static str {
        match self {
            Decision::PartialExport { .. } => "partialExport",
            Decision::StepFailed => "stepFailed",
            Decision::VerifyFailed => "verifyFailed",
        }
    }
}

fn code(value: Option<&str>) -> Cell<'_> {
    value.map_or(Cell::Absent, Cell::Code)
}

fn datum(value: Option<&str>) -> Datum {
    value.map_or(Datum::Absent, |code| Datum::Text(code.into()))
}

impl Record for SwitchRow {
    const TABLE: TableId = TableId::Switch;
    const FLAGS: Flags = Flags::NONE;
    type Cells<'a> = [Cell<'a>; 5];

    fn cells(&self) -> [Cell<'_>; 5] {
        [
            Cell::Text(&self.address),
            Cell::Code(&self.step),
            Cell::Number(self.window),
            code(self.hold),
            code(self.decision),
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
                Datum::Text(self.step),
                Datum::Seconds(self.window),
                datum(self.hold),
                datum(self.decision),
            ]),
        }
    }
}

pub fn switch(
    conn: &Connection,
    query: &TableQuery,
    now: OffsetDateTime,
) -> Result<Page, PageError> {
    let mut select = conn.prepare_cached(SWITCH_PAGE)?;
    let mut rows = select.query([])?;
    let mut records = Vec::new();
    while let Some(row) = rows.next()? {
        let state = JobState::parse(&row.get::<_, String>(2)?).map_err(|_| {
            ProjectError::StateMalformed {
                what: "accounts.state",
            }
        })?;
        let hold: Hold = serde_json::from_str(&row.get::<_, String>(3)?).map_err(|_| {
            ProjectError::StateMalformed {
                what: "accounts.hold",
            }
        })?;
        let last: i64 = row.get(5)?;
        let first: i64 = row.get(6)?;
        let end = if state.is_switching() {
            now.unix_timestamp()
        } else {
            last
        };
        records.push(SwitchRow {
            id: row.get(0)?,
            address: row.get::<_, String>(1)?.into_boxed_str(),
            step: row.get::<_, String>(4)?.into_boxed_str(),
            window: u64::try_from(end.saturating_sub(first)).unwrap_or(0),
            hold: hold.code(state, now),
            decision: hold.decision.map(Decision::code),
        });
    }
    page(records, query)
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/migrate/src/state/page/switch/tests.rs"]
mod tests;
