/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::{BTreeMap, HashMap};

use rusqlite::{Connection, Row};
use serde::Serialize;
use serde_json::Value;
use time::OffsetDateTime;

use super::{PasswordKind, at, json, malformed, password_kinds, text, time};
use crate::flow::msg::{Locale, Msg};
use crate::jobs::{CopyPhase, CopySummary, Failure, Hold, JobState, TaskKind};
use crate::plan::{CutoverMode, Plan, Scope};
use crate::project::ProjectError;
use crate::scheduler::{decode_failure, project_id};

pub const REPORT_FORMAT: u32 = 1;

const ACCOUNTS: &str = "SELECT c.id, p.address, c.target_address, p.kind, p.disabled, c.state, \
     c.failure, c.hold, c.switch_started_at, c.boundary_at, c.last_import_at, \
     c.last_delta_at FROM accounts c JOIN principals p ON p.id = c.principal ORDER BY c.id";
const COPIES: &str = "SELECT t.account_id, a.summary FROM attempts a JOIN tasks t ON t.id = a.task_id \
     WHERE t.account_id IS NOT NULL AND a.summary IS NOT NULL AND a.outcome IN ('ok', 'partial') \
     AND json_extract(t.kind, '$.type') IN ('archive', 'export', 'catchUp') ORDER BY a.id DESC";
const FAILED_TASKS: &str = "SELECT t.account_id, t.kind, a.error_kind, a.error_text FROM tasks t \
     LEFT JOIN attempts a ON a.id = (SELECT max(id) FROM attempts WHERE task_id = t.id) \
     WHERE t.status = 'failed' AND t.account_id IS NOT NULL ORDER BY t.id";
const VERDICTS: &str = "SELECT t.account_id, a.verdict, a.ended_at, a.summary FROM attempts a \
     JOIN tasks t ON t.id = a.task_id WHERE t.account_id IS NOT NULL AND a.verdict IS NOT NULL \
     ORDER BY a.id DESC";
