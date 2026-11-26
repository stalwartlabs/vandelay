/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

mod action;
mod admission;
mod allowed_ip;
mod checklist;
mod command;
mod confirm;
mod desired;
mod discovery;
mod domain;
mod error;
mod finish;
mod inventory;
mod journal;
mod pace;
mod pipeline;
mod provision;
mod queue;
mod retry;
mod schedule;
mod store;
mod sweep;

use std::sync::Arc;

use rusqlite::Transaction;
use time::OffsetDateTime;

use self::action::CurrentPlan;
use self::pace::PACE_WINDOW;
use self::pipeline::{Selected, Stage};
use self::schedule::{Schedules, delta_done};
#[cfg(all(test, vandelay_tests))]
pub(crate) use self::store::task_wait;
use self::store::{Account, Settled};
pub use self::store::{AttemptMark, TaskWait, TaskWatch};
use crate::flow::api::{ApiError, Confirmation};
use crate::jobs::{
    AccountId, AttemptId, AttemptOutcome, Boundary, Failure, FailureKind, InvalidTransition,
    JobEvent, PaceReason, Priority, Requester, Server, TaskId, TaskKind, TaskOutcome, TaskStatus,
    Verdict,
};
use crate::plan::{DeltaSchedule, Plan};
use crate::project::ProjectError;
use crate::state::StateHandle;

#[cfg(all(test, vandelay_tests))]
pub(crate) use self::action::AuditDetail;
pub use self::action::{Applied, Op, Target};
pub use self::admission::Admission;
pub use self::allowed_ip::{HeldIp, IpAudit, IpOutcome};
pub use self::checklist::{ChecklistRow, ChecklistStatus, domain_checklist};
pub use self::command::{Accounts, Answer, Command, Initiator};
pub use self::desired::{
    AliasScan, CatchAllTarget, CredentialNeed, DesiredError, TemporaryOverrides, catch_alls,
    desired,
};
pub use self::discovery::{
    Discovery, ProjectRun, UntickCounts, discovered, project_pending, selected_accounts,
};
pub(crate) use self::domain::account_in;
pub use self::error::{AccountList, ActionError, EmptyRun, StateCounts};
pub use self::finish::{
    AliasCarry, CATCH_ALL_DOMAIN_WIDE, CATCH_ALL_UNLISTED, CatchAllDomain, RetiredArchives,
    any_account_open, catch_all_domains, catch_all_outlook, record_finish_step,
    retire_completed_archives, revert_allowed_ips,
};
#[cfg(all(test, vandelay_tests))]
pub(crate) use self::inventory::ItemCounts;
pub(crate) use self::inventory::kind_code as principal_kind_code;
pub use self::inventory::{
    PrincipalExtras, Recorded, Refusals, ResourceExtras, Retargeted, record_inventory, retarget,
};
pub use self::journal::{FLOW_SWITCH, FlowJournal, StepPosition};
pub use self::pace::{PACE_THRESHOLD_PERCENT, PaceWindow, Pacer};
pub(crate) use self::pipeline::{TARGET_COLUMN_IGNORED, match_selection};
pub use self::provision::{
    Adoption, PlanNotes, ProvisionTally, SnapAccount, SnapDomain, SnapGroup, SnapGroupRef,
    SnapPrincipal, Snapshot, Watched, account_kind, adoptions, drifted, is_group_account, ledger,
    project_id, provision_snapshot, record_account_losses, record_adoptions,
    record_alias_domain_targets, record_intents, record_member_pass_failure, record_provisioned,
    replace_domain_alias_losses, temporary_creates,
};
pub(crate) use self::provision::{
    DESIRED_GROUPS, conflict_text, drop_text, entry_failure, kind_code as object_kind_code,
};
pub use self::queue::Running;
pub use self::retry::{Ladder, RETRY_DELAYS, Retry, RetryVerdict, after_failure};
pub use self::store::decode_failure;
pub(crate) use self::store::{OPEN_ACCOUNT, Store, open_account};
pub use self::sweep::{CutoverCheck, DeltaRecord, DeltaStatus, sweep_estimate};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Task {
    pub id: TaskId,
    pub account: Option<AccountId>,
    pub kind: TaskKind,
    pub priority: Priority,
    pub by: Requester,
    pub attempt: u16,
    pub pipeline: bool,
}

const _: () = assert!(size_of::<Task>() <= 32);

const SAVEPOINT: &str = "SAVEPOINT action";
const RELEASE: &str = "RELEASE action";
const ROLLBACK: &str = "ROLLBACK TO action; RELEASE action";

