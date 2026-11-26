/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::HashMap;
use std::fmt::{self, Write};

use time::OffsetDateTime;
use vandelay_engine::error::Error;
use vandelay_stalwart::provision::desired::CredentialPlan;
use vandelay_stalwart::provision::index::TargetIndex;
use vandelay_stalwart::provision::plan::{Decision, Plan as ProvisionPlan};
use vandelay_stalwart::provision::{
    ConflictReason, DropReason, ExistingAccounts as Existing, Policy, ProvisionKey,
};

use super::report::{Check, CheckCode, CheckStatus};
use super::target::Target;
use crate::jobs::{AccountId, AdoptError, stalwart_error};
use crate::plan::{ExistingAccounts, Plan};
use crate::runner::JobCtx;
use crate::scheduler::{
    AliasScan, SnapAccount, Snapshot, account_kind, conflict_text, desired, drop_text,
    object_kind_code,
};

const MAX_LISTED: usize = 20;
const NO_TARGET: &str = "not checked: the plan has no target";
const TARGET_FAILED: &str = "not checked: the target check did not pass";
const RESOLVE: &str = "; resolve each before provisioning: skip or retarget the account, or change the conflicting object on the target";
const ADOPT: &str = "; provisioning.existing_accounts = \"use\" adopts every object whose conflict is just \"exists on the target\", and clears no other conflict";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
enum Remedy {
    #[default]
    None,
    Resolve,
    ResolveOrAdopt,
}

impl Remedy {
    fn of(reason: &ConflictReason) -> Remedy {
        match reason {
            ConflictReason::Exists => Remedy::ResolveOrAdopt,
            ConflictReason::AddressTaken(_)
            | ConflictReason::KindMismatch
            | ConflictReason::IntentUnproven
            | ConflictReason::OtherProject
            | ConflictReason::Collides { .. } => Remedy::Resolve,
        }
    }
}

#[derive(Debug, Default)]
struct Found {
    remedy: Remedy,
    status: CheckStatus,
    accounts: Vec<AccountId>,
    total: u64,
    listed: usize,
    detail: String,
}

impl Found {
    fn add(&mut self, status: CheckStatus, account: Option<AccountId>, line: fmt::Arguments<'_>) {
        self.status = self.status.max(status);
        self.accounts.extend(account);
        self.total += 1;
        if self.listed < MAX_LISTED {
            if self.listed > 0 {
                self.detail.push_str("; ");
            }
            let _ = self.detail.write_fmt(line);
            self.listed += 1;
        }
    }

    fn into_check(mut self) -> Check {
        self.accounts.sort_unstable();
        self.accounts.dedup();
        if self.total == 0 {
            return Check::detail(
                CheckCode::Conflicts,
                CheckStatus::Ok,
                "no source address conflicts with the target or with another source".into(),
            );
        }
        let mut detail = format!("{} conflicting addresses: ", self.total);
        detail.push_str(&self.detail);
        let more = self.total - u64::try_from(self.listed).unwrap_or(u64::MAX);
        if more > 0 {
            let _ = write!(detail, "; and {more} more");
        }
        match self.remedy {
            Remedy::None => {}
            Remedy::Resolve => detail.push_str(RESOLVE),
            Remedy::ResolveOrAdopt => {
                detail.push_str(RESOLVE);
                detail.push_str(ADOPT);
            }
        }
        Check::new(
            CheckCode::Conflicts,
            self.status,
            detail.into_boxed_str(),
            self.accounts,
        )
    }
}

