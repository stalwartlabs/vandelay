/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use rusqlite::{Connection, OptionalExtension, Row, Transaction};
use time::OffsetDateTime;

use super::Task;
use super::command::Initiator;
use super::error::EmptyRun;
use super::queue::Running;
use super::schedule::Schedules;
use crate::jobs::{
    AccountId, AttemptId, AttemptOutcome, Boundary, CutoverMode, Decision, Failure, Hold,
    InvalidTransition, JobEvent, JobState, Priority, Requester, TaskId, TaskKind, TaskStatus,
    Verdict,
};
use crate::project::{ProjectDir, ProjectError};
use crate::state::StateStore;
use crate::state::audit::{AuditMark, PipelineStop};
use crate::state::trash::retire_archives;

pub(super) const CLOSED_SKIPPED: &str = "skipped.%";

macro_rules! open_account {
    () => {
        "state NOT IN (?1, ?2) AND state NOT LIKE ?3"
    };
}
pub(crate) use open_account;

pub(crate) const OPEN_ACCOUNT: [&str; 3] = [
    JobState::Discovered.name(),
    JobState::Completed.name(),
    CLOSED_SKIPPED,
];

impl TaskKind {
    const fn flow_states(self) -> Option<&'static str> {
        match self {
            TaskKind::Switch => Some("switching.%"),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Account {
    pub id: AccountId,
    pub mode: CutoverMode,
    pub state: JobState,
    pub hold: Hold,
    pub boundary: Boundary,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Settled<'a> {
    pub outcome: AttemptOutcome,
    pub failure: Option<&'a Failure>,
    pub meter_bytes: u64,
    pub summary: Option<&'a str>,
    pub verdict: Option<Verdict>,
    pub at: OffsetDateTime,
}

#[derive(Clone, Copy)]
pub(crate) struct Store<'tx>(pub(crate) &'tx Transaction<'tx>);

fn malformed(what: &'static str) -> ProjectError {
    ProjectError::StateMalformed { what }
}

pub(super) fn state_code(code: &str) -> Result<JobState, ProjectError> {
    JobState::parse(code).map_err(|_| malformed("accounts.state"))
}

pub(super) fn hold_json(json: &str) -> Result<Hold, ProjectError> {
    serde_json::from_str(json).map_err(|_| malformed("accounts.hold"))
}

fn kind_json(json: &str) -> Result<TaskKind, ProjectError> {
    serde_json::from_str(json).map_err(|_| malformed("tasks.kind"))
}

pub(super) fn to_json(
    value: &impl serde::Serialize,
    what: &'static str,
) -> Result<String, ProjectError> {
    serde_json::to_string(value).map_err(|_| malformed(what))
}

pub(super) fn time(seconds: i64) -> Result<OffsetDateTime, ProjectError> {
    OffsetDateTime::from_unix_timestamp(seconds).map_err(|_| malformed("time"))
}

impl Account {
    pub const fn admits(self, kind: TaskKind) -> bool {
        kind.admits(self.mode, self.state, self.boundary)
    }

    pub fn load(tx: &Transaction<'_>, id: AccountId) -> Result<Option<Account>, ProjectError> {
        let row = tx
            .prepare_cached(
                "SELECT mode, state, hold, boundary_at IS NOT NULL FROM accounts WHERE id = ?1",
            )?
            .query_row([id.get()], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, bool>(3)?,
                ))
            })
            .optional()?;
        let Some((mode, state, hold, boundary)) = row else {
            return Ok(None);
        };
        Ok(Some(Account {
            id,
            mode: mode.parse().map_err(|_| malformed("accounts.mode"))?,
            state: state_code(&state)?,
            hold: hold_json(&hold)?,
            boundary: Boundary::of(boundary),
        }))
    }

    pub fn transition(
        &self,
        tx: &Transaction<'_>,
        event: JobEvent,
        schedules: Schedules,
        at: OffsetDateTime,
    ) -> Result<Result<Account, InvalidTransition>, ProjectError> {
        match self.state.next(self.mode, self.hold, event) {
            Ok(next) => self
                .save(tx, next, &Initiator::Pipeline.actor(), schedules, at)
                .map(Ok),
            Err(reason) => Ok(Err(reason)),
        }
    }

    pub fn save(
        &self,
        tx: &Transaction<'_>,
        (state, hold): (JobState, Hold),
        actor: &str,
        schedules: Schedules,
        at: OffsetDateTime,
    ) -> Result<Account, ProjectError> {
        let moved = state != self.state;
        let clears_boundary = moved && matches!(state, JobState::Ready | JobState::Synced);
        let after = Account {
            state,
            hold,
            boundary: Boundary::of(self.boundary.crossed() && !clears_boundary),
            ..*self
        };
        tx.prepare_cached(
            "UPDATE accounts SET state = ?2, hold = ?3, \
             boundary_at = CASE WHEN ?4 THEN NULL ELSE boundary_at END, \
             switch_started_at = CASE WHEN ?4 THEN NULL ELSE switch_started_at END \
             WHERE id = ?1",
        )?
        .execute((
            self.id.get(),
            state.to_string(),
            to_json(&hold, "accounts.hold")?,
            clears_boundary,
        ))?;
        if moved {
            tx.prepare_cached(
                "INSERT INTO transitions (account, from_state, to_state, at, actor) \
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )?
            .execute((
                self.id.get(),
                self.state.to_string(),
                state.to_string(),
                at.unix_timestamp(),
                actor,
            ))?;
            after.cancel_misfits(tx)?;
            schedules.entered(tx, &after, at)?;
        }
        Ok(after)
    }

    pub fn cancel_misfits(&self, tx: &Transaction<'_>) -> Result<(), ProjectError> {
        let mut misfits = Vec::new();
        let mut select = tx.prepare_cached(
            "SELECT id, kind FROM tasks WHERE account_id = ?1 AND status IN (?2, ?3)",
        )?;
        let mut rows = select.query((
            self.id.get(),
            TaskStatus::Queued.as_str(),
            TaskStatus::Failed.as_str(),
        ))?;
        while let Some(row) = rows.next()? {
            if !self.admits(kind_json(text(row, 1, "tasks.kind")?)?) {
                misfits.push(TaskId::new(row.get(0)?));
            }
        }
        drop(rows);
        drop(select);
        for id in misfits {
            Store(tx).set_status(id, TaskStatus::Cancelled, None)?;
        }
        Ok(())
    }
}

