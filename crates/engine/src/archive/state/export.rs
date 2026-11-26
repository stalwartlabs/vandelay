/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::borrow::Cow;
use std::collections::HashSet;
use std::fmt::Write;

use rusqlite::types::{FromSql, FromSqlError, FromSqlResult, ValueRef};
use rusqlite::{Connection, OptionalExtension, params};
use url::Url;

use crate::archive::{LocalId, Store};
use crate::sync::keys::Key32;
use crate::types::ObjectType;

pub const DIGEST_LEN: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportTarget {
    url: Box<str>,
    account_id: Box<str>,
}

impl ExportTarget {
    pub fn new(url: &str, account_id: &str) -> ExportTarget {
        let url = match Url::parse(url.trim()) {
            Ok(parsed) => {
                let path = parsed.path().trim_end_matches('/');
                let mut out = parsed.origin().ascii_serialization();
                out.push_str(path);
                out.into_boxed_str()
            }
            Err(_) => url.trim().trim_end_matches('/').into(),
        };
        ExportTarget {
            url,
            account_id: account_id.into(),
        }
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn account_id(&self) -> &str {
        &self.account_id
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExportMark {
    pub last_id: LocalId,
    pub pending_to: Option<LocalId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryKind {
    Create,
    Update,
}

impl RetryKind {
    const fn as_str(self) -> &'static str {
        match self {
            RetryKind::Create => "create",
            RetryKind::Update => "update",
        }
    }
}

impl FromSql for RetryKind {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        hashify::map!(value.as_bytes()?, RetryKind,
            "create" => RetryKind::Create,
            "update" => RetryKind::Update,
        )
        .copied()
        .ok_or(FromSqlError::InvalidType)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetryRow {
    pub local: LocalId,
    pub kind: RetryKind,
    pub attempts: u32,
    pub last_error: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RetryCounts {
    pub create: u64,
    pub update: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefusalReason {
    NotOwned,
    OverSize,
    ArchiveDefect,
}

impl RefusalReason {
    const fn as_str(self) -> &'static str {
        match self {
            RefusalReason::NotOwned => "notOwned",
            RefusalReason::OverSize => "overSize",
            RefusalReason::ArchiveDefect => "archiveDefect",
        }
    }
}

impl FromSql for RefusalReason {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        hashify::map!(value.as_bytes()?, RefusalReason,
            "notOwned" => RefusalReason::NotOwned,
            "overSize" => RefusalReason::OverSize,
            "archiveDefect" => RefusalReason::ArchiveDefect,
        )
        .copied()
        .ok_or(FromSqlError::InvalidType)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub local: LocalId,
    pub reason: RefusalReason,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DroppedRetry {
    pub type_name: String,
    pub local: LocalId,
    pub last_error: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DigestName<'a> {
    Vacation,
    Sieve(&'a str),
    Identity(Key32),
    MailRule(&'a str),
}

impl<'a> DigestName<'a> {
    fn key(self) -> Cow<'a, str> {
        match self {
            DigestName::Vacation => Cow::Borrowed("vacation"),
            DigestName::Sieve(name) => Cow::Owned(format!("sieve:{name}")),
            DigestName::Identity(key) => Cow::Owned(format!("identity:{key}")),
            DigestName::MailRule(name) => Cow::Owned(format!("mailrule:{name}")),
        }
    }
}

#[derive(Clone, Copy)]
pub struct ExportState<'a> {
    conn: &'a Connection,
    target: &'a ExportTarget,
}

impl<'a> Store<'a> {
    pub fn export_state(self, target: &'a ExportTarget) -> ExportState<'a> {
        ExportState {
            conn: self.connection(),
            target,
        }
    }

    pub fn retry_counts(self, target_account_id: &str) -> rusqlite::Result<RetryCounts> {
        let mut counts = RetryCounts::default();
        let mut stmt = self.connection().prepare_cached(
            "SELECT kind, COUNT(*) FROM export_retry WHERE account_id = ?1 GROUP BY kind",
        )?;
        let mut rows = stmt.query([target_account_id])?;
        while let Some(row) = rows.next()? {
            let raw: i64 = row.get(1)?;
            let count =
                u64::try_from(raw).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(1, raw))?;
            match row.get(0)? {
                RetryKind::Create => counts.create = count,
                RetryKind::Update => counts.update = count,
            }
        }
        Ok(counts)
    }
}

impl ExportState<'_> {
    pub fn mark(&self, ty: ObjectType) -> rusqlite::Result<Option<ExportMark>> {
        self.conn
            .prepare_cached(
                "SELECT last_id, pending_to FROM export_marks
                 WHERE target_url = ?1 AND account_id = ?2 AND type_name = ?3",
            )?
            .query_row(self.key(ty), |row| {
                Ok(ExportMark {
                    last_id: row.get(0)?,
                    pending_to: row.get(1)?,
                })
            })
            .optional()
    }

    pub fn begin_chunk(
        &self,
        ty: ObjectType,
        pending_to: LocalId,
        now: &str,
    ) -> rusqlite::Result<()> {
        let (url, account, type_name) = self.key(ty);
        self.conn
            .prepare_cached(
                "INSERT INTO export_marks (target_url, account_id, type_name, last_id, pending_to, exported_at)
                 VALUES (?1, ?2, ?3, 0, ?4, ?5)
                 ON CONFLICT (target_url, account_id, type_name)
                 DO UPDATE SET pending_to = excluded.pending_to",
            )?
            .execute(params![url, account, type_name, pending_to, now])?;
        Ok(())
    }

    pub fn confirm_chunk(&self, ty: ObjectType, now: &str) -> rusqlite::Result<()> {
        let (url, account, type_name) = self.key(ty);
        self.conn
            .prepare_cached(
                "UPDATE export_marks
                 SET last_id = max(last_id, pending_to), pending_to = NULL, exported_at = ?4
                 WHERE target_url = ?1 AND account_id = ?2 AND type_name = ?3
                   AND pending_to IS NOT NULL",
            )?
            .execute(params![url, account, type_name, now])?;
        Ok(())
    }

    pub fn advance(&self, ty: ObjectType, to: LocalId, now: &str) -> rusqlite::Result<()> {
        let (url, account, type_name) = self.key(ty);
        self.conn
            .prepare_cached(
                "INSERT INTO export_marks (target_url, account_id, type_name, last_id, pending_to, exported_at)
                 VALUES (?1, ?2, ?3, ?4, NULL, ?5)
                 ON CONFLICT (target_url, account_id, type_name)
                 DO UPDATE SET last_id = max(last_id, excluded.last_id), pending_to = NULL,
                               exported_at = excluded.exported_at",
            )?
            .execute(params![url, account, type_name, to, now])?;
        Ok(())
    }

    pub fn close_mark(
        &self,
        ty: ObjectType,
        top: LocalId,
        failed: &HashSet<LocalId>,
        now: &str,
    ) -> rusqlite::Result<()> {
        for retry in self.retries(ty)? {
            if retry.kind == RetryKind::Create && !failed.contains(&retry.local) {
                self.clear_retry(ty, retry.local)?;
            }
        }
        self.advance(ty, top, now)
    }

    pub fn retries(&self, ty: ObjectType) -> rusqlite::Result<Vec<RetryRow>> {
        self.conn
            .prepare_cached(
                "SELECT local_id, kind, attempts, last_error FROM export_retry
                 WHERE target_url = ?1 AND account_id = ?2 AND type_name = ?3
                 ORDER BY local_id",
            )?
            .query_map(self.key(ty), |row| {
                Ok(RetryRow {
                    local: row.get(0)?,
                    kind: row.get(1)?,
                    attempts: row.get(2)?,
                    last_error: row.get(3)?,
                })
            })?
            .collect()
    }

    pub fn record_failure(
        &self,
        ty: ObjectType,
        local: LocalId,
        kind: RetryKind,
        error: &str,
    ) -> rusqlite::Result<()> {
        let (url, account, type_name) = self.key(ty);
        self.conn
            .prepare_cached(
                "INSERT INTO export_retry (target_url, account_id, type_name, local_id, kind, attempts, last_error)
                 VALUES (?1, ?2, ?3, ?4, ?5, 1, ?6)
                 ON CONFLICT (target_url, account_id, type_name, local_id)
                 DO UPDATE SET kind = CASE WHEN kind = 'create' THEN kind ELSE excluded.kind END,
                               attempts = attempts + 1, last_error = excluded.last_error",
            )?
            .execute(params![url, account, type_name, local, kind.as_str(), error])?;
        Ok(())
    }

    pub fn clear_retry(&self, ty: ObjectType, local: LocalId) -> rusqlite::Result<()> {
        let (url, account, type_name) = self.key(ty);
        self.conn
            .prepare_cached(
                "DELETE FROM export_retry
                 WHERE target_url = ?1 AND account_id = ?2 AND type_name = ?3 AND local_id = ?4",
            )?
            .execute(params![url, account, type_name, local])?;
        Ok(())
    }

    pub fn drop_vanished_retries(&self, ty: ObjectType) -> rusqlite::Result<Vec<DroppedRetry>> {
        let sql = format!(
            "DELETE FROM export_retry
             WHERE target_url = ?1 AND account_id = ?2 AND type_name = ?3
               AND local_id NOT IN (SELECT id FROM {})
             RETURNING type_name, local_id, last_error",
            ty.table()
        );
        let mut stmt = self.conn.prepare_cached(&sql)?;
        let mut dropped: Vec<DroppedRetry> = stmt
            .query_map(self.key(ty), DroppedRetry::from_row)?
            .collect::<rusqlite::Result<_>>()?;
        dropped.sort_unstable_by_key(|d| d.local);
        Ok(dropped)
    }

    pub fn retries_of_kind(&self, kind: RetryKind) -> rusqlite::Result<Vec<DroppedRetry>> {
        self.conn
            .prepare_cached(
                "SELECT type_name, local_id, last_error FROM export_retry
                 WHERE target_url = ?1 AND account_id = ?2 AND kind = ?3
                 ORDER BY type_name, local_id",
            )?
            .query_map(
                params![self.target.url(), self.target.account_id(), kind.as_str()],
                DroppedRetry::from_row,
            )?
            .collect()
    }

    pub fn drop_retries(&self, kind: RetryKind) -> rusqlite::Result<Vec<DroppedRetry>> {
        let mut dropped: Vec<DroppedRetry> = self
            .conn
            .prepare_cached(
                "DELETE FROM export_retry
                 WHERE target_url = ?1 AND account_id = ?2 AND kind = ?3
                 RETURNING type_name, local_id, last_error",
            )?
            .query_map(
                params![self.target.url(), self.target.account_id(), kind.as_str()],
                DroppedRetry::from_row,
            )?
            .collect::<rusqlite::Result<_>>()?;
        dropped.sort_unstable_by(|a, b| (&a.type_name, a.local).cmp(&(&b.type_name, b.local)));
        Ok(dropped)
    }

    pub fn has_retries(&self) -> rusqlite::Result<bool> {
        self.conn
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM export_retry WHERE target_url = ?1 AND account_id = ?2)",
            )?
            .query_row(params![self.target.url(), self.target.account_id()], |row| {
                row.get(0)
            })
    }

    pub fn record_refusal(
        &self,
        ty: ObjectType,
        local: LocalId,
        reason: RefusalReason,
        detail: &str,
    ) -> rusqlite::Result<()> {
        let (url, account, type_name) = self.key(ty);
        self.conn
            .prepare_cached(
                "INSERT INTO export_refused (target_url, account_id, type_name, local_id, reason, detail)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT (target_url, account_id, type_name, local_id)
                 DO UPDATE SET reason = excluded.reason, detail = excluded.detail",
            )?
            .execute(params![url, account, type_name, local, reason.as_str(), detail])?;
        Ok(())
    }

    pub fn clear_refusal(&self, ty: ObjectType, local: LocalId) -> rusqlite::Result<()> {
        let (url, account, type_name) = self.key(ty);
        self.conn
            .prepare_cached(
                "DELETE FROM export_refused
                 WHERE target_url = ?1 AND account_id = ?2 AND type_name = ?3 AND local_id = ?4",
            )?
            .execute(params![url, account, type_name, local])?;
        Ok(())
    }

    pub fn clear_refusals(&self, ty: ObjectType, locals: &[LocalId]) -> rusqlite::Result<()> {
        if locals.is_empty() {
            return Ok(());
        }
        let (url, account, type_name) = self.key(ty);
        let any: bool = self
            .conn
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM export_refused
                 WHERE target_url = ?1 AND account_id = ?2 AND type_name = ?3)",
            )?
            .query_row(params![url, account, type_name], |row| row.get(0))?;
        if !any {
            return Ok(());
        }
        let mut ids = String::with_capacity(2 + locals.len() * 8);
        ids.push('[');
        for local in locals {
            if ids.len() > 1 {
                ids.push(',');
            }
            let _ = write!(ids, "{local}");
        }
        ids.push(']');
        self.conn
            .prepare_cached(
                "DELETE FROM export_refused
                 WHERE target_url = ?1 AND account_id = ?2 AND type_name = ?3
                   AND local_id IN (SELECT value FROM json_each(?4))",
            )?
            .execute(params![url, account, type_name, ids])?;
        Ok(())
    }

    pub fn refusals(&self, ty: ObjectType) -> rusqlite::Result<Vec<Refusal>> {
        self.conn
            .prepare_cached(
                "SELECT local_id, reason, detail FROM export_refused
                 WHERE target_url = ?1 AND account_id = ?2 AND type_name = ?3
                 ORDER BY local_id",
            )?
            .query_map(self.key(ty), |row| {
                Ok(Refusal {
                    local: row.get(0)?,
                    reason: row.get(1)?,
                    detail: row.get(2)?,
                })
            })?
            .collect()
    }

    pub fn drop_vanished_refusals(&self, ty: ObjectType) -> rusqlite::Result<usize> {
        let sql = format!(
            "DELETE FROM export_refused
             WHERE target_url = ?1 AND account_id = ?2 AND type_name = ?3
               AND local_id NOT IN (SELECT id FROM {})",
            ty.table()
        );
        self.conn.prepare_cached(&sql)?.execute(self.key(ty))
    }

    pub fn digest(&self, name: DigestName) -> rusqlite::Result<Option<[u8; DIGEST_LEN]>> {
        let stored: Option<Vec<u8>> = self
            .conn
            .prepare_cached(
                "SELECT digest FROM export_digests
                 WHERE target_url = ?1 AND account_id = ?2 AND name = ?3",
            )?
            .query_row(
                params![self.target.url(), self.target.account_id(), name.key()],
                |row| row.get(0),
            )
            .optional()?;
        Ok(stored.and_then(|bytes| <[u8; DIGEST_LEN]>::try_from(bytes.as_slice()).ok()))
    }

    pub fn delete_digest(&self, name: DigestName) -> rusqlite::Result<()> {
        self.conn
            .prepare_cached(
                "DELETE FROM export_digests
                 WHERE target_url = ?1 AND account_id = ?2 AND name = ?3",
            )?
            .execute(params![
                self.target.url(),
                self.target.account_id(),
                name.key()
            ])?;
        Ok(())
    }

    pub fn set_digest(&self, name: DigestName, digest: &[u8; DIGEST_LEN]) -> rusqlite::Result<()> {
        self.conn
            .prepare_cached(
                "INSERT INTO export_digests (target_url, account_id, name, digest)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT (target_url, account_id, name)
                 DO UPDATE SET digest = excluded.digest",
            )?
            .execute(params![
                self.target.url(),
                self.target.account_id(),
                name.key(),
                digest.as_slice()
            ])?;
        Ok(())
    }

    fn key(&self, ty: ObjectType) -> (&str, &str, &'static str) {
        (self.target.url(), self.target.account_id(), ty.jmap_name())
    }
}

impl DroppedRetry {
    fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<DroppedRetry> {
        Ok(DroppedRetry {
            type_name: row.get(0)?,
            local: row.get(1)?,
            last_error: row.get(2)?,
        })
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/archive/state/export/tests.rs"]
mod tests;
