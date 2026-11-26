/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::HashMap;

use rusqlite::{Connection, Error as SqlError};

use super::{Cell, Flag, Flags, PageError, Record, page};
use crate::flow::id::TableId;
use crate::flow::msg::{Arg, Msg};
use crate::flow::table::{Page, Row, TableQuery};
use crate::flow::view::Datum;
use crate::jobs::JobState;
use crate::project::ProjectError;

const ACCOUNTS_PAGE: &str = "SELECT c.id, p.address, p.display_name, p.size, \
     json_extract(p.item_counts, '$.total'), p.password_scheme, \
     (SELECT group_concat(value, ', ') FROM json_each(p.login_forms)), \
     lower(c.target_address), c.state, p.disabled \
     FROM accounts c JOIN principals p ON p.id = c.principal ORDER BY c.id";
const ACCOUNT_CONFLICTS: &str = "SELECT lower(key), reason FROM conflicts \
     WHERE kind IN ('user', 'group', 'resource') ORDER BY id";

struct Account {
    id: i64,
    address: Box<str>,
    name: Option<Box<str>>,
    size: Option<u64>,
    items: Option<u64>,
    password: Option<Box<str>>,
    logins: Option<Box<str>>,
    conflict: Option<Box<str>>,
    state: JobState,
    state_code: Box<str>,
    disabled: bool,
}

impl Account {
    fn domain(&self) -> &str {
        self.address
            .rsplit_once('@')
            .map_or("", |(_, domain)| domain)
    }
}

fn text(value: Option<&str>) -> Cell<'_> {
    value.map_or(Cell::Absent, Cell::Text)
}

fn code(value: Option<&str>) -> Cell<'_> {
    value.map_or(Cell::Absent, Cell::Code)
}

fn number(value: Option<u64>) -> Cell<'static> {
    value.map_or(Cell::Absent, Cell::Number)
}

fn datum(value: Option<Box<str>>) -> Datum {
    value.map_or(Datum::Absent, Datum::Text)
}

impl Record for Account {
    const TABLE: TableId = TableId::Accounts;
    const FLAGS: Flags = Flags::ALL;
    type Cells<'a> = [Cell<'a>; 9];

    fn cells(&self) -> [Cell<'_>; 9] {
        [
            Cell::Text(&self.address),
            text(self.name.as_deref()),
            Cell::Text(self.domain()),
            number(self.size),
            number(self.items),
            code(self.password.as_deref()),
            text(self.logins.as_deref()),
            code(self.conflict.as_deref()),
            Cell::Code(self.state.name()),
        ]
    }

    fn flags(&self) -> Flags {
        Flags::NONE
            .with(
                Flag::Selected,
                !matches!(self.state, JobState::Discovered | JobState::Skipped { .. }),
            )
            .with(Flag::Disabled, self.disabled)
            .with(Flag::Empty, self.size == Some(0))
            .with(Flag::Conflict, self.conflict.is_some())
    }

    fn into_row(self) -> Row {
        let selected = self.flags().has(Flag::Selected);
        let domain = Datum::Text(self.domain().into());
        Row {
            id: self.id.cast_unsigned(),
            selected,
            cells: Box::new([
                Datum::Text(self.address),
                datum(self.name),
                domain,
                self.size.map_or(Datum::Absent, Datum::Bytes),
                self.items.map_or(Datum::Absent, Datum::Count),
                datum(self.password),
                datum(self.logins),
                datum(self.conflict),
                match self.disabled {
                    true => Datum::Msg {
                        msg: Msg::StateDisabledOnSource,
                        args: Box::new([Arg::Text(self.state_code)]),
                    },
                    false => Datum::Text(self.state_code),
                },
            ]),
        }
    }
}

fn conflicts(conn: &Connection) -> Result<HashMap<String, String>, ProjectError> {
    let mut select = conn.prepare_cached(ACCOUNT_CONFLICTS)?;
    let mut rows = select.query([])?;
    let mut conflicts = HashMap::new();
    while let Some(row) = rows.next()? {
        conflicts.entry(row.get(0)?).or_insert(row.get(1)?);
    }
    Ok(conflicts)
}

pub fn accounts(conn: &Connection, query: &TableQuery) -> Result<Page, PageError> {
    let conflicts = conflicts(conn)?;
    let mut select = conn.prepare_cached(ACCOUNTS_PAGE)?;
    let mut rows = select.query([])?;
    let mut records = Vec::new();
    while let Some(row) = rows.next()? {
        let state_code = row.get::<_, String>(8)?.into_boxed_str();
        let state = JobState::parse(&state_code).map_err(|_| ProjectError::StateMalformed {
            what: "accounts.state",
        })?;
        records.push(Account {
            id: row.get(0)?,
            address: row.get::<_, String>(1)?.into_boxed_str(),
            name: row.get::<_, Option<String>>(2)?.map(String::into_boxed_str),
            size: row
                .get::<_, Option<i64>>(3)?
                .and_then(|size| u64::try_from(size).ok()),
            items: row
                .get::<_, Option<i64>>(4)?
                .and_then(|items| u64::try_from(items).ok()),
            password: row.get::<_, Option<String>>(5)?.map(String::into_boxed_str),
            logins: row
                .get::<_, Option<String>>(6)?
                .filter(|logins| !logins.is_empty())
                .map(String::into_boxed_str),
            conflict: row
                .get_ref(7)?
                .as_str_or_null()
                .map_err(SqlError::from)?
                .and_then(|target| conflicts.get(target))
                .map(|reason| reason.as_str().into()),
            state,
            state_code,
            disabled: row.get(9)?,
        });
    }
    page(records, query)
}
