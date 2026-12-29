/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::{HashMap, HashSet};
use std::fmt::Write;
use std::mem;
use std::sync::Arc;

use time::OffsetDateTime;
use vandelay_connect::error::ConnectError;
use vandelay_connect::model::{DkimKey, Loss, PasswordSource, Principal};
use vandelay_engine::error::Error;
use vandelay_engine::failpoint;
use vandelay_engine::net::auth::Auth;
use vandelay_engine::net::budget::Budget;
use vandelay_engine::net::http::ClientOptions;
use vandelay_engine::net::retry::RetryPolicy;
use vandelay_engine::sync::{RunOutcome, Summary};
use vandelay_stalwart::client::XClient;
use vandelay_stalwart::error::StalwartError;
use vandelay_stalwart::provision::desired::{CredentialPlan, Desired, DomainName, EmailAddress};
use vandelay_stalwart::provision::index::TargetIndex;
use vandelay_stalwart::provision::plan::Plan as ProvisionPlan;
use vandelay_stalwart::provision::{
    ExistingAccounts as Existing, ObjectKind, Policy, ProvisionKey,
};
use vandelay_stalwart::secret::ClearPassword;

use super::TaskOutcome;
use super::adopt::{Named, Retarget, Settled};
use crate::flow::fields::FieldId;
use crate::jobs::AccountId;
use crate::plan::{CutoverMode, DkimAction, ExistingAccounts, ProvisioningPlan, Scope, TargetAuth};
use crate::preflight::report::PreflightReport;
use crate::project::ProjectError;
use crate::runner::JobCtx;
use crate::runner::secrets::SecretError;
use crate::scheduler::{
    AliasScan, CredentialNeed, PlanNotes, ProvisionTally, SnapAccount, SnapGroupRef, Snapshot,
    TemporaryOverrides, Watched, account_kind, adoptions, desired, is_group_account,
    provision_snapshot, record_account_losses, record_adoptions, record_alias_domain_targets,
    record_intents, record_member_pass_failure, record_provisioned, replace_domain_alias_losses,
    temporary_creates,
};
use crate::secrets::password::TempPasswords;
use crate::state::losses::record_project_losses;

pub(super) fn provision(ctx: &JobCtx) -> TaskOutcome {
    TaskOutcome::new(
        match ctx.provision_admitted().and_then(|()| run(ctx, None)) {
            Ok(()) => RunOutcome {
                summary: Summary::default(),
                error: None,
            },
            Err(error) => RunOutcome::failed(error),
        },
    )
}

struct Sourced {
    credentials: Vec<CredentialPlan>,
    losses: Vec<(AccountId, Loss)>,
    dkim: HashMap<DomainName, DkimKey>,
}

pub(super) fn create_account(ctx: &JobCtx, id: AccountId) -> Result<(), Error> {
    run(ctx, Some(id))
}

