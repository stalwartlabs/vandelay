/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::ops::{ControlFlow, RangeInclusive};

use rusqlite::{Connection, Row};
use serde::Serialize;
use time::OffsetDateTime;

use crate::project::{ProjectDir, ProjectError};
use crate::state::StateStore;

const AUDIT_PAGE: &str = "SELECT id, at, actor, action, object, detail FROM audit \
     WHERE id > ?1 ORDER BY id LIMIT ?2";
const PAGE_ROWS: usize = 512;
const YEARS: RangeInclusive<i32> = 0..=9999;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditRecord<'a> {
    pub id: i64,
    #[serde(with = "time::serde::rfc3339")]
    pub at: OffsetDateTime,
    pub actor: &'a str,
    pub action: &'a str,
    pub object: &'a str,
    pub detail: Option<&'a str>,
}

#[derive(Debug, Default)]
struct Slot {
    id: i64,
    at: Option<OffsetDateTime>,
    actor: String,
    action: String,
    object: String,
    detail: String,
    has_detail: bool,
}

impl AuditRecord<'_> {
    pub fn each(
        dir: &ProjectDir,
        visit: impl FnMut(&AuditRecord<'_>) -> ControlFlow<()>,
    ) -> Result<(), ProjectError> {
        let (conn, _) = StateStore::open_read_only(&dir.state())?;
        AuditRecord::each_in(&conn, visit)
    }

    pub fn each_in(
        conn: &Connection,
        mut visit: impl FnMut(&AuditRecord<'_>) -> ControlFlow<()>,
    ) -> Result<(), ProjectError> {
        let mut page: Vec<Slot> = Vec::new();
        let mut after = 0;
        loop {
            let mut filled = 0;
            {
                let mut statement = conn.prepare_cached(AUDIT_PAGE)?;
                let mut rows = statement.query((after, PAGE_ROWS as i64))?;
                while let Some(row) = rows.next()? {
                    if filled == page.len() {
                        page.push(Slot::default());
                    }
                    if let Some(slot) = page.get_mut(filled) {
                        slot.fill(row)?;
                        after = slot.id;
                        filled += 1;
                    }
                }
            }
            for slot in page.iter().take(filled) {
                if visit(&slot.record()?).is_break() {
                    return Ok(());
                }
            }
            if filled < PAGE_ROWS {
                return Ok(());
            }
        }
    }
}

impl Slot {
    fn fill(&mut self, row: &Row<'_>) -> Result<(), ProjectError> {
        let text = |index: usize, into: &mut String| -> Result<(), rusqlite::Error> {
            into.clear();
            into.push_str(row.get_ref(index)?.as_str()?);
            Ok(())
        };
        self.id = row.get(0)?;
        self.at = OffsetDateTime::from_unix_timestamp(row.get(1)?)
            .ok()
            .filter(|at| YEARS.contains(&at.year()));
        text(2, &mut self.actor)?;
        text(3, &mut self.action)?;
        text(4, &mut self.object)?;
        let detail = row
            .get_ref(5)?
            .as_str_or_null()
            .map_err(rusqlite::Error::from)?;
        self.has_detail = detail.is_some();
        self.detail.clear();
        self.detail.push_str(detail.unwrap_or_default());
        Ok(())
    }

    fn record(&self) -> Result<AuditRecord<'_>, ProjectError> {
        Ok(AuditRecord {
            id: self.id,
            at: self
                .at
                .ok_or(ProjectError::StateMalformed { what: "audit.at" })?,
            actor: &self.actor,
            action: &self.action,
            object: &self.object,
            detail: self.has_detail.then_some(self.detail.as_str()),
        })
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/flow/audit/tests.rs"]
mod tests;
