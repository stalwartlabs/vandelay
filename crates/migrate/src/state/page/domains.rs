/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::HashSet;

use rusqlite::Connection;
use vandelay_stalwart::provision::desired::DomainName;

use super::{Cell, Flags, PageError, Record, page};
use crate::flow::id::TableId;
use crate::flow::table::{Page, Row, TableQuery};
use crate::flow::view::Datum;
use crate::jobs::JobState;
use crate::plan::{DkimAction, Plan, Scope};
use crate::scheduler::{AliasScan, account_in, provision_snapshot};

const DOMAINS_PAGE: &str = concat!(
    "SELECT d.id, d.source, d.target, d.state, (SELECT count(*) FROM accounts c \
     JOIN principals p ON p.id = c.principal WHERE c.state != ?1 AND c.state NOT LIKE ?2 AND ",
    account_in!("d"),
    ") FROM domains d ORDER BY d.id"
);
const TARGET_ONLY_PAGE: &str = "SELECT name, sum(n) FROM (\
     SELECT lower(substr(target_address, instr(target_address, '@') + 1)) AS name, 1 AS n \
     FROM accounts WHERE state != ?1 AND state NOT LIKE ?2 \
     UNION ALL SELECT lower(key), 0 FROM provisioned WHERE kind = 'domain') \
     WHERE name NOT IN (SELECT lower(source) FROM domains) GROUP BY name ORDER BY name";
const SKIPPED: &str = "skipped.%";
const TARGET_ONLY: &str = "targetOnly";

struct Domain {
    id: i64,
    source: Box<str>,
    target: Box<str>,
    accounts: u64,
    dkim: Option<Box<str>>,
    state: Box<str>,
}

impl Record for Domain {
    const TABLE: TableId = TableId::Domains;
    const FLAGS: Flags = Flags::NONE;
    type Cells<'a> = [Cell<'a>; 5];

    fn cells(&self) -> [Cell<'_>; 5] {
        [
            Cell::Text(&self.source),
            Cell::Text(&self.target),
            Cell::Number(self.accounts),
            self.dkim.as_deref().map_or(Cell::Absent, Cell::Code),
            Cell::Code(&self.state),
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
                Datum::Text(self.source),
                Datum::Text(self.target),
                Datum::Count(self.accounts),
                self.dkim.map_or(Datum::Absent, Datum::Text),
                Datum::Text(self.state),
            ]),
        }
    }
}

pub fn domains(conn: &Connection, query: &TableQuery, plan: &Plan) -> Result<Page, PageError> {
    let tx = conn.unchecked_transaction()?;
    let mut select = tx.prepare_cached(DOMAINS_PAGE)?;
    let mut rows = select.query((JobState::Discovered.name(), SKIPPED))?;
    let mut records = Vec::new();
    let mut last = 0;
    while let Some(row) = rows.next()? {
        let source: Box<str> = row.get(1)?;
        let dkim = DomainName::parse(&source).ok().map(|name| {
            plan.provisioning
                .dkim_action(plan.scope, &name)
                .to_string()
                .into_boxed_str()
        });
        last = row.get(0)?;
        records.push(Domain {
            id: last,
            target: row.get(2)?,
            state: row.get(3)?,
            accounts: u64::try_from(row.get::<_, i64>(4)?).unwrap_or(0),
            dkim,
            source,
        });
    }
    drop(rows);
    drop(select);
    let snapshot = if plan.scope == Scope::Server && plan.provisioning.aliases {
        let mut snapshot = provision_snapshot(&tx, plan)?;
        snapshot.take_alias_domain_targets(&plan.provisioning, plan.scope, AliasScan::Accounts);
        Some(snapshot)
    } else {
        None
    };
    let covered: HashSet<&DomainName> = snapshot.as_ref().map_or_else(HashSet::new, |snapshot| {
        snapshot.covered_alias_domains(&plan.provisioning, plan.scope)
    });
    let mut select = tx.prepare_cached(TARGET_ONLY_PAGE)?;
    let mut rows = select.query((JobState::Discovered.name(), SKIPPED))?;
    while let Some(row) = rows.next()? {
        let name: Box<str> = row.get(0)?;
        let domain = DomainName::parse(&name).ok();
        if domain
            .as_ref()
            .is_some_and(|domain| covered.contains(domain))
        {
            continue;
        }
        let dkim = domain.map(|domain| {
            match plan.provisioning.dkim_action(plan.scope, &domain) {
                DkimAction::Skip => DkimAction::Skip,
                DkimAction::Import | DkimAction::Generate => DkimAction::Generate,
            }
            .to_string()
            .into_boxed_str()
        });
        last += 1;
        records.push(Domain {
            id: last,
            target: name.clone(),
            source: name,
            accounts: u64::try_from(row.get::<_, i64>(1)?).unwrap_or(0),
            dkim,
            state: TARGET_ONLY.into(),
        });
    }
    page(records, query)
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/migrate/src/state/page/domains/tests.rs"]
mod tests;
