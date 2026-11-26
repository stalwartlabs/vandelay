/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

mod catch_all;
mod conflicts;
#[cfg(unix)]
mod local;
mod provisioning;
mod proxy;
pub mod report;
mod sample;
mod source;
mod state;
mod target;

use std::fmt::Write as _;
use std::sync::Arc;

use rusqlite::Transaction;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use vandelay_engine::error::Error;
use vandelay_engine::sync::{RunOutcome, Summary};

use self::report::{Check, CheckCode, CheckStatus, PreflightReport};
use self::source::SourceAccess;
use self::state::{Facts, NOT_DISCOVERED};
use crate::flow::id::TestId;
use crate::jobs::{Failure, JobState, Server, TaskId, TaskKind, TaskOutcome};
use crate::project::ProjectError;
use crate::runner::JobCtx;
use crate::scheduler::{Store, Task, TemporaryOverrides, catch_all_outlook, provision_snapshot};

const FIRST_ATTEMPT: u16 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "u16", into = "u16")]
pub struct SampleSize(u16);

impl SampleSize {
    pub const DEFAULT: SampleSize = SampleSize(3);
    pub const MAX: u16 = 50;
    pub const OUT_OF_RANGE: &str = "the sample size must be from 1 to 50";

    pub const fn new(size: u16) -> Option<SampleSize> {
        match size {
            1..=SampleSize::MAX => Some(SampleSize(size)),
            _ => None,
        }
    }

    pub const fn get(self) -> u16 {
        self.0
    }
}

impl TryFrom<u16> for SampleSize {
    type Error = &'static str;

    fn try_from(size: u16) -> Result<SampleSize, Self::Error> {
        SampleSize::new(size).ok_or(SampleSize::OUT_OF_RANGE)
    }
}

impl From<SampleSize> for u16 {
    fn from(size: SampleSize) -> u16 {
        size.0
    }
}

pub fn run(ctx: &JobCtx, size: SampleSize) -> Result<(), Error> {
    let started = OffsetDateTime::now_utc();
    let Findings { report, failed, .. } = build(ctx, size)?;
    let verdict = verdict(&report, failed);
    let failure = verdict
        .as_ref()
        .err()
        .map(|error| Failure::from_engine(TaskKind::Preflight, error, FIRST_ATTEMPT));
    write(ctx, move |tx| {
        let task = Store(tx).open_operator_preflight(started)?;
        report.store(tx, task)?;
        Store(tx).close_operator_preflight(task, failure.as_ref(), OffsetDateTime::now_utc())
    })?;
    verdict
}

pub fn task(task: &Task, ctx: &JobCtx) -> TaskOutcome {
    produce(task.id, ctx).unwrap_or_else(|error| TaskOutcome::new(RunOutcome::failed(error)))
}

fn produce(task: TaskId, ctx: &JobCtx) -> Result<TaskOutcome, Error> {
    let Findings {
        report,
        failed,
        refused,
    } = build(ctx, SampleSize::DEFAULT)?;
    let verdict = verdict(&report, failed);
    write(ctx, move |tx| report.store(tx, task))?;
    let run = RunOutcome {
        summary: Summary::default(),
        error: verdict.err(),
    };
    Ok(TaskOutcome::new(run).with_refused(refused))
}

fn write<R: Send + 'static>(
    ctx: &JobCtx,
    write: impl FnOnce(&Transaction<'_>) -> Result<R, ProjectError> + Send + 'static,
) -> Result<R, Error> {
    ctx.state.write(write).map_err(Error::from)
}

fn verdict(report: &PreflightReport, failed: Option<Error>) -> Result<(), Error> {
    if let Some(error) = failed {
        return Err(error);
    }
    let mut blocking = 0usize;
    let mut codes: Vec<CheckCode> = Vec::new();
    for check in report
        .checks
        .iter()
        .filter(|check| check.status == CheckStatus::Error)
    {
        blocking += 1;
        if !codes.contains(&check.code) {
            codes.push(check.code);
        }
    }
    let Some((first, rest)) = codes.split_first() else {
        return Ok(());
    };
    let mut line = match blocking {
        1 => String::from("pre-flight found 1 blocking problem ("),
        _ => format!("pre-flight found {blocking} blocking problems ("),
    };
    line.push_str(first.name());
    for code in rest {
        let _ = write!(line, ", {}", code.name());
    }
    line.push(')');
    if codes.contains(&CheckCode::Discovery) {
        let _ = write!(line, "; {NOT_DISCOVERED}");
    }
    line.push_str("; see the pre-flight report");
    Err(Error::Usage(line))
}

