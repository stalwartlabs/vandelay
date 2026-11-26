/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::mem;

use rusqlite::{OptionalExtension, Transaction};
use time::{Duration, OffsetDateTime};
use vandelay_connect::model::Loss;
use vandelay_engine::error::Error;
use vandelay_engine::export::{Confirm, Export, ExportMode, Prune, VacationSelect};
use vandelay_engine::jmap::account::AccountSelector;
use vandelay_engine::jmap::connect::ConnectConfig;
use vandelay_engine::sync::{RunOptions, RunOutcome, Summary};

use super::archive::{ImportMark, Imported, import_source_with};
use super::{
    AccountId, AttemptSummary, CopyPhase, CopySummary, ExportKind, FailureKind, JobEvent, Server,
    SignedIn, TaskKind, TaskOutcome,
};
use crate::plan::DataPlan;
use crate::project::ProjectError;
use crate::runner::{JobCtx, TargetConnectError};
use crate::scheduler::Store;

const EXPORT_TARGET: &str =
    "SELECT target_id, switch_started_at, boundary_at IS NOT NULL FROM accounts WHERE id = ?1";
const CREATE_ONLY_MARGIN: Duration = Duration::DAY;
pub(super) const SWITCH_STARTED_AT: &str = "accounts.switch_started_at";

#[derive(Debug, PartialEq, Eq)]
struct Opened {
    target_id: Option<String>,
    switch_started_at: Option<i64>,
}

#[derive(Debug, PartialEq, Eq)]
enum Gate {
    Open(Opened),
    Refused(Refusal),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refusal {
    NotAdmitted,
    Boundary,
}

impl Refusal {
    fn outcome(self, id: AccountId, summary: Summary) -> TaskOutcome {
        match self {
            Refusal::NotAdmitted => TaskOutcome::new(RunOutcome {
                summary,
                error: Some(Error::Cancelled),
            }),
            Refusal::Boundary => TaskOutcome::new(RunOutcome {
                summary,
                error: Some(Error::Usage(format!(
                    "account {} is past its boundary; a full export would overwrite changes made on the target",
                    id.get()
                ))),
            })
            .with_failure_kind(FailureKind::Usage),
        }
    }
}

pub(super) fn export(ctx: &JobCtx, kind: ExportKind) -> TaskOutcome {
    let outcome = copy(ctx, kind, TaskKind::Export { mode: kind });
    if outcome.run.error.is_some() {
        return outcome;
    }
    outcome.with_event(JobEvent::Copied)
}

impl DataPlan {
    fn engine_export(&self, connect: ConnectConfig, mode: ExportMode) -> Export {
        Export {
            connect,
            objects: self.object_types(),
            prune: Prune::Keep,
            confirm: Confirm::Unavailable,
            mode,
            vacation: self.vacation_select(),
        }
    }

    pub(super) fn vacation_select(&self) -> VacationSelect {
        if self.vacation {
            VacationSelect::On
        } else {
            VacationSelect::Off
        }
    }
}

pub(super) fn copy(ctx: &JobCtx, kind: ExportKind, admit: TaskKind) -> TaskOutcome {
    run(ctx, kind, admit)
        .unwrap_or_else(|error| TaskOutcome::new(RunOutcome::failed(error)))
        .with_meter(ctx.metered())
}

fn run(ctx: &JobCtx, kind: ExportKind, admit: TaskKind) -> Result<TaskOutcome, Error> {
    let id = ctx
        .account
        .ok_or_else(|| Error::Usage("an export task needs an account".into()))?;
    let opened = match ctx.gate_export(id, kind, admit)? {
        Gate::Open(opened) => opened,
        Gate::Refused(refusal) => return Ok(refusal.outcome(id, Summary::default())),
    };
    let connect = match ctx.target_config(id, opened.target_id) {
        Ok(connect) => connect,
        Err(unconnected) => return Ok(unconnected.outcome()),
    };
    ctx.keep_vandelay_ip()?;
    let mode = engine_mode(kind, opened.switch_started_at)?;
    let export = ctx.plan.data.engine_export(connect, mode);
    let mark = match admit {
        TaskKind::CatchUp => ImportMark::ResetOnChange,
        _ => ImportMark::ResetAtStart,
    };
    let Imported { run, signed_in } = match import_source_with(ctx, mark) {
        Ok(imported) => imported,
        Err(error) => {
            let refused = Server::Source.refusing(Some(&error));
            return Ok(TaskOutcome::new(RunOutcome::failed(error)).with_refused(refused));
        }
    };
    let import = CopyPhase::from(&run.summary);
    let (outcome, exported) = export_archive(ctx, id, kind, admit, export, run);
    let signed_in = SignedIn {
        source: signed_in.source,
        ..outcome.signed_in
    };
    Ok(outcome
        .with_signed_in(signed_in)
        .with_summary(AttemptSummary::Copy(CopySummary {
            import: Some(import),
            export: exported,
        })))
}

pub(super) struct Unconnected {
    error: Error,
    kind: Option<FailureKind>,
}

impl Unconnected {
    pub(super) fn outcome(self) -> TaskOutcome {
        let outcome = TaskOutcome::new(RunOutcome::failed(self.error));
        match self.kind {
            Some(kind) => outcome.with_failure_kind(kind),
            None => outcome,
        }
    }
}

impl JobCtx {
    pub(super) fn target_config(
        &self,
        id: AccountId,
        target_id: Option<String>,
    ) -> Result<ConnectConfig, Unconnected> {
        let Some(target_id) = target_id else {
            return Err(Unconnected {
                error: Error::Usage(format!(
                    "account {} has no target account yet; provision the account first",
                    id.get()
                )),
                kind: Some(FailureKind::MissingDependency),
            });
        };
        match self.target_connect() {
            Ok(connect) => Ok(ConnectConfig {
                url: connect.url.to_string(),
                auth: connect.auth,
                account: AccountSelector::Id(target_id),
            }),
            Err(TargetConnectError::Plan(issue)) => Err(Unconnected {
                error: Error::Usage(issue.to_string()),
                kind: None,
            }),
            Err(TargetConnectError::Secret(error)) => Err(Unconnected {
                kind: Some(error.failure_kind()),
                error: Error::from(error),
            }),
        }
    }