fn run(ctx: &JobCtx, only: Option<AccountId>) -> Result<(), Error> {
    let client = ctx.stalwart_client()?;
    if only.is_none() {
        ctx.allow_vandelay_ip(&client)?;
    }
    let plan = Arc::clone(&ctx.plan);
    let mut snapshot = ctx.state.write(move |tx| provision_snapshot(tx, &plan))?;
    if let Some(id) = only {
        snapshot.single(id)?;
    }
    let (retargeted, kept) = match snapshot.adopt_named(&ctx.plan, &client)? {
        Named::Unchanged => (None, None),
        Named::Kept(account, loss) => (None, Some((account, loss))),
        Named::Retarget(retarget) => (Some(retarget), None),
    };
    let scan = match only {
        Some(_) => AliasScan::Accounts,
        None => AliasScan::AccountsAndUnserved,
    };
    let alias_targets =
        snapshot.take_alias_domain_targets(&ctx.plan.provisioning, ctx.plan.scope, scan);
    let sourced = ctx.sourced(&snapshot)?;
    let watched: Vec<Watched> = snapshot
        .accounts
        .iter()
        .zip(&sourced.credentials)
        .map(|(account, credential)| Watched {
            id: account.id,
            target: account.target.clone(),
            carry: matches!(credential, CredentialPlan::Carry(_)),
        })
        .collect();
    let desired = desired(
        &snapshot,
        &ctx.plan.provisioning,
        ctx.plan.scope,
        &sourced.dkim,
        sourced.credentials,
    )
    .map_err(|error| Error::Usage(error.to_string()))?;
    let index = TargetIndex::load(&client, &desired).map_err(stalwart_error)?;
    let domain_wide =
        snapshot.uncarried_domain_aliases(&ctx.plan.provisioning, ctx.plan.scope, |name| {
            index.domain(name)
        });
    let now = OffsetDateTime::now_utc();
    let policy = Policy {
        project_id: &snapshot.project_id,
        existing_accounts: match ctx.plan.provisioning.existing_accounts {
            ExistingAccounts::Use => Existing::Use,
            ExistingAccounts::Skip => Existing::Conflict,
        },
        now,
    };
    let planned = ProvisionPlan::new(&desired, index, &snapshot.ledger, policy);
    let temporary = temporary_creates(planned.entries(), &desired, &snapshot);
    let passwords = if temporary.is_empty() {
        TempPasswords::default()
    } else {
        ctx.temp_passwords(&temporary)?
    };
    ctx.cancel.check()?;
    let intents: Vec<_> = planned
        .intents()
        .map(|intent| (intent.key.clone(), intent.at))
        .collect();
    let adopted = match (only, &retargeted) {
        (None, None) => Vec::new(),
        _ => adoptions(planned.entries(), &snapshot.accounts),
    };
    if let Some(retarget) = &retargeted {
        retarget.confirm(&adopted)?;
    }
    let mut losses = sourced.losses;
    losses.extend(kept);
    let uncarried = snapshot.uncarried_aliases(&ctx.plan.provisioning, ctx.plan.scope);
    losses.extend(uncarried.accounts);
    let project_losses = uncarried.project;
    let scope = ctx.plan.scope;
    let (settled, watched, conflicted) = ctx.state.write(move |tx| {
        let settled = Retarget::settle(retargeted.as_ref(), tx, &watched)?;
        if !matches!(settled, Settled::Ready) {
            return Ok((settled, watched, Vec::new()));
        }
        let conflicted = record_alias_domain_targets(tx, &alias_targets)?;
        record_intents(tx, &intents)?;
        record_adoptions(tx, &adopted, now)?;
        record_account_losses(tx, &losses, now)?;
        if scope == Scope::Account {
            replace_domain_alias_losses(tx, watched.iter().map(|w| w.id), &domain_wide, now)?;
        }
        record_project_losses(tx, &project_losses, now)?;
        Ok((Settled::Ready, watched, conflicted))
    })?;
    match settled {
        Settled::Ready => {}
        Settled::Drift => {
            return Err(Error::Partial(
                "an account changed while provisioning was planned; the next attempt plans again"
                    .into(),
            ));
        }
        Settled::Held(refusal) => return Err(refusal.into()),
    }
    failpoint!(ctx.failpoints, "provision.after_intent");
    let notes = PlanNotes::of(&planned, &desired);
    let mut report = planned.apply(&client, |key| {
        passwords
            .get(key)
            .and_then(|secret| ClearPassword::new(secret.expose()).ok())
    });
    failpoint!(ctx.failpoints, "provision.after_create_answer");
    let error = report.error.take();
    let plan = Arc::clone(&ctx.plan);
    let at = OffsetDateTime::now_utc();
    let mut tally = ctx
        .state
        .write(move |tx| record_provisioned(tx, &report, &notes, &snapshot, &watched, &plan, at))?;
    tally.conflicts = tally
        .conflicts
        .saturating_add(u32::try_from(conflicted.len()).unwrap_or(u32::MAX));
    tally.changed.extend(conflicted);
    for &id in &tally.changed {
        ctx.account_changed(id);
    }
    match error {
        Some(error) => Err(stalwart_error(error)),
        None => outcome(&tally),
    }
}

