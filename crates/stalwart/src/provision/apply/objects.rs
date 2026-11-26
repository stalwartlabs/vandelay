/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::HashSet;
use std::fmt::Write;

use serde_json::{Map, Value, json};
use smallvec::SmallVec;

use super::{Patch, Run, pointer};
use crate::provision::desired::{
    AccountSpec, CredentialPlan, EmailAddress, ListSpec, LoginPlan, RoleSpec,
};
use crate::provision::index::{Detail, IndexedPrincipal};
use crate::provision::plan::{Decision, GroupSlot, Subject};
use crate::provision::{DroppedAlias, Failure, ObjectKind, Owned, PROJECT_TAG};
use crate::secret::{ClearPassword, SourceCredential};
use crate::wire::account::{Account, Credential, Group, Permissions, Resource, Roles, User};
use crate::wire::dkim::DkimSignature;
use crate::wire::domain::Domain;
use crate::wire::mailing_list::MailingList;
use crate::wire::{JmapId, List, Set};

impl Run<'_, '_> {
    pub(super) fn domains(&mut self) {
        let plan = self.plan;
        let project = plan.policy.project_id;
        let mut creates = Vec::new();
        let mut updates = Vec::new();
        for (slot, entry) in plan.entries.iter().enumerate() {
            let Subject::Domain(index) = entry.subject else {
                continue;
            };
            let Some(spec) = plan.desired.domains.get(index) else {
                continue;
            };
            let catch_all = plan.catch_all.get(spec.name.as_str()).copied();
            match &entry.decision {
                Decision::Create => {
                    let mut description = String::with_capacity(PROJECT_TAG.len() + project.len());
                    description.push_str(PROJECT_TAG);
                    description.push_str(project);
                    creates.push((
                        slot,
                        Domain {
                            id: None,
                            name: spec.name.as_str().into(),
                            aliases: Set(spec.aliases.iter().map(|a| a.as_str().into()).collect()),
                            description: Some(description.into()),
                            catch_all_address: catch_all.map(|a| a.as_str().into()),
                            dkim_management: Some(spec.dkim),
                            allow_relaying: None,
                            created_at: None,
                        },
                    ));
                }
                Decision::Existing { .. } => {
                    let Some((id, owned)) = self.target(slot) else {
                        continue;
                    };
                    let id = id.clone();
                    let Some(found) = plan.index.domain_by_id(&id) else {
                        continue;
                    };
                    let mut value = Map::new();
                    for alias in &spec.aliases {
                        if !found.aliases.iter().any(|known| **known == *alias.as_str()) {
                            value.insert(pointer("aliases", alias.as_str()), Value::Bool(true));
                        }
                    }
                    if let Some(address) = catch_all
                        && match found.catch_all.as_deref() {
                            None => true,
                            Some(current) => owned == Owned::Created && current != address.as_str(),
                        }
                    {
                        value.insert("catchAllAddress".into(), json!(address.as_str()));
                    }
                    if !value.is_empty() {
                        updates.push(Patch { slot, id, value });
                    }
                }
                _ => {}
            }
        }
        self.send(creates, updates);
        for (slot, entry) in plan.entries.iter().enumerate() {
            let Subject::Domain(_) = entry.subject else {
                continue;
            };
            if let Some((id, _)) = self.target(slot) {
                let id = id.clone();
                self.owners.add_domain(id.clone(), &entry.key.key);
                self.domain_ids.insert(&entry.key.key, id);
            } else if let Some(reason) = self
                .applied
                .get(slot)
                .and_then(|applied| applied.resolution.drop_reason())
            {
                self.unusable.insert(&entry.key.key, reason);
            }
        }
    }

    pub(super) fn dkim(&mut self) {
        let plan = self.plan;
        let mut creates = Vec::new();
        for (slot, entry) in plan.entries.iter().enumerate() {
            let Subject::Dkim(index) = entry.subject else {
                continue;
            };
            let (Decision::Create, Some(spec)) = (&entry.decision, plan.desired.dkim.get(index))
            else {
                continue;
            };
            match self.domain_id(&spec.domain) {
                Ok(domain_id) => creates.push((
                    slot,
                    DkimSignature {
                        id: None,
                        algorithm: spec.algorithm,
                        domain_id,
                        selector: spec.selector.clone(),
                        private_key: Some(spec.private_key.clone()),
                        public_key: None,
                        created_at: None,
                    },
                )),
                Err(failure) => self.fail(slot, failure),
            }
        }
        self.send(creates, Vec::new());
    }