#[derive(Debug)]
pub struct Scheduler {
    state: StateHandle,
    plan: Arc<Plan>,
    ladder: Ladder,
}

impl Scheduler {
    pub fn new(state: StateHandle, plan: Arc<Plan>) -> Scheduler {
        Scheduler {
            state,
            plan,
            ladder: Ladder::from_env(),
        }
    }

    pub fn requeue_stale(&mut self) -> Result<u64, ProjectError> {
        let at = OffsetDateTime::now_utc();
        let schedules = self.schedules();
        self.state.write(move |tx| {
            let requeued = Store(tx).requeue_running(at)?;
            schedules.seed_open(tx, at)?;
            Ok(requeued)
        })
    }

    pub fn suspend(
        &mut self,
        account: AccountId,
        until: OffsetDateTime,
        reason: PaceReason,
    ) -> Result<bool, ProjectError> {
        let schedules = self.schedules();
        let at = OffsetDateTime::now_utc();
        self.state.write(move |tx| {
            let Some(loaded) = Account::load(tx, account)? else {
                return Ok(false);
            };
            if loaded
                .hold
                .suspended
                .is_some_and(|suspension| suspension.until >= until)
            {
                return Ok(false);
            }
            let event = JobEvent::Suspend { until, reason };
            Ok(loaded.transition(tx, event, schedules, at)?.is_ok())
        })
    }

    pub fn lift_suspensions(
        &mut self,
        now: OffsetDateTime,
    ) -> Result<Vec<AccountId>, ProjectError> {
        let schedules = self.schedules();
        self.state.write(move |tx| {
            let mut lifted = Vec::new();
            for id in Store(tx).suspended()? {
                if let Some(account) = Account::load(tx, id)?
                    && account
                        .hold
                        .suspended
                        .is_some_and(|suspension| suspension.until <= now)
                    && account
                        .transition(tx, JobEvent::Unsuspend, schedules, now)?
                        .is_ok()
                {
                    lifted.push(id);
                }
            }
            Ok(lifted)
        })
    }

    pub fn pace_history(
        &mut self,
        now: OffsetDateTime,
    ) -> Result<Vec<(AccountId, OffsetDateTime, u64)>, ProjectError> {
        self.state
            .write(move |tx| Store(tx).meter_history(now - PACE_WINDOW))
    }

    fn schedules(&self) -> Schedules {
        Schedules::of(&self.plan.cutover)
    }

    pub fn next(
        &mut self,
        now: OffsetDateTime,
        running: &Running,
    ) -> Result<Option<Task>, ProjectError> {
        let running = running.clone();
        let schedules = self.schedules();
        let plan = Arc::clone(&self.plan);
        let ladder = self.ladder;
        self.state.write(move |tx| {
            loop {
                let Some(task) = Store(tx).take_next(&running, now)? else {
                    return Ok(None);
                };
                let Err(reason) = task.mark_start(tx, schedules, now)? else {
                    return Ok(Some(task));
                };
                Settlement {
                    outcome: AttemptOutcome::Failed,
                    failure: Some(Failure::new(
                        task.kind,
                        FailureKind::Internal,
                        reason.to_string().into(),
                        task.attempt,
                    )),
                    refused: None,
                    event: None,
                    meter_bytes: 0,
                    summary: None,
                    verdict: None,
                    schedules,
                    plan: Arc::clone(&plan),
                    ladder,
                    at: now,
                }
                .apply(tx, task)?;
            }
        })
    }

    pub fn attempt(&mut self, task: TaskId) -> Result<Option<AttemptId>, ProjectError> {
        self.state.write(move |tx| Store(tx).open_attempt(task))
    }

    pub fn finished(
        &mut self,
        task: &Task,
        outcome: &TaskOutcome,
        admission: Admission,
    ) -> Result<Finished, ProjectError> {
        let task = *task;
        let summary = outcome
            .summary
            .as_ref()
            .map(|summary| store::to_json(summary, "attempts.summary"))
            .transpose()?;
        let settled = Settlement {
            outcome: outcome.attempt(),
            failure: outcome.failure(task.kind, task.attempt),
            refused: outcome.refused,
            event: outcome.event,
            meter_bytes: outcome.meter_bytes,
            summary,
            verdict: outcome.verdict,
            schedules: self.schedules(),
            plan: Arc::clone(&self.plan),
            ladder: self.ladder,
            at: OffsetDateTime::now_utc(),
        };
        self.state.write(move |tx| {
            let retry = settled.apply(tx, task)?;
            let retargeted = if task.kind == TaskKind::Discover && settled.failure.is_none() {
                retarget(tx, &settled.plan, Refusals::All)?
            } else {
                Retargeted::default()
            };
            let followed = if settled.ends_pipeline_stage(&task) {
                settled.stage().project_done(tx, task.kind, &admission)?
            } else {
                Vec::new()
            };
            Ok(Finished {
                retry,
                followed,
                retargeted,
            })
        })
    }

