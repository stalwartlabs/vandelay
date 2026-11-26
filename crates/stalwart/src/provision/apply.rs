/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::HashMap;
use std::fmt::Write;
use std::mem;

use serde_json::{Map, Value, json};
use smallvec::SmallVec;

use super::desired::{DomainName, EmailAddress, PrincipalSpec};
use super::index::{IndexedPrincipal, OwnerObject, TargetIndex};
use super::plan::{Decision, Entry, Fresh, Plan};
use super::{
    AdoptReason, Conflict, ConflictReason, DropReason, DroppedAlias, Failure, IntentFate,
    ObjectKind, Origin, Owned, ProvisionKey, Resolution, intent_holds,
};
use crate::client::{Outcome, SetOp, XClient};
use crate::error::{ObjectRef, SetErrorKind, StalwartError};
use crate::secret::ClearPassword;
use crate::wire::account::{Principal, Quotas};
use crate::wire::action::Action;
use crate::wire::{EmailAlias, JmapId, List, XObject};

mod objects;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    None,
    Updated,
    Failed(Failure),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Applied {
    pub resolution: Resolution,
    pub change: Change,
    pub intent: Option<IntentFate>,
}

#[derive(Debug)]
pub struct ApplyReport {
    pub entries: Vec<Entry>,
    pub applied: Vec<Applied>,
    pub invalidation: Option<StalwartError>,
    pub error: Option<StalwartError>,
}

struct Patch {
    slot: usize,
    id: JmapId,
    value: Map<String, Value>,
}

struct Run<'p, 'a> {
    plan: &'p Plan<'a>,
    client: &'p XClient,
    applied: Vec<Applied>,
    owners: TargetIndex,
    domain_ids: HashMap<&'p str, JmapId>,
    unusable: HashMap<&'p str, DropReason>,
    dropped: Vec<(usize, DroppedAlias)>,
    principal_ids: HashMap<&'p str, JmapId>,
    error: Option<StalwartError>,
    created: bool,
}

impl Plan<'_> {
    pub fn apply(
        self,
        client: &XClient,
        mut secret: impl FnMut(&str) -> Option<ClearPassword>,
    ) -> ApplyReport {
        let mut run = Run::new(&self, client);
        run.domains();
        run.dkim();
        run.groups();
        run.lists();
        run.accounts(&mut secret);
        run.resources();
        let dropped = mem::take(&mut run.dropped);
        let mut report = run.finish();
        report.entries = self.entries;
        for (slot, alias) in dropped {
            if let Some(entry) = report.entries.get_mut(slot) {
                entry.dropped.push(alias);
            }
        }
        report
    }
}

impl<'p, 'a> Run<'p, 'a> {
    fn new(plan: &'p Plan<'a>, client: &'p XClient) -> Run<'p, 'a> {
        let applied = plan
            .entries
            .iter()
            .map(|entry| Applied {
                resolution: Resolution::from(&entry.decision),
                change: Change::None,
                intent: None,
            })
            .collect();
        let domain_ids = plan
            .index
            .domains()
            .iter()
            .map(|domain| (&*domain.name, domain.id.clone()))
            .collect();
        Run {
            plan,
            client,
            applied,
            owners: TargetIndex::with_domains(&plan.index),
            domain_ids,
            unusable: HashMap::new(),
            dropped: Vec::new(),
            principal_ids: HashMap::new(),
            error: None,
            created: false,
        }
    }

    fn finish(mut self) -> ApplyReport {
        let invalidation = if self.created && self.error.is_none() {
            self.client.action(Action::InvalidateNegativeCaches).err()
        } else {
            None
        };
        let plan = self.plan;
        for (entry, applied) in plan.entries.iter().zip(&mut self.applied) {
            let journaled = entry.decision == Decision::Create
                || matches!(
                    plan.ledger.get(&entry.key).map(|row| &row.origin),
                    Some(Origin::Intent { .. })
                );
            applied.intent = journaled
                .then(|| applied.resolution.intent_fate())
                .flatten();
        }
        ApplyReport {
            entries: Vec::new(),
            applied: mem::take(&mut self.applied),
            invalidation,
            error: self.error,
        }
    }