    pub(super) fn groups(&mut self) {
        let plan = self.plan;
        let mut creates = Vec::new();
        let mut updates = Vec::new();
        let mut dropped = Vec::new();
        for (slot, entry) in plan.entries.iter().enumerate() {
            let Subject::Group(index) = entry.subject else {
                continue;
            };
            let Some(spec) = plan.desired.groups.get(index) else {
                continue;
            };
            let spec = &spec.principal;
            let result = match entry.decision {
                Decision::Create => self
                    .principal(slot, spec, &mut dropped)
                    .map(|principal| creates.push((slot, Account::Group(Group { principal })))),
                Decision::Existing { .. } => self.update(
                    slot,
                    |run, found, owned, patch| {
                        run.principal_patch(slot, spec, found, owned, patch, &mut dropped)
                    },
                    &mut updates,
                ),
                _ => Ok(()),
            };
            if let Err(failure) = result {
                self.fail(slot, failure);
            }
        }
        self.dropped.append(&mut dropped);
        self.send(creates, updates);
        for (slot, entry) in plan.entries.iter().enumerate() {
            if let Subject::Group(_) = entry.subject {
                self.register(slot, &entry.key.key);
            }
        }
    }

    pub(super) fn lists(&mut self) {
        let plan = self.plan;
        let mut creates = Vec::new();
        let mut updates = Vec::new();
        let mut dropped = Vec::new();
        for (slot, entry) in plan.entries.iter().enumerate() {
            let Subject::List(index) = entry.subject else {
                continue;
            };
            let Some(spec) = plan.desired.lists.get(index) else {
                continue;
            };
            let result = match entry.decision {
                Decision::Create => self
                    .list(slot, spec, &mut dropped)
                    .map(|list| creates.push((slot, list))),
                Decision::Existing { .. } => self.update(
                    slot,
                    |run, found, owned, patch| {
                        if owned == Owned::Created
                            && let Some(display) = spec.display.as_deref()
                            && found.description.as_deref() != Some(display)
                        {
                            patch.insert("description".into(), json!(display));
                        }
                        if let Detail::List { recipients } = &found.detail {
                            let known: HashSet<&str> = recipients.iter().map(|r| &**r).collect();
                            for recipient in &spec.recipients {
                                if !known.contains(recipient.as_str()) {
                                    patch.insert(
                                        pointer("recipients", recipient.as_str()),
                                        Value::Bool(true),
                                    );
                                }
                            }
                        }
                        run.alias_patch(
                            slot,
                            &spec.address,
                            &spec.aliases,
                            found,
                            patch,
                            &mut dropped,
                        )
                    },
                    &mut updates,
                ),
                _ => Ok(()),
            };
            if let Err(failure) = result {
                self.fail(slot, failure);
            }
        }
        self.dropped.append(&mut dropped);
        self.send(creates, updates);
    }

    fn list(
        &self,
        slot: usize,
        spec: &ListSpec,
        dropped: &mut Vec<(usize, DroppedAlias)>,
    ) -> Result<MailingList, Failure> {
        let aliases = self.aliases(slot, &spec.aliases, dropped)?;
        Ok(MailingList {
            id: None,
            name: spec.address.local().into(),
            domain_id: self.domain_id(spec.address.domain())?,
            description: spec.display.clone(),
            aliases: List(aliases),
            recipients: Set(spec.recipients.iter().map(|r| r.as_str().into()).collect()),
            email_address: None,
        })
    }

    fn update(
        &self,
        slot: usize,
        build: impl FnOnce(
            &Self,
            &IndexedPrincipal,
            Owned,
            &mut Map<String, Value>,
        ) -> Result<(), Failure>,
        updates: &mut Vec<Patch>,
    ) -> Result<(), Failure> {
        let Some((id, owned, found)) = self.existing(slot) else {
            return Ok(());
        };
        let mut value = Map::new();
        build(self, found, owned, &mut value)?;
        if !value.is_empty() {
            updates.push(Patch { slot, id, value });
        }
        Ok(())
    }

