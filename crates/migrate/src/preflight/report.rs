/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt;

use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use vandelay_engine::sync::PlanCounts;

use crate::flow::id::named_ids;
use crate::flow::wire::TypeKey;
use crate::jobs::{AccountId, AttemptOutcome, TaskId, TaskKind};
use crate::plan::PlanFingerprint;
use crate::project::ProjectError;
use crate::project::binding::Identities;

pub const MAX_CHECK_ACCOUNTS: usize = 1000;

const STORE: &str = "UPDATE attempts SET summary = ?2 WHERE id = \
     (SELECT max(id) FROM attempts WHERE task_id = ?1 AND ended_at IS NULL)";
const LATEST: &str = "SELECT a.summary, a.outcome FROM attempts a JOIN tasks t ON t.id = a.task_id \
     WHERE t.kind = ?1 AND a.summary IS NOT NULL ORDER BY a.id DESC LIMIT 1";
const SUMMARY: &str = "attempts.summary";

named_ids! {
    CheckCode {
        TargetReachable => "target-reachable",
        TargetVersion => "target-version",
        TargetPermissions => "target-permissions",
        TargetSuperuser => "target-superuser",
        TargetLimits => "target-limits",
        SourceAccess => "source-access",
        Disk => "disk",
        ProjectPermissions => "project-permissions",
        Passwords => "passwords",
        Conflicts => "conflicts",
        InventoryLosses => "inventory-losses",
        SharedMailboxes => "shared-mailboxes",
        Proxy => "proxy",
        CatchAll => "catch-all",
        DryRun => "dry-run",
        Discovery => "discovery",
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CheckStatus {
    #[default]
    Ok,
    Warn,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Check {
    pub code: CheckCode,
    pub status: CheckStatus,
    pub affected: u64,
    pub accounts: Box<[AccountId]>,
    pub detail: Box<str>,
}

impl Check {
    pub fn new(
        code: CheckCode,
        status: CheckStatus,
        detail: Box<str>,
        accounts: impl IntoIterator<Item = AccountId>,
    ) -> Check {
        let mut affected = 0_u64;
        let mut kept = Vec::new();
        for account in accounts {
            affected += 1;
            if kept.len() < MAX_CHECK_ACCOUNTS {
                kept.push(account);
            }
        }
        Check {
            code,
            status,
            affected,
            accounts: kept.into_boxed_slice(),
            detail,
        }
    }

    pub fn detail(code: CheckCode, status: CheckStatus, detail: Box<str>) -> Check {
        Check {
            code,
            status,
            affected: 0,
            accounts: Box::default(),
            detail,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SampleCount {
    #[serde(rename = "type")]
    pub ty: TypeKey,
    #[serde(flatten)]
    pub counts: PlanCounts,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NamedRole {
    pub folder: Box<str>,
    pub role: Box<str>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SampleRow {
    pub account: AccountId,
    pub address: Box<str>,
    pub counts: Box<[SampleCount]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed: Option<Box<str>>,
    #[serde(
        default,
        rename = "namedRoles",
        skip_serializing_if = "<[_]>::is_empty"
    )]
    pub named_roles: Box<[NamedRole]>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreflightReport {
    pub plan: PlanFingerprint,
    #[serde(with = "time::serde::rfc3339")]
    pub at: OffsetDateTime,
    pub checks: Vec<Check>,
    pub sample: Vec<SampleRow>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreflightRefusal {
    PlanReplaced,
    OtherSource,
    NotRun,
    Stale,
    Blocked,
}

impl fmt::Display for PreflightRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            PreflightRefusal::PlanReplaced => {
                "plan.toml changed on disk; reload or discard the change first"
            }
            PreflightRefusal::OtherSource => {
                "the accounts were discovered with other source settings (system, server or mail route); discover them again: Discover on the Accounts step, or `vandelay migrate discover`"
            }
            PreflightRefusal::NotRun => {
                "pre-flight has not run yet; run `vandelay migrate preflight` first"
            }
            PreflightRefusal::Stale => {
                "the plan changed after the last pre-flight; run `vandelay migrate preflight` again"
            }
            PreflightRefusal::Blocked => {
                "the last pre-flight did not pass; fix what it reports and run `vandelay migrate preflight` again"
            }
        })
    }
}

impl PreflightReport {
    pub fn store(&self, conn: &Connection, task: TaskId) -> Result<(), ProjectError> {
        let json = serde_json::to_string(self)
            .map_err(|_| ProjectError::StateMalformed { what: SUMMARY })?;
        match conn.prepare_cached(STORE)?.execute((task.get(), json))? {
            0 => Err(ProjectError::StateMalformed { what: SUMMARY }),
            _ => Ok(()),
        }
    }

    pub fn latest(conn: &Connection) -> Result<Option<PreflightReport>, ProjectError> {
        Ok(Self::latest_attempt(conn)?.map(|(report, _)| report))
    }

    pub fn refusal(
        conn: &Connection,
        plan: PlanFingerprint,
        identities: &Identities,
    ) -> Result<Option<PreflightRefusal>, ProjectError> {
        if identities.other_inventory(conn)? {
            return Ok(Some(PreflightRefusal::OtherSource));
        }
        Ok(match Self::latest_attempt(conn)? {
            None => Some(PreflightRefusal::NotRun),
            Some((report, _)) if report.plan != plan => Some(PreflightRefusal::Stale),
            Some((report, ended_ok))
                if ended_ok
                    && report
                        .status()
                        .is_some_and(|status| status != CheckStatus::Error) =>
            {
                None
            }
            Some(_) => Some(PreflightRefusal::Blocked),
        })
    }

    fn latest_attempt(conn: &Connection) -> Result<Option<(PreflightReport, bool)>, ProjectError> {
        let kind = serde_json::to_string(&TaskKind::Preflight)
            .map_err(|_| ProjectError::StateMalformed { what: "tasks.kind" })?;
        let found = conn
            .prepare_cached(LATEST)?
            .query_row([kind], |row| {
                let ended_ok = row
                    .get_ref(1)?
                    .as_str_or_null()?
                    .is_some_and(|outcome| outcome == AttemptOutcome::Ok.as_str());
                Ok((row.get::<_, String>(0)?, ended_ok))
            })
            .optional()?;
        found
            .map(|(json, ended_ok)| serde_json::from_str(&json).map(|report| (report, ended_ok)))
            .transpose()
            .map_err(|_| ProjectError::StateMalformed { what: SUMMARY })
    }

    pub fn status(&self) -> Option<CheckStatus> {
        self.checks.iter().map(|check| check.status).max()
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/preflight/report/tests.rs"]
mod tests;
