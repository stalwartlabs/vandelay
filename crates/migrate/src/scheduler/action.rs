/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::borrow::Cow;
use std::cmp::Reverse;
use std::collections::HashSet;
use std::mem;

use rusqlite::Transaction;
use time::OffsetDateTime;

use serde::Serialize;

use super::admission::Admission;
use super::checklist;
use super::command::{Accounts, Command, Initiator};
use super::confirm::{self, Basis};
use super::domain::Domain;
use super::error::{AccountList, ActionError, StateCounts};
use super::pipeline::{Selected, Stage, TARGET_COLUMN_IGNORED};
use super::schedule::Schedules;
use super::store::{Account, Origin, Store};
use crate::flow::api::{ActionChoice, Confirmation, FinishStep, FinishSteps};
use crate::flow::id::ActionId;
use crate::jobs::{
    AccountId, Boundary, Choice, CutoverMode, Decision, ExportKind, Hold, InvalidTransition,
    JobEvent, JobState, Priority, Requester, SkipReason, TaskId, TaskKind, VerifyDepth,
};
use crate::plan::Plan;
use crate::project::ProjectError;
use crate::project::binding::follow_mode;
use crate::state::audit::{AuditAction, AuditEntry};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Account(TaskKind),
    Project(TaskKind),
}

impl Target {
    pub const fn pipeline(mode: CutoverMode, state: JobState) -> Option<Target> {
        match (mode, state) {
            (CutoverMode::Proxy, JobState::Selected) => Some(Target::Account(TaskKind::Archive)),
            (CutoverMode::Domain | CutoverMode::None, JobState::Selected) => {
                Some(Target::Project(TaskKind::Provision))
            }
            (CutoverMode::Domain | CutoverMode::None, JobState::Provisioned) => {
                Some(Target::Account(TaskKind::Export {
                    mode: ExportKind::Full,
                }))
            }
            _ => None,
        }
    }

    pub const fn delta(mode: CutoverMode, state: JobState, boundary: Boundary) -> Option<Target> {
        match state {
            JobState::Discovered
            | JobState::Selected
            | JobState::Switching { .. }
            | JobState::Completed
            | JobState::Skipped { .. } => None,
            _ if boundary.crossed() => Some(Target::Account(TaskKind::CatchUp)),
            JobState::Archiving | JobState::Ready if matches!(mode, CutoverMode::Proxy) => {
                Some(Target::Account(TaskKind::Archive))
            }
            JobState::Provisioned | JobState::Copying | JobState::Synced | JobState::Verified
                if !matches!(mode, CutoverMode::Proxy) =>
            {
                Some(Target::Account(TaskKind::Export {
                    mode: ExportKind::FullKeywords,
                }))
            }
            _ => None,
        }
    }