    fn group_ids(&self, address: &str, explicit: &[EmailAddress]) -> SmallVec<[JmapId; 4]> {
        let plan = self.plan;
        let via_members = plan
            .memberships
            .get(address)
            .into_iter()
            .flatten()
            .filter_map(|&group| match group {
                GroupSlot::Planned(slot) => {
                    plan.desired.groups.get(slot).map(|g| &g.principal.address)
                }
                GroupSlot::Reference(slot) => plan.desired.group_refs.get(slot).map(|g| &g.address),
            });
        let mut ids: SmallVec<[JmapId; 4]> = SmallVec::new();
        for group in explicit.iter().chain(via_members) {
            if let Some(id) = self.provisioned_id(ObjectKind::Group, group.as_str())
                && !ids.contains(&id)
            {
                ids.push(id);
            }
        }
        ids
    }

    pub(super) fn accounts(&mut self, secret: &mut impl FnMut(&str) -> Option<ClearPassword>) {
        let plan = self.plan;
        let mut creates = Vec::new();
        let mut updates = Vec::new();
        let mut dropped = Vec::new();
        for (slot, entry) in plan.entries.iter().enumerate() {
            let result = match entry.subject {
                Subject::Account(index) => {
                    let Some(spec) = plan.desired.accounts.get(index) else {
                        continue;
                    };
                    let groups = self.group_ids(spec.principal.address.as_str(), &spec.groups);
                    match entry.decision {
                        Decision::Create => self
                            .user(slot, spec, groups, secret, &mut dropped)
                            .map(|user| creates.push((slot, Account::User(user)))),
                        Decision::Existing { .. } => self.update(
                            slot,
                            |run, found, owned, patch| {
                                found.group_patch(&groups, patch);
                                if owned == Owned::Created {
                                    found.credential_patch(spec, patch);
                                    found.login_patch(spec.login, patch);
                                }
                                run.principal_patch(
                                    slot,
                                    &spec.principal,
                                    found,
                                    owned,
                                    patch,
                                    &mut dropped,
                                )
                            },
                            &mut updates,
                        ),
                        _ => Ok(()),
                    }
                }
                Subject::Member(index) => {
                    let Some(address) = plan.members.get(index) else {
                        continue;
                    };
                    let groups = self.group_ids(address.as_str(), &[]);
                    self.update(
                        slot,
                        |_, found, _, patch| {
                            found.group_patch(&groups, patch);
                            Ok(())
                        },
                        &mut updates,
                    )
                }
                _ => continue,
            };
            if let Err(failure) = result {
                self.fail(slot, failure);
            }
        }
        self.dropped.append(&mut dropped);
        self.send(creates, updates);
        for (slot, entry) in plan.entries.iter().enumerate() {
            if let Subject::Account(_) = entry.subject {
                self.register(slot, &entry.key.key);
            }
        }
    }

    fn user(
        &self,
        slot: usize,
        spec: &AccountSpec,
        groups: SmallVec<[JmapId; 4]>,
        secret: &mut impl FnMut(&str) -> Option<ClearPassword>,
        dropped: &mut Vec<(usize, DroppedAlias)>,
    ) -> Result<User, Failure> {
        let credential = match &spec.credential {
            CredentialPlan::Carry(SourceCredential::Hash(hash)) => {
                Some(Credential::Hash(hash.clone()))
            }
            CredentialPlan::Carry(SourceCredential::Cleartext(password)) => {
                Some(Credential::Clear(password.clone()))
            }
            CredentialPlan::Temporary {
                vault_key,
                force_change,
            } => {
                let password = secret(vault_key).ok_or(Failure::MissingSecret)?;
                Some(if *force_change {
                    Credential::MustChange(password)
                } else {
                    Credential::Clear(password)
                })
            }
            CredentialPlan::External | CredentialPlan::Settled => None,
        };
        let mut permissions = Permissions::Inherit;
        permissions.set_login(spec.login.login());
        Ok(User {
            principal: self.principal(slot, &spec.principal, dropped)?,
            credentials: List(credential.into_iter().collect()),
            member_group_ids: Set(groups.into_vec()),
            roles: match &spec.role {
                RoleSpec::Default => None,
                RoleSpec::Admin => Some(Roles::Admin),
                RoleSpec::Custom(ids) => Some(Roles::Custom {
                    role_ids: Set(ids.clone()),
                }),
            },
            permissions,
        })
    }

