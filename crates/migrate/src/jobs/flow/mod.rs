/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

mod proxy;

use std::cell::Cell;
use std::fmt::Write;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use crossbeam_channel::bounded;
use rusqlite::Transaction;
use time::OffsetDateTime;
use vandelay_engine::error::Error;
#[cfg(vandelay_tests)]
use vandelay_engine::failpoint::Failpoints;
use vandelay_engine::sync::cancel::Cancel;
use vandelay_engine::sync::{RunOutcome, Summary};

use self::proxy::{Mapped, Proxied, REARM_INTERVAL};
use super::export::copy;
use super::provision::{create_account, member_pass};
use super::refusal::is_refusal;
use super::verify::verify;
use super::{
    AttemptId, AttemptSummary, CutoverMode, ExportKind, FailureKind, JobEvent, JobState, Owner,
    Server, SignedIn, SwitchStep, TaskKind, TaskOutcome, Verdict, VerifyDepth,
};
use crate::plan::Plan;
use crate::project::ProjectError;
use crate::runner::JobCtx;
use crate::scheduler::{FlowJournal, StepPosition};
use crate::state::StateHandle;

const DRAINED: &str = r#"{"drained":true}"#;
const SWITCH_VERIFY: VerifyDepth = VerifyDepth::Sample;
const VERIFY_WITHOUT_ATTEMPT: &str = "the switch's verify step needs an open attempt";
const VERIFY_WITHOUT_VERDICT: &str = "the switch's verify step ended without a verdict";
const RECORD_VERDICT: &str =
    "UPDATE attempts SET summary = ?2, verdict = ?3 WHERE id = ?1 AND ended_at IS NULL";

pub(super) struct StepEnd {
    event: JobEvent,
    detail: Option<Box<str>>,
    record: Record,
}

enum Record {
    Nothing,
    Mapped(Mapped),
    Verified {
        attempt: AttemptId,
        verdict: Verdict,
        summary: Box<str>,
    },
}

type Data<'d> = dyn FnMut(JobState, &Cancel) -> Result<StepEnd, Error> + 'd;

struct Flow<'f> {
    state: &'f StateHandle,
    plan: &'f Arc<Plan>,
    journal: FlowJournal,
    cancel: &'f Cancel,
    proxy: Option<Proxied>,
    every: Duration,
    #[cfg(vandelay_tests)]
    failpoints: &'f Failpoints,
}

enum Boundary {
    Go(JobState),
    End,
    Drain,
}

impl StepEnd {
    const DONE: StepEnd = StepEnd {
        event: JobEvent::StepDone,
        detail: None,
        record: Record::Nothing,
    };

