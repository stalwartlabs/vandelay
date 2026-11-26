/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use rusqlite::{Connection, OptionalExtension};
use time::OffsetDateTime;

use crate::jobs::{AttemptOutcome, CutoverMode, JobState, TaskKind, TaskStatus};
use crate::plan::Selection;
use crate::project::ProjectError;

use super::store::to_json;

const DISCOVER_KIND: &str = r#"{"type":"discover"}"#;

const PENDING: &str = "SELECT EXISTS (SELECT 1 FROM tasks WHERE account_id IS NULL AND kind = ?1 \
     AND (status = ?2 OR (status = ?3 AND not_before <= ?4)))";
const PENDING_OF: &str = "SELECT EXISTS (SELECT 1 FROM tasks WHERE account_id IS NULL \
     AND json_extract(kind, '$.type') = ?1 \
     AND (status = ?2 OR (status = ?3 AND not_before <= ?4)))";
const LAST_OF: &str = "SELECT a.ended_at, a.outcome, a.error_text FROM attempts a \
     JOIN tasks t ON t.id = a.task_id WHERE t.account_id IS NULL \
     AND json_extract(t.kind, '$.type') = ?1 \
     AND a.ended_at IS NOT NULL ORDER BY a.id DESC LIMIT 1";
const EVER_OK: &str = "SELECT EXISTS (SELECT 1 FROM attempts a JOIN tasks t ON t.id = a.task_id \
     WHERE t.account_id IS NULL AND t.kind = ?1 AND a.outcome = ?2)";
const PRESENT: &str =
    "SELECT count(*) FROM accounts WHERE coalesce(json_extract(hold, '$.sourceGone'), 0) = 0";

const SELECTED: &str = "SELECT count(*) FROM accounts \
     WHERE state != ?1 AND state NOT LIKE ?2 \
     AND coalesce(json_extract(hold, '$.sourceGone'), 0) = 0";
const SKIPPED: &str = "skipped%";
const UNTICK: &str = "SELECT \
     coalesce(sum(state = ?1 OR (mode = ?2 AND state IN (?3, ?4))), 0), \
     coalesce(sum(state NOT IN (?1, ?5) AND state NOT LIKE ?6 \
     AND NOT (mode = ?2 AND state IN (?3, ?4))), 0) \
     FROM accounts";