impl Account {
    pub(super) fn clear_failure_left_behind(
        self,
        tx: &Transaction<'_>,
    ) -> Result<(), ProjectError> {
        let current: Option<String> = tx
            .prepare_cached("SELECT failure FROM accounts WHERE id = ?1")?
            .query_row([self.id.get()], |row| row.get(0))?;
        match decode_failure(current.as_deref())? {
            Some(failure) if !self.admits(failure.during) => Store(tx).set_failure(self.id, None),
            _ => Ok(()),
        }
    }
}

pub fn decode_failure(json: Option<&str>) -> Result<Option<Failure>, ProjectError> {
    json.map(serde_json::from_str)
        .transpose()
        .map_err(|_| malformed("accounts.failure"))
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Origin {
    pub by: Requester,
    pub priority: Priority,
    pub pipeline: bool,
}

impl Origin {
    pub const fn of(kind: TaskKind, by: Requester) -> Origin {
        Origin {
            by,
            priority: kind.priority(by),
            pipeline: false,
        }
    }

    pub const fn pipeline(kind: TaskKind) -> Origin {
        Origin {
            pipeline: true,
            ..Origin::of(kind, Requester::Pipeline)
        }
    }
}

impl Store<'_> {
    pub(super) fn flow_origin(
        self,
        account: AccountId,
        kind: TaskKind,
    ) -> Result<Option<Origin>, ProjectError> {
        let tx = self.0;
        let kind_code = to_json(&kind, "tasks.kind")?;
        let row = tx
            .prepare_cached(
                "SELECT requester, pipeline FROM tasks WHERE account_id = ?1 AND kind = ?2 \
                 ORDER BY id DESC LIMIT 1",
            )?
            .query_row((account.get(), kind_code), |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?))
            })
            .optional()?;
        let Some((requester, pipeline)) = row else {
            return Ok(None);
        };
        let by = Requester::parse(&requester).ok_or_else(|| malformed("tasks.requester"))?;
        Ok(Some(Origin {
            pipeline,
            ..Origin::of(kind, by)
        }))
    }

    pub(super) fn enqueue(
        self,
        account: Option<AccountId>,
        kind: TaskKind,
        origin: Origin,
        not_before: OffsetDateTime,
        at: OffsetDateTime,
    ) -> Result<TaskId, ProjectError> {
        let tx = self.0;
        let Origin {
            by,
            priority,
            pipeline,
        } = origin;
        let operator = by == Requester::Operator;
        let flow = kind.flow_states();
        let kind = to_json(&kind, "tasks.kind")?;
        let existing = tx
            .prepare_cached(
                "SELECT id FROM tasks WHERE account_id IS ?1 AND kind = ?2 \
                 AND (status = ?3 OR (?5 AND status = ?4 AND (?6 IS NULL OR created_at >= \
                 ifnull((SELECT max(at) FROM transitions WHERE account = ?1 \
                 AND to_state LIKE ?6 AND from_state NOT LIKE ?6), 0)))) \
                 ORDER BY status = ?3 DESC, id DESC LIMIT 1",
            )?
            .query_row(
                (
                    account.map(AccountId::get),
                    &kind,
                    TaskStatus::Queued.as_str(),
                    TaskStatus::Failed.as_str(),
                    operator,
                    flow,
                ),
                |row| row.get::<_, i64>(0),
            )
            .optional()?;
        if let Some(id) = existing {
            tx.prepare_cached(
                "UPDATE tasks SET status = ?2, \
                 not_before = CASE WHEN status = ?2 THEN min(not_before, ?3) ELSE ?3 END, \
                 priority = max(priority, ?4), \
                 retries = CASE WHEN status = ?2 AND NOT ?5 THEN retries ELSE 0 END, \
                 requester = CASE WHEN ?5 THEN ?6 ELSE requester END, \
                 actor = CASE WHEN ?5 THEN ?6 ELSE actor END, \
                 pipeline = CASE WHEN status = ?2 OR account_id IS NOT NULL THEN max(pipeline, ?7) ELSE ?7 END \
                 WHERE id = ?1",
            )?
            .execute((
                id,
                TaskStatus::Queued.as_str(),
                not_before.unix_timestamp(),
                priority.rank(),
                operator,
                by.as_str(),
                pipeline,
            ))?;
            return Ok(TaskId::new(id));
        }
        tx.prepare_cached(
            "INSERT INTO tasks (account_id, kind, priority, requester, actor, not_before, created_at, status, pipeline) \
             VALUES (?1, ?2, ?3, ?4, ?4, ?5, ?6, ?7, ?8)",
        )?
        .execute((
            account.map(AccountId::get),
            &kind,
            priority.rank(),
            by.as_str(),
            not_before.unix_timestamp(),
            at.unix_timestamp(),
            TaskStatus::Queued.as_str(),
            pipeline,
        ))?;
        Ok(TaskId::new(tx.last_insert_rowid()))
    }
}