impl Snapshot {
    fn single(&mut self, id: AccountId) -> Result<(), Error> {
        let found = self
            .proxied
            .iter()
            .position(|account| account.id == id)
            .ok_or_else(|| {
                Error::Account(format!(
                    "account {} cannot be created: its source account is gone or it left the switch",
                    id.get()
                ))
            })?;
        let mut member = self.proxied.swap_remove(found);
        self.retain_served(&mut member.members);
        let Snapshot {
            accounts,
            proxied,
            group_refs,
            ledger,
            ..
        } = self;
        group_refs.extend(
            proxied
                .iter()
                .filter(|group| {
                    account_kind(&group.principal.kind) == ObjectKind::Group
                        && group.served(ledger)
                        && group.members.contains(&member.principal.address)
                        && ledger
                            .get(&ProvisionKey::new(ObjectKind::Group, group.target.as_str()))
                            .is_some_and(|recorded| recorded.origin.target().is_some())
                })
                .map(|group| SnapGroupRef {
                    address: group.target.clone(),
                    members: vec![member.principal.address.clone()],
                }),
        );
        accounts.clear();
        accounts.push(member);
        Ok(())
    }

    fn retain_served(&self, members: &mut Vec<EmailAddress>) {
        if members.is_empty() {
            return;
        }
        let served: HashSet<&str> = self
            .proxied
            .iter()
            .filter(|account| account.served(&self.ledger))
            .map(|account| account.principal.address.as_str())
            .collect();
        members.retain(|member| served.contains(member.as_str()));
    }

    fn members_only(
        &mut self,
        id: AccountId,
        provisioning: &ProvisioningPlan,
        scope: Scope,
    ) -> Result<Option<Desired>, Error> {
        let Some(group) = self.proxied.iter_mut().find(|account| {
            account.id == id && account_kind(&account.principal.kind) == ObjectKind::Group
        }) else {
            return Ok(None);
        };
        let address = group.target.clone();
        let mut members = mem::take(&mut group.members);
        self.retain_served(&mut members);
        let reference = SnapGroupRef { address, members };
        self.domains.clear();
        self.accounts.clear();
        self.groups.clear();
        self.lists.clear();
        self.group_refs.clear();
        self.group_refs.push(reference);
        let built = desired(self, provisioning, scope, &HashMap::new(), Vec::new())
            .map_err(|error| Error::Usage(error.to_string()))?;
        Ok(Some(Desired {
            group_refs: built.group_refs,
            ..Desired::default()
        }))
    }
}

pub(super) fn member_pass(ctx: &JobCtx, id: AccountId) -> Result<(), Error> {
    let Err(error) = group_members(ctx, id) else {
        return Ok(());
    };
    if matches!(error, Error::Cancelled) {
        return Err(error);
    }
    let text = error.to_string();
    let at = OffsetDateTime::now_utc();
    ctx.state
        .write(move |tx| record_member_pass_failure(tx, id, &text, at))
        .map_err(Error::from)
}

fn group_members(ctx: &JobCtx, id: AccountId) -> Result<(), Error> {
    if ctx.plan.cutover.mode != CutoverMode::Proxy
        || !ctx.state.write(move |tx| is_group_account(tx, id))?
    {
        return Ok(());
    }
    let plan = Arc::clone(&ctx.plan);
    let mut snapshot = ctx.state.write(move |tx| provision_snapshot(tx, &plan))?;
    let Some(desired) = snapshot.members_only(id, &ctx.plan.provisioning, ctx.plan.scope)? else {
        return Ok(());
    };
    let client = ctx.stalwart_client()?;
    let index = TargetIndex::load(&client, &desired).map_err(stalwart_error)?;
    let policy = Policy {
        project_id: &snapshot.project_id,
        existing_accounts: Existing::Use,
        now: OffsetDateTime::now_utc(),
    };
    let planned = ProvisionPlan::new(&desired, index, &snapshot.ledger, policy);
    ctx.cancel.check()?;
    let notes = PlanNotes::of(&planned, &desired);
    let mut report = planned.apply(&client, |_| None);
    let error = report.error.take();
    let plan = Arc::clone(&ctx.plan);
    let at = OffsetDateTime::now_utc();
    let tally = ctx
        .state
        .write(move |tx| record_provisioned(tx, &report, &notes, &snapshot, &[], &plan, at))?;
    match error {
        Some(error) => Err(stalwart_error(error)),
        None => outcome(&tally),
    }
}

