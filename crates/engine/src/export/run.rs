/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::HashMap;
use std::mem;

use serde_json::{Value, json};

use super::sieve::IS_ACTIVE;
use super::target::{Maps, TargetJson};
use super::{Export, Exporter, Plan, Prune};
use crate::archive::state::export::DigestName;
use crate::error::Error;
use crate::jmap::error::JmapError;
use crate::jmap::request::{Request, SetRequest, URN_VACATION_RESPONSE};
use crate::jmap::wire::JmapId;
use crate::logging::{Initial, Phase};
use crate::net::http::RetryStats;
use crate::sync::{NotCopied, PlanCounts, RunOutcome, Summary, SummaryType, TypeCounts};
use crate::types::ObjectType;

#[derive(Default)]
pub(super) struct RunState {
    work: Vec<ObjectType>,
    counts: HashMap<ObjectType, TypeCounts>,
    vacation: Option<TypeCounts>,
    plan: Vec<(SummaryType, PlanCounts)>,
    plans: HashMap<ObjectType, Plan>,
    not_copied: Vec<NotCopied>,
}

impl RunState {
    pub(super) fn candidates(&self) -> impl Iterator<Item = (ObjectType, &[String])> {
        self.work.iter().filter_map(|ty| {
            self.plans
                .get(ty)
                .filter(|p| !p.prune_candidates.is_empty())
                .map(|p| (*ty, p.prune_candidates.as_slice()))
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Destroy {
    Planned,
    Nothing,
}

pub(super) struct ExportRun<'e, 'a> {
    exporter: &'e Exporter<'a>,
    config: &'e Export,
    state: RunState,
}

impl<'e, 'a> ExportRun<'e, 'a> {
    pub(super) fn new(exporter: &'e Exporter<'a>, config: &'e Export) -> ExportRun<'e, 'a> {
        ExportRun {
            exporter,
            config,
            state: RunState {
                work: exporter.work_list(config),
                ..RunState::default()
            },
        }
    }

    pub(super) fn resume(
        exporter: &'e Exporter<'a>,
        config: &'e Export,
        state: RunState,
    ) -> ExportRun<'e, 'a> {
        ExportRun {
            exporter,
            config,
            state,
        }
    }

    pub(super) fn into_state(self) -> RunState {
        self.state
    }

    pub(super) fn has_prune_candidates(&self) -> bool {
        self.config.prune == Prune::Destroy && self.state.candidates().next().is_some()
    }

    pub(super) fn outcome(mut self, result: Result<(), Error>) -> RunOutcome {
        let exporter = self.exporter;
        let stats = exporter.account.client().stats();
        let result = result.and_then(|()| exporter.options.cancel.check());
        let outcome = match result {
            Ok(()) if exporter.is_dry_run() => {
                let plan = mem::take(&mut self.state.plan);
                RunOutcome {
                    summary: Summary {
                        plan,
                        ..self.summary(RetryStats::default())
                    },
                    error: None,
                }
            }
            Ok(()) => RunOutcome {
                summary: self.summary(stats),
                error: None,
            },
            Err(e) => RunOutcome {
                summary: self.summary(stats),
                error: Some(e),
            },
        };
        outcome.summary.report_all(&exporter.options.logger);
        outcome
    }

    pub(super) fn create_phase(&mut self) -> Result<(), Error> {
        let exporter = self.exporter;
        let logger = &exporter.options.logger;
        let mut maps = Maps::default();
        let state = &mut self.state;
        state.plans.reserve(state.work.len());

        for &ty in &state.work {
            exporter.checkpoint()?;
            logger.info(format_args!("Exporting {}", Initial::Lower(ty.label())));
            logger.phase(ty.into(), Phase::Matching);
            let counts = state.counts.entry(ty).or_default();
            let plan = match exporter.reconcile(ty, &mut maps, counts) {
                Ok(mut plan) => {
                    state.not_copied.append(&mut plan.not_copied);
                    if exporter.is_dry_run() {
                        state.plan.push((
                            ty.into(),
                            PlanCounts {
                                new: counts.created,
                                vanished: if !exporter.export_mode.is_full() {
                                    0
                                } else {
                                    plan.prune_candidates.len() as u64
                                },
                                present: counts.skipped,
                            },
                        ));
                    }
                    plan
                }
                Err(e) if e.aborts_run() => return Err(e),
                Err(e) => {
                    logger.warn(format_args!("{} aborted: {e}", Initial::Lower(ty.label())));
                    counts.failed += 1;
                    Plan::default()
                }
            };
            state.plans.insert(ty, plan);
        }
        Ok(())
    }

    pub(super) fn finish_phase(&mut self, destroy: Destroy) -> Result<(), Error> {
        let exporter = self.exporter;
        if destroy == Destroy::Planned && !exporter.is_dry_run() {
            exporter.checkpoint()?;
            let state = &mut self.state;
            for ty in state.work.iter().rev() {
                if let Some(plan) = state.plans.get(ty)
                    && !plan.prune_candidates.is_empty()
                    && let Some(counts) = state.counts.get_mut(ty)
                {
                    exporter.options.logger.phase((*ty).into(), Phase::Pruning);
                    exporter.destroy(*ty, plan, counts)?;
                }
            }
        }
        if self.config.selects_vacation()
            && self.config.mode.is_full()
            && exporter
                .account
                .session()
                .may_support(exporter.account.account_id(), URN_VACATION_RESPONSE)
        {
            exporter.checkpoint()?;
            exporter
                .options
                .logger
                .phase(SummaryType::VacationResponse, Phase::Matching);
            let mut counts = TypeCounts::default();
            let present = match exporter.reconcile_vacation(&mut counts) {
                Ok(present) => present,
                Err(e) if e.aborts_run() => {
                    self.state.vacation = Some(counts);
                    return Err(e);
                }
                Err(e) => {
                    exporter.options.logger.warn(format_args!(
                        "{} aborted: {e}",
                        SummaryType::VacationResponse.noun()
                    ));
                    counts.failed += 1;
                    true
                }
            };
            if present {
                if exporter.is_dry_run() {
                    self.state.plan.push((
                        SummaryType::VacationResponse,
                        PlanCounts {
                            new: counts.updated,
                            ..PlanCounts::default()
                        },
                    ));
                }
                self.state.vacation = Some(counts);
            }
        }
        Ok(())
    }

    fn summary(mut self, stats: RetryStats) -> Summary {
        let mut summary = Summary::default();
        for ty in &self.state.work {
            if let Some(counts) = self.state.counts.remove(ty) {
                summary.per_type.push(((*ty).into(), counts));
            }
        }
        if let Some(counts) = self.state.vacation {
            summary
                .per_type
                .push((SummaryType::VacationResponse, counts));
        }
        summary.set_retry_stats(stats);
        summary.not_copied = self.state.not_copied;
        summary
    }
}

impl Exporter<'_> {
    fn destroy(&self, ty: ObjectType, plan: &Plan, counts: &mut TypeCounts) -> Result<(), Error> {
        if ty == ObjectType::SieveScript
            && plan.active_sieve_target.is_none()
            && self.prune_candidate_is_active(&plan.prune_candidates)
        {
            self.options.cancel.check()?;
            self.deactivate_sieve_scripts();
        }
        let extra = ty.destroy_contents_arg();
        let limit =
            usize::try_from(self.account.limits().max_objects_in_set.max(1)).unwrap_or(usize::MAX);
        let mut chunks = plan.prune_candidates.chunks(limit);
        while let Some(chunk) = chunks.next() {
            self.checkpoint()?;
            let request = SetRequest {
                destroy: Some(Value::Array(
                    chunk.iter().cloned().map(Value::String).collect(),
                )),
                extra_args: extra.as_slice(),
                ..Default::default()
            };
            let outcome = match self.set(ty.jmap_name(), request) {
                Ok(outcome) => outcome,
                Err(JmapError::Cancelled(cancelled)) => return Err(cancelled.into()),
                Err(e) => {
                    self.options.logger.warn(format_args!(
                        "prune: destroying {} failed: {e}",
                        Initial::Lower(ty.label())
                    ));
                    let left: usize = chunks.map(<[String]>::len).sum();
                    counts.failed += (chunk.len() + left) as u64;
                    return Ok(());
                }
            };
            counts.deleted += outcome.destroyed.len() as u64;
            if ty == ObjectType::MailRule {
                self.forget_rule_digests(plan, &outcome.destroyed);
            }
            for (id, err) in &outcome.not_destroyed {
                self.options.logger.warn(format_args!(
                    "prune: {} {id} not destroyed: {err}",
                    ty.noun()
                ));
                counts.skipped += 1;
            }
        }
        Ok(())
    }

    fn forget_rule_digests(&self, plan: &Plan, destroyed: &[String]) {
        let state = self.store.export_state(self.target);
        for name in destroyed.iter().filter_map(|id| plan.rule_names.get(id)) {
            if let Err(e) = state.delete_digest(DigestName::MailRule(name)) {
                self.options.logger.warn(format_args!(
                    "prune: forgetting {} \"{name}\" failed: {e}",
                    ObjectType::MailRule.noun()
                ));
            }
        }
    }

    fn prune_candidate_is_active(&self, candidates: &[String]) -> bool {
        let ids: Vec<JmapId> = candidates.iter().cloned().map(JmapId).collect();
        match self.account.get::<Value>(
            ObjectType::SieveScript.jmap_name(),
            &ids,
            Some(&[IS_ACTIVE]),
        ) {
            Ok(result) => result
                .list
                .iter()
                .any(|script| TargetJson(script).flag(IS_ACTIVE) == Some(true)),
            Err(e) => {
                self.options.logger.warn(format_args!(
                    "prune: reading which sieve script is active failed: {e}"
                ));
                false
            }
        }
    }

    fn deactivate_sieve_scripts(&self) {
        let mut req = Request::new();
        req.call(
            "SieveScript/set",
            json!({ "accountId": self.account.account_id(), "onSuccessDeactivateScript": true }),
            "d",
        );
        let outcome = self
            .account
            .send(&req)
            .and_then(|resp| resp.first()?.check_error());
        if let Err(e) = outcome {
            self.options.logger.warn(format_args!(
                "prune: deactivating sieve scripts before destroy failed: {e}"
            ));
        }
    }
}

impl ObjectType {
    fn destroy_contents_arg(self) -> Option<(&'static str, Value)> {
        let name = match self {
            ObjectType::AddressBook => "onDestroyRemoveContents",
            ObjectType::Calendar => "onDestroyRemoveEvents",
            ObjectType::FileNode => "onDestroyRemoveChildren",
            _ => return None,
        };
        Some((name, Value::Bool(false)))
    }
}