macro_rules! queued_select {
    ($tail:literal) => {
        concat!(
            "SELECT t.id, t.account_id, t.kind, t.priority, t.requester, t.retries, t.not_before, \
             a.mode, a.state, a.hold, a.boundary_at IS NOT NULL, t.pipeline \
             FROM tasks t LEFT JOIN accounts a ON a.id = t.account_id WHERE t.status = ?1 ",
            $tail
        )
    };
}

pub(super) const TAKE_NEXT: &str =
    queued_select!("AND +t.not_before <= ?2 ORDER BY t.priority DESC, t.not_before, t.id");
pub(super) const NEXT_DUE: &str = queued_select!("ORDER BY t.not_before");
const QUEUED_TASK: &str = queued_select!("AND t.id = ?2");
const RUNNING_TASK: &str = "SELECT account_id FROM tasks WHERE id = ?1 AND status = ?2";
const OPEN_PIPELINE: &str =
    "SELECT id, account_id FROM tasks WHERE status IN (?1, ?2) AND pipeline = 1";
const OPEN_PIPELINE_OF: &str = "SELECT id, account_id FROM tasks WHERE status IN (?1, ?2) AND pipeline = 1 AND account_id = ?3";

const WORKED_PIPELINE: &str = "SELECT DISTINCT t.id FROM tasks t JOIN attempts a ON a.task_id = t.id \
     WHERE a.id > ?1 AND t.pipeline = 1 AND t.account_id IS NULL ORDER BY t.id";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AttemptMark(i64);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskWait {
    Pending(Option<AccountId>),
    Settled,
}

pub struct TaskWatch {
    conn: Connection,
}

impl TaskWatch {
    pub fn open(dir: &ProjectDir) -> Result<TaskWatch, ProjectError> {
        let (conn, _) = StateStore::open_read_only(&dir.state())?;
        Ok(TaskWatch { conn })
    }

    pub fn wait(&self, task: TaskId) -> Result<TaskWait, ProjectError> {
        let snapshot = self.conn.unchecked_transaction()?;
        task_wait(&snapshot, task)
    }

    pub fn open_pipeline(
        &self,
        account: Option<AccountId>,
        out: &mut Vec<(TaskId, Option<AccountId>)>,
    ) -> Result<(), ProjectError> {
        let statuses = (TaskStatus::Queued.as_str(), TaskStatus::Running.as_str());
        let mut push = |row: &Row<'_>| -> Result<(), ProjectError> {
            out.push((TaskId::new(row.get(0)?), account_id(row)?));
            Ok(())
        };
        match account {
            Some(account) => {
                let mut select = self.conn.prepare_cached(OPEN_PIPELINE_OF)?;
                let mut rows = select.query((statuses.0, statuses.1, account.get()))?;
                while let Some(row) = rows.next()? {
                    push(row)?;
                }
            }
            None => {
                let mut select = self.conn.prepare_cached(OPEN_PIPELINE)?;
                let mut rows = select.query(statuses)?;
                while let Some(row) = rows.next()? {
                    push(row)?;
                }
            }
        }
        Ok(())
    }

    pub fn attempt_mark(&self) -> Result<AttemptMark, ProjectError> {
        Ok(AttemptMark(self.conn.query_row(
            "SELECT ifnull(max(id), 0) FROM attempts",
            [],
            |row| row.get(0),
        )?))
    }

    pub fn worked_pipeline(&self, mark: AttemptMark) -> Result<Vec<TaskId>, ProjectError> {
        let mut select = self.conn.prepare_cached(WORKED_PIPELINE)?;
        let mut rows = select.query([mark.0])?;
        let mut tasks = Vec::new();
        while let Some(row) = rows.next()? {
            tasks.push(TaskId::new(row.get(0)?));
        }
        Ok(tasks)
    }

    pub fn audit_mark(&self) -> Result<AuditMark, ProjectError> {
        AuditMark::read(&self.conn)
    }

    pub fn pipeline_stops(&self, mark: AuditMark) -> Result<Vec<PipelineStop>, ProjectError> {
        PipelineStop::since(&self.conn, mark)
    }
}

