/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

pub mod address;
mod copies;
mod cutover_domain;
mod cutover_proxy;
mod dashboard;
mod detail;
mod discovery;
pub mod log;
mod preflight;
mod tally;
mod verify;

use std::fmt::Write;

use rusqlite::{Connection, OptionalExtension, Row};
use time::OffsetDateTime;

use crate::jobs::{AccountId, Boundary, Hold, JobEvent, JobState, TaskKind};
use crate::plan::{CutoverMode, Plan, PlanFingerprint};
use crate::project::slug::Slug;
use crate::project::{ProjectDir, ProjectError};
use crate::runner::view::Views;
use crate::scheduler::{Op, Target};
use crate::text::ExactText;

pub(crate) use self::discovery::Tick;
pub(crate) use self::verify::finished_at;

use self::address::{Addressed, Ambiguity, Lookup};
use super::api::{AccountRef, ApiError, ApiErrorKind, LogLine};
use super::id::StepId;
use super::msg::{Arg, Msg};
use super::view::{ActionView, Block, Nav, StepView};

const ACCOUNT_BY_ID: &str = "SELECT id FROM accounts WHERE id = ?1";
const TARGET_ADDRESS: &str = "SELECT target_address FROM accounts WHERE id = ?1";
const LOG_SUFFIX: &str = ".log";

pub const STATE_LABELS: [Msg; 12] = [
    Msg::StateDiscovered,
    Msg::StateSelected,
    Msg::StateArchiving,
    Msg::StateReady,
    Msg::StateProvisioned,
    Msg::StateCopying,
    Msg::StateSynced,
    Msg::StateSwitching,
    Msg::StateSwitched,
    Msg::StateVerified,
    Msg::StateCompleted,
    Msg::StateSkipped,
];

impl JobState {
    pub const fn slot(self) -> usize {
        match self {
            JobState::Discovered => 0,
            JobState::Selected => 1,
            JobState::Archiving => 2,
            JobState::Ready => 3,
            JobState::Provisioned => 4,
            JobState::Copying => 5,
            JobState::Synced => 6,
            JobState::Switching { .. } => 7,
            JobState::Switched => 8,
            JobState::Verified => 9,
            JobState::Completed => 10,
            JobState::Skipped { .. } => 11,
        }
    }