    fn target(&self, slot: usize) -> Option<(&JmapId, Owned)> {
        self.applied.get(slot)?.resolution.target()
    }

    fn resolve(&mut self, slot: usize, resolution: Resolution) {
        if let Some(applied) = self.applied.get_mut(slot) {
            applied.resolution = resolution;
        }
    }

    fn fail(&mut self, slot: usize, failure: Failure) {
        self.resolve(slot, Resolution::Failed(failure));
    }

    fn domain_id(&self, domain: &DomainName) -> Result<JmapId, Failure> {
        self.domain_ids
            .get(domain.as_str())
            .cloned()
            .ok_or_else(|| Failure::missing(ObjectKind::Domain, domain.as_str()))
    }

    fn alias(&self, address: &EmailAddress) -> Result<EmailAlias, Failure> {
        Ok(EmailAlias {
            name: address.local().into(),
            domain_id: self.domain_id(address.domain())?,
            enable: true,
            description: None,
        })
    }

    fn usable(
        &self,
        slot: usize,
        address: &EmailAddress,
        dropped: &mut Vec<(usize, DroppedAlias)>,
    ) -> bool {
        if self
            .planned_drops(slot)
            .iter()
            .any(|known| known.address == *address)
        {
            return false;
        }
        match self.unusable.get(address.domain().as_str()) {
            Some(&reason) => {
                dropped.push((
                    slot,
                    DroppedAlias {
                        address: address.clone(),
                        reason,
                    },
                ));
                false
            }
            None => true,
        }
    }

    fn aliases(
        &self,
        slot: usize,
        aliases: &[EmailAddress],
        dropped: &mut Vec<(usize, DroppedAlias)>,
    ) -> Result<Vec<EmailAlias>, Failure> {
        let mut out = Vec::with_capacity(aliases.len());
        for alias in aliases {
            if self.usable(slot, alias, dropped) {
                out.push(self.alias(alias)?);
            }
        }
        Ok(out)
    }

    fn principal(
        &self,
        slot: usize,
        spec: &PrincipalSpec,
        dropped: &mut Vec<(usize, DroppedAlias)>,
    ) -> Result<Principal, Failure> {
        let aliases = self.aliases(slot, &spec.aliases, dropped)?;
        Ok(Principal {
            id: None,
            name: spec.address.local().into(),
            domain_id: self.domain_id(spec.address.domain())?,
            description: spec.display.clone(),
            aliases: List(aliases),
            quotas: Quotas {
                max_disk_quota: spec.quota,
            },
            email_address: None,
            created_at: None,
        })
    }

    fn provisioned_id(&self, kind: ObjectKind, address: &str) -> Option<JmapId> {
        if let Some(id) = self.principal_ids.get(address) {
            return Some(id.clone());
        }
        let key = ProvisionKey::new(kind, address);
        let (id, _) = self.plan.ledger.get(&key)?.origin.target()?;
        self.plan.index.principal(kind, id).map(|p| p.id.clone())
    }

    fn register(&mut self, slot: usize, address: &'p str) {
        if let Some((id, _)) = self.target(slot) {
            let id = id.clone();
            self.principal_ids.insert(address, id);
        }
    }

    fn existing(&self, slot: usize) -> Option<(JmapId, Owned, &'p IndexedPrincipal)> {
        let (id, owned) = self.target(slot)?;
        let kind = self.plan.entries.get(slot)?.key.kind;
        let found = self.plan.index.principal(kind, id)?;
        Some((id.clone(), owned, found))
    }