pub(crate) fn task_wait(conn: &Connection, task: TaskId) -> Result<TaskWait, ProjectError> {
    let running = conn
        .prepare_cached(RUNNING_TASK)?
        .query_row((task.get(), TaskStatus::Running.as_str()), |row| {
            row.get::<_, Option<i64>>(0)
        })
        .optional()?;
    if let Some(account) = running {
        return Ok(TaskWait::Pending(account.map(AccountId::new)));
    }
    let mut select = conn.prepare_cached(QUEUED_TASK)?;
    let mut rows = select.query((TaskStatus::Queued.as_str(), task.get()))?;
    let Some(row) = rows.next()? else {
        return Ok(TaskWait::Settled);
    };
    let queued = Queued::read(row, account_id(row)?)?;
    Ok(if queued.admitted() && queued.due()?.is_some() {
        TaskWait::Pending(queued.task.account)
    } else {
        TaskWait::Settled
    })
}

struct Queued {
    task: Task,
    not_before: i64,
    account: Option<Account>,
}

fn text<'r>(row: &'r Row<'_>, index: usize, what: &'static str) -> Result<&'r str, ProjectError> {
    row.get_ref(index)?.as_str().map_err(|_| malformed(what))
}

fn account_id(row: &Row<'_>) -> Result<Option<AccountId>, ProjectError> {
    Ok(row.get::<_, Option<i64>>(1)?.map(AccountId::new))
}

impl Queued {
    fn read(row: &Row<'_>, account: Option<AccountId>) -> Result<Queued, ProjectError> {
        let account = match account {
            Some(id) => Some(Account {
                id,
                mode: text(row, 7, "accounts.mode")?
                    .parse()
                    .map_err(|_| malformed("accounts.mode"))?,
                state: state_code(text(row, 8, "accounts.state")?)?,
                hold: hold_json(text(row, 9, "accounts.hold")?)?,
                boundary: Boundary::of(row.get(10)?),
            }),
            None => None,
        };
        let retries: u16 = row.get(5)?;
        Ok(Queued {
            task: Task {
                id: TaskId::new(row.get(0)?),
                account: account.map(|account| account.id),
                kind: kind_json(text(row, 2, "tasks.kind")?)?,
                priority: Priority::from_rank(row.get(3)?)
                    .ok_or_else(|| malformed("tasks.priority"))?,
                by: Requester::parse(text(row, 4, "tasks.requester")?)
                    .ok_or_else(|| malformed("tasks.requester"))?,
                attempt: retries.saturating_add(1),
                pipeline: row.get(11)?,
            },
            not_before: row.get(6)?,
            account,
        })
    }

    fn admitted(&self) -> bool {
        self.account
            .is_none_or(|account| account.admits(self.task.kind))
    }

    fn stopped(&self, at: OffsetDateTime) -> bool {
        self.account
            .is_some_and(|account| account.hold.stops(account.state, self.task.kind, at))
    }

    fn due(&self) -> Result<Option<OffsetDateTime>, ProjectError> {
        let not_before = time(self.not_before)?;
        if !self.stopped(not_before) {
            return Ok(Some(not_before));
        }
        Ok(self
            .account
            .and_then(|account| account.hold.suspended)
            .map(|suspension| suspension.until)
            .filter(|until| !self.stopped(*until)))
    }
}