fn outcome(tally: &ProvisionTally) -> Result<(), Error> {
    if tally.failed + tally.unconfirmed + tally.conflicts + tally.drifted == 0 {
        return Ok(());
    }
    let mut text = format!(
        "provisioning left {} failed, {} unconfirmed and {} conflicting objects",
        tally.failed, tally.unconfirmed, tally.conflicts
    );
    if tally.drifted > 0 {
        let _ = match tally.drifted {
            1 => write!(
                text,
                "; 1 account changed during the pass and is planned again on the next attempt"
            ),
            drifted => write!(
                text,
                "; {drifted} accounts changed during the pass and are planned again on the next attempt"
            ),
        };
    }
    if let Some(failure) = &tally.first_failure {
        let _ = write!(text, "; first failure: {failure}");
    }
    Err(Error::Partial(text))
}

impl JobCtx {
    fn provision_admitted(&self) -> Result<(), Error> {
        let plan = self.fingerprint;
        let identities = self.identities.clone();
        let refusal = self
            .state
            .write(move |tx| PreflightReport::refusal(tx, plan, &identities))?;
        match refusal {
            Some(refusal) => Err(Error::Usage(refusal.to_string())),
            None => Ok(()),
        }
    }

    pub(super) fn stalwart_client(&self) -> Result<XClient, Error> {
        let target = self
            .plan
            .target
            .as_ref()
            .ok_or_else(|| Error::Usage("the plan has no target".into()))?;
        let tls = target
            .tls_policy()
            .map_err(|issue| Error::Usage(issue.to_string()))?;
        let auth = match &target.auth {
            TargetAuth::Basic { user, password } => Auth::Basic {
                user: user.to_string(),
                password: self
                    .field_secret(FieldId::TargetPassword, password)?
                    .expose()
                    .to_owned(),
            },
            TargetAuth::Bearer { token } => Auth::Bearer {
                token: self
                    .field_secret(FieldId::TargetToken, token)?
                    .expose()
                    .to_owned(),
            },
        };
        let options = ClientOptions {
            retry: RetryPolicy::new(self.plan.advanced.max_retries),
            tls,
            logger: self.logger(),
            budget: Budget::default(),
            cancel: self.cancel.clone(),
        };
        XClient::connect(target.url.as_str(), auth, options).map_err(stalwart_error)
    }

