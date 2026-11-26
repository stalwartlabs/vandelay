/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

mod checks;
mod detail;

use std::fs;
use std::path::PathBuf;

use rusqlite::{OptionalExtension, Transaction};
use vandelay_engine::archive::{Archive, ArchiveError};
use vandelay_engine::error::Error;
use vandelay_engine::export::Verify;
use vandelay_engine::sync::{RunOutcome, Summary};

pub use self::checks::{CheckFailure, CheckFailures, CheckNames};
use self::detail::ItemLosses;
pub use self::detail::{NotChecked, TypeIssues, Verdict, VerifyDetail, VerifyRow, VerifyStatus};
use super::{
    AccountId, AttemptOutcome, AttemptSummary, Boundary, CutoverMode, FailureKind, JobEvent,
    JobState, Server, SignedIn, TaskKind, TaskOutcome, VerifyDepth,
};
use crate::project::ProjectError;
use crate::runner::JobCtx;
use crate::scheduler::Store;
use crate::state::archives;

const VERIFY_TARGET: &str = "SELECT target_id FROM accounts WHERE id = ?1";
const VERIFY_FACTS: &str = "SELECT c.mode, c.state, c.boundary_at IS NOT NULL, c.last_import_at IS NULL, \
     c.last_import_at IS NOT NULL AND EXISTS (SELECT 1 FROM attempts x JOIN tasks t ON t.id = x.task_id \
     WHERE t.account_id = c.id AND json_extract(t.kind, '$.type') = ?2 AND x.ended_at IS NOT NULL AND x.outcome <> ?3 \
     AND x.started_at > c.last_import_at) \
     FROM accounts c WHERE c.id = ?1";
const ACCOUNT_LOSSES: &str = "SELECT detail FROM losses WHERE account = ?1";

enum Gate {
    Open(Option<String>),
    NotAdmitted,
}

struct Facts {
    mode: CutoverMode,
    state: JobState,
    boundary: Boundary,
    losses: ItemLosses,
    import_incomplete: bool,
    catch_up_missed: bool,
}

pub(super) fn verify(ctx: &JobCtx, depth: VerifyDepth, admit: TaskKind) -> TaskOutcome {
    run(ctx, depth, admit)
        .unwrap_or_else(|error| TaskOutcome::new(RunOutcome::failed(error)))
        .with_meter(ctx.metered())
}

fn run(ctx: &JobCtx, depth: VerifyDepth, admit: TaskKind) -> Result<TaskOutcome, Error> {
    let id = ctx
        .account
        .ok_or_else(|| Error::Usage("a verify task needs an account".into()))?;
    let target_id = match ctx.state.write(move |tx| gate(tx, id, admit))? {
        Some(Gate::Open(target_id)) => target_id,
        Some(Gate::NotAdmitted) => {
            return Ok(TaskOutcome::new(RunOutcome::failed(Error::Cancelled)));
        }
        None => return Err(id.not_in_state()),
    };
    let connect = match ctx.target_config(id, target_id) {
        Ok(connect) => connect,
        Err(unconnected) => return Ok(unconnected.outcome()),
    };
    ctx.cancel.check()?;
    let Some(archive) = ctx.imported_archive(id)? else {
        return Ok(no_archive(id));
    };
    let options = ctx
        .export_options(archive)
        .map_err(|issue| Error::Usage(issue.to_string()))?;
    let compared = Verify {
        connect,
        objects: ctx.plan.data.object_types(),
        vacation: ctx.plan.data.vacation_select(),
    }
    .run(options);
    if let Some(error) = compared.error {
        let refused = Server::Target.refusing(Some(&error));
        return Ok(TaskOutcome::new(RunOutcome::failed(error)).with_refused(refused));
    }
    let facts = ctx
        .state
        .write(move |tx| facts(tx, id))?
        .ok_or_else(|| id.not_in_state())?;
    let detail = VerifyDetail {
        import_incomplete: facts.import_incomplete,
        catch_up_missed: facts.catch_up_missed,
        ..VerifyDetail::new(
            depth,
            compared.types,
            &compared.settings,
            facts.losses,
            facts.boundary,
        )
    };
    let verdict = detail.verdict();
    let outcome = TaskOutcome::new(RunOutcome {
        summary: Summary::default(),
        error: None,
    })
    .with_summary(AttemptSummary::Verify(detail))
    .with_signed_in(SignedIn {
        source: false,
        target: true,
    })
    .with_verdict(verdict);
    let event = JobEvent::after_verify(facts.mode, facts.state, verdict);
    Ok(match event {
        Some(event) => outcome.with_event(event),
        None => outcome,
    })
}

