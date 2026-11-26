/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::HashSet;
use std::fmt::Write;
use std::path::Path;

use rusqlite::{Connection, OptionalExtension, Transaction};
use time::OffsetDateTime;
use vandelay_connect::csv::{SelectedAddress, Selection};

use super::action::Target;
use super::admission::Admission;
use super::command::Initiator;
use super::error::ActionError;
use super::schedule::Schedules;
use super::store::{Account, Origin, Store, to_json};
use crate::flow::fields::FieldId;
use crate::jobs::{
    AccountId, CutoverMode, FailureKind, JobEvent, JobState, SkipReason, TaskKind, TaskStatus,
};
use crate::plan::{Plan, Scope};
use crate::preflight::report::PreflightRefusal;
use crate::project::ProjectError;
use crate::project::binding::follow_mode;
use crate::state::audit::{AuditAction, AuditEntry, PIPELINE_STOP, PipelineStop};

const UNMATCHED_SHOWN: usize = 20;
pub(crate) const TARGET_COLUMN_IGNORED: &str =
    "selection.csv column target is ignored; set targets with `migrate account-set`";
const SELECTION: &str = "selection";
const SELECTED_IDLE: &str = "SELECT c.id FROM accounts c WHERE c.state = ?1 AND NOT EXISTS \
     (SELECT 1 FROM tasks t WHERE t.account_id = c.id AND t.status = ?2) \
     AND (SELECT r.actor FROM transitions r WHERE r.account = c.id ORDER BY r.id DESC LIMIT 1) = ?3 \
     ORDER BY c.id";
const PROVISION_RUNNING: &str =
    "SELECT EXISTS (SELECT 1 FROM tasks WHERE account_id IS NULL AND kind = ?1 AND status = ?2)";

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(super) enum Stopped {
    #[error("selection.account {0} is not in the source inventory")]
    AccountMissing(Box<str>),
    #[error("selection.account is not set and the source lists {0} accounts; name one")]
    AccountUnnamed(usize),
    #[error("selection.account is not set and the source inventory has no accounts")]
    NoAccounts,
    #[error("selection.csv: {0}")]
    CsvUnreadable(Box<str>),
    #[error("selection.csv names no account")]
    CsvEmpty,
    #[error("selection.csv: {0}")]
    CsvUnmatched(Box<str>),
}