    pub const fn flow(state: JobState) -> Option<Target> {
        if state.is_switching() {
            Some(Target::Account(TaskKind::Switch))
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    Pause,
    Resume,
    Skip,
    Unskip,
    Run,
    Delta,
    Switch,
    Decide(Choice),
    Verify(VerifyDepth),
    Close,
    Select { selected: bool },
    Deselect,
}

impl Op {
    pub const fn of(command: &Command) -> Option<Op> {
        Some(match command {
            Command::Run { .. } => Op::Run,
            Command::Delta { .. } => Op::Delta,
            Command::Pause { .. } => Op::Pause,
            Command::Resume { .. } => Op::Resume,
            Command::Skip { .. } => Op::Skip,
            Command::Unskip { .. } => Op::Unskip,
            Command::Switch { .. } => Op::Switch,
            Command::Decide { answer, .. } => Op::Decide(answer.choice()),
            Command::Verify { depth, .. } => Op::Verify(*depth),
            Command::Complete { .. } => Op::Close,
            Command::Select { selected, .. } => Op::Select {
                selected: *selected,
            },
            Command::Deselect { .. } => Op::Deselect,
            _ => return None,
        })
    }

    pub const fn event(self, state: JobState) -> Option<JobEvent> {
        match self {
            Op::Pause => Some(JobEvent::Pause),
            Op::Resume => Some(JobEvent::Resume),
            Op::Skip => Some(JobEvent::Skip(SkipReason::Operator)),
            Op::Unskip => Some(JobEvent::Unskip),
            Op::Run if matches!(state, JobState::Discovered) => Some(JobEvent::Select),
            Op::Switch => Some(JobEvent::SwitchRequested),
            Op::Decide(choice) => Some(JobEvent::Decide(choice)),
            Op::Close => Some(JobEvent::Close),
            Op::Select { selected: true } => match state {
                JobState::Discovered => Some(JobEvent::Select),
                JobState::Skipped { .. } => Some(JobEvent::Unskip),
                _ => None,
            },
            Op::Select { selected: false } => match state {
                JobState::Skipped { .. } => None,
                _ => Some(JobEvent::Skip(SkipReason::Operator)),
            },
            Op::Deselect => match state {
                JobState::Selected => Some(JobEvent::Deselect),
                JobState::Discovered | JobState::Skipped { .. } => None,
                _ => Some(JobEvent::Skip(SkipReason::Operator)),
            },
            Op::Run | Op::Delta | Op::Verify(_) => None,
        }
    }

    const fn selects(self) -> bool {
        matches!(self, Op::Run | Op::Unskip | Op::Select { selected: true })
    }

    const fn needs_task(self) -> bool {
        matches!(self, Op::Delta | Op::Verify(_))
    }

    pub const fn follow(
        self,
        mode: CutoverMode,
        state: JobState,
        boundary: Boundary,
    ) -> Option<Target> {
        match self {
            Op::Run => Target::pipeline(mode, state),
            Op::Delta => Target::delta(mode, state, boundary),
            Op::Switch | Op::Decide(_) => Target::flow(state),
            Op::Verify(depth) => match state {
                JobState::Synced | JobState::Switched | JobState::Verified => {
                    Some(Target::Account(TaskKind::Verify { depth }))
                }
                _ => None,
            },
            Op::Pause
            | Op::Resume
            | Op::Skip
            | Op::Unskip
            | Op::Close
            | Op::Select { .. }
            | Op::Deselect => None,
        }
    }
}

#[derive(Serialize)]
pub(crate) struct AuditDetail<'a> {
    pub(crate) accounts: &'a [AccountId],
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) domain: Option<&'a str>,
    pub(crate) choice: ActionChoice,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Applied {
    pub tasks: Vec<TaskId>,
    pub accounts: Box<[AccountId]>,
    pub followed: Vec<AccountId>,
    pub warnings: Vec<&'static str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Exact,
    Eligible,
}

#[derive(Default)]
struct Picked {
    tasks: Vec<TaskId>,
    kept: Vec<AccountId>,
    unchanged: usize,
    left: Vec<JobState>,
    starts_writes: bool,
    basis: Vec<(AccountId, Basis)>,
}

impl Picked {
    fn counts(&self) -> StateCounts {
        let mut names: Vec<&'static str> = self.left.iter().map(|state| state.name()).collect();
        names.sort_unstable();
        let mut counts: Vec<(&'static str, u32)> = Vec::new();
        for name in names {
            match counts.last_mut() {
                Some((last, count)) if *last == name => *count += 1,
                _ => counts.push((name, 1)),
            }
        }
        counts.sort_by_key(|&(_, count)| Reverse(count));
        StateCounts(counts.into_boxed_slice())
    }
}

struct Ctx<'t, 'c> {
    tx: &'t Transaction<'c>,
    by: Requester,
    actor: &'t str,
    mode: Mode,
    confirmed: Option<ActionId>,
    skips: HashSet<&'t str>,
    auto_switch: bool,
    schedules: Schedules,
    at: OffsetDateTime,
}

#[derive(Debug, Clone, Copy)]
pub struct CurrentPlan<'p> {
    pub plan: &'p Plan,
    pub admission: &'p Admission,
}

pub fn apply(
    tx: &Transaction<'_>,
    command: &Command,
    by: &Initiator,
    confirm: Option<Confirmation>,
    current: CurrentPlan<'_>,
    schedules: Schedules,
    at: OffsetDateTime,
) -> Result<Applied, ActionError> {
    let plan = current.plan;
    let followed = follow_mode(tx, plan.cutover.mode)?;
    let mut warnings = Vec::new();
    if command.runs_selection_stage() {
        match Stage::new(plan, schedules, at).select_for_operator(tx)? {
            Ok(Selected::Done) => {}
            Ok(Selected::TargetColumnIgnored) => warnings.push(TARGET_COLUMN_IGNORED),
            Err(stopped) => return Err(stopped.into_action()),
        }
    }
    let (candidates, mode): (Cow<'_, [AccountId]>, Mode) = match command.accounts() {
        Some(Accounts::Exact(ids)) => (Cow::Borrowed(ids), Mode::Exact),
        Some(Accounts::Eligible(ids)) => (Cow::Borrowed(ids), Mode::Eligible),
        Some(Accounts::Open) => (Cow::Owned(Store(tx).account_ids(true)?), Mode::Eligible),
        Some(Accounts::All) => (Cow::Owned(Store(tx).account_ids(false)?), Mode::Eligible),
        None => (Cow::Borrowed(&[][..]), Mode::Exact),
    };
    let run = matches!(command, Command::Run { .. });
    if run
        && mode == Mode::Eligible
        && candidates.is_empty()
        && let Some(empty) = Store(tx).empty_run()?
        && !Store(tx).has_open_work()?
    {
        return Err(ActionError::EmptyRun(empty));
    }
    let actor = by.actor();
    let ctx = Ctx {
        tx,
        by: by.requester(),
        actor: &actor,
        mode,
        confirmed: (command.needs_confirm() && (confirm.is_some() || by.is_operator()))
            .then(|| command.action()),
        skips: if Op::of(command).is_some_and(Op::selects) {
            plan.skipped_addresses()
        } else {
            HashSet::new()
        },
        auto_switch: run && plan.cutover.auto_switch,
        schedules,
        at,
    };
    let mut affected = None;
    let mut picked = match command {
        Command::Discover => Picked {
            tasks: vec![ctx.enqueue(None, TaskKind::Discover)?],
            ..Picked::default()
        },
        Command::Provision => Picked {
            tasks: vec![ctx.enqueue(None, TaskKind::Provision)?],
            starts_writes: true,
            ..Picked::default()
        },
        Command::Pipeline => Picked {
            tasks: vec![Store(tx).enqueue(
                None,
                TaskKind::Discover,
                Origin::pipeline(TaskKind::Discover),
                at,
                at,
            )?],
            ..Picked::default()
        },
        Command::DeltaSweep { domain } => ctx.sweep(Domain::find(tx, domain)?)?,
        Command::ConfirmMx { domain } => ctx.confirm_mx(domain, Domain::find(tx, domain)?)?,
        Command::RetryFailed { .. } => ctx.retry_failed(&candidates)?,
        Command::Rerun { .. } => ctx.rerun(&candidates)?,
        Command::Finish { steps } => {
            let (task, selected) = ctx.finish(*steps)?;
            affected = Some(selected);
            Picked {
                tasks: vec![task],
                ..Picked::default()
            }
        }
        _ => match Op::of(command) {
            Some(op) => ctx.ops(&candidates, op)?,
            None => return Err(ActionError::Unsupported(command.action())),
        },
    };
    if mode == Mode::Eligible
        && !run
        && !matches!(command, Command::Deselect { .. })
        && picked.kept.is_empty()
        && picked.unchanged == 0
    {
        return Err(ActionError::NoneEligible {
            action: command.action(),
            states: picked.counts(),
        });
    }
    if picked.starts_writes
        && let Some(refusal) = current.admission.admit(tx)?
    {
        return Err(ActionError::Preflight(refusal));
    }
    if let Some(confirmed) = ctx.confirmed {
        let basis = match command {
            Command::Finish { .. } => Store(tx)
                .account_states()?
                .into_iter()
                .map(|(id, state)| (id, Basis::Finish(state)))
                .collect(),
            _ => mem::take(&mut picked.basis),
        };
        let count = affected.unwrap_or(picked.kept.len());
        let current = confirm::confirmation(confirmed, command, count, basis)?;
        if confirm != Some(current) {
            return Err(ActionError::Confirm {
                current,
                changed: confirm.is_some_and(|sent| sent.set != current.set),
            });
        }
    }
    if matches!(command, Command::Select { .. } | Command::Deselect { .. })
        && picked.kept.is_empty()
    {
        return Ok(Applied {
            tasks: picked.tasks,
            accounts: Box::default(),
            followed,
            warnings,
        });
    }
    let detail = serde_json::to_string(&AuditDetail {
        accounts: &picked.kept,
        domain: command.domain(),
        choice: command.choice(),
    })
    .map_err(|_| ProjectError::StateMalformed {
        what: "audit.detail",
    })?;
    AuditEntry {
        at,
        actor: &actor,
        action: AuditAction::Action,
        object: command.action().name(),
        detail: Some(&detail),
    }
    .append(tx)?;
    Ok(Applied {
        tasks: picked.tasks,
        accounts: picked.kept.into_boxed_slice(),
        followed,
        warnings,
    })
}

impl Ctx<'_, '_> {
    fn enqueue(&self, account: Option<AccountId>, kind: TaskKind) -> Result<TaskId, ProjectError> {
        self.enqueue_at(account, kind, kind.priority(self.by))
    }