pub struct Tested {
    pub checks: Vec<Check>,
    pub failed: Option<Error>,
}

pub fn test(ctx: &JobCtx, what: TestId) -> Result<Tested, Error> {
    let mut checks = Vec::new();
    let failed = match what {
        TestId::Target => target::checks(ctx, &mut checks)?.into_error(),
        TestId::Source => {
            let candidates = write(ctx, source::sample_accounts)?;
            let source = match candidates.is_empty() {
                true => source::reachable(ctx, &mut checks)?,
                false => source::answering(ctx, &candidates, &mut checks)?.0,
            };
            source.into_error()
        }
        TestId::Proxy => proxy::test(ctx, &mut checks)?,
    };
    Ok(Tested { checks, failed })
}

struct Findings {
    report: PreflightReport,
    failed: Option<Error>,
    refused: Option<Server>,
}

fn build(ctx: &JobCtx, size: SampleSize) -> Result<Findings, Error> {
    let mut checks = Vec::new();
    let candidates = write(ctx, source::sample_accounts)?;
    let target = target::checks(ctx, &mut checks)?;
    let (source, answered) = source::answering(ctx, &candidates, &mut checks)?;
    let (sample, dry_run) = match (target.failed(), &source) {
        (false, SourceAccess::Passed) => {
            let sampled = answered.get(..usize::from(size.get())).unwrap_or(&answered);
            sample::dry_run(ctx, sampled)?
        }
        _ => (Vec::new(), None),
    };
    let facts = write(ctx, Facts::read)?;
    checks.push(state::disk(
        &facts.inventory,
        state::free_space(ctx.project.root()),
    ));
    checks.push(state::losses(&facts.losses));
    let plan = Arc::clone(&ctx.plan);
    let (mut snapshot, catch_alls) = write(ctx, move |tx| {
        let snapshot = provision_snapshot(tx, &plan)?;
        let catch_alls = catch_all_outlook(tx, &plan, &snapshot.ledger)?;
        Ok((snapshot, catch_alls))
    })?;
    snapshot
        .proxied
        .retain(|account| account.state != JobState::Completed);
    snapshot.accounts.append(&mut snapshot.proxied);
    let overrides = TemporaryOverrides::of(&ctx.plan.accounts);
    checks.push(provisioning::passwords(
        &snapshot.accounts,
        &ctx.plan.provisioning,
        &overrides,
        ctx.plan.cutover.mode,
    ));
    checks.push(provisioning::shared_mailboxes(&snapshot.accounts));
    checks.extend(catch_all::check(
        &catch_alls,
        &snapshot.domains_in_use(&ctx.plan.provisioning, ctx.plan.scope),
        ctx.plan.scope,
    ));
    let (conflicts, conflict_error) = conflicts::check(ctx, &target, snapshot)?;
    checks.push(conflicts);
    let proxy_error = proxy::check(ctx, &mut checks)?;
    #[cfg(unix)]
    checks.push(local::project_permissions(ctx.project.root()));
    checks.extend(dry_run);
    checks.extend(state::discovery(facts.discovered));
    let identities = ctx.identities.clone();
    checks.extend(state::other_source(write(ctx, move |tx| {
        identities.other_inventory(tx)
    })?));
    let report = PreflightReport {
        plan: ctx.fingerprint,
        at: OffsetDateTime::now_utc(),
        checks,
        sample,
    };
    let refused = source.refused();
    let failed = target
        .into_error()
        .or_else(|| source.into_error())
        .or(conflict_error)
        .or(proxy_error);
    Ok(Findings {
        report,
        failed,
        refused,
    })
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/preflight/tests.rs"]
mod tests;
