/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use rusqlite::{Connection, Row};
use serde::Serialize;
use time::OffsetDateTime;

use crate::jobs::{AccountId, Failure, Hold, JobState};
use crate::project::runner_file::RunnerInfo;
use crate::project::{ProjectDir, ProjectError};
use crate::runner::RunnerState;
use crate::state::StateStore;

const ACCOUNTS: &str = "SELECT a.id, p.address, a.state, a.hold, a.failure, \
     a.boundary_at FROM accounts a JOIN principals p ON p.id = a.principal ORDER BY a.id";
const DOMAINS: &str = "SELECT source, mx_confirmed_at FROM domains ORDER BY source";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StatusDoc {
    pub runner: Option<RunnerStatus>,
    pub accounts: Vec<AccountStatus>,
    pub domains: Vec<DomainStatus>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RunnerStatus {
    pub state: RunnerState,
    pub pid: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountStatus {
    pub id: AccountId,
    pub address: Box<str>,
    pub state: JobState,
    pub hold: Hold,
    pub failure: Option<Failure>,
    #[serde(with = "time::serde::rfc3339::option")]
    pub boundary_at: Option<OffsetDateTime>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DomainStatus {
    pub source: Box<str>,
    #[serde(with = "time::serde::rfc3339::option")]
    pub mx_confirmed_at: Option<OffsetDateTime>,
}

impl StatusDoc {
    pub fn read(dir: &ProjectDir) -> Result<StatusDoc, ProjectError> {
        let (conn, _) = StateStore::open_read_only(&dir.state())?;
        let runner = RunnerInfo::live_pid(dir)?.map(|pid| RunnerStatus {
            state: RunnerState::Running,
            pid,
        });
        Ok(StatusDoc {
            runner,
            accounts: read_all(&conn, ACCOUNTS, AccountStatus::from_row)?,
            domains: read_all(&conn, DOMAINS, DomainStatus::from_row)?,
        })
    }
}

impl AccountStatus {
    pub fn waits_for_operator(&self) -> bool {
        self.failure.is_some() || self.hold.paused || self.hold.decision.is_some()
    }

    fn from_row(row: &Row<'_>) -> Result<AccountStatus, ProjectError> {
        let state: String = row.get(2)?;
        let hold: String = row.get(3)?;
        let failure: Option<String> = row.get(4)?;
        Ok(AccountStatus {
            id: AccountId::new(row.get(0)?),
            address: row.get::<_, String>(1)?.into_boxed_str(),
            state: JobState::parse(&state).map_err(|_| malformed("accounts.state"))?,
            hold: serde_json::from_str(&hold).map_err(|_| malformed("accounts.hold"))?,
            failure: failure
                .map(|failure| serde_json::from_str(&failure))
                .transpose()
                .map_err(|_| malformed("accounts.failure"))?,
            boundary_at: time(row.get(5)?)?,
        })
    }
}

impl DomainStatus {
    fn from_row(row: &Row<'_>) -> Result<DomainStatus, ProjectError> {
        Ok(DomainStatus {
            source: row.get::<_, String>(0)?.into_boxed_str(),
            mx_confirmed_at: time(row.get(1)?)?,
        })
    }
}

fn read_all<T>(
    conn: &Connection,
    sql: &str,
    convert: fn(&Row<'_>) -> Result<T, ProjectError>,
) -> Result<Vec<T>, ProjectError> {
    let mut statement = conn.prepare(sql)?;
    let mut rows = statement.query([])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        out.push(convert(row)?);
    }
    Ok(out)
}

fn time(seconds: Option<i64>) -> Result<Option<OffsetDateTime>, ProjectError> {
    seconds
        .map(OffsetDateTime::from_unix_timestamp)
        .transpose()
        .map_err(|_| malformed("timestamp"))
}

fn malformed(what: &'static str) -> ProjectError {
    ProjectError::StateMalformed { what }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/flow/status/tests.rs"]
mod tests;