    fn enqueue_at(
        &self,
        account: Option<AccountId>,
        kind: TaskKind,
        priority: Priority,
    ) -> Result<TaskId, ProjectError> {
        let origin = Origin {
            by: self.by,
            priority,
            pipeline: false,
        };
        Store(self.tx).enqueue(account, kind, origin, self.at, self.at)
    }

    fn basis(&self, picked: &mut Picked, account: &Account) {
        if let Some(action) = self.confirmed {
            picked.basis.push((account.id, Basis::of(action, account)));
        }
    }

    fn load(&self, id: AccountId) -> Result<Account, ActionError> {
        Account::load(self.tx, id)?.ok_or(ActionError::NotFound(id))
    }

    fn plan(&self, account: &Account, event: JobEvent) -> Result<(JobState, Hold), ActionError> {
        let next = account.state.next(account.mode, account.hold, event);
        next.map_err(|reason| ActionError::Refused {
            account: account.id,
            reason,
        })
    }

    fn follow(
        &self,
        account: &Account,
        target: Option<Target>,
        tasks: &mut Vec<TaskId>,
        project_task: &mut Option<TaskId>,
    ) -> Result<(), ProjectError> {
        match target {
            Some(Target::Account(kind)) if account.admits(kind) => {
                let origin = Origin {
                    pipeline: self.auto_switch && kind == TaskKind::Archive,
                    ..Origin::of(kind, self.by)
                };
                tasks.push(Store(self.tx).enqueue(
                    Some(account.id),
                    kind,
                    origin,
                    self.at,
                    self.at,
                )?);
            }
            Some(Target::Project(kind)) if project_task.is_none() => {
                let origin = Origin {
                    pipeline: self.mode == Mode::Eligible,
                    ..Origin::of(kind, self.by)
                };
                let id = Store(self.tx).enqueue(None, kind, origin, self.at, self.at)?;
                *project_task = Some(id);
                tasks.push(id);
            }
            Some(Target::Account(_) | Target::Project(_)) | None => {}
        }
        Ok(())
    }