    pub const fn label(self) -> Msg {
        STATE_LABELS[self.slot()]
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Facts {
    pub(super) state: JobState,
    pub(super) hold: Hold,
    pub(super) mode: CutoverMode,
    pub(super) boundary: Boundary,
}

impl Facts {
    pub(super) fn read(row: &Row<'_>) -> Result<Facts, ProjectError> {
        let malformed = |what| ProjectError::StateMalformed { what };
        let text = |column, what| -> Result<&str, ProjectError> {
            row.get_ref(column)?.as_str().map_err(|_| malformed(what))
        };
        Ok(Facts {
            state: JobState::parse(text(0, "accounts.state")?)
                .map_err(|_| malformed("accounts.state"))?,
            hold: serde_json::from_str(text(1, "accounts.hold")?)
                .map_err(|_| malformed("accounts.hold"))?,
            mode: text(2, "accounts.mode")?
                .parse()
                .map_err(|_| malformed("accounts.mode"))?,
            boundary: Boundary::of(row.get(3)?),
        })
    }

    pub(super) const fn admits(self, kind: TaskKind) -> bool {
        kind.admits(self.mode, self.state, self.boundary)
    }

    pub(super) const fn blocked(self) -> bool {
        matches!(self.hold.decision, Some(decision) if decision.blocks())
    }

    pub(super) const fn retries(self, kind: TaskKind) -> bool {
        !(self.blocked() && kind.is_cutover()) && self.admits(kind)
    }

    pub(super) fn takes_delta(self) -> bool {
        matches!(
            Op::Delta.follow(self.mode, self.state, self.boundary),
            Some(Target::Account(kind)) if self.admits(kind)
        )
    }

    pub(super) fn allows(self, event: JobEvent) -> bool {
        self.state.next(self.mode, self.hold, event).is_ok()
    }

    pub(super) fn switchable(self) -> bool {
        self.allows(JobEvent::SwitchRequested)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct OpsCtx<'a> {
    pub dir: &'a ProjectDir,
    pub plan: &'a Plan,
    pub fingerprint: PlanFingerprint,
    pub conn: &'a Connection,
    pub now: OffsetDateTime,
    pub live: Option<&'a Views>,
    pub preflight_live: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum OpsError {
    #[error(transparent)]
    State(#[from] ProjectError),
    #[error("no account of this project matches {0}")]
    UnknownAccount(Box<str>),
    #[error("{0}")]
    Ambiguous(Ambiguity),
    #[error("not an email address: {0}")]
    NotAnAddress(Box<str>),
    #[error(
        "{address} is the source address of more than one account: {accounts}; open one by its id"
    )]
    SeveralSources {
        address: Box<str>,
        accounts: Box<str>,
    },
}

impl From<rusqlite::Error> for OpsError {
    fn from(error: rusqlite::Error) -> OpsError {
        OpsError::State(ProjectError::State(error))
    }
}

impl From<&OpsError> for ApiError {
    fn from(error: &OpsError) -> ApiError {
        match error {
            OpsError::State(error) => ApiError::from(error),
            OpsError::UnknownAccount(named) => ApiError::new(
                ApiErrorKind::NotFound,
                Msg::ErrorNoAccount,
                Box::new([Arg::Text(named.clone())]),
            ),
            OpsError::Ambiguous(Ambiguity {
                address,
                source,
                target,
            }) => ApiError::new(
                ApiErrorKind::Usage,
                Msg::ErrorAmbiguousAddress,
                Box::new([
                    Arg::Text(address.clone()),
                    Arg::display(source),
                    Arg::display(target),
                ]),
            ),
            OpsError::NotAnAddress(_) => ApiError::new(
                ApiErrorKind::Usage,
                Msg::ErrorEngine,
                Box::new([Arg::display(error)]),
            ),
            OpsError::SeveralSources { address, accounts } => ApiError::new(
                ApiErrorKind::Usage,
                Msg::ErrorSeveralSources,
                Box::new([Arg::Text(address.clone()), Arg::Text(accounts.clone())]),
            ),
        }
    }
}

impl OpsCtx<'_> {
    fn view(&self, step: StepId, blocks: Vec<Block>) -> StepView {
        StepView {
            step,
            title: step.title(),
            blocks,
            issues: Vec::new(),
            nav: Nav::of(step, self.plan.scope),
            cli: Box::default(),
        }
    }

    fn read_only(&self, mut view: StepView) -> Result<StepView, ProjectError> {
        if finished_at(self.conn, self.now)?.is_none() {
            return Ok(view);
        }
        for block in &mut view.blocks {
            match block {
                Block::Actions { actions } => {
                    for action in actions.iter_mut() {
                        *action = ActionView::new(action.action, false)
                            .with_hint(Msg::HintMigrationFinished);
                    }
                }
                Block::Table { bulk, .. } => bulk.clear(),
                _ => {}
            }
        }
        Ok(view)
    }

    pub fn step(&self, step: StepId) -> Result<Option<StepView>, ProjectError> {
        let view = match step {
            StepId::Preflight => self.read_only(self.preflight_view()?)?,
            StepId::Dashboard => self.read_only(self.dashboard_view()?)?,
            StepId::CutoverProxy => self.read_only(self.cutover_proxy_view()?)?,
            StepId::CutoverDomain => self.read_only(self.cutover_domain_view()?)?,
            StepId::Verify => self.verify_view()?,
            StepId::Start
            | StepId::Target
            | StepId::SourceDetect
            | StepId::SourceAccess
            | StepId::Accounts
            | StepId::Account
            | StepId::Data
            | StepId::Provisioning
            | StepId::Cutover
            | StepId::AccountDetail => return Ok(None),
        };
        Ok(Some(view))
    }

    pub fn account(&self, account: &AccountRef) -> Result<StepView, OpsError> {
        let id = account.resolve(self.conn)?;
        Ok(self.read_only(self.detail_view(id)?)?)
    }

    pub fn log(&self, account: &AccountRef, after: u64) -> Result<(Vec<LogLine>, u64), OpsError> {
        let id = account.resolve(self.conn)?;
        let target: Box<str> = self
            .conn
            .prepare_cached(TARGET_ADDRESS)?
            .query_row([id.get()], |row| row.get(0))?;
        let mut name = String::with_capacity(target.len() + LOG_SUFFIX.len());
        name.push_str(Slug::of(&target).as_str());
        name.push_str(LOG_SUFFIX);
        Ok(log::read(&self.dir.logs().join(name), after)?)
    }
}

impl AccountRef {
    pub fn resolve(&self, conn: &Connection) -> Result<AccountId, OpsError> {
        match self {
            AccountRef::Id(id) => conn
                .prepare_cached(ACCOUNT_BY_ID)?
                .query_row([id.get()], |row| row.get(0))
                .optional()?
                .map(AccountId::new)
                .ok_or_else(|| OpsError::UnknownAccount(ExactText::boxed(id))),
            AccountRef::Address(entry) => match Lookup::read(conn, entry)? {
                Lookup::Invalid | Lookup::Unknown => Err(OpsError::UnknownAccount(entry.clone())),
                Lookup::Found(found) => match found.as_slice() {
                    [only] => Ok(only.id),
                    several => Err(OpsError::several_sources(several)),
                },
                Lookup::Ambiguous(ambiguity) => Err(OpsError::Ambiguous(ambiguity)),
            },
        }
    }
}

impl OpsError {
    fn several_sources(found: &[Addressed]) -> OpsError {
        let mut accounts = String::new();
        for addressed in found {
            let separator = if accounts.is_empty() { "" } else { ", " };
            let _ = write!(accounts, "{separator}{} ({addressed})", addressed.id);
        }
        OpsError::SeveralSources {
            address: found
                .first()
                .map_or_else(Box::default, |first| first.source.clone()),
            accounts: accounts.into_boxed_str(),
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/migrate/src/flow/ops/tests.rs"]
mod tests;