const LOSSES: &str = "SELECT account, category, detail, at FROM losses ORDER BY id";
const CONFLICTS: &str = "SELECT kind, key, reason, detail, at FROM conflicts ORDER BY id";

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Report {
    pub format: u32,
    pub project: Box<str>,
    #[serde(with = "time::serde::rfc3339")]
    pub generated_at: OffsetDateTime,
    pub vandelay: &'static str,
    pub scope: Scope,
    pub cutover: CutoverMode,
    pub accounts_by_state: BTreeMap<&'static str, u64>,
    pub accounts: Vec<AccountReport>,
    pub losses: Vec<LossRow>,
    pub conflicts: Vec<ConflictRow>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AccountReport {
    pub address: Box<str>,
    pub target: Box<str>,
    pub kind: Box<str>,
    pub disabled: bool,
    pub state: JobState,
    pub failure: Option<Failure>,
    pub hold: Hold,
    pub password: Option<PasswordKind>,
    pub times: Times,
    pub import: Option<CopyPhase>,
    pub export: Option<CopyPhase>,
    pub failed_tasks: Vec<FailedTask>,
    pub verify: Option<VerifyRecord>,
    pub losses: Vec<LossRow>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Times {
    #[serde(with = "time::serde::rfc3339::option")]
    pub switch_started_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339::option")]
    pub boundary_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339::option")]
    pub last_import_at: Option<OffsetDateTime>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_import_note: Option<&'static str>,
    #[serde(with = "time::serde::rfc3339::option")]
    pub last_delta_at: Option<OffsetDateTime>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FailedTask {
    pub kind: TaskKind,
    pub error_kind: Option<Box<str>>,
    pub error_text: Option<Box<str>>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct VerifyRecord {
    pub verdict: Box<str>,
    #[serde(with = "time::serde::rfc3339::option")]
    pub at: Option<OffsetDateTime>,
    pub detail: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<&'static str>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LossRow {
    pub category: Box<str>,
    pub detail: Box<str>,
    #[serde(with = "time::serde::rfc3339")]
    pub at: OffsetDateTime,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ConflictRow {
    pub kind: Box<str>,
    pub key: Box<str>,
    pub reason: Box<str>,
    pub detail: Option<Box<str>>,
    #[serde(with = "time::serde::rfc3339")]
    pub at: OffsetDateTime,
}

impl Report {
    pub fn read(
        conn: &Connection,
        plan: &Plan,
        now: OffsetDateTime,
    ) -> Result<Report, ProjectError> {
        let tx = conn.unchecked_transaction()?;
        let passwords = password_kinds(&tx)?;
        let mut index = HashMap::new();
        let mut accounts = Vec::new();
        let mut accounts_by_state = BTreeMap::new();
        {
            let mut select = tx.prepare_cached(ACCOUNTS)?;
            let mut rows = select.query([])?;
            while let Some(row) = rows.next()? {
                let account = AccountReport::from_row(row, &passwords)?;
                *accounts_by_state.entry(account.state.name()).or_insert(0) += 1;
                index.insert(row.get::<_, i64>(0)?, accounts.len());
                accounts.push(account);
            }
        }
        read_copies(&tx, &index, &mut accounts)?;
        for account in &mut accounts {
            if account.import.is_some() && account.times.last_import_at.is_none() {
                account.times.last_import_note = Some(Msg::ReportLastImportBlank.text(Locale::En));
            }
        }
        read_failed_tasks(&tx, &index, &mut accounts)?;
        read_verdicts(&tx, &index, &mut accounts)?;
        let losses = read_losses(&tx, &index, &mut accounts)?;
        let conflicts = read_conflicts(&tx)?;
        Ok(Report {
            format: REPORT_FORMAT,
            project: project_id(&tx)?,
            generated_at: now,
            vandelay: env!("CARGO_PKG_VERSION"),
            scope: plan.scope,
            cutover: plan.cutover.mode,
            accounts_by_state,
            accounts,
            losses,
            conflicts,
        })
    }

    pub fn write_json(&self, out: &mut Vec<u8>) -> Result<(), ProjectError> {
        serde_json::to_writer_pretty(out, self).map_err(|_| malformed("report"))
    }
}

impl AccountReport {
    fn from_row(
        row: &Row<'_>,
        passwords: &HashMap<Box<str>, PasswordKind>,
    ) -> Result<AccountReport, ProjectError> {
        let target: String = row.get(2)?;
        let state = JobState::parse(text(row, 5, "accounts.state")?)
            .map_err(|_| malformed("accounts.state"))?;
        Ok(AccountReport {
            address: row.get::<_, String>(1)?.into_boxed_str(),
            password: passwords.get(target.to_lowercase().as_str()).copied(),
            target: target.into_boxed_str(),
            kind: row.get::<_, String>(3)?.into_boxed_str(),
            disabled: row.get(4)?,
            state,
            failure: decode_failure(row.get::<_, Option<String>>(6)?.as_deref())?,
            hold: json(row, 7, "accounts.hold")?,
            times: Times {
                switch_started_at: time(row.get(8)?, "accounts.switch_started_at")?,
                boundary_at: time(row.get(9)?, "accounts.boundary_at")?,
                last_import_at: time(row.get(10)?, "accounts.last_import_at")?,
                last_import_note: None,
                last_delta_at: time(row.get(11)?, "accounts.last_delta_at")?,
            },
            import: None,
            export: None,
            failed_tasks: Vec::new(),
            verify: None,
            losses: Vec::new(),
        })
    }
}

fn account_of<'a>(
    row: &Row<'_>,
    index: &HashMap<i64, usize>,
    accounts: &'a mut [AccountReport],
) -> Result<Option<&'a mut AccountReport>, ProjectError> {
    let Some(id) = row.get::<_, Option<i64>>(0)? else {
        return Ok(None);
    };
    Ok(index.get(&id).and_then(|&at| accounts.get_mut(at)))
}

fn read_copies(
    conn: &Connection,
    index: &HashMap<i64, usize>,
    accounts: &mut [AccountReport],
) -> Result<(), ProjectError> {
    let mut select = conn.prepare_cached(COPIES)?;
    let mut rows = select.query([])?;
    while let Some(row) = rows.next()? {
        let Some(account) = account_of(row, index, accounts)? else {
            continue;
        };
        if account.import.is_some() && account.export.is_some() {
            continue;
        }
        let summary: CopySummary = json(row, 1, "attempts.summary")?;
        if account.import.is_none() {
            account.import = summary.import;
        }
        if account.export.is_none() {
            account.export = summary.export;
        }
    }
    Ok(())
}

fn read_failed_tasks(
    conn: &Connection,
    index: &HashMap<i64, usize>,
    accounts: &mut [AccountReport],
) -> Result<(), ProjectError> {
    let mut select = conn.prepare_cached(FAILED_TASKS)?;
    let mut rows = select.query([])?;
    while let Some(row) = rows.next()? {
        let Some(account) = account_of(row, index, accounts)? else {
            continue;
        };
        account.failed_tasks.push(FailedTask {
            kind: json(row, 1, "tasks.kind")?,
            error_kind: row.get::<_, Option<String>>(2)?.map(String::into_boxed_str),
            error_text: row.get::<_, Option<String>>(3)?.map(String::into_boxed_str),
        });
    }
    Ok(())
}

fn read_verdicts(
    conn: &Connection,
    index: &HashMap<i64, usize>,
    accounts: &mut [AccountReport],
) -> Result<(), ProjectError> {
    let mut select = conn.prepare_cached(VERDICTS)?;
    let mut rows = select.query([])?;
    while let Some(row) = rows.next()? {
        let Some(account) = account_of(row, index, accounts)? else {
            continue;
        };
        if account.verify.is_some() {
            continue;
        }
        let detail = row
            .get_ref(3)?
            .as_str_or_null()
            .map_err(|_| malformed("attempts.summary"))?
            .map(serde_json::from_str)
            .transpose()
            .map_err(|_| malformed("attempts.summary"))?;
        let flagged = |key: &str| {
            matches!(
                detail.as_ref().and_then(|detail: &Value| detail.get(key)),
                Some(Value::Bool(true))
            )
        };
        let reason = if flagged("importIncomplete") {
            Some(Msg::VerifyImportIncomplete.text(Locale::En))
        } else if flagged("catchUpMissed") {
            Some(Msg::VerifyCatchUpMissed.text(Locale::En))
        } else {
            None
        };
        account.verify = Some(VerifyRecord {
            verdict: row.get::<_, String>(1)?.into_boxed_str(),
            at: time(row.get(2)?, "attempts.ended_at")?,
            detail,
            reason,
        });
    }
    Ok(())
}

fn read_losses(
    conn: &Connection,
    index: &HashMap<i64, usize>,
    accounts: &mut [AccountReport],
) -> Result<Vec<LossRow>, ProjectError> {
    let mut inventory = Vec::new();
    let mut select = conn.prepare_cached(LOSSES)?;
    let mut rows = select.query([])?;
    while let Some(row) = rows.next()? {
        let loss = LossRow {
            category: row.get::<_, String>(1)?.into_boxed_str(),
            detail: row.get::<_, String>(2)?.into_boxed_str(),
            at: at(row, 3, "losses.at")?,
        };
        match row.get::<_, Option<i64>>(0)? {
            None => inventory.push(loss),
            Some(_) => {
                if let Some(account) = account_of(row, index, accounts)? {
                    account.losses.push(loss);
                }
            }
        }
    }
    Ok(inventory)
}

fn read_conflicts(conn: &Connection) -> Result<Vec<ConflictRow>, ProjectError> {
    let mut conflicts = Vec::new();
    let mut select = conn.prepare_cached(CONFLICTS)?;
    let mut rows = select.query([])?;
    while let Some(row) = rows.next()? {
        conflicts.push(ConflictRow {
            kind: row.get::<_, String>(0)?.into_boxed_str(),
            key: row.get::<_, String>(1)?.into_boxed_str(),
            reason: row.get::<_, String>(2)?.into_boxed_str(),
            detail: row.get::<_, Option<String>>(3)?.map(String::into_boxed_str),
            at: at(row, 4, "conflicts.at")?,
        });
    }
    Ok(conflicts)
}
