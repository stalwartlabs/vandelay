/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::slice;

use rusqlite::Connection;
use rusqlite::types::ValueRef;

use super::{Cell, Flags, PageError, Record, page};
use crate::flow::id::TableId;
use crate::flow::msg::{Arg, Locale, Msg};
use crate::flow::table::{Page, Row, TableQuery};
use crate::flow::view::Datum;
use crate::jobs::{
    CheckFailure, CheckFailures, CheckNames, NotChecked, TypeIssues, Verdict as JobVerdict,
    VerifyRow,
};

const VERIFY_PAGE: &str = "SELECT c.id, c.target_address, a.verdict, a.error_text, \
     CASE WHEN json_valid(a.summary) THEN coalesce(json_extract(a.summary, '$.importIncomplete'), 0) \
     ELSE 0 END, \
     CASE WHEN json_valid(a.summary) THEN coalesce(json_extract(a.summary, '$.catchUpMissed'), 0) \
     ELSE 0 END, \
     CASE WHEN json_valid(a.summary) THEN CASE WHEN json_type(a.summary, '$.failedChecks') = 'array' \
     THEN json_extract(a.summary, '$.failedChecks') END END, \
     CASE WHEN json_valid(a.summary) THEN CASE WHEN json_type(a.summary, '$.notChecked') = 'array' \
     THEN json_extract(a.summary, '$.notChecked') END END, \
     CASE WHEN json_valid(a.summary) THEN CASE WHEN json_type(a.summary, '$.types') = 'array' \
     THEN json_extract(a.summary, '$.types') END END, p.disabled, \
     CASE WHEN json_valid(a.summary) THEN CASE WHEN json_type(a.summary, '$.losses') = 'integer' \
     THEN json_extract(a.summary, '$.losses') END END \
     FROM (SELECT t.account_id AS account, max(x.id) AS attempt FROM attempts x \
     JOIN tasks t ON t.id = x.task_id WHERE x.verdict IS NOT NULL AND t.account_id IS NOT NULL \
     GROUP BY t.account_id) v JOIN accounts c ON c.id = v.account \
     JOIN attempts a ON a.id = v.attempt JOIN principals p ON p.id = c.principal ORDER BY c.id";

enum Detail {
    Error(Box<str>),
    Note(Msg),
    Listed { msg: Msg, arg: Arg, text: Box<str> },
}

impl Detail {
    fn listed(msg: Msg, list: String) -> Detail {
        Detail::with_arg(msg, Arg::Text(list.into_boxed_str()))
    }

    fn with_arg(msg: Msg, arg: Arg) -> Detail {
        let mut text = String::new();
        msg.append(Locale::En, slice::from_ref(&arg), &mut text);
        Detail::Listed {
            msg,
            arg,
            text: text.into_boxed_str(),
        }
    }

    fn failed_checks(json: Option<String>) -> Option<Detail> {
        let failed: Vec<CheckFailure> = serde_json::from_str(&json?).ok()?;
        (!failed.is_empty())
            .then(|| Detail::listed(Msg::VerifyChecksFailed, CheckFailures(&failed).to_string()))
    }

    fn type_issues(json: Option<String>) -> Option<Detail> {
        let types: Vec<VerifyRow> = serde_json::from_str(&json?).ok()?;
        types
            .iter()
            .any(VerifyRow::has_issue)
            .then(|| Detail::listed(Msg::VerifyTypeIssues, TypeIssues(&types).to_string()))
    }

    fn not_checked(json: Option<String>) -> Option<Detail> {
        let names: Vec<NotChecked> = serde_json::from_str(&json?).ok()?;
        (!names.is_empty())
            .then(|| Detail::listed(Msg::VerifyNotChecked, CheckNames(&names).to_string()))
    }
}

struct Verdict {
    id: i64,
    address: Box<str>,
    verdict: VerdictName,
    detail: Option<Detail>,
}

struct VerdictName {
    name: Box<str>,
    disabled: bool,
}

impl VerdictName {
    fn into_datum(self) -> Datum {
        match (JobVerdict::parse(&self.name), self.disabled) {
            (Some(verdict), false) => Datum::Msg {
                msg: verdict.label(),
                args: Box::default(),
            },
            (Some(verdict), true) => Datum::Msg {
                msg: Msg::StateDisabledOnSource,
                args: Box::new([Arg::Msg(verdict.label())]),
            },
            (None, _) => Datum::Text(self.name),
        }
    }
}

impl Record for Verdict {
    const TABLE: TableId = TableId::Verify;
    const FLAGS: Flags = Flags::NONE;
    type Cells<'a> = [Cell<'a>; 3];

    fn cells(&self) -> [Cell<'_>; 3] {
        [
            Cell::Text(&self.address),
            Cell::Code(&self.verdict.name),
            match &self.detail {
                Some(Detail::Error(text)) => Cell::Text(text),
                Some(Detail::Note(msg)) => Cell::Text(msg.text(Locale::En)),
                Some(Detail::Listed { text, .. }) => Cell::Text(text),
                None => Cell::Absent,
            },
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
                self.verdict.into_datum(),
                match self.detail {
                    Some(Detail::Error(text)) => Datum::Text(text),
                    Some(Detail::Note(msg)) => Datum::Msg {
                        msg,
                        args: Box::default(),
                    },
                    Some(Detail::Listed { msg, arg, .. }) => Datum::Msg {
                        msg,
                        args: Box::new([arg]),
                    },
                    None => Datum::Absent,
                },
            ]),
        }
    }
}

pub fn verify(conn: &Connection, query: &TableQuery) -> Result<Page, PageError> {
    let mut select = conn.prepare_cached(VERIFY_PAGE)?;
    let mut rows = select.query([])?;
    let mut records = Vec::new();
    while let Some(row) = rows.next()? {
        let detail = match row.get::<_, Option<String>>(3)? {
            Some(text) => Some(Detail::Error(text.into_boxed_str())),
            None => match Detail::failed_checks(row.get(6)?) {
                Some(failed) => Some(failed),
                None if row.get::<_, bool>(4)? => Some(Detail::Note(Msg::VerifyImportIncomplete)),
                None if row.get::<_, bool>(5)? => Some(Detail::Note(Msg::VerifyCatchUpMissed)),
                None => match Detail::type_issues(row.get(8)?) {
                    Some(issues) => Some(issues),
                    None => match row.get_ref(10)? {
                        ValueRef::Integer(losses @ 1..) => Some(Detail::with_arg(
                            Msg::VerifyLosses,
                            Arg::Count(losses.unsigned_abs()),
                        )),
                        _ => Detail::not_checked(row.get(7)?),
                    },
                },
            },
        };
        records.push(Verdict {
            id: row.get(0)?,
            address: row.get::<_, String>(1)?.into_boxed_str(),
            verdict: VerdictName {
                name: row.get::<_, String>(2)?.into_boxed_str(),
                disabled: row.get(9)?,
            },
            detail,
        });
    }
    page(records, query)
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/migrate/src/state/page/verify/tests.rs"]
mod tests;
