/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::{HashMap, HashSet};
use std::fmt::{self, Write};
use std::iter;

use rusqlite::{OptionalExtension, Transaction};
use vandelay_connect::model::{Credential, DkimKey, Loss, LossKind};
use vandelay_stalwart::provision::ObjectKind;
use vandelay_stalwart::provision::desired::{
    AccountSpec, Cleartext, CredentialPlan, Desired, DkimSpec, DomainName, DomainSpec,
    EmailAddress, GroupRef, GroupSpec, ListSpec, LoginPlan, NotCarried, PrincipalSpec,
    ResourceSpec, RoleSpec,
};
use vandelay_stalwart::provision::index::IndexedDomain;
use vandelay_stalwart::wire::account::Login;
use vandelay_stalwart::wire::domain::DkimManagement;

use super::provision::{SnapAccount, SnapPrincipal, Snapshot, account_kind, kind_code};
use super::store::CLOSED_SKIPPED;
use crate::jobs::{AccountId, JobState};
use crate::plan::{AccountOverride, DkimAction, PasswordPolicy, ProvisioningPlan, Scope};
use crate::project::ProjectError;
use crate::secrets::password::TempKey;

const DELEGATED: &str = "delegated";
const UNCARRIED_ALIASES: &str = "aliases not carried, their domain is not provisioned: ";
pub(super) const DOMAIN_ALIASES: &str = "domain aliases of ";
const CATCH_ALL_OF: &str = "SELECT catch_all FROM domains WHERE lower(source) = lower(?1)";
const ACCOUNT_TARGET: &str = "WITH wanted (address) AS (SELECT lower(?1) UNION \
     SELECT lower(substr(?1, 1, instr(?1, '@'))) || lower(d.source) FROM domains d, json_each(d.aliases) j \
     WHERE lower(j.value) = lower(substr(?1, instr(?1, '@') + 1))) \
     SELECT a.target_address, a.state != ?2 AND a.state NOT LIKE ?3, \
     coalesce(json_extract(a.hold, '$.sourceGone'), 0) != 0 AS gone, \
     (a.mode != 'proxy' OR a.state IN (?4, ?5, ?6) OR a.state LIKE ?7) \
     AND EXISTS (SELECT 1 FROM provisioned v WHERE v.kind IN ('user', 'group', 'resource') \
     AND lower(v.key) = lower(a.target_address) AND v.target_id IS NOT NULL) \
     FROM principals p JOIN accounts a ON a.principal = p.id \
     WHERE lower(p.address) IN (SELECT address FROM wanted) \
     OR EXISTS (SELECT 1 FROM json_each(p.aliases) WHERE lower(value) IN (SELECT address FROM wanted)) \
     ORDER BY gone, lower(p.address) IN (SELECT address FROM wanted) DESC, a.id LIMIT 1";
const SWITCHING: &str = "switching.%";
const DOMAIN_WIDE: &str = " (domain aliases are domain-wide; add them in Stalwart or migrate the domain with a server-scope project)";

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DesiredError {
    #[error("provisioning.role {0:?} is not a Stalwart role; use \"user\" or \"admin\"")]
    Role(Box<str>),
    #[error("{0} is a resource without its kind in the inventory; run discovery again")]
    Resource(Box<str>),
}

#[derive(Debug)]
pub enum CredentialNeed {
    Decided(CredentialPlan),
    Source,
}

#[derive(Debug, Default)]
pub struct TemporaryOverrides<'p>(HashSet<&'p str>);

impl<'p> TemporaryOverrides<'p> {
    pub fn of(overrides: &'p [AccountOverride]) -> TemporaryOverrides<'p> {
        TemporaryOverrides(
            overrides
                .iter()
                .filter(|account| account.temporary_password)
                .map(|account| account.address.as_str())
                .collect(),
        )
    }

    fn forces(&self, account: &SnapAccount) -> bool {
        self.0.contains(account.principal.address.as_str())
    }
}

impl SnapAccount {
    fn temporary(&self) -> CredentialPlan {
        CredentialPlan::Temporary {
            vault_key: TempKey::new(self.id).as_str().into(),
            force_change: false,
        }
    }