pub(super) fn check(
    ctx: &JobCtx,
    target: &Target,
    mut snapshot: Snapshot,
) -> Result<(Check, Option<Error>), Error> {
    let client = match target {
        Target::Usable(client) => client,
        Target::Absent => return Ok((skipped(NO_TARGET), None)),
        Target::Unusable | Target::Failed(_) => return Ok((skipped(TARGET_FAILED), None)),
    };
    let plan = &*ctx.plan;
    let mut found = Found::default();
    let adopted = snapshot.adopt_named(plan, client);
    ctx.cancel.check()?;
    match adopted {
        Ok(_) => {}
        Err(AdoptError::Stalwart(error)) => {
            let error = stalwart_error(error);
            found.add(
                CheckStatus::Error,
                None,
                format_args!("cannot look up target.account on the target: {error}"),
            );
            return Ok((found.into_check(), Some(error)));
        }
        Err(error) => {
            found.add(CheckStatus::Error, None, format_args!("{error}"));
            return Ok((found.into_check(), None));
        }
    }
    found.alias_domain_targets(&mut snapshot, plan);
    let credentials = vec![CredentialPlan::Settled; snapshot.accounts.len()];
    let desired = match desired(
        &snapshot,
        &plan.provisioning,
        plan.scope,
        &HashMap::new(),
        credentials,
    ) {
        Ok(desired) => desired,
        Err(error) => {
            found.add(
                CheckStatus::Error,
                None,
                format_args!("not checked against the target: {error}"),
            );
            return Ok((found.into_check(), None));
        }
    };
    if desired.is_empty() {
        return Ok((found.into_check(), None));
    }
    let index = TargetIndex::load(client, &desired);
    ctx.cancel.check()?;
    let index = match index {
        Ok(index) => index,
        Err(error) => {
            let error = stalwart_error(error);
            found.add(
                CheckStatus::Error,
                None,
                format_args!("cannot read the target's addresses: {error}"),
            );
            return Ok((found.into_check(), Some(error)));
        }
    };
    let policy = Policy {
        project_id: &snapshot.project_id,
        existing_accounts: match plan.provisioning.existing_accounts {
            ExistingAccounts::Use => Existing::Use,
            ExistingAccounts::Skip => Existing::Conflict,
        },
        now: OffsetDateTime::now_utc(),
    };
    let planned = ProvisionPlan::new(&desired, index, &snapshot.ledger, policy);
    found.planned_conflicts(&planned, &snapshot.accounts);
    Ok((found.into_check(), None))
}

impl Found {
    fn planned_conflicts(&mut self, planned: &ProvisionPlan<'_>, accounts: &[SnapAccount]) {
        let owners: HashMap<ProvisionKey, AccountId> = accounts
            .iter()
            .map(|account| {
                (
                    ProvisionKey::new(
                        account_kind(&account.principal.kind),
                        account.target.as_str(),
                    ),
                    account.id,
                )
            })
            .collect();
        for entry in planned.entries() {
            let owner = owners.get(&entry.key).copied();
            if let Decision::Conflict(conflict) = &entry.decision {
                self.remedy = self.remedy.max(Remedy::of(&conflict.reason));
                self.add(
                    CheckStatus::Error,
                    owner,
                    format_args!(
                        "{} {} {}",
                        object_kind_code(entry.key.kind),
                        entry.key.key,
                        conflict_text(conflict)
                    ),
                );
            }
            for dropped in &entry.dropped {
                if matches!(dropped.reason, DropReason::Taken | DropReason::OtherProject) {
                    self.add(
                        CheckStatus::Warn,
                        owner,
                        format_args!(
                            "alias {} of {}{}",
                            dropped.address.as_str(),
                            entry.key.key,
                            drop_text(dropped.reason)
                        ),
                    );
                }
            }
        }
    }

    fn alias_domain_targets(&mut self, snapshot: &mut Snapshot, plan: &Plan) {
        for target in
            snapshot.take_alias_domain_targets(&plan.provisioning, plan.scope, AliasScan::Accounts)
        {
            self.remedy = self.remedy.max(Remedy::Resolve);
            self.add(
                CheckStatus::Error,
                Some(target.id),
                format_args!("{}", target.text),
            );
        }
    }
}

fn skipped(detail: &str) -> Check {
    Check::detail(CheckCode::Conflicts, CheckStatus::Warn, detail.into())
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/preflight/conflicts/tests.rs"]
mod tests;