    fn kicked(kicked: u32) -> StepEnd {
        let mut detail = String::with_capacity(20);
        let _ = write!(detail, r#"{{"kicked":{kicked}}}"#);
        StepEnd {
            detail: Some(detail.into_boxed_str()),
            ..StepEnd::DONE
        }
    }

    fn mapped(mapped: Mapped) -> StepEnd {
        StepEnd {
            record: Record::Mapped(mapped),
            ..StepEnd::DONE
        }
    }

    fn drained() -> StepEnd {
        StepEnd {
            detail: Some(DRAINED.into()),
            ..StepEnd::DONE
        }
    }

    fn verified(
        attempt: AttemptId,
        verdict: Verdict,
        summary: &AttemptSummary,
    ) -> Result<StepEnd, Error> {
        let summary = serde_json::to_string(summary).map_err(|_| {
            Error::from(ProjectError::StateMalformed {
                what: "attempts.summary",
            })
        })?;
        Ok(StepEnd {
            event: match verdict {
                Verdict::Pass | Verdict::PassWithWarnings => JobEvent::StepDone,
                Verdict::Fail => JobEvent::VerifyFailed,
            },
            detail: None,
            record: Record::Verified {
                attempt,
                verdict,
                summary: summary.into_boxed_str(),
            },
        })
    }

    fn exported(failed: u64) -> StepEnd {
        match failed {
            0 => StepEnd::DONE,
            failed => StepEnd {
                event: JobEvent::PartialExport { failed },
                ..StepEnd::DONE
            },
        }
    }
}

const fn final_delta(mode: CutoverMode) -> ExportKind {
    match mode {
        CutoverMode::Proxy => ExportKind::FullKeywords,
        CutoverMode::Domain | CutoverMode::None => ExportKind::CreateOnly,
    }
}

pub(super) fn flow(ctx: &mut JobCtx, kind: TaskKind) -> TaskOutcome {
    let mut copies = Copies::default();
    let refused = Cell::new(None);
    let error = run(ctx, kind, &mut copies, &refused).err();
    let refused = error.as_ref().and(refused.get());
    let Copies {
        summary,
        refused: refused_by,
        signed_in,
    } = copies;
    let refused_by = refused_by.filter(|_| error.as_ref().is_some_and(is_refusal));
    let outcome = TaskOutcome::new(RunOutcome { summary, error })
        .with_refused(refused_by)
        .with_signed_in(signed_in)
        .with_meter(ctx.metered());
    match refused {
        Some(kind) => outcome.with_failure_kind(kind),
        None => outcome,
    }
}

fn run(
    ctx: &mut JobCtx,
    kind: TaskKind,
    copies: &mut Copies,
    refused: &Cell<Option<FailureKind>>,
) -> Result<(), Error> {
    let id = ctx
        .account
        .ok_or_else(|| Error::Usage("a switch task needs an account".into()))?;
    let state = ctx.state.clone();
    let plan = Arc::clone(&ctx.plan);
    let cancel = ctx.cancel.clone();
    #[cfg(vandelay_tests)]
    let failpoints = ctx.failpoints.clone();
    let (mode, proxy) = Proxied::open(ctx, id)?;
    let journal = FlowJournal { account: id, kind };
    let flow = Flow {
        state: &state,
        plan: &plan,
        journal,
        cancel: &cancel,
        proxy,
        every: REARM_INTERVAL,
        #[cfg(vandelay_tests)]
        failpoints: &failpoints,
    };
    let final_delta = final_delta(mode);
    flow.run(&mut |state, cancel| {
        ctx.data_step(journal, state, final_delta, cancel, copies, refused)
    })
}

#[derive(Default)]
struct Copies {
    summary: Summary,
    refused: Option<Server>,
    signed_in: SignedIn,
}

impl Copies {
    fn logins(&mut self, outcome: &TaskOutcome) {
        self.refused = outcome.refused;
        self.signed_in.source |= outcome.signed_in.source;
        self.signed_in.target |= outcome.signed_in.target;
    }
}

impl JobCtx {
    fn switch_copy(
        &mut self,
        kind: ExportKind,
        cancel: &Cancel,
        copies: &mut Copies,
    ) -> Result<u64, Error> {
        let outcome = self.with_cancel(cancel.clone(), |ctx| copy(ctx, kind, TaskKind::Switch));
        copies.logins(&outcome);
        let failed = outcome.run.summary.failed();
        copies.summary.absorb(outcome.run.summary);
        outcome.run.error.map_or(Ok(failed), Err)
    }

    fn switch_verify(
        &self,
        copies: &mut Copies,
        refused: &Cell<Option<FailureKind>>,
    ) -> Result<StepEnd, Error> {
        let Owner::Attempt(attempt) = self.owner else {
            return Err(Error::Usage(VERIFY_WITHOUT_ATTEMPT.into()));
        };
        let outcome = verify(self, SWITCH_VERIFY, TaskKind::Switch);
        copies.logins(&outcome);
        verify_end(attempt, outcome, refused)
    }