    fn planned_drops(&self, slot: usize) -> &'p [DroppedAlias] {
        self.plan
            .entries
            .get(slot)
            .map_or(&[], |entry| &entry.dropped)
    }

    fn principal_patch(
        &self,
        slot: usize,
        spec: &PrincipalSpec,
        found: &IndexedPrincipal,
        owned: Owned,
        patch: &mut Map<String, Value>,
        dropped: &mut Vec<(usize, DroppedAlias)>,
    ) -> Result<(), Failure> {
        if owned == Owned::Created {
            if let Some(display) = spec.display.as_deref()
                && found.description.as_deref() != Some(display)
            {
                patch.insert("description".into(), json!(display));
            }
            if let Some(quota) = spec.quota
                && found.quota != Some(quota)
            {
                patch.insert("quotas/maxDiskQuota".into(), json!(quota));
            }
        }
        self.alias_patch(slot, &spec.address, &spec.aliases, found, patch, dropped)
    }

    fn alias_patch(
        &self,
        slot: usize,
        address: &EmailAddress,
        aliases: &[EmailAddress],
        found: &IndexedPrincipal,
        patch: &mut Map<String, Value>,
        dropped: &mut Vec<(usize, DroppedAlias)>,
    ) -> Result<(), Failure> {
        let planned = self.planned_drops(slot);
        let current: SmallVec<[Box<str>; 4]> = self.plan.index.addresses(found).collect();
        let mut added: SmallVec<[&EmailAddress; 4]> = SmallVec::new();
        for wanted in aliases.iter().filter(|alias| {
            *alias == address
                || current.iter().any(|known| **known == *alias.as_str())
                || self.usable(slot, alias, dropped)
        }) {
            if wanted != address
                && !current.iter().any(|known| **known == *wanted.as_str())
                && !planned.iter().any(|taken| taken.address == *wanted)
                && !added.contains(&wanted)
            {
                added.push(wanted);
            }
        }
        if !added.is_empty() {
            let mut merged = Vec::with_capacity(found.aliases.len() + added.len());
            merged.extend_from_slice(&found.aliases);
            for wanted in added {
                merged.push(self.alias(wanted)?);
            }
            patch.insert(
                "aliases".into(),
                serde_json::to_value(List(merged)).unwrap_or_default(),
            );
        }
        Ok(())
    }

    fn send<T: XObject>(&mut self, creates: Vec<(usize, T)>, mut updates: Vec<Patch>) {
        if self.error.is_some() {
            for (slot, _) in &creates {
                self.fail(*slot, Failure::NotSent);
            }
            for patch in &updates {
                self.change(patch.slot, Change::Failed(Failure::NotSent));
            }
            return;
        }
        if creates.is_empty() && updates.is_empty() {
            return;
        }
        let mut keys = Vec::with_capacity(creates.len());
        for (slot, _) in &creates {
            let mut key = String::with_capacity(8);
            let _ = write!(key, "c{slot}");
            keys.push(key);
        }
        let mut ops = Vec::with_capacity(creates.len() + updates.len());
        for ((_, object), key) in creates.iter().zip(&keys) {
            ops.push(SetOp::Create { key, object });
        }
        for patch in &mut updates {
            ops.push(SetOp::Update {
                id: &patch.id,
                patch: Value::Object(mem::take(&mut patch.value)),
            });
        }
        let report = self.client.set(ops);
        let mut outcomes = report.outcomes.into_iter();
        let mut owners: Vec<(usize, ObjectRef)> = Vec::new();
        for ((slot, _), outcome) in creates.iter().zip(outcomes.by_ref()) {
            let slot = *slot;
            match outcome {
                Outcome::Created(id) => {
                    self.created = true;
                    self.resolve(slot, Resolution::Created(id));
                }
                Outcome::Rejected(error) => match error.kind {
                    SetErrorKind::PrimaryKeyViolation {
                        owner: Some(owner), ..
                    } => owners.push((slot, owner)),
                    SetErrorKind::PrimaryKeyViolation { owner: None, .. } => self.resolve(
                        slot,
                        Resolution::Conflict(Conflict {
                            reason: ConflictReason::Exists,
                            owner: None,
                        }),
                    ),
                    _ => self.fail(slot, Failure::Rejected(error)),
                },
                other => self.fail(slot, other.into()),
            }
        }
        for (patch, outcome) in updates.iter().zip(outcomes) {
            let change = match outcome {
                Outcome::Updated => Change::Updated,
                Outcome::Rejected(error) => Change::Failed(Failure::Rejected(error)),
                other => Change::Failed(other.into()),
            };
            self.change(patch.slot, change);
        }
        if let Some(error) = report.error {
            self.error = Some(error);
        }
        self.resolve_owners(owners);
    }

    fn change(&mut self, slot: usize, change: Change) {
        if let Some(applied) = self.applied.get_mut(slot) {
            applied.change = change;
        }
    }

    fn resolve_owners(&mut self, owners: Vec<(usize, ObjectRef)>) {
        if owners.is_empty() {
            return;
        }
        let mut unfetched: SmallVec<[OwnerObject; 3]> = SmallVec::new();
        for object in [
            OwnerObject::Account,
            OwnerObject::MailingList,
            OwnerObject::Domain,
        ] {
            let ids: Vec<JmapId> = owners
                .iter()
                .filter(|(_, owner)| OwnerObject::parse(&owner.object) == Some(object))
                .map(|(_, owner)| owner.id.clone())
                .collect();
            if !ids.is_empty() && self.owners.fetch(self.client, object, &ids).is_err() {
                unfetched.push(object);
            }
        }
        let now = self.plan.policy.now;
        for (slot, owner) in owners {
            let Some(entry) = self.plan.entries.get(slot) else {
                continue;
            };
            let key = &entry.key;
            let object = OwnerObject::parse(&owner.object);
            let resolution = match object {
                Some(object) if unfetched.contains(&object) => {
                    Resolution::Failed(Failure::Unconfirmed)
                }
                Some(OwnerObject::Domain) if key.kind == ObjectKind::Domain => {
                    match self.owners.domain_by_id(&owner.id) {
                        Some(domain)
                            if *domain.name == *key.key
                                && domain.marked_by_other(self.plan.policy.project_id) =>
                        {
                            Resolution::Conflict(Conflict {
                                reason: ConflictReason::OtherProject,
                                owner: Some(owner),
                            })
                        }
                        Some(domain) if *domain.name == *key.key => {
                            if intent_holds(now, domain.created_at) {
                                Resolution::Created(domain.id.clone())
                            } else {
                                Resolution::Adopted {
                                    id: domain.id.clone(),
                                    reason: AdoptReason::Existing,
                                }
                            }
                        }
                        _ => Resolution::taken(key, owner),
                    }
                }
                Some(object @ (OwnerObject::Account | OwnerObject::MailingList)) => {
                    match self.owners.principal(object.kind(), &owner.id) {
                        Some(found) if found.address.as_deref() == Some(&*key.key) => {
                            if !found.is_kind(key.kind) {
                                Resolution::Conflict(Conflict {
                                    reason: ConflictReason::KindMismatch,
                                    owner: Some(owner),
                                })
                            } else if key.kind == ObjectKind::MailingList {
                                Resolution::Adopted {
                                    id: found.id.clone(),
                                    reason: AdoptReason::InterruptedList,
                                }
                            } else if intent_holds(now, found.created_at) {
                                Resolution::Created(found.id.clone())
                            } else {
                                Resolution::Conflict(Conflict {
                                    reason: ConflictReason::IntentUnproven,
                                    owner: Some(owner),
                                })
                            }
                        }
                        Some(found) => {
                            let address = self
                                .plan
                                .addresses(entry.subject)
                                .find(|address| {
                                    self.owners
                                        .owner(address.as_str())
                                        .is_some_and(|holder| holder.same(found))
                                })
                                .map_or_else(|| key.key.clone(), |address| address.as_str().into());
                            Resolution::Conflict(Conflict {
                                reason: ConflictReason::AddressTaken(address),
                                owner: Some(owner),
                            })
                        }
                        None => Resolution::taken(key, owner),
                    }
                }
                _ => Resolution::taken(key, owner),
            };
            self.resolve(slot, resolution);
        }
    }
}