    pub fn credential_need(
        &self,
        provisioning: &ProvisioningPlan,
        overrides: &TemporaryOverrides<'_>,
    ) -> CredentialNeed {
        if self.settled || account_kind(&self.principal.kind) != ObjectKind::User {
            return CredentialNeed::Decided(CredentialPlan::Settled);
        }
        if overrides.forces(self) {
            return CredentialNeed::Decided(self.temporary());
        }
        if self.principal.password_scheme.as_deref() == Some(DELEGATED) {
            return CredentialNeed::Decided(CredentialPlan::External);
        }
        match provisioning.passwords {
            PasswordPolicy::External => CredentialNeed::Decided(CredentialPlan::External),
            PasswordPolicy::Temporary => CredentialNeed::Decided(self.temporary()),
            PasswordPolicy::CarryOrTemporary => CredentialNeed::Source,
        }
    }

    pub fn unread(&self, error: &dyn fmt::Display) -> (CredentialPlan, Loss) {
        (
            self.temporary(),
            Loss {
                kind: LossKind::Setting,
                detail: format!(
                    "the source password could not be read ({error}); a temporary password is used if the account is created"
                )
                .into_boxed_str(),
            },
        )
    }

    pub fn carried(
        &self,
        credential: &Credential,
        provisioning: &ProvisioningPlan,
    ) -> (CredentialPlan, Option<Loss>) {
        let Credential::Hash(raw) = credential else {
            return (self.temporary(), None);
        };
        let cleartext = if provisioning.carry_cleartext_passwords {
            Cleartext::Carry
        } else {
            Cleartext::Replace
        };
        match CredentialPlan::carry(raw.expose(), cleartext) {
            Ok(credential) => (CredentialPlan::Carry(credential), None),
            Err(NotCarried::Cleartext) => (self.temporary(), None),
            Err(NotCarried::Refused(refusal)) => (
                self.temporary(),
                Some(Loss {
                    kind: LossKind::Setting,
                    detail: format!(
                        "{refusal}; a temporary password is used if the account is created"
                    )
                    .into_boxed_str(),
                }),
            ),
        }
    }
}

impl ProvisioningPlan {
    fn role_spec(&self) -> Result<RoleSpec, DesiredError> {
        hashify::fnc_map!(self.role.as_bytes(),
            "user" => Ok(RoleSpec::Default),
            "admin" => Ok(RoleSpec::Admin),
            _ => Err(DesiredError::Role(self.role.clone())),
        )
    }