    fn data_step(
        &mut self,
        journal: FlowJournal,
        state: JobState,
        final_delta: ExportKind,
        cancel: &Cancel,
        copies: &mut Copies,
        refused: &Cell<Option<FailureKind>>,
    ) -> Result<StepEnd, Error> {
        let id = journal.account;
        match state {
            JobState::Switching {
                step: SwitchStep::CreateAccount,
            } => create_account(self, id).map(|()| StepEnd::DONE),
            JobState::Switching {
                step: SwitchStep::ExportArchive,
            } => self
                .switch_copy(ExportKind::FullKeywords, cancel, copies)
                .map(StepEnd::exported),
            JobState::Switching {
                step: SwitchStep::FinalDelta,
            } => self
                .switch_copy(final_delta, cancel, copies)
                .map(|_| StepEnd::DONE),
            JobState::Switching {
                step: SwitchStep::CatchUp,
            } => self
                .switch_copy(ExportKind::CreateOnly, cancel, copies)
                .map(|_| StepEnd::DONE),
            JobState::Switching {
                step: SwitchStep::Kick,
            } => member_pass(self, id).map(|()| StepEnd::DONE),
            JobState::Switching {
                step: SwitchStep::Verify,
            } => self.switch_verify(copies, refused),
            state => Err(Error::Usage(format!(
                "{} copies no data during the switch",
                state.name()
            ))),
        }
    }
}

fn verify_end(
    attempt: AttemptId,
    outcome: TaskOutcome,
    refused: &Cell<Option<FailureKind>>,
) -> Result<StepEnd, Error> {
    if let Some(failure) = outcome.failure(TaskKind::Switch, 0) {
        refused.set(Some(failure.kind));
    }
    match (outcome.run.error, outcome.summary, outcome.verdict) {
        (Some(error), ..) => Err(error),
        (None, Some(summary), Some(verdict)) => StepEnd::verified(attempt, verdict, &summary),
        (None, ..) => Err(Error::Usage(VERIFY_WITHOUT_VERDICT.into())),
    }
}

fn record_mappings(
    tx: &Transaction<'_>,
    journal: FlowJournal,
    mapped: &Mapped,
    at: OffsetDateTime,
) -> Result<(), ProjectError> {
    for form in &mapped.forms {
        journal.mapped(tx, form, &mapped.destination, at)?;
    }
    Ok(())
}

fn record_verdict(
    tx: &Transaction<'_>,
    attempt: AttemptId,
    verdict: Verdict,
    summary: &str,
) -> Result<(), ProjectError> {
    match tx
        .prepare_cached(RECORD_VERDICT)?
        .execute((attempt.get(), summary, verdict.as_str()))?
    {
        1 => Ok(()),
        _ => Err(ProjectError::StateMalformed {
            what: "attempts.verdict",
        }),
    }
}

impl Flow<'_> {
    fn run(&self, data: &mut Data<'_>) -> Result<(), Error> {
        let mut expected = None;
        let mut armed = None;
        loop {
            let Some(at) = self.started(expected)? else {
                return Ok(());
            };
            if expected.is_none() {
                match self.boundary(Some(at)) {
                    Boundary::Go(_) => {}
                    Boundary::End => return Ok(()),
                    Boundary::Drain => return Err(Error::Cancelled),
                }
            }
            let next = if self.proxy.is_some() && at.state.holds_logins() {
                self.stretch(at, armed, data)?
            } else {
                let issued = Instant::now();
                let end = self.act(at.state, data)?;
                armed = (at.state
                    == JobState::Switching {
                        step: SwitchStep::HoldLogins,
                    })
                .then_some(issued);
                self.done(at.state, end)?
            };
            match self.boundary(next) {
                Boundary::Go(state) => expected = Some(state),
                Boundary::End => return Ok(()),
                Boundary::Drain => return Err(Error::Cancelled),
            }
        }
    }

    fn boundary(&self, next: Option<StepPosition>) -> Boundary {
        let Some(next) = next else {
            return Boundary::End;
        };
        if !self.journal.kind.flows_in(next.state) || next.hold.decision.is_some() {
            return Boundary::End;
        }
        if next.state.in_login_hold() {
            return Boundary::Go(next.state);
        }
        let now = OffsetDateTime::now_utc();
        if next.hold.stops(next.state, self.journal.kind, now) || !self.cancel.is_running() {
            return Boundary::Drain;
        }
        Boundary::Go(next.state)
    }

    fn proxied(&self) -> Result<&Proxied, Error> {
        self.proxy
            .as_ref()
            .ok_or_else(|| Error::Usage("a proxy step needs a proxy-mode account".into()))
    }

