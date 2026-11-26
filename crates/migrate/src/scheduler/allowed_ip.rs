/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use rusqlite::Transaction;
use serde::Serialize;
use time::OffsetDateTime;
use vandelay_stalwart::wire::JmapId;

use super::store::to_json;
use crate::project::ProjectError;
use crate::state::audit::{AuditAction, AuditEntry};

const RUNNER: &str = "runner";
const DUE: &str = "SELECT id, target_id, value, expires_at FROM server_changes \
     WHERE kind = ?1 AND reverted_at IS NULL AND expires_at <= ?2 ORDER BY id";
const SET_EXPIRY: &str = "UPDATE server_changes SET expires_at = ?2 WHERE id = ?1";
const GONE: &str = "UPDATE server_changes SET reverted_at = ?2 WHERE id = ?1";
const HOLDS: &str = "SELECT EXISTS (SELECT 1 FROM server_changes \
     WHERE kind = ?1 AND value = ?2 AND reverted_at IS NULL)";
const INSERT: &str = "INSERT INTO server_changes (kind, target_id, value, expires_at, at) \
     VALUES (?1, ?2, ?3, ?4, ?5)";
const UNREVERTED: &str =
    "SELECT target_id FROM server_changes WHERE kind = ?1 AND reverted_at IS NULL ORDER BY id";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldIp {
    row: i64,
    pub target_id: JmapId,
    pub address: Option<Box<str>>,
    previous: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum IpOutcome {
    Added,
    Extended,
    Foreign,
    Gone,
    Failed,
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct IpAudit<'a> {
    pub outcome: IpOutcome,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<&'a str>,
}

impl HeldIp {
    pub fn claim_due(
        tx: &Transaction<'_>,
        due: OffsetDateTime,
        until: OffsetDateTime,
    ) -> Result<Vec<HeldIp>, ProjectError> {
        let mut claimed = Vec::new();
        let mut select = tx.prepare_cached(DUE)?;
        let mut rows = select.query((AuditAction::AllowedIp.as_str(), due.unix_timestamp()))?;
        while let Some(row) = rows.next()? {
            claimed.push(HeldIp {
                row: row.get(0)?,
                target_id: JmapId(row.get(1)?),
                address: row.get::<_, Option<String>>(2)?.map(String::into_boxed_str),
                previous: row.get(3)?,
            });
        }
        let mut update = tx.prepare_cached(SET_EXPIRY)?;
        let until = until.unix_timestamp();
        for held in &claimed {
            update.execute((held.row, until))?;
        }
        Ok(claimed)
    }

    pub fn release(&self, tx: &Transaction<'_>) -> Result<(), ProjectError> {
        tx.prepare_cached(SET_EXPIRY)?
            .execute((self.row, self.previous))?;
        Ok(())
    }

    pub fn gone(&self, tx: &Transaction<'_>, at: OffsetDateTime) -> Result<(), ProjectError> {
        tx.prepare_cached(GONE)?
            .execute((self.row, at.unix_timestamp()))?;
        Ok(())
    }

    pub fn object(&self) -> &str {
        self.address.as_deref().unwrap_or(&self.target_id.0)
    }

    pub fn holds(tx: &Transaction<'_>, address: &str) -> Result<bool, ProjectError> {
        Ok(tx
            .prepare_cached(HOLDS)?
            .query_row((AuditAction::AllowedIp.as_str(), address), |row| row.get(0))?)
    }

    pub fn record(
        tx: &Transaction<'_>,
        target_id: &str,
        address: &str,
        until: OffsetDateTime,
        at: OffsetDateTime,
    ) -> Result<(), ProjectError> {
        tx.prepare_cached(INSERT)?.execute((
            AuditAction::AllowedIp.as_str(),
            target_id,
            address,
            until.unix_timestamp(),
            at.unix_timestamp(),
        ))?;
        Ok(())
    }

    pub fn unreverted(tx: &Transaction<'_>) -> Result<Vec<JmapId>, ProjectError> {
        let mut select = tx.prepare_cached(UNREVERTED)?;
        let mut rows = select.query([AuditAction::AllowedIp.as_str()])?;
        let mut ids = Vec::new();
        while let Some(row) = rows.next()? {
            ids.push(JmapId(row.get(0)?));
        }
        Ok(ids)
    }
}

impl IpAudit<'_> {
    pub fn append(
        &self,
        tx: &Transaction<'_>,
        object: &str,
        at: OffsetDateTime,
    ) -> Result<(), ProjectError> {
        let detail = to_json(self, "audit.detail")?;
        AuditEntry {
            at,
            actor: RUNNER,
            action: AuditAction::AllowedIp,
            object,
            detail: Some(&detail),
        }
        .append(tx)
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/scheduler/allowed_ip/tests.rs"]
mod tests;