impl Store<'_> {
    pub(super) fn open_attempt(self, task: TaskId) -> Result<Option<AttemptId>, ProjectError> {
        let tx = self.0;
        Ok(tx
            .prepare_cached("SELECT max(id) FROM attempts WHERE task_id = ?1 AND ended_at IS NULL")?
            .query_row([task.get()], |row| row.get::<_, Option<i64>>(0))?
            .map(AttemptId::new))
    }

    pub(super) fn take_next(
        self,
        running: &Running,
        now: OffsetDateTime,
    ) -> Result<Option<Task>, ProjectError> {
        let tx = self.0;
        if running.alone() {
            return Ok(None);
        }
        let mut select = tx.prepare_cached(TAKE_NEXT)?;
        let mut rows = select.query((TaskStatus::Queued.as_str(), now.unix_timestamp()))?;
        let mut picked = None;
        let mut misfits = Vec::new();
        let mut reserved = false;
        while let Some(row) = rows.next()? {
            let account = account_id(row)?;
            if account.is_some() && running.holds(account) {
                continue;
            }
            let queued = Queued::read(row, account)?;
            let kind = queued.task.kind;
            let alone = matches!(kind, TaskKind::Finish { .. }) && !running.is_empty();
            if account.is_none() {
                if !alone && running.holds(None) {
                    continue;
                }
                if running.reserves(kind) {
                    reserved = true;
                    continue;
                }
            } else if running.holds_writer(kind) || (reserved && kind.yields_to_provision()) {
                continue;
            }
            if !queued.admitted() {
                misfits.push(queued.task.id);
            } else if queued.stopped(now) {
                continue;
            } else if alone {
                break;
            } else {
                picked = Some(queued.task);
                break;
            }
        }
        drop(rows);
        drop(select);
        for id in misfits {
            self.set_status(id, TaskStatus::Cancelled, None)?;
        }
        let Some(task) = picked else {
            return Ok(None);
        };
        self.set_status(task.id, TaskStatus::Running, None)?;
        tx.prepare_cached("INSERT INTO attempts (task_id, started_at) VALUES (?1, ?2)")?
            .execute((task.id.get(), now.unix_timestamp()))?;
        Ok(Some(task))
    }

    pub(super) fn requeue_running(self, at: OffsetDateTime) -> Result<u64, ProjectError> {
        let tx = self.0;
        tx.prepare_cached(
            "UPDATE attempts SET ended_at = ?2, outcome = ?3 WHERE ended_at IS NULL \
             AND task_id IN (SELECT id FROM tasks WHERE status = ?1)",
        )?
        .execute((
            TaskStatus::Running.as_str(),
            at.unix_timestamp(),
            AttemptOutcome::Interrupted.as_str(),
        ))?;
        let requeued = tx
            .prepare_cached("UPDATE tasks SET status = ?2 WHERE status = ?1")?
            .execute((TaskStatus::Running.as_str(), TaskStatus::Queued.as_str()))?;
        Ok(u64::try_from(requeued).unwrap_or(u64::MAX))
    }

    pub(crate) fn open_operator_preflight(
        self,
        at: OffsetDateTime,
    ) -> Result<TaskId, ProjectError> {
        let tx = self.0;
        tx.prepare_cached(
            "INSERT INTO tasks (account_id, kind, priority, requester, actor, not_before, created_at, status, pipeline) \
             VALUES (NULL, ?1, ?2, ?3, ?3, ?4, ?4, ?5, 0)",
        )?
        .execute((
            to_json(&TaskKind::Preflight, "tasks.kind")?,
            Priority::Operator.rank(),
            Requester::Operator.as_str(),
            at.unix_timestamp(),
            TaskStatus::Running.as_str(),
        ))?;
        let task = TaskId::new(tx.last_insert_rowid());
        tx.prepare_cached("INSERT INTO attempts (task_id, started_at) VALUES (?1, ?2)")?
            .execute((task.get(), at.unix_timestamp()))?;
        Ok(task)
    }

    pub(crate) fn close_operator_preflight(
        self,
        task: TaskId,
        failure: Option<&Failure>,
        at: OffsetDateTime,
    ) -> Result<(), ProjectError> {
        let (outcome, status) = match failure {
            None => (AttemptOutcome::Ok, TaskStatus::Done),
            Some(_) => (AttemptOutcome::Failed, TaskStatus::Failed),
        };
        self.settle_attempt(
            task,
            &Settled {
                outcome,
                failure,
                meter_bytes: 0,
                summary: None,
                verdict: None,
                at,
            },
        )?;
        self.set_status(task, status, None)
    }

    pub(super) fn settle_attempt(
        self,
        task: TaskId,
        settled: &Settled<'_>,
    ) -> Result<(), ProjectError> {
        let tx = self.0;
        tx.prepare_cached(
            "UPDATE attempts SET ended_at = ?2, outcome = ?3, error_kind = ?4, error_text = ?5, \
             meter_bytes = ?6, summary = coalesce(?7, summary), verdict = coalesce(?8, verdict) WHERE id = (SELECT max(id) FROM attempts WHERE task_id = ?1 AND ended_at IS NULL)",
        )?
        .execute((
            task.get(),
            settled.at.unix_timestamp(),
            settled.outcome.as_str(),
            settled.failure.map(|failure| failure.kind.as_str()),
            settled.failure.map(|failure| &*failure.text),
            i64::try_from(settled.meter_bytes).unwrap_or(i64::MAX),
            settled.summary,
            settled.verdict.map(Verdict::as_str),
        ))?;
        Ok(())
    }

    pub(super) fn retries(self, task: TaskId) -> Result<Option<u16>, ProjectError> {
        let tx = self.0;
        Ok(tx
            .prepare_cached("SELECT retries FROM tasks WHERE id = ?1")?
            .query_row([task.get()], |row| row.get(0))
            .optional()?)
    }

    pub(super) fn reset_running_retries(
        self,
        account: AccountId,
        kind: TaskKind,
    ) -> Result<(), ProjectError> {
        let tx = self.0;
        tx.prepare_cached(
            "UPDATE tasks SET retries = 0 WHERE account_id = ?1 AND kind = ?2 AND status = ?3",
        )?
        .execute((
            account.get(),
            to_json(&kind, "tasks.kind")?,
            TaskStatus::Running.as_str(),
        ))?;
        Ok(())
    }

    pub(super) fn set_status(
        self,
        task: TaskId,
        status: TaskStatus,
        requeue: Option<(OffsetDateTime, u16)>,
    ) -> Result<(), ProjectError> {
        let tx = self.0;
        match requeue {
            Some((not_before, retries)) => tx
                .prepare_cached(
                    "UPDATE tasks SET status = ?2, not_before = ?3, retries = ?4 WHERE id = ?1",
                )?
                .execute((
                    task.get(),
                    status.as_str(),
                    not_before.unix_timestamp(),
                    retries,
                ))?,
            None => tx
                .prepare_cached("UPDATE tasks SET status = ?2 WHERE id = ?1")?
                .execute((task.get(), status.as_str()))?,
        };
        Ok(())
    }

    pub(super) fn pipeline_queued(
        self,
        account: AccountId,
        kind: TaskKind,
    ) -> Result<bool, ProjectError> {
        let tx = self.0;
        let kind = to_json(&kind, "tasks.kind")?;
        Ok(tx
            .prepare_cached(
                "SELECT 1 FROM tasks WHERE account_id = ?1 AND kind = ?2 AND pipeline = 1 \
                 AND created_at >= ifnull((SELECT max(at) FROM transitions \
                 WHERE account = ?1 AND to_state = ?3), 0) \
                 AND (SELECT count(*) FROM transitions WHERE account = ?1 AND to_state = ?4 \
                 AND id > ifnull((SELECT max(id) FROM transitions \
                 WHERE account = ?1 AND to_state = ?3), 0)) <= 1 LIMIT 1",
            )?
            .exists((
                account.get(),
                &kind,
                JobState::Selected.name(),
                JobState::Ready.name(),
            ))?)
    }

    pub(super) fn queued_kind(
        self,
        account: AccountId,
        kind: TaskKind,
    ) -> Result<bool, ProjectError> {
        let tx = self.0;
        let kind = to_json(&kind, "tasks.kind")?;
        Ok(tx
            .prepare_cached(
                "SELECT 1 FROM tasks WHERE account_id = ?1 AND kind = ?2 AND status = ?3 LIMIT 1",
            )?
            .exists((account.get(), &kind, TaskStatus::Queued.as_str()))?)
    }

    fn queued_twin(self, task: TaskId) -> Result<Option<TaskId>, ProjectError> {
        let tx = self.0;
        Ok(tx
            .prepare_cached(
                "SELECT t.id FROM tasks t JOIN tasks s ON s.id = ?1 \
                 WHERE t.account_id IS s.account_id AND t.kind = s.kind AND t.status = ?2 \
                 AND t.id != ?1 ORDER BY t.id LIMIT 1",
            )?
            .query_row((task.get(), TaskStatus::Queued.as_str()), |row| {
                row.get(0).map(TaskId::new)
            })
            .optional()?)
    }

    pub(super) fn cancel_duplicate(self, task: TaskId) -> Result<(), ProjectError> {
        let tx = self.0;
        let Some(twin) = self.queued_twin(task)? else {
            return Ok(());
        };
        tx.prepare_cached(
            "UPDATE tasks SET not_before = min(tasks.not_before, d.not_before), \
             priority = max(tasks.priority, d.priority), \
             requester = CASE WHEN d.requester = ?3 THEN d.requester ELSE tasks.requester END, \
             actor = CASE WHEN d.requester = ?3 THEN d.actor ELSE tasks.actor END, \
             pipeline = max(tasks.pipeline, d.pipeline) \
             FROM tasks AS d WHERE tasks.id = ?1 AND d.id = ?2",
        )?
        .execute((twin.get(), task.get(), Requester::Operator.as_str()))?;
        self.set_status(task, TaskStatus::Cancelled, None)
    }

    pub(super) fn cancel_scheduled(self) -> Result<(), ProjectError> {
        let tx = self.0;
        tx.prepare_cached(
            "UPDATE tasks SET status = ?1 WHERE status = ?2 AND requester = ?3 AND retries = 0",
        )?
        .execute((
            TaskStatus::Cancelled.as_str(),
            TaskStatus::Queued.as_str(),
            Requester::Schedule.as_str(),
        ))?;
        Ok(())
    }

    pub(super) fn next_due(self) -> Result<Option<OffsetDateTime>, ProjectError> {
        let tx = self.0;
        let mut select = tx.prepare_cached(NEXT_DUE)?;
        let mut rows = select.query([TaskStatus::Queued.as_str()])?;
        let mut earliest: Option<OffsetDateTime> = None;
        while let Some(row) = rows.next()? {
            let queued = Queued::read(row, account_id(row)?)?;
            if earliest.is_some_and(|earliest| earliest.unix_timestamp() <= queued.not_before) {
                break;
            }
            if !queued.admitted() {
                continue;
            }
            if let Some(due) = queued.due()? {
                earliest = Some(earliest.map_or(due, |earliest| earliest.min(due)));
            }
        }
        Ok(earliest)
    }

    pub(super) fn runs_task(self, account: AccountId) -> Result<bool, ProjectError> {
        let tx = self.0;
        Ok(tx
            .prepare_cached("SELECT 1 FROM tasks WHERE account_id = ?1 AND status = ?2 LIMIT 1")?
            .exists((account.get(), TaskStatus::Running.as_str()))?)
    }
}