    fn gate_export(&self, id: AccountId, kind: ExportKind, admit: TaskKind) -> Result<Gate, Error> {
        self.state
            .write(move |tx| read_gate(tx, id, kind, admit))?
            .ok_or_else(|| id.not_in_state())
    }
}

fn export_archive(
    ctx: &JobCtx,
    id: AccountId,
    kind: ExportKind,
    admit: TaskKind,
    export: Export,
    mut run: RunOutcome,
) -> (TaskOutcome, Option<CopyPhase>) {
    if run.error.is_some() {
        let refused = Server::Source.refusing(run.error.as_ref());
        return (TaskOutcome::new(run).with_refused(refused), None);
    }
    let options = ctx.cancel.check().and_then(|()| {
        let archive = ctx.archive(id)?;
        ctx.export_options(archive)
            .map_err(|issue| Error::Usage(issue.to_string()))
    });
    match options {
        Ok(options) => deliver(ctx, id, kind, admit, export, options, run),
        Err(error) => {
            run.error = Some(error);
            (TaskOutcome::new(run), None)
        }
    }
}

fn deliver(
    ctx: &JobCtx,
    id: AccountId,
    kind: ExportKind,
    admit: TaskKind,
    export: Export,
    options: RunOptions,
    mut run: RunOutcome,
) -> (TaskOutcome, Option<CopyPhase>) {
    match ctx.gate_export(id, kind, admit) {
        Ok(Gate::Open(_)) => {}
        Ok(Gate::Refused(refusal)) => return (refusal.outcome(id, run.summary), None),
        Err(error) => {
            run.error = Some(error);
            return (TaskOutcome::new(run), None);
        }
    }
    let mut exported = export.run(options);
    let losses = mem::take(&mut exported.summary.not_copied)
        .into_iter()
        .map(Loss::not_copied)
        .collect();
    if let Err(error) = ctx.record_losses(id, losses) {
        ctx.logger().warn(format_args!(
            "the losses of this export were not recorded: {error}"
        ));
    }
    let phase = CopyPhase::from(&exported.summary);
    run.summary.absorb(exported.summary);
    run.error = exported.error;
    let refused = Server::Target.refusing(run.error.as_ref());
    let signed_in = SignedIn {
        source: false,
        target: matches!(run.error, None | Some(Error::Partial(_))),
    };
    let outcome = TaskOutcome::new(run)
        .with_refused(refused)
        .with_signed_in(signed_in);
    (outcome, Some(phase))
}

pub(super) fn create_only_after(switch_started_at: i64) -> Option<OffsetDateTime> {
    OffsetDateTime::from_unix_timestamp(switch_started_at)
        .ok()?
        .checked_sub(CREATE_ONLY_MARGIN)
}

pub(super) fn engine_mode(
    kind: ExportKind,
    switch_started_at: Option<i64>,
) -> Result<ExportMode, Error> {
    let received_after = match kind {
        ExportKind::Full | ExportKind::FullKeywords => OffsetDateTime::UNIX_EPOCH,
        ExportKind::CreateOnly => {
            switch_started_at
                .and_then(create_only_after)
                .ok_or_else(|| {
                    Error::from(ProjectError::StateMalformed {
                        what: SWITCH_STARTED_AT,
                    })
                })?
        }
    };
    Ok(kind.engine_mode(received_after))
}

fn read_gate(
    tx: &Transaction<'_>,
    id: AccountId,
    kind: ExportKind,
    admit: TaskKind,
) -> Result<Option<Gate>, ProjectError> {
    let Some((target_id, switch_started_at, boundary)) = tx
        .prepare_cached(EXPORT_TARGET)?
        .query_row([id.get()], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .optional()?
    else {
        return Ok(None);
    };
    Ok(Some(if !Store(tx).admitted(id, admit)? {
        Gate::Refused(Refusal::NotAdmitted)
    } else if boundary && matches!(kind, ExportKind::Full | ExportKind::FullKeywords) {
        Gate::Refused(Refusal::Boundary)
    } else {
        Gate::Open(Opened {
            target_id,
            switch_started_at,
        })
    }))
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/jobs/export/tests.rs"]
mod tests;
