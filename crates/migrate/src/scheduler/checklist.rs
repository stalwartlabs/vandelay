/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::time::Duration;

use rusqlite::Connection;
use time::OffsetDateTime;

use super::domain::account_in;
use super::store::time;
use super::sweep::{DeltaRecord, DeltaStatus};
use crate::jobs::{AccountId, CutoverMode, JobState};
use crate::project::ProjectError;

const SKIPPED: &str = "skipped.%";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChecklistStatus {
    Ready,
    Stale,
    Blocking,
    Switched { by: Box<str> },
}

impl ChecklistStatus {
    pub const fn name(&self) -> &'static str {
        match self {
            ChecklistStatus::Ready => "ready",
            ChecklistStatus::Stale => "stale",
            ChecklistStatus::Blocking => "blocking",
            ChecklistStatus::Switched { .. } => "switched",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChecklistRow {
    pub domain: Box<str>,
    pub account: AccountId,
    pub address: Box<str>,
    pub last_delta: Option<OffsetDateTime>,
    pub status: ChecklistStatus,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Entry {
    pub domain: Box<str>,
    pub record: DeltaRecord,
    pub address: Box<str>,
    pub switched_by: Option<Box<str>>,
}

impl Entry {
    pub fn blocks(&self) -> bool {
        self.switched_by.is_none() && self.record.last_delta.is_none()
    }
}

pub(super) fn entries(conn: &Connection, domain: Option<&str>) -> Result<Vec<Entry>, ProjectError> {
    let mut select = conn.prepare_cached(concat!(
        "SELECT d.source, c.id, p.address, c.last_delta_at, \
         CASE WHEN c.boundary_at IS NULL THEN NULL ELSE ifnull((SELECT x.source FROM domains x \
         WHERE x.mx_confirmed_at IS NOT NULL AND ",
        account_in!("x"),
        " ORDER BY x.mx_confirmed_at, x.id LIMIT 1), d.source) END \
         FROM domains d, accounts c JOIN principals p ON p.id = c.principal \
         WHERE (?1 IS NULL OR lower(d.source) = lower(?1)) AND c.mode = ?2 \
         AND c.state != ?3 AND c.state NOT LIKE ?4 AND ",
        account_in!("d"),
        " ORDER BY d.source, c.last_delta_at IS NOT NULL, c.last_delta_at, c.id"
    ))?;
    let mut rows = select.query((
        domain,
        CutoverMode::Domain.as_str(),
        JobState::Discovered.name(),
        SKIPPED,
    ))?;
    let mut entries = Vec::new();
    while let Some(row) = rows.next()? {
        entries.push(Entry {
            domain: row.get::<_, String>(0)?.into_boxed_str(),
            record: DeltaRecord {
                account: AccountId::new(row.get(1)?),
                last_delta: row.get::<_, Option<i64>>(3)?.map(time).transpose()?,
            },
            address: row.get::<_, String>(2)?.into_boxed_str(),
            switched_by: row.get::<_, Option<String>>(4)?.map(String::into_boxed_str),
        });
    }
    Ok(entries)
}

pub fn domain_checklist(
    conn: &Connection,
    domain: Option<&str>,
    now: OffsetDateTime,
    max_delta_age: Duration,
) -> Result<Vec<ChecklistRow>, ProjectError> {
    Ok(entries(conn, domain)?
        .into_iter()
        .map(|entry| {
            let status = match entry.switched_by {
                Some(by) => ChecklistStatus::Switched { by },
                None => match entry.record.status(now, max_delta_age) {
                    DeltaStatus::Fresh => ChecklistStatus::Ready,
                    DeltaStatus::Stale => ChecklistStatus::Stale,
                    DeltaStatus::Blocking => ChecklistStatus::Blocking,
                },
            };
            ChecklistRow {
                domain: entry.domain,
                account: entry.record.account,
                address: entry.address,
                last_delta: entry.record.last_delta,
                status,
            }
        })
        .collect())
}