impl Resolution {
    fn target(&self) -> Option<(&JmapId, Owned)> {
        match self {
            Resolution::Created(id) => Some((id, Owned::Created)),
            Resolution::Adopted { id, .. } => Some((id, Owned::Adopted)),
            Resolution::Kept { id, owned } => Some((id, *owned)),
            _ => None,
        }
    }

    fn intent_fate(&self) -> Option<IntentFate> {
        match self {
            Resolution::Created(_) | Resolution::Adopted { .. } | Resolution::Kept { .. } => None,
            Resolution::Failed(Failure::Unconfirmed) => Some(IntentFate::Keep),
            Resolution::Conflict(_) | Resolution::Skipped(_) | Resolution::Failed(_) => {
                Some(IntentFate::Clear)
            }
        }
    }

    fn drop_reason(&self) -> Option<DropReason> {
        match self {
            Resolution::Created(_) | Resolution::Adopted { .. } | Resolution::Kept { .. } => None,
            Resolution::Conflict(Conflict {
                reason: ConflictReason::OtherProject,
                ..
            }) => Some(DropReason::OtherProject),
            Resolution::Conflict(_) | Resolution::Failed(Failure::Rejected(_)) => {
                Some(DropReason::Refused)
            }
            Resolution::Skipped(_) | Resolution::Failed(_) => Some(DropReason::Failed),
        }
    }