    pub(super) fn resources(&mut self) {
        let plan = self.plan;
        let mut creates = Vec::new();
        let mut updates = Vec::new();
        let mut dropped = Vec::new();
        for (slot, entry) in plan.entries.iter().enumerate() {
            let Subject::Resource(index) = entry.subject else {
                continue;
            };
            let Some(spec) = plan.desired.resources.get(index) else {
                continue;
            };
            let delegates: SmallVec<[JmapId; 4]> = spec
                .delegates
                .iter()
                .filter_map(|d| self.provisioned_id(ObjectKind::User, d.as_str()))
                .collect();
            let result = match entry.decision {
                Decision::Create => {
                    self.principal(slot, &spec.principal, &mut dropped)
                        .map(|principal| {
                            creates.push((
                                slot,
                                Account::Resource(Resource {
                                    principal,
                                    kind: Some(spec.kind),
                                    capacity: spec.capacity,
                                    location: spec.location.clone(),
                                    booking: spec.booking,
                                    delegate_ids: Set(delegates.into_vec()),
                                }),
                            ));
                        })
                }
                Decision::Existing { .. } => self.update(
                    slot,
                    |run, found, owned, patch| {
                        if owned == Owned::Created
                            && let Detail::Resource { delegate_ids } = &found.detail
                        {
                            for id in &delegates {
                                if !delegate_ids.contains(id) {
                                    patch.insert(pointer("delegateIds", &id.0), Value::Bool(true));
                                }
                            }
                        }
                        run.principal_patch(
                            slot,
                            &spec.principal,
                            found,
                            owned,
                            patch,
                            &mut dropped,
                        )
                    },
                    &mut updates,
                ),
                _ => Ok(()),
            };
            if let Err(failure) = result {
                self.fail(slot, failure);
            }
        }
        self.dropped.append(&mut dropped);
        self.send(creates, updates);
    }
}

impl IndexedPrincipal {
    fn group_patch(&self, groups: &[JmapId], patch: &mut Map<String, Value>) {
        if let Detail::User {
            member_group_ids, ..
        } = &self.detail
        {
            for id in groups {
                if !member_group_ids.contains(id) {
                    patch.insert(pointer("memberGroupIds", &id.0), Value::Bool(true));
                }
            }
        }
    }

    fn credential_patch(&self, spec: &AccountSpec, patch: &mut Map<String, Value>) {
        let secret = match &spec.credential {
            CredentialPlan::Carry(SourceCredential::Hash(hash)) => hash.as_str(),
            CredentialPlan::Carry(SourceCredential::Cleartext(password)) => password.as_str(),
            CredentialPlan::Temporary { .. }
            | CredentialPlan::External
            | CredentialPlan::Settled => {
                return;
            }
        };
        let Detail::User {
            password,
            next_credential,
            ..
        } = &self.detail
        else {
            return;
        };
        let mut path = String::with_capacity(24);
        match password {
            Some(slot) => {
                let _ = write!(path, "credentials/{slot}/secret");
                patch.insert(path, json!(secret));
            }
            None => {
                let _ = write!(path, "credentials/{next_credential}");
                patch.insert(path, json!({ "@type": "Password", "secret": secret }));
            }
        }
    }

    fn login_patch(&self, login: LoginPlan, patch: &mut Map<String, Value>) {
        let LoginPlan::Mirror(login) = login else {
            return;
        };
        let Detail::User { permissions, .. } = &self.detail else {
            return;
        };
        if permissions.login() == login {
            return;
        }
        let mut permissions = permissions.clone();
        permissions.set_login(login);
        patch.insert("permissions".into(), json!(permissions));
    }
}