impl Account {
    pub(super) fn retry_failed(
        &self,
        tx: &Transaction<'_>,
        by: Requester,
        at: OffsetDateTime,
    ) -> Result<Vec<TaskId>, ProjectError> {
        let deciding = self.hold.decision.is_some_and(Decision::blocks);
        let mut failed = Vec::new();
        let mut select = tx.prepare_cached(
            "SELECT id, kind FROM tasks WHERE account_id = ?1 AND status = ?2 ORDER BY id",
        )?;
        let mut rows = select.query((self.id.get(), TaskStatus::Failed.as_str()))?;
        while let Some(row) = rows.next()? {
            let kind = kind_json(text(row, 1, "tasks.kind")?)?;
            if !(deciding && kind.is_cutover()) && self.admits(kind) {
                failed.push(TaskId::new(row.get(0)?));
            }
        }
        drop(rows);
        drop(select);
        let mut retried = Vec::with_capacity(failed.len());
        for id in failed {
            let queued = match Store(tx).queued_twin(id)? {
                Some(twin) => {
                    Store(tx).set_status(id, TaskStatus::Cancelled, None)?;
                    tx.prepare_cached(
                        "UPDATE tasks SET not_before = min(not_before, ?2), retries = 0 WHERE id = ?1",
                    )?
                    .execute((twin.get(), at.unix_timestamp()))?;
                    twin
                }
                None => {
                    Store(tx).set_status(id, TaskStatus::Queued, Some((at, 0)))?;
                    id
                }
            };
            if by == Requester::Operator {
                tx.prepare_cached("UPDATE tasks SET requester = ?2, actor = ?2 WHERE id = ?1")?
                    .execute((queued.get(), by.as_str()))?;
            }
            retried.push(queued);
        }
        Ok(retried)
    }
}