    fn resume(
        &self,
        account: &Account,
        target: Option<Target>,
        tasks: &mut Vec<TaskId>,
    ) -> Result<(), ProjectError> {
        let Some(Target::Account(kind)) = target else {
            return Ok(());
        };
        if !account.admits(kind) || account.hold.decision.is_some_and(Decision::blocks) {
            return Ok(());
        }
        let origin = match Store(self.tx).flow_origin(account.id, kind)? {
            Some(origin) => origin,
            None => Origin::of(kind, self.by),
        };
        tasks.push(Store(self.tx).enqueue(Some(account.id), kind, origin, self.at, self.at)?);
        Ok(())
    }

    fn refused(
        &self,
        picked: &mut Picked,
        account: &Account,
        error: ActionError,
    ) -> Result<(), ActionError> {
        match (self.mode, &error) {
            (Mode::Eligible, ActionError::Refused { .. } | ActionError::SkipOverride(_)) => {
                picked.left.push(account.state);
                Ok(())
            }
            _ => Err(error),
        }
    }

    fn skip_override(&self, account: &Account) -> Result<Option<ActionError>, ActionError> {
        if self.skips.is_empty() {
            return Ok(None);
        }
        let address = Store(self.tx).source_address(account.id)?;
        Ok(self
            .skips
            .contains(&*address)
            .then(|| ActionError::SkipOverride(address)))
    }