    pub fn stopped_on_refusals(
        &mut self,
        stage: TaskKind,
        text: Box<str>,
    ) -> Result<(), ProjectError> {
        let plan = Arc::clone(&self.plan);
        let schedules = self.schedules();
        let at = OffsetDateTime::now_utc();
        self.state.write(move |tx| {
            Stage::new(&plan, schedules, at).stopped(tx, stage, FailureKind::Connection, &text)
        })
    }

    pub fn set_plan(&mut self, plan: Arc<Plan>) -> Result<(), ProjectError> {
        let before = self.schedules();
        self.plan = plan;
        let after = self.schedules();
        if before == after {
            return Ok(());
        }
        let at = OffsetDateTime::now_utc();
        self.state.write(move |tx| after.reseed(tx, at).map(drop))
    }

    pub fn next_due(&mut self) -> Result<Option<OffsetDateTime>, ProjectError> {
        self.state.write(|tx| Store(tx).next_due())
    }

    pub fn has_scheduled_work(&mut self) -> Result<bool, ProjectError> {
        let deltas = self.plan.cutover.deltas != DeltaSchedule::Manual;
        let catch_up = self.plan.cutover.catch_up != DeltaSchedule::Manual;
        if !deltas && !catch_up {
            return Ok(false);
        }
        self.state.write(move |tx| {
            Ok((deltas && Store(tx).open_accounts(Boundary::Before)?)
                || (catch_up && Store(tx).open_accounts(Boundary::After)?))
        })
    }

    pub fn action(
        &mut self,
        command: Command,
        by: Initiator,
        confirm: Option<Confirmation>,
        admission: Admission,
    ) -> Result<Applied, ApiError> {
        let at = OffsetDateTime::now_utc();
        let schedules = self.schedules();
        let plan = Arc::clone(&self.plan);
        self.state
            .write(move |tx| {
                tx.execute_batch(SAVEPOINT)?;
                let current = CurrentPlan {
                    plan: &plan,
                    admission: &admission,
                };
                let applied = action::apply(tx, &command, &by, confirm, current, schedules, at);
                tx.execute_batch(match applied {
                    Ok(_) => RELEASE,
                    Err(_) => ROLLBACK,
                })?;
                match applied {
                    Err(ActionError::Project(error)) => Err(error),
                    applied => Ok(applied),
                }
            })
            .map_err(ActionError::from)
            .and_then(|applied| applied)
            .map_err(|error| ApiError::from(&error))
    }

    pub fn select(&mut self) -> Result<Vec<&'static str>, ApiError> {
        let at = OffsetDateTime::now_utc();
        let schedules = self.schedules();
        let plan = Arc::clone(&self.plan);
        self.state
            .write(move |tx| {
                Ok(
                    match Stage::new(&plan, schedules, at).select_for_operator(tx)? {
                        Ok(Selected::Done) => Ok(Vec::new()),
                        Ok(Selected::TargetColumnIgnored) => Ok(vec![TARGET_COLUMN_IGNORED]),
                        Err(stopped) => Err(stopped.into_action()),
                    },
                )
            })
            .map_err(ActionError::from)
            .and_then(|selected| selected)
            .map_err(|error| ApiError::from(&error))
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Finished {
    pub retry: Option<Retry>,
    pub followed: Vec<AccountId>,
    pub retargeted: Retargeted,
}

struct Settlement {
    outcome: AttemptOutcome,
    failure: Option<Failure>,
    refused: Option<Server>,
    event: Option<JobEvent>,
    meter_bytes: u64,
    summary: Option<String>,
    verdict: Option<Verdict>,
    schedules: Schedules,
    plan: Arc<Plan>,
    ladder: Ladder,
    at: OffsetDateTime,
}

impl Settlement {
    fn stage(&self) -> Stage<'_> {
        Stage::new(&self.plan, self.schedules, self.at)
    }

    fn ends_pipeline_stage(&self, task: &Task) -> bool {
        task.pipeline
            && task.account.is_none()
            && self.failure.is_none()
            && self.outcome != AttemptOutcome::Drained
    }

