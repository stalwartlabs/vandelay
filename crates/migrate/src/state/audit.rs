/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use rusqlite::{Connection, Transaction};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use vandelay_engine::error::ExitStatus;

use crate::jobs::{FailureKind, TaskKind};
use crate::project::ProjectError;

pub const PIPELINE_STOP: &str = "pipelineStop";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AuditAction {
    Provision,
    AllowedIp,
    CatchAll,
    ArchiveDelete,
    SecretWipe,
    TempPasswordDownload,
    ProxyMapping,
    Action,
}

impl AuditAction {
    pub fn as_str(self) -> &'static str {
        match self {
            AuditAction::Provision => "provision",
            AuditAction::AllowedIp => "allowedIp",
            AuditAction::CatchAll => "catchAll",
            AuditAction::ArchiveDelete => "archiveDelete",
            AuditAction::SecretWipe => "secretWipe",
            AuditAction::TempPasswordDownload => "tempPasswordDownload",
            AuditAction::ProxyMapping => "proxyMapping",
            AuditAction::Action => "action",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct AuditEntry<'a> {
    pub at: OffsetDateTime,
    pub actor: &'a str,
    pub action: AuditAction,
    pub object: &'a str,
    pub detail: Option<&'a str>,
}

impl AuditEntry<'_> {
    pub fn append(&self, tx: &Transaction<'_>) -> Result<(), ProjectError> {
        let mut insert = tx.prepare_cached(
            "INSERT INTO audit (at, actor, action, object, detail) VALUES (?1, ?2, ?3, ?4, ?5)",
        )?;
        insert.execute((
            self.at.unix_timestamp(),
            self.actor,
            self.action.as_str(),
            self.object,
            self.detail,
        ))?;
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AuditMark(i64);

impl AuditMark {
    pub fn read(conn: &Connection) -> Result<AuditMark, ProjectError> {
        Ok(AuditMark(conn.query_row(
            "SELECT ifnull(max(id), 0) FROM audit",
            [],
            |row| row.get(0),
        )?))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PipelineStop {
    pub stage: TaskKind,
    pub kind: FailureKind,
    pub error: Box<str>,
}

impl PipelineStop {
    pub fn since(conn: &Connection, mark: AuditMark) -> Result<Vec<PipelineStop>, ProjectError> {
        let mut select = conn
            .prepare_cached("SELECT detail FROM audit WHERE id > ?1 AND object = ?2 ORDER BY id")?;
        let mut rows = select.query((mark.0, PIPELINE_STOP))?;
        let mut stops = Vec::new();
        while let Some(row) = rows.next()? {
            let detail = row.get_ref(0)?.as_str_or_null().ok().flatten();
            let stop = detail
                .and_then(|detail| serde_json::from_str(detail).ok())
                .ok_or(ProjectError::StateMalformed {
                    what: "audit.detail",
                })?;
            stops.push(stop);
        }
        Ok(stops)
    }

    pub const fn exit_status(&self) -> ExitStatus {
        self.kind.exit_status()
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/state/audit/tests.rs"]
mod tests;