impl Stopped {
    pub fn into_action(self) -> ActionError {
        let field = match self {
            Stopped::AccountMissing(_) | Stopped::AccountUnnamed(_) | Stopped::NoAccounts => {
                FieldId::SelectionAccount
            }
            Stopped::CsvUnreadable(_) | Stopped::CsvEmpty | Stopped::CsvUnmatched(_) => {
                FieldId::SelectionCsv
            }
        };
        ActionError::Stage {
            field,
            text: self.to_string().into_boxed_str(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Selected {
    Done,
    TargetColumnIgnored,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OperatorSkips {
    Kept,
    Lifted,
}

impl OperatorSkips {
    const fn event(self, state: JobState, event: JobEvent) -> Option<JobEvent> {
        match (state, event, self) {
            (JobState::Discovered, event, _) => Some(event),
            (
                JobState::Skipped {
                    reason: SkipReason::Operator,
                },
                JobEvent::Select,
                OperatorSkips::Lifted,
            ) => Some(JobEvent::Unskip),
            _ => None,
        }
    }
}

pub(super) struct Stage<'p> {
    plan: &'p Plan,
    schedules: Schedules,
    at: OffsetDateTime,
}

impl<'p> Stage<'p> {
    pub const fn new(plan: &'p Plan, schedules: Schedules, at: OffsetDateTime) -> Stage<'p> {
        Stage {
            plan,
            schedules,
            at,
        }
    }

    pub fn project_done(
        &self,
        tx: &Transaction<'_>,
        kind: TaskKind,
        admission: &Admission,
    ) -> Result<Vec<AccountId>, ProjectError> {
        let followed = follow_mode(tx, self.plan.cutover.mode)?;
        match kind {
            TaskKind::Discover if admission.identities.other_inventory(tx)? => self.stopped(
                tx,
                kind,
                FailureKind::Usage,
                &PreflightRefusal::OtherSource.to_string(),
            )?,
            TaskKind::Discover => match self.select(tx)? {
                Ok(selected) => {
                    if selected == Selected::TargetColumnIgnored {
                        self.audit(tx, SELECTION, TARGET_COLUMN_IGNORED)?;
                    }
                    self.queue(tx, None, TaskKind::Preflight)
                }
                Err(stopped) => self.stopped(tx, kind, FailureKind::Usage, &stopped.to_string()),
            }?,
            TaskKind::Preflight => match admission.admit(tx)? {
                None => self.queue(tx, None, TaskKind::Provision),
                Some(refusal) => self.stopped(
                    tx,
                    TaskKind::Provision,
                    FailureKind::Usage,
                    &refusal.to_string(),
                ),
            }?,
            TaskKind::Provision => self.first_copies(tx)?,
            TaskKind::Archive
            | TaskKind::Export { .. }
            | TaskKind::Switch
            | TaskKind::CatchUp
            | TaskKind::Verify { .. }
            | TaskKind::Finish { .. } => {}
        }
        Ok(followed)
    }

    pub fn copy_done(
        &self,
        tx: &Transaction<'_>,
        kind: TaskKind,
        before: JobState,
        account: &Account,
    ) -> Result<(), ProjectError> {
        if kind != TaskKind::Archive
            || !self.plan.cutover.auto_switch
            || account.mode != CutoverMode::Proxy
            || before == JobState::Ready
            || account.state != JobState::Ready
            || !Store(tx).pipeline_queued(account.id, kind)?
        {
            return Ok(());
        }
        let after =
            match account.transition(tx, JobEvent::SwitchRequested, self.schedules, self.at)? {
                Ok(after) => after,
                Err(refused) => {
                    return self.stopped(
                        tx,
                        TaskKind::Switch,
                        FailureKind::Usage,
                        &refused.to_string(),
                    );
                }
            };
        match Target::flow(after.state) {
            Some(Target::Account(kind)) if after.admits(kind) => {
                self.queue(tx, Some(after.id), kind)
            }
            Some(Target::Account(_) | Target::Project(_)) | None => Ok(()),
        }
    }

    pub fn stopped(
        &self,
        tx: &Transaction<'_>,
        stage: TaskKind,
        kind: FailureKind,
        error: &str,
    ) -> Result<(), ProjectError> {
        let stop = PipelineStop {
            stage,
            kind,
            error: error.into(),
        };
        let detail = serde_json::to_string(&stop).map_err(|_| ProjectError::StateMalformed {
            what: "audit.detail",
        })?;
        self.audit(tx, PIPELINE_STOP, &detail)
    }

    fn audit(&self, tx: &Transaction<'_>, object: &str, detail: &str) -> Result<(), ProjectError> {
        AuditEntry {
            at: self.at,
            actor: &Initiator::Pipeline.actor(),
            action: AuditAction::Action,
            object,
            detail: Some(detail),
        }
        .append(tx)
    }

    pub fn select_for_operator(
        &self,
        tx: &Transaction<'_>,
    ) -> Result<Result<Selected, Stopped>, ProjectError> {
        if Self::has_accounts(tx)? {
            self.select(tx)
        } else {
            Ok(Ok(Selected::Done))
        }
    }

    fn has_accounts(tx: &Transaction<'_>) -> Result<bool, ProjectError> {
        Ok(
            tx.query_row("SELECT EXISTS (SELECT 1 FROM accounts)", [], |row| {
                row.get(0)
            })?,
        )
    }

    fn queue(
        &self,
        tx: &Transaction<'_>,
        account: Option<AccountId>,
        kind: TaskKind,
    ) -> Result<(), ProjectError> {
        Store(tx)
            .enqueue(account, kind, Origin::pipeline(kind), self.at, self.at)
            .map(drop)
    }

    fn select(&self, tx: &Transaction<'_>) -> Result<Result<Selected, Stopped>, ProjectError> {
        match self.plan.scope {
            Scope::Account => self
                .select_account(tx)
                .map(|done| done.map(|()| Selected::Done)),
            Scope::Server => match &self.plan.selection.csv {
                Some(path) => self.select_csv(tx, path, OperatorSkips::Kept),
                None => self.select_server(tx).map(|()| Ok(Selected::Done)),
            },
        }
    }

    fn select_server(&self, tx: &Transaction<'_>) -> Result<(), ProjectError> {
        let selection = &self.plan.selection;
        if !selection.all {
            return Ok(());
        }
        let skips = self.plan.skipped_addresses();
        let mut chosen = Vec::new();
        {
            let mut select = tx.prepare_cached(
                "SELECT c.id, p.address, p.disabled, p.size FROM accounts c \
                 JOIN principals p ON p.id = c.principal WHERE c.state IN (?1, ?2) ORDER BY c.id",
            )?;
            let mut rows =
                select.query([JobState::Discovered.name(), JobState::Selected.name()])?;
            while let Some(row) = rows.next()? {
                let id = AccountId::new(row.get(0)?);
                let address: String = row.get(1)?;
                if skips.contains(address.as_str()) {
                    chosen.push((id, JobEvent::Skip(SkipReason::Operator)));
                    continue;
                }
                let disabled: bool = row.get(2)?;
                let empty = row.get::<_, Option<i64>>(3)? == Some(0);
                if (disabled && !selection.include_disabled) || (empty && !selection.include_empty)
                {
                    continue;
                }
                chosen.push((id, JobEvent::Select));
            }
        }
        self.narrow(tx, &chosen)?;
        self.apply(tx, chosen, OperatorSkips::Kept)
    }

    fn select_csv(
        &self,
        tx: &Transaction<'_>,
        path: &Path,
        operator: OperatorSkips,
    ) -> Result<Result<Selected, Stopped>, ProjectError> {
        let file = match Selection::read_file(path) {
            Ok(file) => file,
            Err(error) => return Ok(Err(Stopped::CsvUnreadable(error.to_string().into()))),
        };
        if file.rows.is_empty() {
            return Ok(Err(Stopped::CsvEmpty));
        }
        let matched = match match_selection(tx, &file)? {
            Ok(matched) => matched,
            Err(text) => return Ok(Err(Stopped::CsvUnmatched(text))),
        };
        let skips = self.plan.skipped_addresses();
        let chosen: Vec<_> = matched
            .into_iter()
            .map(|(id, row)| {
                let event = if skips.contains(row.address.as_str()) {
                    JobEvent::Skip(SkipReason::Operator)
                } else {
                    JobEvent::Select
                };
                (id, event)
            })
            .collect();
        self.narrow(tx, &chosen)?;
        self.apply(tx, chosen, operator)?;
        Ok(Ok(if file.target_column {
            Selected::TargetColumnIgnored
        } else {
            Selected::Done
        }))
    }

    fn select_account(&self, tx: &Transaction<'_>) -> Result<Result<(), Stopped>, ProjectError> {
        let found = match &self.plan.selection.account {
            Some(named) => {
                let found = tx
                    .prepare_cached(
                        "SELECT c.id, p.address FROM accounts c JOIN principals p \
                         ON p.id = c.principal WHERE p.address = ?1",
                    )?
                    .query_row([named.as_str()], |row| {
                        Ok((AccountId::new(row.get(0)?), row.get::<_, String>(1)?))
                    })
                    .optional()?;
                match found {
                    Some(found) => found,
                    None => return Ok(Err(Stopped::AccountMissing(named.as_str().into()))),
                }
            }
            None => {
                let mut select = tx.prepare_cached(
                    "SELECT c.id, p.address FROM accounts c JOIN principals p \
                     ON p.id = c.principal ORDER BY c.id LIMIT 2",
                )?;
                let mut rows = select.query_map([], |row| {
                    Ok((AccountId::new(row.get(0)?), row.get::<_, String>(1)?))
                })?;
                match (rows.next().transpose()?, rows.next().transpose()?) {
                    (Some(only), None) => only,
                    (None, _) => return Ok(Err(Stopped::NoAccounts)),
                    (Some(_), Some(_)) => {
                        let count: i64 =
                            tx.query_row("SELECT count(*) FROM accounts", [], |row| row.get(0))?;
                        return Ok(Err(Stopped::AccountUnnamed(
                            usize::try_from(count).unwrap_or(usize::MAX),
                        )));
                    }
                }
            }
        };
        let (id, address) = found;
        let event = if self.plan.skipped_addresses().contains(address.as_str()) {
            JobEvent::Skip(SkipReason::Operator)
        } else {
            JobEvent::Select
        };
        self.apply(tx, vec![(id, event)], OperatorSkips::Kept)
            .map(Ok)
    }

    fn narrow(
        &self,
        tx: &Transaction<'_>,
        chosen: &[(AccountId, JobEvent)],
    ) -> Result<(), ProjectError> {
        let provisioning: bool = tx.prepare_cached(PROVISION_RUNNING)?.query_row(
            (
                to_json(&TaskKind::Provision, "tasks.kind")?,
                TaskStatus::Running.as_str(),
            ),
            |row| row.get(0),
        )?;
        if provisioning {
            return Ok(());
        }
        let kept: HashSet<AccountId> = chosen.iter().map(|(id, _)| *id).collect();
        let mut dropped = Vec::new();
        {
            let mut select = tx.prepare_cached(SELECTED_IDLE)?;
            let mut rows = select.query((
                JobState::Selected.name(),
                TaskStatus::Running.as_str(),
                Initiator::Pipeline.actor(),
            ))?;
            while let Some(row) = rows.next()? {
                let id = AccountId::new(row.get(0)?);
                if !kept.contains(&id) {
                    dropped.push(id);
                }
            }
        }
        for id in dropped {
            if let Some(account) = Account::load(tx, id)? {
                account
                    .transition(tx, JobEvent::Deselect, self.schedules, self.at)?
                    .ok();
            }
        }
        Ok(())
    }

    fn apply(
        &self,
        tx: &Transaction<'_>,
        chosen: Vec<(AccountId, JobEvent)>,
        skips: OperatorSkips,
    ) -> Result<(), ProjectError> {
        for (id, event) in chosen {
            if let Some(account) = Account::load(tx, id)?
                && let Some(event) = skips.event(account.state, event)
            {
                account.transition(tx, event, self.schedules, self.at)?.ok();
            }
        }
        Ok(())
    }

    fn first_copies(&self, tx: &Transaction<'_>) -> Result<(), ProjectError> {
        let mut ids = Vec::new();
        {
            let mut select =
                tx.prepare_cached("SELECT id FROM accounts WHERE state IN (?1, ?2) ORDER BY id")?;
            let mut rows =
                select.query([JobState::Selected.name(), JobState::Provisioned.name()])?;
            while let Some(row) = rows.next()? {
                ids.push(AccountId::new(row.get(0)?));
            }
        }
        for id in ids {
            let Some(account) = Account::load(tx, id)? else {
                continue;
            };
            if let Some(Target::Account(kind)) = Target::pipeline(account.mode, account.state)
                && account.admits(kind)
            {
                self.queue(tx, Some(id), kind)?;
            }
        }
        Ok(())
    }
}

pub(crate) type Matched<'s> = Vec<(AccountId, &'s SelectedAddress)>;

pub(crate) fn match_selection<'s>(
    conn: &Connection,
    selection: &'s Selection,
) -> Result<Result<Matched<'s>, Box<str>>, ProjectError> {
    let mut matched = Vec::with_capacity(selection.rows.len());
    let mut unmatched: Vec<&SelectedAddress> = Vec::new();
    let mut select = conn.prepare_cached(
        "SELECT c.id FROM accounts c JOIN principals p ON p.id = c.principal \
         WHERE p.address = ?1",
    )?;
    for row in &selection.rows {
        match select
            .query_row([row.address.as_str()], |found| found.get(0))
            .optional()?
        {
            Some(id) => matched.push((AccountId::new(id), row)),
            None => unmatched.push(row),
        }
    }
    if unmatched.is_empty() {
        return Ok(Ok(matched));
    }
    unmatched.sort_unstable_by_key(|row| row.line);
    let mut text = String::new();
    let _ = write!(
        text,
        "{} {} no account of the project:",
        unmatched.len(),
        if unmatched.len() == 1 {
            "address matches"
        } else {
            "addresses match"
        }
    );
    for row in unmatched.iter().take(UNMATCHED_SHOWN) {
        let _ = write!(text, " line {} {},", row.line, row.address.as_str());
    }
    text.pop();
    if let Some(more) = unmatched.len().checked_sub(UNMATCHED_SHOWN)
        && more > 0
    {
        let _ = write!(text, "; and {more} more");
    }
    Ok(Err(text.into_boxed_str()))
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CsvSaved {
    Unchanged,
    Selected(Selected),
    Stopped(Box<str>),
}

impl CsvSaved {
    pub(crate) const fn moved(&self) -> bool {
        matches!(self, CsvSaved::Selected(_))
    }

    pub(crate) fn warning(self) -> Option<Box<str>> {
        match self {
            CsvSaved::Selected(Selected::TargetColumnIgnored) => {
                Some(Box::from(TARGET_COLUMN_IGNORED))
            }
            CsvSaved::Stopped(warning) => Some(warning),
            CsvSaved::Unchanged | CsvSaved::Selected(Selected::Done) => None,
        }
    }
}

impl Plan {
    pub(crate) fn select_saved_csv(
        &self,
        tx: &Transaction<'_>,
        before: &Plan,
        root: &Path,
        at: OffsetDateTime,
    ) -> Result<CsvSaved, ProjectError> {
        let Some(path) = self.selection.csv.as_deref() else {
            return Ok(CsvSaved::Unchanged);
        };
        let unchanged =
            before.scope == Scope::Server && before.selection.csv.as_deref() == Some(path);
        if self.scope != Scope::Server || unchanged || !Stage::has_accounts(tx)? {
            return Ok(CsvSaved::Unchanged);
        }
        let stage = Stage::new(self, Schedules::of(&self.cutover), at);
        Ok(
            match stage.select_csv(tx, &root.join(path), OperatorSkips::Lifted)? {
                Ok(selected) => CsvSaved::Selected(selected),
                Err(stopped) => CsvSaved::Stopped(stopped.to_string().into_boxed_str()),
            },
        )
    }

    pub(super) fn skipped_addresses(&self) -> HashSet<&str> {
        self.accounts
            .iter()
            .filter(|account| account.skip)
            .map(|account| account.address.as_str())
            .collect()
    }
}