    fn taken(key: &ProvisionKey, owner: ObjectRef) -> Resolution {
        Resolution::Conflict(Conflict {
            reason: ConflictReason::AddressTaken(key.key.clone()),
            owner: Some(owner),
        })
    }
}

impl From<&Decision> for Resolution {
    fn from(decision: &Decision) -> Resolution {
        match decision {
            Decision::Create => Resolution::Failed(Failure::NotSent),
            Decision::Existing {
                id, owned, fresh, ..
            } => match fresh {
                Fresh::No => Resolution::Kept {
                    id: id.clone(),
                    owned: *owned,
                },
                Fresh::Created => Resolution::Created(id.clone()),
                Fresh::Adopted(reason) => Resolution::Adopted {
                    id: id.clone(),
                    reason: *reason,
                },
            },
            Decision::Conflict(conflict) => Resolution::Conflict(conflict.clone()),
            Decision::Skip(reason) => Resolution::Skipped(*reason),
            Decision::Missing(key) => Resolution::Failed(Failure::MissingDependency(key.clone())),
        }
    }
}

impl Failure {
    fn missing(kind: ObjectKind, key: &str) -> Failure {
        Failure::MissingDependency(ProvisionKey::new(kind, key))
    }
}

impl From<Outcome> for Failure {
    fn from(outcome: Outcome) -> Failure {
        match outcome {
            Outcome::Rejected(error) => Failure::Rejected(error),
            Outcome::TooLarge => Failure::TooLarge,
            Outcome::NotSent => Failure::NotSent,
            Outcome::Created(_) | Outcome::Updated | Outcome::Destroyed | Outcome::Unknown => {
                Failure::Unconfirmed
            }
        }
    }
}

fn pointer(property: &str, key: &str) -> String {
    let mut out = String::with_capacity(property.len() + 1 + key.len());
    out.push_str(property);
    out.push('/');
    for c in key.chars() {
        match c {
            '~' => out.push_str("~0"),
            '/' => out.push_str("~1"),
            c => out.push(c),
        }
    }
    out
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/stalwart/src/provision/apply/tests.rs"]
mod tests;