impl JobEvent {
    const fn after_verify(
        mode: CutoverMode,
        state: JobState,
        verdict: Verdict,
    ) -> Option<JobEvent> {
        let cutover = !matches!(mode, CutoverMode::None);
        match (verdict, state) {
            (Verdict::Fail, JobState::Switched | JobState::Verified) if cutover => {
                Some(JobEvent::VerifyFailed)
            }
            (Verdict::Fail, JobState::Synced | JobState::Verified) if !cutover => {
                Some(JobEvent::VerifyFailed)
            }
            (Verdict::Pass | Verdict::PassWithWarnings, JobState::Switched) if cutover => {
                Some(JobEvent::VerifyPassed)
            }
            (Verdict::Pass | Verdict::PassWithWarnings, JobState::Synced) if !cutover => {
                Some(JobEvent::VerifyPassed)
            }
            _ => None,
        }
    }
}

impl JobCtx {
    fn imported_archive(&self, id: AccountId) -> Result<Option<PathBuf>, Error> {
        let project = self.project.clone();
        let Some(path) = self
            .state
            .write(move |tx| archives::existing(tx, &project, id))?
        else {
            return Ok(None);
        };
        if !path.try_exists()? || fs::metadata(&path)?.len() == 0 {
            return Ok(None);
        }
        match Archive::open_read_only(&path) {
            Ok(_) => Ok(Some(path)),
            Err(ArchiveError::Empty) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }
}

fn no_archive(id: AccountId) -> TaskOutcome {
    TaskOutcome::new(RunOutcome::failed(Error::Usage(format!(
        "account {} has no archive to verify against (missing or empty); restore the archive and retry",
        id.get()
    ))))
    .with_failure_kind(FailureKind::MissingDependency)
}

fn gate(
    tx: &Transaction<'_>,
    id: AccountId,
    admit: TaskKind,
) -> Result<Option<Gate>, ProjectError> {
    let Some(target_id) = tx
        .prepare_cached(VERIFY_TARGET)?
        .query_row([id.get()], |row| row.get(0))
        .optional()?
    else {
        return Ok(None);
    };
    Ok(Some(if Store(tx).admitted(id, admit)? {
        Gate::Open(target_id)
    } else {
        Gate::NotAdmitted
    }))
}

fn facts(tx: &Transaction<'_>, id: AccountId) -> Result<Option<Facts>, ProjectError> {
    let Some((mode, state, boundary, import_incomplete, catch_up_missed)) = tx
        .prepare_cached(VERIFY_FACTS)?
        .query_row(
            (
                id.get(),
                TaskKind::CatchUp.name(),
                AttemptOutcome::Ok.as_str(),
            ),
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, bool>(2)?,
                    row.get::<_, bool>(3)?,
                    row.get::<_, bool>(4)?,
                ))
            },
        )
        .optional()?
    else {
        return Ok(None);
    };
    let mut losses = ItemLosses::default();
    let mut select = tx.prepare_cached(ACCOUNT_LOSSES)?;
    let mut rows = select.query([id.get()])?;
    while let Some(row) = rows.next()? {
        losses.add(
            row.get_ref(0)?
                .as_str()
                .map_err(|_| malformed("losses.detail"))?,
        );
    }
    Ok(Some(Facts {
        mode: mode.parse().map_err(|_| malformed("accounts.mode"))?,
        state: JobState::parse(&state).map_err(|_| malformed("accounts.state"))?,
        boundary: Boundary::of(boundary),
        losses,
        import_incomplete,
        catch_up_missed,
    }))
}

fn malformed(what: &'static str) -> ProjectError {
    ProjectError::StateMalformed { what }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/migrate/src/jobs/verify/tests.rs"]
mod tests;
