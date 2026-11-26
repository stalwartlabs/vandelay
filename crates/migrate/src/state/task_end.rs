/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use rusqlite::{Connection, OptionalExtension};

use crate::jobs::{AccountId, AttemptOutcome, FailureKind, TaskId, TaskStatus};
use crate::project::{ProjectDir, ProjectError};

use super::StateStore;

const TASK_END: &str = "SELECT t.account_id, t.status, a.error_kind, a.outcome FROM tasks t \
     LEFT JOIN attempts a ON a.id = (SELECT max(l.id) FROM attempts l WHERE l.task_id = t.id) \
     WHERE t.id = ?1";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskEnd {
    pub account: Option<AccountId>,
    pub failed: Option<FailureKind>,
    pub partial: bool,
}

impl TaskEnd {
    pub fn read(dir: &ProjectDir, tasks: &[TaskId]) -> Result<Vec<TaskEnd>, ProjectError> {
        let (conn, _) = StateStore::open_read_only(&dir.state())?;
        TaskEnd::of(&conn, tasks)
    }

    pub fn of(conn: &Connection, tasks: &[TaskId]) -> Result<Vec<TaskEnd>, ProjectError> {
        let mut select = conn.prepare_cached(TASK_END)?;
        let mut ends = Vec::with_capacity(tasks.len());
        for task in tasks {
            let Some((account, status, kind, outcome)) = select
                .query_row([task.get()], |row| {
                    Ok((
                        row.get::<_, Option<i64>>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, Option<String>>(3)?,
                    ))
                })
                .optional()?
            else {
                continue;
            };
            let status = TaskStatus::parse(&status).ok_or(ProjectError::StateMalformed {
                what: "tasks.status",
            })?;
            let failed = match status {
                TaskStatus::Failed => Some(kind.as_deref().and_then(FailureKind::parse).ok_or(
                    ProjectError::StateMalformed {
                        what: "attempts.error_kind",
                    },
                )?),
                _ => None,
            };
            ends.push(TaskEnd {
                account: account.map(AccountId::new),
                failed,
                partial: outcome.as_deref() == Some(AttemptOutcome::Partial.as_str()),
            });
        }
        Ok(ends)
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/state/task_end/tests.rs"]
mod tests;