    fn gives_up_switch(&self, account: &Account, op: Op) -> Option<ActionError> {
        let JobState::Switching { .. } = account.state else {
            return None;
        };
        let event = op.event(account.state)?;
        if !matches!(event, JobEvent::Skip(_)) || (op == Op::Skip && self.mode == Mode::Exact) {
            return None;
        }
        Some(ActionError::Refused {
            account: account.id,
            reason: InvalidTransition::NotAllowed {
                state: account.state,
                event: event.name(),
            },
        })
    }

    fn ops(&self, accounts: &[AccountId], op: Op) -> Result<Picked, ActionError> {
        let mut picked = Picked::default();
        let mut planned = Vec::with_capacity(accounts.len());
        for &id in accounts {
            let account = self.load(id)?;
            let retry = op == Op::Run
                && matches!(account.state, JobState::Switching { .. })
                && !account.hold.paused
                && matches!(
                    account.hold.decision,
                    Some(Decision::StepFailed | Decision::PartialExport { .. })
                );
            let event = if retry {
                Some(JobEvent::Decide(Choice::Retry))
            } else {
                op.event(account.state)
            };
            if matches!(event, Some(JobEvent::Select | JobEvent::Unskip)) {
                if let Some(error) = self.skip_override(&account)? {
                    self.refused(&mut picked, &account, error)?;
                    continue;
                }
                if self.mode == Mode::Eligible
                    && matches!(op, Op::Select { .. })
                    && matches!(account.state, JobState::Skipped { reason } if reason != SkipReason::Operator)
                {
                    picked.left.push(account.state);
                    continue;
                }
            }
            if let Some(error) = self.gives_up_switch(&account, op) {
                self.refused(&mut picked, &account, error)?;
                continue;
            }
            let next = match event {
                Some(event) => match self.plan(&account, event) {
                    Ok(next) => Some(next),
                    Err(error) => {
                        self.refused(&mut picked, &account, error)?;
                        continue;
                    }
                },
                None => None,
            };
            if self.mode == Mode::Eligible
                && op.needs_task()
                && !matches!(
                    op.follow(account.mode, account.state, account.boundary),
                    Some(Target::Account(kind)) if account.admits(kind)
                )
            {
                picked.left.push(account.state);
                continue;
            }
            planned.push((account, next, retry));
        }
        let mut project_task = None;
        picked.kept.reserve(planned.len());
        for (account, next, retry) in planned {
            if next.is_none() && matches!(op, Op::Select { .. } | Op::Deselect) {
                picked.unchanged += 1;
                continue;
            }
            let gives_up = op == Op::Skip && matches!(account.state, JobState::Switching { .. });
            self.basis(&mut picked, &account);
            let account = match next {
                Some(next) => account.save(self.tx, next, self.actor, self.schedules, self.at)?,
                None => account,
            };
            if gives_up {
                Store(self.tx).set_failure(account.id, None)?;
            }
            let queued = picked.tasks.len();
            if retry {
                self.resume(&account, Target::flow(account.state), &mut picked.tasks)?;
            } else {
                let target = op.follow(account.mode, account.state, account.boundary);
                match op {
                    Op::Decide(_) => self.resume(&account, target, &mut picked.tasks)?,
                    _ => self.follow(&account, target, &mut picked.tasks, &mut project_task)?,
                }
            }
            picked.starts_writes |=
                op == Op::Run && account.state == JobState::Selected && picked.tasks.len() > queued;
            picked.kept.push(account.id);
        }
        Ok(picked)
    }

    fn retry_failed(&self, accounts: &[AccountId]) -> Result<Picked, ActionError> {
        let mut loaded = Vec::with_capacity(accounts.len());
        for &id in accounts {
            loaded.push(self.load(id)?);
        }
        let mut picked = Picked::default();
        for account in loaded {
            let retried = account.retry_failed(self.tx, self.by, self.at)?;
            if self.mode == Mode::Eligible && retried.is_empty() {
                picked.left.push(account.state);
                continue;
            }
            if !account.hold.decision.is_some_and(Decision::blocks) {
                Store(self.tx).set_failure(account.id, None)?;
            }
            picked.tasks.extend(retried);
            picked.kept.push(account.id);
        }
        Ok(picked)
    }