    fn sourced(&self, snapshot: &Snapshot) -> Result<Sourced, Error> {
        let provisioning = &self.plan.provisioning;
        let overrides = TemporaryOverrides::of(&self.plan.accounts);
        let needs: Vec<CredentialNeed> = snapshot
            .accounts
            .iter()
            .map(|account| account.credential_need(provisioning, &overrides))
            .collect();
        let in_use: HashSet<&DomainName> = snapshot
            .domains_in_use(provisioning, self.plan.scope)
            .into_iter()
            .collect();
        let imports: Vec<&DomainName> = snapshot
            .domains
            .iter()
            .filter(|domain| domain.dkim_selected)
            .map(|domain| &domain.name)
            .filter(|name| {
                in_use.contains(name)
                    && provisioning.dkim_action(self.plan.scope, name) == DkimAction::Import
            })
            .collect();
        let mut sourced = Sourced {
            credentials: Vec::with_capacity(needs.len()),
            losses: Vec::new(),
            dkim: HashMap::new(),
        };
        if imports.is_empty()
            && !needs
                .iter()
                .any(|need| matches!(need, CredentialNeed::Source))
        {
            sourced
                .credentials
                .extend(needs.into_iter().map(|need| match need {
                    CredentialNeed::Decided(plan) => plan,
                    CredentialNeed::Source => CredentialPlan::Settled,
                }));
            return Ok(sourced);
        }
        self.with_source(|connector, cx| {
            for (account, need) in snapshot.accounts.iter().zip(needs) {
                let plan = match need {
                    CredentialNeed::Decided(plan) => plan,
                    CredentialNeed::Source => match account.source_principal() {
                        Ok(principal) => match connector.credential(&principal, cx) {
                            Ok(credential) => {
                                let (plan, loss) = account.carried(&credential, provisioning);
                                if let Some(loss) = loss {
                                    sourced.losses.push((account.id, loss));
                                }
                                plan
                            }
                            Err(
                                error @ (ConnectError::UnknownAccount(_)
                                | ConnectError::NoCredential(_)
                                | ConnectError::HashUnread { .. }
                                | ConnectError::SeparatorInLogin { .. }),
                            ) => {
                                let (plan, loss) = account.unread(&error);
                                sourced.losses.push((account.id, loss));
                                plan
                            }
                            Err(error) => return Err(error),
                        },
                        Err(error) => {
                            let (plan, loss) = account.unread(&error);
                            sourced.losses.push((account.id, loss));
                            plan
                        }
                    },
                };
                sourced.credentials.push(plan);
            }
            for name in imports {
                let key = connector.dkim(name, cx)?.ok_or_else(|| {
                    ConnectError::Engine(Error::SourceChange(format!(
                        "the source no longer gives the DKIM key that discovery found for {name}; discover again"
                    )))
                })?;
                sourced.dkim.insert(name.clone(), key);
            }
            Ok(sourced)
        })
    }
}

#[cfg(all(test, vandelay_tests))]
impl JobCtx {
    pub(crate) fn source_losses(
        &self,
        snapshot: &Snapshot,
    ) -> Result<Vec<(AccountId, Loss)>, Error> {
        self.sourced(snapshot).map(|sourced| sourced.losses)
    }

    pub(crate) fn source_dkim(&self, snapshot: &Snapshot) -> Result<Vec<DomainName>, Error> {
        self.sourced(snapshot)
            .map(|sourced| sourced.dkim.into_keys().collect())
    }
}

impl SnapAccount {
    fn source_principal(&self) -> Result<Principal, ProjectError> {
        let snap = &self.principal;
        let kind = snap.extras.account_kind(&snap.kind)?;
        Ok(Principal {
            kind,
            address: snap.address.clone(),
            target: Some(self.target.clone()),
            display: snap.display.clone(),
            aliases: snap.aliases.iter().cloned().collect(),
            login_forms: Default::default(),
            size: None,
            items: None,
            quota: snap.quota,
            disabled: snap.disabled,
            password: PasswordSource::None,
        })
    }
}

impl From<SecretError> for Error {
    fn from(error: SecretError) -> Error {
        match error {
            SecretError::Cancelled { .. } => Error::Cancelled,
            error => Error::Usage(error.to_string()),
        }
    }
}

pub(crate) fn stalwart_error(error: StalwartError) -> Error {
    match error {
        StalwartError::Transport(error) => error.into(),
        StalwartError::Engine(error) => error,
        error @ StalwartError::NotStalwart => Error::Usage(error.to_string()),
        error @ StalwartError::Malformed(_) => Error::Connection(error.to_string()),
        error @ (StalwartError::Rejected { .. } | StalwartError::Unconfirmed { .. }) => {
            Error::Partial(error.to_string())
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/jobs/provision/tests.rs"]
mod tests;
