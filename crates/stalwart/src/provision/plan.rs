/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::{HashMap, HashSet};
use std::{iter, mem};

use smallvec::SmallVec;
use time::OffsetDateTime;

use super::desired::{CredentialPlan, Desired, DkimSpec, DomainName, DomainSpec, EmailAddress};
use super::index::{Detail, IndexedPrincipal, TargetIndex};
use super::{
    AdoptReason, Conflict, ConflictReason, DropReason, DroppedAlias, ExistingAccounts, Intent,
    Ledger, ObjectKind, Origin, Owned, Policy, ProvisionKey, SkipReason, intent_holds,
};
use crate::error::ObjectRef;
use crate::wire::JmapId;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Subject {
    Domain(usize),
    Dkim(usize),
    Group(usize),
    List(usize),
    Account(usize),
    Resource(usize),
    Member(usize),
    CatchAll(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum GroupSlot {
    Planned(usize),
    Reference(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fresh {
    No,
    Created,
    Adopted(AdoptReason),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Create,
    Existing {
        id: JmapId,
        owned: Owned,
        fresh: Fresh,
    },
    Conflict(Conflict),
    Skip(SkipReason),
    Missing(ProvisionKey),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub key: ProvisionKey,
    pub subject: Subject,
    pub decision: Decision,
    pub dropped: Vec<DroppedAlias>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StaleMembership<'p> {
    pub group: &'p ProvisionKey,
    pub member: &'p IndexedPrincipal,
}

pub struct Plan<'a> {
    pub(super) desired: &'a Desired,
    pub(super) index: TargetIndex,
    pub(super) ledger: &'a Ledger,
    pub(super) policy: Policy<'a>,
    pub(super) entries: Vec<Entry>,
    pub(super) members: Vec<&'a EmailAddress>,
    pub(super) memberships: HashMap<&'a str, SmallVec<[GroupSlot; 2]>>,
    pub(super) catch_all: HashMap<&'a str, &'a EmailAddress>,
    blocked: HashSet<&'a str>,
    unresolved: Vec<&'a EmailAddress>,
}

impl<'a> Plan<'a> {
    pub fn new(
        desired: &'a Desired,
        index: TargetIndex,
        ledger: &'a Ledger,
        policy: Policy<'a>,
    ) -> Plan<'a> {
        let mut plan = Plan {
            desired,
            index,
            ledger,
            policy,
            entries: Vec::new(),
            members: Vec::new(),
            memberships: HashMap::new(),
            catch_all: desired
                .catch_all
                .iter()
                .map(|(domain, address)| (domain.as_str(), address))
                .collect(),
            blocked: HashSet::new(),
            unresolved: Vec::new(),
        };
        plan.reconcile();
        plan
    }

    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    pub fn intents(&self) -> impl Iterator<Item = Intent<'_>> {
        let at = self.policy.now;
        self.entries
            .iter()
            .filter(|entry| entry.decision == Decision::Create)
            .map(move |entry| Intent {
                key: &entry.key,
                at,
            })
    }

    pub fn unresolved_refs(&self) -> &[&'a EmailAddress] {
        &self.unresolved
    }

    pub fn conflicts(&self) -> impl Iterator<Item = (&ProvisionKey, &Conflict)> {
        self.entries
            .iter()
            .filter_map(|entry| match &entry.decision {
                Decision::Conflict(conflict) => Some((&entry.key, conflict)),
                _ => None,
            })
    }

    pub fn creates_without_credential(&self) -> impl Iterator<Item = &ProvisionKey> {
        self.entries.iter().filter_map(|entry| match entry.subject {
            Subject::Account(slot)
                if entry.decision == Decision::Create
                    && self
                        .desired
                        .accounts
                        .get(slot)
                        .is_some_and(|spec| spec.credential == CredentialPlan::Settled) =>
            {
                Some(&entry.key)
            }
            _ => None,
        })
    }

    pub fn stale_memberships(&self) -> Vec<StaleMembership<'_>> {
        let mut groups: HashMap<&JmapId, (&ProvisionKey, HashSet<&str>)> = HashMap::new();
        for entry in &self.entries {
            if let (
                Subject::Group(slot),
                Decision::Existing {
                    id,
                    owned: Owned::Created,
                    ..
                },
            ) = (entry.subject, &entry.decision)
                && let Some(spec) = self.desired.groups.get(slot)
            {
                let members = spec.members.iter().map(EmailAddress::as_str).collect();
                groups.insert(id, (&entry.key, members));
            }
        }
        let mut stale = Vec::new();
        if groups.is_empty() {
            return stale;
        }
        for principal in self.index.principals() {
            let Detail::User {
                member_group_ids, ..
            } = &principal.detail
            else {
                continue;
            };
            for id in member_group_ids {
                if let Some((group, members)) = groups.get(id)
                    && principal
                        .address
                        .as_deref()
                        .is_none_or(|address| !members.contains(address))
                {
                    stale.push(StaleMembership {
                        group,
                        member: principal,
                    });
                }
            }
        }
        stale
    }

    pub fn catch_alls_kept(&self) -> impl Iterator<Item = (&ProvisionKey, &str)> {
        self.entries.iter().filter_map(|entry| {
            let Decision::Existing {
                id,
                owned: Owned::Adopted,
                ..
            } = &entry.decision
            else {
                return None;
            };
            let Subject::Domain(_) = entry.subject else {
                return None;
            };
            let wanted = self.catch_all.get(&*entry.key.key)?;
            let current = self.index.domain_by_id(id)?.catch_all.as_deref()?;
            (current != wanted.as_str()).then_some((&entry.key, current))
        })
    }

    fn reconcile(&mut self) {
        let desired = self.desired;
        for (slot, spec) in desired.domains.iter().enumerate() {
            let key = ProvisionKey::new(ObjectKind::Domain, spec.name.as_str());
            let decision = self.domain(&key, spec);
            if let Decision::Conflict(Conflict {
                reason: ConflictReason::OtherProject,
                ..
            }) = decision
            {
                self.blocked.insert(spec.name.as_str());
            }
            self.push(key, Subject::Domain(slot), decision);
        }
        for (slot, spec) in desired.dkim.iter().enumerate() {
            let key = ProvisionKey::dkim(spec.domain.as_str(), &spec.selector);
            let decision = match self.blocked_by(&spec.domain) {
                Some(domain) => Decision::Missing(domain),
                None => self.dkim(&key, spec),
            };
            self.push(key, Subject::Dkim(slot), decision);
        }
        let mut claimed: HashMap<&'a str, usize> = HashMap::new();
        for (slot, spec) in desired.groups.iter().enumerate() {
            let p = &spec.principal;
            let key = ProvisionKey::new(ObjectKind::Group, p.address.as_str());
            let planned = self.claimed_principal(&mut claimed, &key, &p.address, &p.aliases);
            self.push_dropping(key, Subject::Group(slot), planned);
            self.add_memberships(GroupSlot::Planned(slot), &spec.members);
        }
        self.resolve_refs();
        for (slot, spec) in desired.lists.iter().enumerate() {
            let key = ProvisionKey::new(ObjectKind::MailingList, spec.address.as_str());
            let planned = if spec.recipients.is_empty() {
                (Decision::Skip(SkipReason::NoRecipients), Vec::new())
            } else {
                self.claimed_principal(&mut claimed, &key, &spec.address, &spec.aliases)
            };
            self.push_dropping(key, Subject::List(slot), planned);
        }
        for (slot, spec) in desired.accounts.iter().enumerate() {
            let p = &spec.principal;
            let key = ProvisionKey::new(ObjectKind::User, p.address.as_str());
            let planned = self.claimed_principal(&mut claimed, &key, &p.address, &p.aliases);
            self.push_dropping(key, Subject::Account(slot), planned);
        }
        for (slot, spec) in desired.resources.iter().enumerate() {
            let p = &spec.principal;
            let key = ProvisionKey::new(ObjectKind::Resource, p.address.as_str());
            let planned = self.claimed_principal(&mut claimed, &key, &p.address, &p.aliases);
            self.push_dropping(key, Subject::Resource(slot), planned);
        }
        self.plan_members();
        self.plan_catch_all();
    }

    pub fn addresses(&self, subject: Subject) -> impl Iterator<Item = &'a EmailAddress> + use<'a> {
        let desired = self.desired;
        let (address, aliases): (Option<&'a EmailAddress>, &'a [EmailAddress]) = match subject {
            Subject::Group(slot) => desired.groups.get(slot).map_or((None, &[]), |g| {
                (Some(&g.principal.address), &g.principal.aliases)
            }),
            Subject::List(slot) => desired
                .lists
                .get(slot)
                .map_or((None, &[]), |l| (Some(&l.address), &l.aliases)),
            Subject::Account(slot) => desired.accounts.get(slot).map_or((None, &[]), |a| {
                (Some(&a.principal.address), &a.principal.aliases)
            }),
            Subject::Resource(slot) => desired.resources.get(slot).map_or((None, &[]), |r| {
                (Some(&r.principal.address), &r.principal.aliases)
            }),
            _ => (None, &[]),
        };
        address.into_iter().chain(aliases)
    }

    fn claimed_principal(
        &self,
        claimed: &mut HashMap<&'a str, usize>,
        key: &ProvisionKey,
        address: &'a EmailAddress,
        aliases: &'a [EmailAddress],
    ) -> (Decision, Vec<DroppedAlias>) {
        let addresses = || iter::once(address).chain(aliases);
        let clash = addresses().find_map(|address| {
            let slot = claimed.get(address.as_str())?;
            let other = self.entries.get(*slot)?;
            Some(Decision::conflict(
                ConflictReason::Collides {
                    address: address.as_str().into(),
                    with: other.key.clone(),
                },
                None,
            ))
        });
        if let Some(clash) = clash {
            return (clash, Vec::new());
        }
        let slot = self.entries.len();
        for address in addresses() {
            claimed.insert(address.as_str(), slot);
        }
        if let Some(domain) = self.blocked_by(address.domain()) {
            return (Decision::Missing(domain), Vec::new());
        }
        self.principal(key, address, aliases)
    }

    fn drop_blocked(
        &self,
        own: Option<&IndexedPrincipal>,
        aliases: &[EmailAddress],
        dropped: &mut Vec<DroppedAlias>,
    ) {
        if self.blocked.is_empty() {
            return;
        }
        for alias in aliases {
            if self.is_blocked(alias)
                && !own.is_some_and(|own| {
                    self.index
                        .owner(alias.as_str())
                        .is_some_and(|owner| owner.same(own))
                })
                && !dropped.iter().any(|known| known.address == *alias)
            {
                dropped.push(DroppedAlias {
                    address: alias.clone(),
                    reason: DropReason::OtherProject,
                });
            }
        }
    }

    fn is_blocked(&self, address: &EmailAddress) -> bool {
        self.blocked.contains(address.domain().as_str())
    }

    fn blocked_by(&self, domain: &DomainName) -> Option<ProvisionKey> {
        self.blocked
            .contains(domain.as_str())
            .then(|| ProvisionKey::new(ObjectKind::Domain, domain.as_str()))
    }

    fn push(&mut self, key: ProvisionKey, subject: Subject, decision: Decision) {
        self.push_dropping(key, subject, (decision, Vec::new()));
    }

    fn push_dropping(
        &mut self,
        key: ProvisionKey,
        subject: Subject,
        (decision, dropped): (Decision, Vec<DroppedAlias>),
    ) {
        self.entries.push(Entry {
            key,
            subject,
            decision,
            dropped,
        });
    }

    fn add_memberships(&mut self, group: GroupSlot, members: &'a [EmailAddress]) {
        for member in members {
            self.memberships
                .entry(member.as_str())
                .or_default()
                .push(group);
        }
    }

    fn resolve_refs(&mut self) {
        let desired = self.desired;
        for (slot, reference) in desired.group_refs.iter().enumerate() {
            let key = ProvisionKey::new(ObjectKind::Group, reference.address.as_str());
            let found = self.recorded_target(&key).is_some_and(|(id, _)| {
                self.index
                    .principal(ObjectKind::Group, id)
                    .is_some_and(|found| found.is_kind(ObjectKind::Group))
            });
            if found {
                self.add_memberships(GroupSlot::Reference(slot), &reference.members);
            } else {
                self.unresolved.push(&reference.address);
            }
        }
    }

    fn plan_members(&mut self) {
        let desired = self.desired;
        let mut seen: HashSet<&str> = desired
            .accounts
            .iter()
            .map(|account| account.principal.address.as_str())
            .collect();
        for spec in &desired.groups {
            for member in &spec.members {
                self.plan_member(&mut seen, member);
            }
        }
        let unresolved = mem::take(&mut self.unresolved);
        let mut pending = unresolved.iter().peekable();
        for reference in &desired.group_refs {
            if pending
                .next_if(|address| **address == &reference.address)
                .is_some()
            {
                continue;
            }
            for member in &reference.members {
                self.plan_member(&mut seen, member);
            }
        }
        self.unresolved = unresolved;
    }

    fn plan_member(&mut self, seen: &mut HashSet<&'a str>, member: &'a EmailAddress) {
        if !seen.insert(member.as_str()) {
            return;
        }
        let key = ProvisionKey::new(ObjectKind::User, member.as_str());
        let Some((id, owned)) = self.recorded_target(&key) else {
            return;
        };
        if !self
            .index
            .principal(ObjectKind::User, id)
            .is_some_and(|p| matches!(p.detail, Detail::User { .. }))
        {
            return;
        }
        let decision = Decision::existing(id, owned, Fresh::No);
        let slot = self.members.len();
        self.members.push(member);
        self.push(key, Subject::Member(slot), decision);
    }

    fn plan_catch_all(&mut self) {
        let desired = self.desired;
        if desired.catch_all.is_empty() {
            return;
        }
        let planned: HashMap<&DomainName, usize> = desired
            .domains
            .iter()
            .enumerate()
            .map(|(slot, spec)| (&spec.name, slot))
            .collect();
        for (slot, (domain, _)) in desired.catch_all.iter().enumerate() {
            let reachable = planned
                .get(domain)
                .and_then(|&entry| self.entries.get(entry))
                .is_some_and(|entry| {
                    matches!(entry.decision, Decision::Create | Decision::Existing { .. })
                });
            if !reachable {
                let key = ProvisionKey::new(ObjectKind::Domain, domain.as_str());
                self.push(key.clone(), Subject::CatchAll(slot), Decision::Missing(key));
            }
        }
    }

    fn recorded_target(&self, key: &ProvisionKey) -> Option<(&'a JmapId, Owned)> {
        self.ledger.get(key)?.origin.target()
    }

    fn intent_at(&self, key: &ProvisionKey) -> Option<OffsetDateTime> {
        match self.ledger.get(key)?.origin {
            Origin::Intent { at } => Some(at),
            _ => None,
        }
    }

    fn adoption(&self, key: &ProvisionKey) -> AdoptReason {
        if self.ledger.adopts(key) {
            AdoptReason::Operator
        } else {
            AdoptReason::Existing
        }
    }

    fn account_adoption(&self, key: &ProvisionKey) -> Option<AdoptReason> {
        match self.adoption(key) {
            AdoptReason::Existing
                if self.policy.existing_accounts == ExistingAccounts::Conflict =>
            {
                None
            }
            reason => Some(reason),
        }
    }

    fn domain(&self, key: &ProvisionKey, spec: &DomainSpec) -> Decision {
        let index = &self.index;
        if let Some((id, owned)) = self.recorded_target(key)
            && index.domain_by_id(id).is_some()
        {
            return Decision::existing(id, owned, Fresh::No);
        }
        if let Some(found) = index.domain(spec.name.as_str()) {
            let fresh = if self.ledger.adopts(key) {
                Fresh::Adopted(AdoptReason::Operator)
            } else if found.marked_by_other(self.policy.project_id) {
                return Decision::conflict(ConflictReason::OtherProject, Some(found.reference()));
            } else {
                match self.intent_at(key) {
                    Some(at) if intent_holds(at, found.created_at) => Fresh::Created,
                    _ => Fresh::Adopted(AdoptReason::Existing),
                }
            };
            return Decision::existing_fresh(&found.id, fresh);
        }
        let clash = iter::once(&spec.name)
            .chain(&spec.aliases)
            .find_map(|name| index.domain_clash(name, &spec.name));
        match clash {
            Some(conflict) => Decision::Conflict(conflict),
            None => Decision::Create,
        }
    }

    fn dkim(&self, key: &ProvisionKey, spec: &DkimSpec) -> Decision {
        let Some(domain) = self.index.domain(spec.domain.as_str()) else {
            return Decision::Create;
        };
        let Some(found) = self.index.dkim(&domain.id, &spec.selector) else {
            return Decision::Create;
        };
        if let Some((id, owned)) = self.recorded_target(key)
            && *id == found.id
        {
            return Decision::existing(id, owned, Fresh::No);
        }
        let fresh = match self.intent_at(key) {
            Some(at) if intent_holds(at, found.created_at) => Fresh::Created,
            _ => Fresh::Adopted(self.adoption(key)),
        };
        Decision::existing_fresh(&found.id, fresh)
    }

    fn principal(
        &self,
        key: &ProvisionKey,
        address: &EmailAddress,
        aliases: &[EmailAddress],
    ) -> (Decision, Vec<DroppedAlias>) {
        let index = &self.index;
        let usable = || aliases.iter().filter(|alias| !self.is_blocked(alias));
        let recorded = self.ledger.get(key);
        if let Some((id, owned)) = recorded.and_then(|r| r.origin.target())
            && let Some(found) = index.principal(key.kind, id)
        {
            if !found.is_kind(key.kind) {
                return (
                    Decision::conflict(ConflictReason::KindMismatch, Some(found.reference())),
                    Vec::new(),
                );
            }
            let mut dropped = self.taken(found, usable());
            self.drop_blocked(Some(found), aliases, &mut dropped);
            return (Decision::existing(id, owned, Fresh::No), dropped);
        }
        let Some(found) = index.owner(address.as_str()) else {
            let decision = usable()
                .find_map(|alias| {
                    let owner = index.owner(alias.as_str())?;
                    Some(Decision::conflict(
                        ConflictReason::AddressTaken(alias.as_str().into()),
                        Some(owner.reference()),
                    ))
                })
                .unwrap_or(Decision::Create);
            let mut dropped = Vec::new();
            if decision == Decision::Create {
                self.drop_blocked(None, aliases, &mut dropped);
            }
            return (decision, dropped);
        };
        if !found.is(address) {
            return (
                Decision::conflict(
                    ConflictReason::AddressTaken(address.as_str().into()),
                    Some(found.reference()),
                ),
                Vec::new(),
            );
        }
        if !found.is_kind(key.kind) {
            return (
                Decision::conflict(ConflictReason::KindMismatch, Some(found.reference())),
                Vec::new(),
            );
        }
        let fresh = match self.intent_at(key) {
            _ if self.ledger.adopts(key) => Fresh::Adopted(AdoptReason::Operator),
            Some(_) if key.kind == ObjectKind::MailingList => {
                Fresh::Adopted(AdoptReason::InterruptedList)
            }
            Some(at) if intent_holds(at, found.created_at) => Fresh::Created,
            Some(_) => {
                return (
                    Decision::conflict(ConflictReason::IntentUnproven, Some(found.reference())),
                    Vec::new(),
                );
            }
            None => match self.account_adoption(key) {
                Some(reason) => Fresh::Adopted(reason),
                None => {
                    return (
                        Decision::conflict(ConflictReason::Exists, Some(found.reference())),
                        Vec::new(),
                    );
                }
            },
        };
        let mut dropped = self.taken(found, usable());
        self.drop_blocked(Some(found), aliases, &mut dropped);
        (Decision::existing_fresh(&found.id, fresh), dropped)
    }

    fn taken<'e>(
        &self,
        own: &IndexedPrincipal,
        aliases: impl Iterator<Item = &'e EmailAddress>,
    ) -> Vec<DroppedAlias> {
        let mut dropped: Vec<DroppedAlias> = Vec::new();
        for alias in aliases {
            if self
                .index
                .owner(alias.as_str())
                .is_some_and(|owner| !owner.same(own))
                && !dropped.iter().any(|known| known.address == *alias)
            {
                dropped.push(DroppedAlias {
                    address: alias.clone(),
                    reason: DropReason::Taken,
                });
            }
        }
        dropped
    }
}

impl Decision {
    fn existing(id: &JmapId, owned: Owned, fresh: Fresh) -> Decision {
        Decision::Existing {
            id: id.clone(),
            owned,
            fresh,
        }
    }

    fn existing_fresh(id: &JmapId, fresh: Fresh) -> Decision {
        let owned = match fresh {
            Fresh::Created => Owned::Created,
            Fresh::No | Fresh::Adopted(_) => Owned::Adopted,
        };
        Decision::existing(id, owned, fresh)
    }

    fn conflict(reason: ConflictReason, owner: Option<ObjectRef>) -> Decision {
        Decision::Conflict(Conflict { reason, owner })
    }
}

impl TargetIndex {
    fn domain_clash(&self, name: &DomainName, own: &DomainName) -> Option<Conflict> {
        let owner = self
            .domain_with_alias(name.as_str())
            .or_else(|| self.domain(name.as_str()))
            .filter(|domain| *domain.name != *own.as_str())?;
        Some(Conflict {
            reason: ConflictReason::AddressTaken(name.as_str().into()),
            owner: Some(owner.reference()),
        })
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/stalwart/src/provision/plan/tests.rs"]
mod tests;
