/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use rusqlite::{Connection, Error as SqlError};
use vandelay_connect::detect::Confidence;
use vandelay_engine::net::http::LoggedUrl;

use super::{Cell, Flags, PageError, Record, page};
use crate::flow::fields::FieldId;
use crate::flow::id::TableId;
use crate::flow::msg::{Arg, Msg};
use crate::flow::table::{Page, Row, TableQuery};
use crate::flow::value::Value;
use crate::flow::view::Datum;

const DETECTIONS_PAGE: &str =
    "SELECT id, key, value, origin, confidence FROM detections ORDER BY id";

struct Detection {
    id: i64,
    probe: Box<str>,
    field: Msg,
    value: Box<str>,
    confidence: Option<Confidence>,
}

impl Record for Detection {
    const TABLE: TableId = TableId::Detections;
    const FLAGS: Flags = Flags::NONE;
    type Cells<'a> = [Cell<'a>; 3];

    fn cells(&self) -> [Cell<'_>; 3] {
        [
            Cell::Text(&self.probe),
            Cell::Text(&self.value),
            self.confidence
                .map_or(Cell::Absent, |confidence| Cell::Code(code(confidence))),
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
                Datum::Text(self.probe),
                Datum::Msg {
                    msg: Msg::DetectionResult,
                    args: Box::new([Arg::Msg(self.field), Arg::Text(self.value)]),
                },
                self.confidence
                    .map_or(Datum::Absent, |confidence| Datum::Msg {
                        msg: confidence.into(),
                        args: Box::default(),
                    }),
            ]),
        }
    }
}

pub fn detections(conn: &Connection, query: &TableQuery) -> Result<Page, PageError> {
    let mut select = conn.prepare_cached(DETECTIONS_PAGE)?;
    let mut rows = select.query([])?;
    let mut records = Vec::new();
    while let Some(row) = rows.next()? {
        let key = row.get_ref(1)?.as_str().map_err(SqlError::from)?;
        let Some(field) = FieldId::from_key(key.as_bytes()) else {
            continue;
        };
        let value = match serde_json::from_str::<Value>(
            row.get_ref(2)?.as_str().map_err(SqlError::from)?,
        ) {
            Ok(Value::Text(text) | Value::Choice(text)) => {
                LoggedUrl(&text).to_string().into_boxed_str()
            }
            _ => continue,
        };
        records.push(Detection {
            id: row.get(0)?,
            probe: row.get(3)?,
            field: field.spec().label,
            value,
            confidence: usize::try_from(row.get::<_, i64>(4)?)
                .ok()
                .and_then(|rank| Confidence::ALL.get(rank))
                .copied(),
        });
    }
    page(records, query)
}

const fn code(confidence: Confidence) -> &'static str {
    match confidence {
        Confidence::Low => "low",
        Confidence::Medium => "medium",
        Confidence::High => "high",
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/migrate/src/state/page/detections/tests.rs"]
mod tests;
