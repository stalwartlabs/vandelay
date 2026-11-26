/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use rusqlite::{OptionalExtension, Transaction};
use time::OffsetDateTime;

use super::command::Initiator;
use super::schedule::Schedules;
use super::store::{Account, Store, time};
use crate::jobs::{
    AccountId, Boundary, Hold, InvalidTransition, JobEvent, JobState, SwitchStep, TaskKind,
};
use crate::plan::CutoverPlan;
use crate::project::ProjectError;
use crate::state::audit::{AuditAction, AuditEntry};

pub const FLOW_SWITCH: &str = "switch";
pub const PHASE_STARTED: &str = "started";
pub const PHASE_DONE: &str = "done";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FlowJournal {
    pub account: AccountId,
    pub kind: TaskKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StepPosition {
    pub state: JobState,
    pub hold: Hold,
    pub held_since: Option<OffsetDateTime>,
}

fn checked(
    tx: &Transaction<'_>,
    journal: FlowJournal,
    expected: Option<JobState>,
) -> Result<Option<Account>, ProjectError> {
    Ok(Account::load(tx, journal.account)?.filter(|loaded| {
        loaded.admits(journal.kind) && expected.is_none_or(|expected| expected == loaded.state)
    }))
}

fn append_step(
    tx: &Transaction<'_>,
    account: AccountId,
    state: JobState,
    phase: &'static str,
    detail: Option<&str>,
    at: OffsetDateTime,
) -> Result<(), ProjectError> {
    let JobState::Switching { step } = state else {
        return Ok(());
    };
    tx.prepare_cached(
        "INSERT INTO switch_steps (account_id, run, flow, step, phase, at, detail) \
         VALUES (?1, (SELECT ifnull(max(run), 0) FROM switch_steps WHERE account_id = ?1), \
         ?2, ?3, ?4, ?5, ?6)",
    )?
    .execute((
        account.get(),
        FLOW_SWITCH,
        step.as_str(),
        phase,
        at.unix_timestamp(),
        detail,
    ))?;
    Ok(())
}

impl Account {
    fn position(&self, tx: &Transaction<'_>) -> Result<StepPosition, ProjectError> {
        let held_since = if self.state.holds_logins() {
            tx.prepare_cached(
                "SELECT at FROM switch_steps WHERE account_id = ?1 AND step = ?2 AND phase = ?3 \
                 ORDER BY id DESC LIMIT 1",
            )?
            .query_row(
                (
                    self.id.get(),
                    SwitchStep::HoldLogins.as_str(),
                    PHASE_STARTED,
                ),
                |row| row.get::<_, i64>(0),
            )
            .optional()?
            .map(time)
            .transpose()?
        } else {
            None
        };
        Ok(StepPosition {
            state: self.state,
            hold: self.hold,
            held_since,
        })
    }
}

impl FlowJournal {
    pub fn mapped(
        self,
        tx: &Transaction<'_>,
        identifier: &str,
        destination: &str,
        at: OffsetDateTime,
    ) -> Result<(), ProjectError> {
        AuditEntry {
            at,
            actor: &Initiator::Pipeline.actor(),
            action: AuditAction::ProxyMapping,
            object: identifier,
            detail: Some(destination),
        }
        .append(tx)
    }

    pub fn started(
        self,
        tx: &Transaction<'_>,
        expected: Option<JobState>,
        at: OffsetDateTime,
    ) -> Result<Option<StepPosition>, ProjectError> {
        let Some(loaded) = checked(tx, self, expected)? else {
            return Ok(None);
        };
        append_step(tx, self.account, loaded.state, PHASE_STARTED, None, at)?;
        if loaded.state
            == (JobState::Switching {
                step: SwitchStep::CreateAccount,
            })
        {
            tx.prepare_cached(
                "UPDATE accounts SET switch_started_at = ifnull(switch_started_at, ?2) \
                 WHERE id = ?1",
            )?
            .execute((self.account.get(), at.unix_timestamp()))?;
        }
        loaded.position(tx).map(Some)
    }

    pub fn done(
        self,
        tx: &Transaction<'_>,
        state: JobState,
        event: JobEvent,
        detail: Option<&str>,
        cutover: &CutoverPlan,
        at: OffsetDateTime,
    ) -> Result<Result<Option<StepPosition>, InvalidTransition>, ProjectError> {
        let Some(mut loaded) = checked(tx, self, Some(state))? else {
            return Ok(Ok(None));
        };
        let maps = event == JobEvent::StepDone
            && state
                == (JobState::Switching {
                    step: SwitchStep::MapLogins,
                });
        loaded.boundary = Boundary::of(loaded.boundary.crossed() || maps);
        let after = match loaded.transition(tx, event, Schedules::of(cutover), at)? {
            Ok(after) => after,
            Err(reason) => return Ok(Err(reason)),
        };
        if maps {
            Store(tx).start_boundary(self.account, at)?;
        }
        Store(tx).reset_running_retries(self.account, self.kind)?;
        append_step(tx, self.account, state, PHASE_DONE, detail, at)?;
        after.position(tx).map(|position| Ok(Some(position)))
    }
}