    fn apply(&self, tx: &Transaction<'_>, task: Task) -> Result<Option<Retry>, ProjectError> {
        Store(tx).settle_attempt(
            task.id,
            &Settled {
                outcome: self.outcome,
                failure: self.failure.as_ref(),
                meter_bytes: self.meter_bytes,
                summary: self.summary.as_deref(),
                verdict: self.verdict,
                at: self.at,
            },
        )?;
        let account = match task.account {
            Some(id) => Account::load(tx, id)?,
            None => None,
        };
        let admitted = account.is_none_or(|account| account.admits(task.kind));
        let Some(failure) = &self.failure else {
            let status = match self.outcome {
                AttemptOutcome::Drained if admitted => TaskStatus::Queued,
                AttemptOutcome::Drained => TaskStatus::Cancelled,
                _ => TaskStatus::Done,
            };
            Store(tx).set_status(task.id, status, None)?;
            if status == TaskStatus::Queued {
                Store(tx).cancel_duplicate(task.id)?;
            }
            let Some(account) = account else {
                return Ok(None);
            };
            let delta = status == TaskStatus::Done && task.kind.is_delta();
            if status == TaskStatus::Done {
                Store(tx).clear_failure_of(account.id, task.kind)?;
            }
            if delta && task.kind.stamps_delta() && !account.boundary.crossed() {
                delta_done(tx, account.id, self.at)?;
            }
            let before = account.state;
            let account = match self.event.filter(|_| admitted) {
                Some(event) => match account.transition(tx, event, self.schedules, self.at)? {
                    Ok(after) => {
                        if status == TaskStatus::Done && after.state != before {
                            after.clear_failure_left_behind(tx)?;
                        }
                        after
                    }
                    Err(reason) => {
                        Store(tx).set_failure(
                            account.id,
                            Some(&Failure::new(
                                task.kind,
                                FailureKind::Internal,
                                reason.to_string().into(),
                                task.attempt,
                            )),
                        )?;
                        account
                    }
                },
                None => account,
            };
            if delta {
                self.schedules.seed(tx, &account, self.at, self.at)?;
            }
            if status == TaskStatus::Done {
                self.stage().copy_done(tx, task.kind, before, &account)?;
            }
            return Ok(None);
        };
        if !admitted {
            return Store(tx)
                .set_status(task.id, TaskStatus::Cancelled, None)
                .map(|()| None);
        }
        let retries = Store(tx)
            .retries(task.id)?
            .unwrap_or_else(|| task.attempt.saturating_sub(1));
        let state = account.map(|account| account.state);
        let verdict = after_failure(
            task.kind,
            state,
            failure.kind,
            self.refused,
            retries,
            self.ladder,
            self.at,
        );
        if task.pipeline
            && task.account.is_none()
            && !matches!(verdict, RetryVerdict::Requeue { .. })
        {
            self.stage()
                .stopped(tx, task.kind, failure.kind, &failure.text)?;
        }
        match verdict {
            RetryVerdict::Requeue {
                not_before,
                retries,
            } => Store(tx)
                .set_status(task.id, TaskStatus::Queued, Some((not_before, retries)))
                .map(|()| Retry::from_verdict(verdict)),
            RetryVerdict::Failed => {
                Store(tx).set_status(task.id, TaskStatus::Failed, None)?;
                let Some(account) = account else {
                    return Ok(None);
                };
                Store(tx).set_failure(account.id, Some(failure))?;
                if task.kind.is_delta() {
                    self.schedules.seed(tx, &account, self.at, self.at)?;
                }
                Ok(None)
            }
            RetryVerdict::NeedsDecision => {
                Store(tx).set_status(task.id, TaskStatus::Failed, None)?;
                let Some(account) = account else {
                    return Ok(None);
                };
                Store(tx).set_failure(account.id, Some(failure))?;
                account
                    .transition(tx, JobEvent::StepFailed, self.schedules, self.at)
                    .map(|_| None)
            }
        }
    }
}

impl Task {
    fn mark_start(
        &self,
        tx: &Transaction<'_>,
        schedules: Schedules,
        at: OffsetDateTime,
    ) -> Result<Result<(), InvalidTransition>, ProjectError> {
        let Some(id) = self.account else {
            return Ok(Ok(()));
        };
        let Some(account) = Account::load(tx, id)? else {
            return Ok(Ok(()));
        };
        let Some(event) = self.kind.start_event(account.state) else {
            return Ok(Ok(()));
        };
        Ok(account.transition(tx, event, schedules, at)?.map(drop))
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/scheduler/tests.rs"]
mod tests;