const UNSELECTED: &str = "SELECT coalesce(sum(p.disabled != 0 AND coalesce(p.size, -1) != 0), 0), \
     coalesce(sum(p.disabled = 0 AND p.size = 0), 0), \
     coalesce(sum(p.disabled != 0 AND p.size = 0), 0), count(*) \
     FROM accounts c JOIN principals p ON p.id = c.principal \
     WHERE c.state = ?1 AND coalesce(json_extract(c.hold, '$.sourceGone'), 0) = 0";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Discovery {
    Never,
    Pending,
    Done {
        at: i64,
        accounts: u32,
        selected: u32,
        unselected: Unselected,
    },
    Failed {
        at: i64,
        error: Box<str>,
    },
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Unselected {
    pub disabled: u32,
    pub empty: u32,
    pub both: u32,
    pub discovered: u32,
}

impl Unselected {
    fn read(conn: &Connection) -> Result<Unselected, ProjectError> {
        Ok(conn
            .prepare_cached(UNSELECTED)?
            .query_row([JobState::Discovered.name()], |row| {
                Ok(Unselected {
                    disabled: row.get(0)?,
                    empty: row.get(1)?,
                    both: row.get(2)?,
                    discovered: row.get(3)?,
                })
            })?)
    }

    pub fn eligible(self, selection: &Selection) -> u32 {
        self.discovered.saturating_sub(self.left_out(selection))
    }

    pub fn left_out(self, selection: &Selection) -> u32 {
        let disabled = if selection.include_disabled {
            0
        } else {
            self.disabled
        };
        let empty = if selection.include_empty {
            0
        } else {
            self.empty
        };
        let both = if selection.include_disabled && selection.include_empty {
            0
        } else {
            self.both
        };
        disabled.saturating_add(empty).saturating_add(both)
    }
}

impl Discovery {
    pub fn pending(conn: &Connection, now: OffsetDateTime) -> Result<bool, ProjectError> {
        project_pending(conn, TaskKind::Discover, now)
    }

    pub fn read(conn: &Connection, now: OffsetDateTime) -> Result<Discovery, ProjectError> {
        Ok(match ProjectRun::read(conn, TaskKind::Discover, now)? {
            ProjectRun::Never => Discovery::Never,
            ProjectRun::Pending => Discovery::Pending,
            ProjectRun::Ended { at, failed: None } => Discovery::Done {
                at,
                accounts: conn
                    .prepare_cached(PRESENT)?
                    .query_row([], |row| row.get(0))?,
                selected: selected_accounts(conn)?,
                unselected: Unselected::read(conn)?,
            },
            ProjectRun::Ended {
                at,
                failed: Some(error),
            } => Discovery::Failed { at, error },
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectRun {
    Never,
    Pending,
    Ended { at: i64, failed: Option<Box<str>> },
}

impl ProjectRun {
    pub fn read(
        conn: &Connection,
        kind: TaskKind,
        now: OffsetDateTime,
    ) -> Result<ProjectRun, ProjectError> {
        let pending: bool = conn.prepare_cached(PENDING_OF)?.query_row(
            (
                kind.name(),
                TaskStatus::Running.as_str(),
                TaskStatus::Queued.as_str(),
                now.unix_timestamp(),
            ),
            |row| row.get(0),
        )?;
        if pending {
            return Ok(ProjectRun::Pending);
        }
        let last = conn
            .prepare_cached(LAST_OF)?
            .query_row([kind.name()], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            })
            .optional()?;
        Ok(match last {
            None => ProjectRun::Never,
            Some((at, Some(outcome), _)) if outcome == AttemptOutcome::Ok.as_str() => {
                ProjectRun::Ended { at, failed: None }
            }
            Some((at, outcome, error)) => ProjectRun::Ended {
                at,
                failed: Some(error.or(outcome).unwrap_or_default().into_boxed_str()),
            },
        })
    }
}

pub fn project_pending(
    conn: &Connection,
    kind: TaskKind,
    now: OffsetDateTime,
) -> Result<bool, ProjectError> {
    Ok(conn.prepare_cached(PENDING)?.query_row(
        (
            to_json(&kind, "tasks.kind")?,
            TaskStatus::Running.as_str(),
            TaskStatus::Queued.as_str(),
            now.unix_timestamp(),
        ),
        |row| row.get(0),
    )?)
}

pub fn selected_accounts(conn: &Connection) -> Result<u32, ProjectError> {
    Ok(conn
        .prepare_cached(SELECTED)?
        .query_row((JobState::Discovered.name(), SKIPPED), |row| row.get(0))?)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UntickCounts {
    pub movable: u32,
    pub staying: u32,
}

impl UntickCounts {
    pub fn read(conn: &Connection) -> Result<UntickCounts, ProjectError> {
        Ok(conn.prepare_cached(UNTICK)?.query_row(
            (
                JobState::Selected.name(),
                CutoverMode::Proxy.as_str(),
                JobState::Archiving.name(),
                JobState::Ready.name(),
                JobState::Discovered.name(),
                SKIPPED,
            ),
            |row| {
                Ok(UntickCounts {
                    movable: row.get(0)?,
                    staying: row.get(1)?,
                })
            },
        )?)
    }
}

pub fn discovered(conn: &Connection) -> Result<bool, ProjectError> {
    Ok(conn
        .prepare_cached(EVER_OK)?
        .query_row((DISCOVER_KIND, AttemptOutcome::Ok.as_str()), |row| {
            row.get(0)
        })?)
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/scheduler/discovery/tests.rs"]
mod tests;