    fn rerun(&self, accounts: &[AccountId]) -> Result<Picked, ActionError> {
        let mut picked = Picked::default();
        let mut planned = Vec::with_capacity(accounts.len());
        for &id in accounts {
            let account = self.load(id)?;
            let next = if Store(self.tx).runs_task(id)? {
                Err(ActionError::Refused {
                    account: id,
                    reason: InvalidTransition::TaskRunning,
                })
            } else {
                self.plan(&account, JobEvent::Rerun)
            };
            match next {
                Ok(next) => planned.push((account, next)),
                Err(error) => self.refused(&mut picked, &account, error)?,
            }
        }
        let mut project_task = None;
        picked.starts_writes = !planned.is_empty();
        picked.kept.reserve(planned.len());
        for (account, next) in planned {
            self.basis(&mut picked, &account);
            Store(self.tx).restart(account.id, self.at)?;
            let account = Account {
                boundary: Boundary::Before,
                ..account
            }
            .save(self.tx, next, self.actor, self.schedules, self.at)?;
            let target = match account.state {
                JobState::Archiving => Some(Target::Account(TaskKind::Archive)),
                state => Target::pipeline(account.mode, state),
            };
            self.follow(&account, target, &mut picked.tasks, &mut project_task)?;
            picked.kept.push(account.id);
        }
        Ok(picked)
    }

    fn finish(&self, steps: FinishSteps) -> Result<(TaskId, usize), ActionError> {
        if steps.contains(FinishStep::Vault) {
            let open = Store(self.tx).account_ids(true)?;
            if !open.is_empty() {
                return Err(ActionError::VaultInUse(AccountList(
                    open.into_boxed_slice(),
                )));
            }
        }
        let task = self.enqueue_at(None, TaskKind::Finish { steps }, Priority::Operator)?;
        Ok((task, Store(self.tx).selected_count()?))
    }

    fn sweep(&self, domain: Domain) -> Result<Picked, ActionError> {
        let mut picked = Picked::default();
        for id in domain.accounts(self.tx)? {
            let account = self.load(id)?;
            if account.boundary.crossed() {
                continue;
            }
            if let Some(Target::Account(kind)) =
                Target::delta(account.mode, account.state, Boundary::Before)
                && account.admits(kind)
            {
                picked
                    .tasks
                    .push(self.enqueue_at(Some(id), kind, Priority::Copy)?);
                picked.kept.push(id);
            }
        }
        picked.kept.sort_unstable_by_key(|id| id.get());
        Ok(picked)
    }

    fn confirm_mx(&self, name: &str, domain: Domain) -> Result<Picked, ActionError> {
        let blocking: Box<[AccountId]> = checklist::entries(self.tx, Some(name))?
            .iter()
            .filter(|entry| entry.blocks())
            .map(|entry| entry.record.account)
            .collect();
        if !blocking.is_empty() {
            return Err(ActionError::Blocked {
                domain: name.into(),
                accounts: AccountList(blocking),
            });
        }
        let ids = domain.accounts(self.tx)?;
        if ids.is_empty() {
            return Err(ActionError::NoAccounts(name.into()));
        }
        let mut planned = Vec::with_capacity(ids.len());
        for id in ids {
            let account = self.load(id)?;
            if account.state == JobState::Discovered {
                continue;
            }
            let next = self.plan(&account, JobEvent::MxConfirmed)?;
            planned.push((account, next));
        }
        domain.confirm_mx(self.tx, self.at)?;
        let mut picked = Picked::default();
        for (account, next) in planned {
            if next.0 == account.state {
                continue;
            }
            self.basis(&mut picked, &account);
            picked.kept.push(account.id);
            Store(self.tx).start_boundary(account.id, self.at)?;
            let account = Account {
                boundary: Boundary::After,
                ..account
            }
            .save(self.tx, next, self.actor, self.schedules, self.at)?;
            if let Some(Target::Account(kind)) = Target::flow(account.state) {
                picked.tasks.push(self.enqueue(Some(account.id), kind)?);
            }
        }
        picked.kept.sort_unstable_by_key(|id| id.get());
        Ok(picked)
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/scheduler/action/tests.rs"]
mod tests;
