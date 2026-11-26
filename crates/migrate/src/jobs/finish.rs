/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::Write;

use time::OffsetDateTime;
use vandelay_engine::error::Error;
use vandelay_engine::sync::{RunOutcome, Summary};
use vandelay_stalwart::client::XClient;
use vandelay_stalwart::provision::allow_ip::{AllowError, Deleted};
use vandelay_stalwart::provision::desired::{Desired, DomainSpec};
use vandelay_stalwart::provision::index::TargetIndex;
use vandelay_stalwart::provision::plan::{Decision, Plan as ProvisionPlan, Subject};
use vandelay_stalwart::provision::{ExistingAccounts as Existing, Policy};
use vandelay_stalwart::wire::domain::DkimManagement;

use super::TaskOutcome;
use super::provision::stalwart_error;
use super::summary::{AttemptSummary, FinishReport, StepOutcome, StepReport};
use crate::flow::api::{FinishStep, FinishSteps};
use crate::plan::{DkimAction, ExistingAccounts, Scope};
use crate::runner::JobCtx;
use crate::scheduler::{
    AliasCarry, CATCH_ALL_DOMAIN_WIDE, CATCH_ALL_UNLISTED, CatchAllTarget, HeldIp,
    any_account_open, catch_all_domains, catch_alls, entry_failure, ledger, project_id,
    record_finish_step, retire_completed_archives, revert_allowed_ips,
};
use crate::state::trash::{self, Sweep};

const OPEN_ACCOUNTS: &str = "skipped while accounts are open";
const AFTER_FAILURE: &str = "skipped because an earlier step failed";

struct Run<'c> {
    ctx: &'c JobCtx,
    client: Option<XClient>,
}

pub(super) fn finish(ctx: &JobCtx, steps: FinishSteps) -> TaskOutcome {
    let mut report = FinishReport::default();
    let error = run(ctx, steps, &mut report).err();
    let error = error.or_else(|| {
        report.failed().then(|| {
            Error::Partial(format!(
                "finish: {} of {} steps failed",
                report
                    .steps
                    .iter()
                    .filter(|step| step.outcome == StepOutcome::Failed)
                    .count(),
                report.steps.len()
            ))
        })
    });
    TaskOutcome::new(RunOutcome {
        summary: Summary::default(),
        error,
    })
    .with_summary(AttemptSummary::Finish(report))
}

fn run(ctx: &JobCtx, steps: FinishSteps, report: &mut FinishReport) -> Result<(), Error> {
    let mut run = Run { ctx, client: None };
    for &step in FinishStep::ALL {
        if !steps.contains(step) {
            continue;
        }
        ctx.cancel.check()?;
        let done = match step {
            FinishStep::CatchAll => run.catch_all(),
            FinishStep::AllowedIp => run.allowed_ip(),
            FinishStep::Archives => run.archives(),
            FinishStep::Vault => run.vault(report),
        };
        let done = match done {
            Ok(done) => done,
            Err(Error::Cancelled) => return Err(Error::Cancelled),
            Err(error) => StepReport {
                step,
                outcome: StepOutcome::Failed,
                count: 0,
                notes: vec![error.to_string().into()],
            },
        };
        let at = OffsetDateTime::now_utc();
        let plan = ctx.fingerprint;
        let done = ctx
            .state
            .write(move |tx| record_finish_step(tx, &done, plan, at).map(|()| done))?;
        report.steps.push(done);
    }
    Ok(())
}