    fn act(&self, state: JobState, data: &mut Data<'_>) -> Result<StepEnd, Error> {
        match state {
            JobState::Switching {
                step: SwitchStep::HoldLogins,
            } => {
                let budget = self.plan.cutover.hold_logins.duration();
                self.proxied()?.hold(budget).map(|()| StepEnd::DONE)
            }
            JobState::Switching {
                step: SwitchStep::MapLogins,
            } => self.proxied()?.map().map(StepEnd::mapped),
            JobState::Switching {
                step: SwitchStep::Kick,
            } => {
                let _ = data(state, self.cancel);
                self.cancel.check()?;
                self.proxied()?.kick().map(StepEnd::kicked)
            }
            JobState::Switching {
                step: SwitchStep::KickSource,
            } => self.proxied()?.kick().map(StepEnd::kicked),
            state => data(state, self.cancel),
        }
    }

    fn stretch(
        &self,
        at: StepPosition,
        armed: Option<Instant>,
        data: &mut Data<'_>,
    ) -> Result<Option<StepPosition>, Error> {
        let proxy = self.proxied()?;
        let left = at.held_since.map_or(Duration::ZERO, |since| {
            let until = since + self.plan.cutover.hold_logins.duration();
            (until - OffsetDateTime::now_utc())
                .try_into()
                .unwrap_or(Duration::ZERO)
        });
        let deadline = Instant::now() + left;
        let issued = armed.unwrap_or_else(|| {
            let issued = Instant::now();
            proxy.rearm(deadline);
            issued
        });
        let budget = Cancel::default();
        let (stop, stopped) = bounded::<()>(1);
        let outcome = thread::scope(|scope| {
            let rearm =
                scope.spawn(|| proxy.keep_holding(issued, deadline, self.every, &stopped, &budget));
            let outcome = self.held(at, deadline, &budget, data);
            drop(stop);
            if rearm.join().is_err() {
                proxy.rearm_lost();
            }
            outcome
        });
        if outcome.is_err() {
            proxy.release_quietly(proxy.forms().iter());
        }
        outcome
    }

    fn held(
        &self,
        mut at: StepPosition,
        deadline: Instant,
        budget: &Cancel,
        data: &mut Data<'_>,
    ) -> Result<Option<StepPosition>, Error> {
        loop {
            let end = match at.state {
                JobState::Switching {
                    step: SwitchStep::FinalDelta,
                } => {
                    if Instant::now() >= deadline
                        || !budget.is_running()
                        || at
                            .hold
                            .suspended
                            .is_some_and(|suspension| suspension.until > OffsetDateTime::now_utc())
                    {
                        StepEnd::drained()
                    } else {
                        match data(at.state, budget) {
                            Err(_) if !budget.is_running() => StepEnd::drained(),
                            end => end?,
                        }
                    }
                }
                state => self.act(state, data)?,
            };
            let Some(next) = self.done(at.state, end)? else {
                return Ok(None);
            };
            if !next.state.holds_logins() || next.hold.decision.is_some() {
                return Ok(Some(next));
            }
            let Some(started) = self.started(Some(next.state))? else {
                return Ok(None);
            };
            at = started;
        }
    }

    fn started(&self, expected: Option<JobState>) -> Result<Option<StepPosition>, Error> {
        let journal = self.journal;
        let at = OffsetDateTime::now_utc();
        self.state
            .write(move |tx| journal.started(tx, expected, at))
            .map_err(Error::from)
    }

    fn done(&self, state: JobState, end: StepEnd) -> Result<Option<StepPosition>, Error> {
        let journal = self.journal;
        let plan = Arc::clone(self.plan);
        let at = OffsetDateTime::now_utc();
        let done = self
            .state
            .write(move |tx| {
                let done = journal.done(
                    tx,
                    state,
                    end.event,
                    end.detail.as_deref(),
                    &plan.cutover,
                    at,
                )?;
                if let Ok(Some(_)) = &done {
                    match &end.record {
                        Record::Mapped(mapped) => record_mappings(tx, journal, mapped, at)?,
                        Record::Verified {
                            attempt,
                            verdict,
                            summary,
                        } => record_verdict(tx, *attempt, *verdict, summary)?,
                        Record::Nothing => {}
                    }
                }
                Ok(done)
            })?
            .map_err(|reason| Error::Usage(reason.to_string()))?;
        #[cfg(vandelay_tests)]
        if done.is_some()
            && let Some(name) = state.failpoint()
        {
            self.failpoints.hit(name);
        }
        Ok(done)
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/migrate/src/jobs/flow/tests.rs"]
mod tests;