impl Store<'_> {
    pub(crate) fn admitted(self, id: AccountId, kind: TaskKind) -> Result<bool, ProjectError> {
        let tx = self.0;
        Ok(Account::load(tx, id)?.is_some_and(|account| account.admits(kind)))
    }

    pub(super) fn set_failure(
        self,
        account: AccountId,
        failure: Option<&Failure>,
    ) -> Result<(), ProjectError> {
        let tx = self.0;
        let json = failure
            .map(|failure| to_json(failure, "accounts.failure"))
            .transpose()?;
        tx.prepare_cached("UPDATE accounts SET failure = ?2 WHERE id = ?1")?
            .execute((account.get(), json))?;
        Ok(())
    }

    pub(super) fn clear_failure_of(
        self,
        account: AccountId,
        kind: TaskKind,
    ) -> Result<(), ProjectError> {
        let tx = self.0;
        tx.prepare_cached(
            "UPDATE accounts SET failure = NULL \
             WHERE id = ?1 AND json_extract(failure, '$.during.type') = ?2",
        )?
        .execute((account.get(), kind.name()))?;
        Ok(())
    }

    pub(super) fn account_ids(self, open: bool) -> Result<Vec<AccountId>, ProjectError> {
        let tx = self.0;
        let mut ids = Vec::new();
        let mut push = |row: &Row<'_>| -> Result<(), ProjectError> {
            ids.push(AccountId::new(row.get(0)?));
            Ok(())
        };
        if open {
            let mut select = tx.prepare_cached(concat!(
                "SELECT id FROM accounts WHERE ",
                open_account!(),
                " ORDER BY id"
            ))?;
            let mut rows = select.query(OPEN_ACCOUNT)?;
            while let Some(row) = rows.next()? {
                push(row)?;
            }
        } else {
            let mut select = tx.prepare_cached("SELECT id FROM accounts ORDER BY id")?;
            let mut rows = select.query([])?;
            while let Some(row) = rows.next()? {
                push(row)?;
            }
        }
        Ok(ids)
    }

    pub(super) fn account_states(self) -> Result<Vec<(AccountId, JobState)>, ProjectError> {
        let tx = self.0;
        let mut select = tx.prepare_cached("SELECT id, state FROM accounts ORDER BY id")?;
        let mut rows = select.query([])?;
        let mut states = Vec::new();
        while let Some(row) = rows.next()? {
            let state = state_code(text(row, 1, "accounts.state")?)?;
            states.push((AccountId::new(row.get(0)?), state));
        }
        Ok(states)
    }

    pub(super) fn selected_count(self) -> Result<usize, ProjectError> {
        let tx = self.0;
        let selected: i64 = tx
            .prepare_cached(
                "SELECT count(*) FROM accounts WHERE state != ?1 AND state NOT LIKE ?2",
            )?
            .query_row((JobState::Discovered.name(), CLOSED_SKIPPED), |row| {
                row.get(0)
            })?;
        Ok(usize::try_from(selected).unwrap_or(usize::MAX))
    }

    pub(super) fn empty_run(self) -> Result<Option<EmptyRun>, ProjectError> {
        let tx = self.0;
        let (total, selected): (i64, i64) = tx
            .prepare_cached(
                "SELECT count(*), coalesce(sum(state != ?1 AND state NOT LIKE ?2), 0) FROM accounts",
            )?
            .query_row((JobState::Discovered.name(), CLOSED_SKIPPED), |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?;
        Ok(match (total, selected) {
            (0, _) => Some(EmptyRun::NoAccounts),
            (_, 0) => Some(EmptyRun::NoneSelected),
            _ => None,
        })
    }

    pub(super) fn has_open_work(self) -> Result<bool, ProjectError> {
        let tx = self.0;
        let running: bool = tx
            .prepare_cached("SELECT EXISTS (SELECT 1 FROM tasks WHERE status = ?1)")?
            .query_row([TaskStatus::Running.as_str()], |row| row.get(0))?;
        Ok(running || self.next_due()?.is_some())
    }

    pub(super) fn source_address(self, id: AccountId) -> Result<Box<str>, ProjectError> {
        let tx = self.0;
        let address: String = tx
            .prepare_cached(
                "SELECT p.address FROM accounts c JOIN principals p ON p.id = c.principal \
                 WHERE c.id = ?1",
            )?
            .query_row([id.get()], |row| row.get(0))?;
        Ok(address.into_boxed_str())
    }

    pub(super) fn open_accounts(self, boundary: Boundary) -> Result<bool, ProjectError> {
        let tx = self.0;
        let [discovered, completed, skipped] = OPEN_ACCOUNT;
        Ok(tx
            .prepare_cached(concat!(
                "SELECT EXISTS (SELECT 1 FROM accounts WHERE (boundary_at IS NOT NULL) = ?4 AND ",
                open_account!(),
                ")"
            ))?
            .query_row(
                (discovered, completed, skipped, boundary.crossed()),
                |row| row.get(0),
            )?)
    }

    pub(super) fn start_boundary(
        self,
        account: AccountId,
        at: OffsetDateTime,
    ) -> Result<(), ProjectError> {
        let tx = self.0;
        tx.prepare_cached(
            "UPDATE accounts SET boundary_at = ifnull(boundary_at, ?2), \
             switch_started_at = ifnull(switch_started_at, ?2) WHERE id = ?1",
        )?
        .execute((account.get(), at.unix_timestamp()))?;
        Ok(())
    }

    pub(super) fn restart(
        self,
        account: AccountId,
        at: OffsetDateTime,
    ) -> Result<(), ProjectError> {
        let tx = self.0;
        tx.prepare_cached(
            "UPDATE tasks SET status = ?2 WHERE account_id = ?1 AND status IN (?3, ?4)",
        )?
        .execute((
            account.get(),
            TaskStatus::Cancelled.as_str(),
            TaskStatus::Queued.as_str(),
            TaskStatus::Failed.as_str(),
        ))?;
        retire_archives(tx, account, at)?;
        tx.prepare_cached(
            "UPDATE accounts SET failure = NULL, switch_started_at = NULL, boundary_at = NULL, \
             last_delta_at = NULL, last_import_at = NULL WHERE id = ?1",
        )?
        .execute([account.get()])?;
        Ok(())
    }

    pub(super) fn suspended(self) -> Result<Vec<AccountId>, ProjectError> {
        let tx = self.0;
        let mut select = tx.prepare_cached(
            "SELECT id FROM accounts WHERE json_extract(hold, '$.suspended') IS NOT NULL",
        )?;
        let rows = select.query_map([], |row| row.get(0).map(AccountId::new))?;
        rows.map(|row| row.map_err(ProjectError::from)).collect()
    }

    pub(super) fn meter_history(
        self,
        since: OffsetDateTime,
    ) -> Result<Vec<(AccountId, OffsetDateTime, u64)>, ProjectError> {
        let tx = self.0;
        let mut select = tx.prepare_cached(
            "SELECT t.account_id, a.ended_at, a.meter_bytes FROM attempts a \
             JOIN tasks t ON t.id = a.task_id WHERE t.account_id IS NOT NULL \
             AND a.ended_at >= ?1 AND a.meter_bytes > 0 ORDER BY a.ended_at, a.id",
        )?;
        let mut rows = select.query([since.unix_timestamp()])?;
        let mut history = Vec::new();
        while let Some(row) = rows.next()? {
            history.push((
                AccountId::new(row.get(0)?),
                time(row.get(1)?)?,
                u64::try_from(row.get::<_, i64>(2)?)
                    .map_err(|_| malformed("attempts.meter_bytes"))?,
            ));
        }
        Ok(history)
    }
}