impl Run<'_> {
    fn client(&mut self) -> Result<&XClient, Error> {
        let client = match self.client.take() {
            Some(client) => client,
            None => self.ctx.stalwart_client()?,
        };
        Ok(self.client.insert(client))
    }

    fn policy<'p>(&self, project_id: &'p str) -> Policy<'p> {
        Policy {
            project_id,
            existing_accounts: match self.ctx.plan.provisioning.existing_accounts {
                ExistingAccounts::Use => Existing::Use,
                ExistingAccounts::Skip => Existing::Conflict,
            },
            now: OffsetDateTime::now_utc(),
        }
    }

    fn any_open(&self) -> Result<bool, Error> {
        self.ctx.state.write(any_account_open).map_err(Error::from)
    }

    fn catch_all(&mut self) -> Result<StepReport, Error> {
        if self.ctx.plan.scope == Scope::Account {
            return Ok(skipped(FinishStep::CatchAll, CATCH_ALL_DOMAIN_WIDE));
        }
        let carry = AliasCarry::of(&self.ctx.plan);
        let (domains, wanted, ledger, project_id) = self.ctx.state.write(move |tx| {
            let domains = catch_all_domains(tx, carry)?;
            let wanted = catch_alls(
                tx,
                domains
                    .iter()
                    .filter(|domain| domain.eligible())
                    .map(|domain| &domain.name),
            )?;
            Ok((domains, wanted, ledger(tx)?, project_id(tx)?))
        })?;
        let mut report = StepReport {
            step: FinishStep::CatchAll,
            outcome: StepOutcome::Done,
            count: 0,
            notes: Vec::new(),
        };
        let mut text = String::new();
        let mut ready = Vec::with_capacity(wanted.len());
        let mut wanted = wanted.into_iter().peekable();
        let mut any_wanted = false;
        for domain in &domains {
            let target = wanted.next_if(|(name, _)| *name == domain.name);
            if !domain.wanted() {
                continue;
            }
            any_wanted = true;
            if domain.ready != domain.accounts {
                let _ = write!(
                    text,
                    "{}: {} of {} accounts are not switched or closed yet",
                    domain.name,
                    domain.accounts - domain.ready,
                    domain.accounts
                );
                report.note(&mut text);
            }
            if domain.held > 0 {
                let _ = write!(
                    text,
                    "{}: catch-all not set: {} {} still served by the source: ",
                    domain.name,
                    domain.held,
                    if domain.held == 1 {
                        "principal is"
                    } else {
                        "principals are"
                    }
                );
                domain.write_held_sample(&mut text);
                report.note(&mut text);
            }
            if !domain.eligible() {
                continue;
            }
            match target {
                None => continue,
                Some((_, CatchAllTarget::NotMigrated(address))) => {
                    let _ = write!(
                        text,
                        "{}: the catch-all {address} belongs to an account that is not migrated",
                        domain.name
                    );
                }
                Some((_, CatchAllTarget::LeftSource(address))) => {
                    let _ = write!(
                        text,
                        "{}: catch-all not set: {address} belongs only to accounts that left the source; set the catch-all by hand",
                        domain.name
                    );
                }
                Some((_, CatchAllTarget::NotOnTarget(address))) => {
                    let _ = write!(
                        text,
                        "{}: catch-all not set: the account of {address} is not served by the target yet; run finish again once it is",
                        domain.name
                    );
                }
                Some((name, CatchAllTarget::Address(address))) => {
                    ready.push((name, address));
                    continue;
                }
            }
            report.note(&mut text);
        }
        if any_wanted {
            report.notes.push(CATCH_ALL_UNLISTED.into());
        }
        let mut desired = Desired::default();
        for (domain, address) in ready {
            desired.domains.push(DomainSpec {
                dkim: match self
                    .ctx
                    .plan
                    .provisioning
                    .dkim_action(self.ctx.plan.scope, &domain)
                {
                    DkimAction::Skip => DkimManagement::Manual,
                    DkimAction::Import | DkimAction::Generate => DkimManagement::Automatic,
                },
                name: domain.clone(),
                aliases: Vec::new(),
            });
            desired.catch_all.push((domain, address));
        }
        if desired.catch_all.is_empty() {
            return Ok(report);
        }
        let policy = self.policy(&project_id);
        let client = self.client()?;
        let index = TargetIndex::load(client, &desired).map_err(stalwart_error)?;
        let mut planned = ProvisionPlan::new(&desired, index, &ledger, policy);
        let gone: Vec<usize> = planned
            .entries()
            .iter()
            .filter_map(|entry| match (entry.subject, &entry.decision) {
                (Subject::Domain(slot), Decision::Create) => Some(slot),
                _ => None,
            })
            .collect();
        if !gone.is_empty() {
            drop(planned);
            for &slot in gone.iter().rev() {
                let spec = desired.domains.remove(slot);
                let _ = write!(
                    text,
                    "{}: the domain recorded for this project is gone from the target",
                    spec.name
                );
                report.note(&mut text);
                desired.catch_all.retain(|(name, _)| *name != spec.name);
            }
            report.outcome = StepOutcome::Failed;
            if desired.catch_all.is_empty() {
                return Ok(report);
            }
            let index = TargetIndex::load(client, &desired).map_err(stalwart_error)?;
            planned = ProvisionPlan::new(&desired, index, &ledger, policy);
        }
        let mut unset = 0usize;
        for (key, current) in planned.catch_alls_kept() {
            let _ = write!(text, "{}: kept the existing catch-all {current}", key.key);
            report.note(&mut text);
            unset += 1;
        }
        let applied = planned.apply(client, |_| None);
        if let Some(error) = applied.error {
            return Err(stalwart_error(error));
        }
        for (entry, outcome) in applied.entries.iter().zip(&applied.applied) {
            let Subject::Domain(_) = entry.subject else {
                continue;
            };
            if let Some((_, failure)) = entry_failure(outcome) {
                let _ = write!(text, "{}: {failure}", entry.key.key);
                report.note(&mut text);
                report.outcome = StepOutcome::Failed;
                unset += 1;
            }
        }
        report.count = count(desired.catch_all.len().saturating_sub(unset));
        Ok(report)
    }

    fn allowed_ip(&mut self) -> Result<StepReport, Error> {
        if self.any_open()? {
            return Ok(skipped(FinishStep::AllowedIp, OPEN_ACCOUNTS));
        }
        let held = self.ctx.state.write(HeldIp::unreverted)?;
        let mut revoked = Vec::with_capacity(held.len());
        let mut removed = 0;
        let mut failed = None;
        if !held.is_empty() {
            let client = self.client()?;
            for id in held {
                match client.revoke_ip(&id) {
                    Ok(deleted) => {
                        removed += usize::from(deleted == Deleted::Now);
                        revoked.push(id);
                    }
                    Err(AllowError::ReloadPending { id, error }) => {
                        failed = Some(Error::Partial(format!(
                            "allowed IP {} revoked, settings reload failed: {error}",
                            id.0
                        )));
                        revoked.push(id);
                        break;
                    }
                    Err(AllowError::Stalwart(error)) => {
                        failed = Some(stalwart_error(error));
                        break;
                    }
                }
            }
        }
        let at = OffsetDateTime::now_utc();
        let count = count(removed);
        self.ctx
            .state
            .write(move |tx| revert_allowed_ips(tx, revoked.iter().map(|id| id.0.as_str()), at))?;
        if let Some(error) = failed {
            return Err(error);
        }
        Ok(StepReport {
            step: FinishStep::AllowedIp,
            outcome: StepOutcome::Done,
            count,
            notes: Vec::new(),
        })
    }

    fn archives(&mut self) -> Result<StepReport, Error> {
        let at = OffsetDateTime::now_utc();
        let retired = self
            .ctx
            .state
            .write(move |tx| retire_completed_archives(tx, at))?;
        let swept = trash::sweep(&self.ctx.state, self.ctx.project.root(), Sweep::All)?;
        let mut report = StepReport {
            step: FinishStep::Archives,
            outcome: StepOutcome::Done,
            count: count(retired.retired),
            notes: Vec::new(),
        };
        if !swept.kept.is_empty() {
            report.outcome = StepOutcome::Failed;
            report.notes = swept
                .kept
                .iter()
                .map(|kept| kept.to_string().into_boxed_str())
                .collect();
        }
        if retired.skipped_kept > 0 {
            let mut text = String::new();
            retired.write_skipped_kept(&mut text);
            report.notes.push(text.into_boxed_str());
        }
        Ok(report)
    }

    fn vault(&mut self, report: &FinishReport) -> Result<StepReport, Error> {
        if report.failed() {
            return Ok(skipped(FinishStep::Vault, AFTER_FAILURE));
        }
        if self.any_open()? {
            return Ok(skipped(FinishStep::Vault, OPEN_ACCOUNTS));
        }
        let removed = self.ctx.wipe_vault()?;
        Ok(StepReport {
            step: FinishStep::Vault,
            outcome: StepOutcome::Done,
            count: u32::from(removed),
            notes: Vec::new(),
        })
    }
}

impl StepReport {
    fn note(&mut self, text: &mut String) {
        self.notes.push(text.as_str().into());
        text.clear();
    }
}

fn skipped(step: FinishStep, note: &str) -> StepReport {
    StepReport {
        step,
        outcome: StepOutcome::Skipped,
        count: 0,
        notes: vec![note.into()],
    }
}

fn count(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}