    pub fn dkim_action(&self, scope: Scope, domain: &DomainName) -> DkimAction {
        if scope == Scope::Account {
            return DkimAction::Skip;
        }
        self.dkim
            .iter()
            .find(|rule| rule.domain == *domain)
            .map_or(DkimAction::Import, |rule| rule.action)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CatchAllTarget {
    Address(EmailAddress),
    NotMigrated(Box<str>),
    LeftSource(Box<str>),
    NotOnTarget(Box<str>),
}

pub fn catch_alls<'d>(
    tx: &Transaction<'_>,
    domains: impl IntoIterator<Item = &'d DomainName>,
) -> Result<Vec<(DomainName, CatchAllTarget)>, ProjectError> {
    let malformed = |what| ProjectError::StateMalformed { what };
    let mut catch_all = tx.prepare_cached(CATCH_ALL_OF)?;
    let mut target = tx.prepare_cached(ACCOUNT_TARGET)?;
    let mut found = Vec::new();
    for domain in domains {
        let Some(address) = catch_all
            .query_row([domain.as_str()], |row| row.get::<_, Option<String>>(0))
            .optional()?
            .flatten()
        else {
            continue;
        };
        let mapped: Option<(String, bool, bool, bool)> = target
            .query_row(
                (
                    address.as_str(),
                    JobState::Discovered.name(),
                    CLOSED_SKIPPED,
                    JobState::Switched.name(),
                    JobState::Verified.name(),
                    JobState::Completed.name(),
                    SWITCHING,
                ),
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?;
        let entry = match mapped {
            Some((_, _, true, _)) => CatchAllTarget::LeftSource(address.into_boxed_str()),
            Some((_, false, false, _)) => CatchAllTarget::NotMigrated(address.into_boxed_str()),
            Some((_, true, false, false)) => CatchAllTarget::NotOnTarget(address.into_boxed_str()),
            Some((mapped, true, false, true)) => CatchAllTarget::Address(
                EmailAddress::parse(&mapped).map_err(|_| malformed("accounts.target_address"))?,
            ),
            None => CatchAllTarget::Address(
                EmailAddress::parse(&address).map_err(|_| malformed("domains.catch_all"))?,
            ),
        };
        found.push((domain.clone(), entry));
    }
    Ok(found)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AliasScan {
    Accounts,
    AccountsAndUnserved,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AliasDomainTarget {
    pub id: AccountId,
    pub text: Box<str>,
}

impl Snapshot {
    pub fn domains_in_use(
        &self,
        provisioning: &ProvisioningPlan,
        scope: Scope,
    ) -> Vec<&DomainName> {
        let mut used = self.used_domains(provisioning, scope);
        let covered = self.covered_aliases(&used, provisioning, scope);
        if !covered.is_empty() {
            used.retain(|domain| !covered.contains_key(domain));
        }
        used
    }

    pub fn covered_alias_domains(
        &self,
        provisioning: &ProvisioningPlan,
        scope: Scope,
    ) -> HashSet<&DomainName> {
        let used = self.used_domains(provisioning, scope);
        self.covered_aliases(&used, provisioning, scope)
            .into_keys()
            .collect()
    }

    pub fn take_alias_domain_targets(
        &mut self,
        provisioning: &ProvisioningPlan,
        scope: Scope,
        scan: AliasScan,
    ) -> Vec<AliasDomainTarget> {
        let used = self.used_domains(provisioning, scope);
        let covered = self.covered_aliases(&used, provisioning, scope);
        if covered.is_empty() {
            return Vec::new();
        }
        let proxied = self.proxied.iter().filter(|account| {
            scan == AliasScan::AccountsAndUnserved && !account.served(&self.ledger)
        });
        let mut taken = Vec::new();
        let mut seen: HashSet<&DomainName> = self.kept_parents.iter().collect();
        let mut kept = Vec::new();
        let mut text = String::new();
        for account in self.accounts.iter().chain(proxied) {
            let alias = account.target.domain();
            let Some(parent) = covered.get(alias) else {
                continue;
            };
            if seen.insert(*parent) {
                kept.push((*parent).clone());
            }
            text.clear();
            let _ = write!(
                text,
                "target address {} is in {alias}, an alias domain of {parent}; target {}@{parent}, which receives {alias} mail through the domain alias",
                account.target,
                account.target.local()
            );
            taken.push(AliasDomainTarget {
                id: account.id,
                text: text.as_str().into(),
            });
        }
        if !taken.is_empty() {
            let ids: HashSet<AccountId> = taken.iter().map(|target| target.id).collect();
            self.accounts.retain(|account| !ids.contains(&account.id));
        }
        self.kept_parents.extend(kept);
        taken
    }

    fn covered_aliases<'s>(
        &'s self,
        used: &[&'s DomainName],
        provisioning: &ProvisioningPlan,
        scope: Scope,
    ) -> HashMap<&'s DomainName, &'s DomainName> {
        if !provisioning.aliases || scope != Scope::Server {
            return HashMap::new();
        }
        let used: HashSet<&DomainName> = used.iter().copied().collect();
        self.domains
            .iter()
            .filter(|domain| used.contains(&domain.name))
            .flat_map(|domain| {
                domain
                    .aliases
                    .iter()
                    .map(move |alias| (alias, &domain.name))
            })
            .collect()
    }

    fn used_domains(&self, provisioning: &ProvisioningPlan, scope: Scope) -> Vec<&DomainName> {
        let created = || {
            self.accounts
                .iter()
                .map(|account| &account.principal)
                .chain(
                    self.groups
                        .iter()
                        .chain(&self.lists)
                        .map(|group| &group.principal),
                )
        };
        let inventory: HashSet<&DomainName> =
            self.domains.iter().map(|domain| &domain.name).collect();
        let listed = |account: &&SnapAccount| {
            account.target == account.principal.address
                || inventory.contains(account.principal.address.domain())
        };
        let principals = self
            .accounts
            .iter()
            .filter(listed)
            .map(|account| &account.principal)
            .chain(
                self.groups
                    .iter()
                    .chain(&self.lists)
                    .map(|group| &group.principal),
            )
            .chain(
                self.proxied
                    .iter()
                    .filter(listed)
                    .map(|account| &account.principal),
            )
            .map(|principal| principal.address.domain());
        let targets = self
            .accounts
            .iter()
            .chain(&self.proxied)
            .map(|account| account.target.domain());
        let aliases = created()
            .filter(|_| provisioning.aliases && scope == Scope::Server)
            .flat_map(|principal| &principal.aliases)
            .map(EmailAddress::domain)
            .filter(|domain| inventory.contains(domain));
        let own_aliases = self
            .accounts
            .iter()
            .filter(|_| provisioning.aliases && scope == Scope::Account)
            .flat_map(|account| &account.principal.aliases)
            .map(EmailAddress::domain);
        let mut used: HashSet<&DomainName> = HashSet::new();
        principals
            .chain(targets)
            .chain(aliases)
            .chain(own_aliases)
            .chain(&self.kept_parents)
            .filter(|domain| used.insert(domain))
            .collect()
    }

    pub fn uncarried_aliases(&self, provisioning: &ProvisioningPlan, scope: Scope) -> Uncarried {
        let mut uncarried = Uncarried::default();
        if !provisioning.aliases {
            return uncarried;
        }
        let in_use: HashSet<&DomainName> = self
            .domains_in_use(provisioning, scope)
            .into_iter()
            .collect();
        let mut detail = String::new();
        for account in &self.accounts {
            detail.clear();
            if account.principal.push_outside(&mut detail, &in_use) {
                uncarried.accounts.push((
                    account.id,
                    Loss {
                        kind: LossKind::Setting,
                        detail: detail.as_str().into(),
                    },
                ));
            }
        }
        let groups = self.groups.iter().map(|group| (ObjectKind::Group, group));
        for (kind, group) in groups.chain(
            self.lists
                .iter()
                .map(|list| (ObjectKind::MailingList, list)),
        ) {
            detail.clear();
            let _ = write!(
                detail,
                "{} {}: ",
                kind_code(kind),
                group.principal.address.as_str()
            );
            if group.principal.push_outside(&mut detail, &in_use) {
                uncarried.project.push(Loss {
                    kind: LossKind::Directory,
                    detail: detail.as_str().into(),
                });
            }
        }
        uncarried
    }

    pub fn uncarried_domain_aliases<'t>(
        &self,
        provisioning: &ProvisioningPlan,
        scope: Scope,
        target: impl Fn(&str) -> Option<&'t IndexedDomain>,
    ) -> Vec<(AccountId, Loss)> {
        let mut losses = Vec::new();
        if scope != Scope::Account {
            return losses;
        }
        let mut used: Vec<&DomainName> = Vec::new();
        for account in &self.accounts {
            used.clear();
            let aliases = account
                .principal
                .aliases
                .iter()
                .filter(|_| provisioning.aliases)
                .map(EmailAddress::domain);
            for name in iter::once(account.principal.address.domain()).chain(aliases) {
                if used.contains(&name) {
                    continue;
                }
                used.push(name);
                let Some(domain) = self.domains.iter().find(|domain| domain.name == *name) else {
                    continue;
                };
                let held = target(name.as_str()).map_or(&[][..], |held| &held.aliases);
                let mut missing = domain
                    .aliases
                    .iter()
                    .filter(|alias| !held.iter().any(|held| **held == *alias.as_str()))
                    .peekable();
                if missing.peek().is_none() {
                    continue;
                }
                let mut detail = String::from(DOMAIN_ALIASES);
                detail.push_str(name.as_str());
                detail.push_str(" not carried: ");
                for (index, alias) in missing.enumerate() {
                    if index > 0 {
                        detail.push_str(", ");
                    }
                    detail.push_str(alias.as_str());
                }
                detail.push_str(DOMAIN_WIDE);
                losses.push((
                    account.id,
                    Loss {
                        kind: LossKind::Setting,
                        detail: detail.into_boxed_str(),
                    },
                ));
            }
        }
        losses
    }
}

#[derive(Debug, Default)]
pub struct Uncarried {
    pub accounts: Vec<(AccountId, Loss)>,
    pub project: Vec<Loss>,
}

impl SnapPrincipal {
    fn push_outside(&self, detail: &mut String, in_use: &HashSet<&DomainName>) -> bool {
        let mut aliases = self
            .aliases
            .iter()
            .filter(|alias| !in_use.contains(alias.domain()))
            .peekable();
        if aliases.peek().is_none() {
            return false;
        }
        detail.push_str(UNCARRIED_ALIASES);
        for (index, alias) in aliases.enumerate() {
            if index > 0 {
                detail.push_str(", ");
            }
            detail.push_str(alias.as_str());
        }
        true
    }
}

struct Builder<'a> {
    provisioning: &'a ProvisioningPlan,
    targets: HashMap<&'a str, &'a EmailAddress>,
    in_use: HashSet<&'a DomainName>,
}

impl<'a> Builder<'a> {
    fn spec(&self, address: &EmailAddress, principal: &SnapPrincipal) -> PrincipalSpec {
        PrincipalSpec {
            address: address.clone(),
            display: principal.display.clone(),
            aliases: if self.provisioning.aliases {
                principal
                    .aliases
                    .iter()
                    .filter(|alias| self.in_use.contains(alias.domain()))
                    .cloned()
                    .collect()
            } else {
                Default::default()
            },
            quota: principal.quota.filter(|_| self.provisioning.quotas),
        }
    }

    fn mapped(&self, members: &[EmailAddress]) -> Vec<EmailAddress> {
        members
            .iter()
            .map(|member| {
                self.targets
                    .get(member.as_str())
                    .map_or_else(|| member.clone(), |&target| target.clone())
            })
            .collect()
    }
}

pub fn desired(
    snapshot: &Snapshot,
    provisioning: &ProvisioningPlan,
    scope: Scope,
    imported: &HashMap<DomainName, DkimKey>,
    credentials: Vec<CredentialPlan>,
) -> Result<Desired, DesiredError> {
    let order = snapshot.domains_in_use(provisioning, scope);
    let builder = Builder {
        provisioning,
        targets: snapshot
            .accounts
            .iter()
            .chain(&snapshot.proxied)
            .map(|account| (account.principal.address.as_str(), &account.target))
            .collect(),
        in_use: order.iter().copied().collect(),
    };
    let mut desired = Desired::default();
    let role = if snapshot.accounts.is_empty() {
        RoleSpec::Default
    } else {
        provisioning.role_spec()?
    };
    for (account, credential) in snapshot.accounts.iter().zip(credentials) {
        let principal = builder.spec(&account.target, &account.principal);
        match account_kind(&account.principal.kind) {
            ObjectKind::Group => desired.groups.push(GroupSpec {
                principal,
                members: builder.mapped(&account.members),
            }),
            ObjectKind::Resource => {
                let extras = account
                    .principal
                    .extras
                    .resource
                    .as_ref()
                    .ok_or_else(|| DesiredError::Resource(account.target.as_str().into()))?;
                desired.resources.push(ResourceSpec {
                    principal,
                    kind: extras.kind,
                    capacity: extras.capacity.map(u64::from),
                    location: None,
                    booking: extras.booking,
                    delegates: Vec::new(),
                });
            }
            _ => {
                let login = if account.principal.disabled {
                    Login::Disabled
                } else {
                    Login::Enabled
                };
                desired.accounts.push(AccountSpec {
                    principal,
                    groups: Default::default(),
                    credential,
                    role: role.clone(),
                    login: if account.settled {
                        LoginPlan::AtCreate(login)
                    } else {
                        LoginPlan::Mirror(login)
                    },
                });
            }
        }
    }
    for group in &snapshot.groups {
        desired.groups.push(GroupSpec {
            principal: builder.spec(&group.principal.address, &group.principal),
            members: builder.mapped(&group.members),
        });
    }
    desired
        .group_refs
        .extend(snapshot.group_refs.iter().map(|group| GroupRef {
            address: group.address.clone(),
            members: builder.mapped(&group.members),
        }));
    for list in &snapshot.lists {
        let spec = builder.spec(&list.principal.address, &list.principal);
        desired.lists.push(ListSpec {
            address: spec.address,
            display: spec.display,
            aliases: spec.aliases,
            recipients: builder.mapped(&list.members),
        });
    }
    let mut used: HashSet<&DomainName> = order.iter().copied().collect();
    for domain in &snapshot.domains {
        if !used.remove(&domain.name) {
            continue;
        }
        let action = provisioning.dkim_action(scope, &domain.name);
        let (dkim, key) = match (action, imported.get(&domain.name)) {
            (DkimAction::Import, Some(key)) => (DkimManagement::Manual, Some(key)),
            (DkimAction::Import | DkimAction::Generate, _) => (DkimManagement::Automatic, None),
            (DkimAction::Skip, _) => (DkimManagement::Manual, None),
        };
        desired.domains.push(DomainSpec {
            name: domain.name.clone(),
            aliases: if scope == Scope::Server && provisioning.aliases {
                domain.aliases.clone()
            } else {
                Vec::new()
            },
            dkim,
        });
        if let Some(key) = key {
            desired.dkim.push(DkimSpec {
                domain: domain.name.clone(),
                selector: key.selector.clone(),
                algorithm: key.algorithm,
                private_key: key.private_key.clone(),
            });
        }
    }
    for domain in order.into_iter().filter(|domain| used.contains(domain)) {
        desired.domains.push(DomainSpec {
            name: domain.clone(),
            aliases: Vec::new(),
            dkim: match provisioning.dkim_action(scope, domain) {
                DkimAction::Skip => DkimManagement::Manual,
                DkimAction::Import | DkimAction::Generate => DkimManagement::Automatic,
            },
        });
    }
    Ok(desired)
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/scheduler/desired/tests.rs"]
mod tests;
