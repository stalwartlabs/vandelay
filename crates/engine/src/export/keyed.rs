/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value};

use super::target::{ClientId, TargetJson};
use super::{Exporter, Plan};
use crate::archive::LocalId;
use crate::archive::state::export::{DIGEST_LEN, DigestName, ExportState, RefusalReason};
use crate::error::Error;
use crate::jmap::error::JmapError;
use crate::jmap::request::{SetOutcome, SetRequest};
use crate::jmap::wire::identity::Identity;
use crate::sync::keys::Key32;
use crate::sync::{NotCopied, TypeCounts};
use crate::types::ObjectType;

const ADDRESS_FIELDS: [&str; 2] = ["replyTo", "bcc"];
const SIGNATURE_FIELDS: [&str; 2] = ["textSignature", "htmlSignature"];
const MAX_SIGNATURE_BYTES: usize = 2047;
const IDENTITY: ObjectType = ObjectType::Identity;

#[derive(Clone, Copy, PartialEq, Eq)]
enum NameSync {
    Keep,
    Send,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Round {
    First,
    Final,
}

struct LocalIdentity {
    local: LocalId,
    key: Key32,
    wire: Value,
}

struct Pending {
    key: Key32,
    wire: Value,
    patch: Map<String, Value>,
}

impl Exporter<'_> {
    pub(super) fn reconcile_identities(&self, counts: &mut TypeCounts) -> Result<Plan, Error> {
        let locals = self.identity_locals()?;
        let targets = self.get_all(IDENTITY)?;
        let target_by_key: HashMap<Key32, &Value> = targets
            .iter()
            .map(|t| {
                let json = TargetJson(t);
                let key = Key32::identity(
                    json.text("name").unwrap_or_default(),
                    json.text("email").unwrap_or_default(),
                );
                (key, t)
            })
            .collect();

        let state = self.store.export_state(self.target);
        let mut seen: HashSet<Key32> = HashSet::with_capacity(locals.len());
        let mut unmatched = Vec::new();
        let mut matched = Vec::new();
        let mut pending: HashMap<String, Pending> = HashMap::new();
        for identity in locals {
            if !seen.insert(identity.key) {
                counts.skipped += 1;
                continue;
            }
            match target_by_key.get(&identity.key) {
                Some(target) => {
                    matched.push(identity.local);
                    self.plan_refresh(
                        identity,
                        target,
                        NameSync::Keep,
                        state,
                        &mut pending,
                        counts,
                    )?;
                }
                None => unmatched.push(identity),
            }
        }

        let mut free_targets: HashMap<String, Vec<&Value>> = HashMap::new();
        for (key, target) in &target_by_key {
            if !seen.contains(key) {
                free_targets
                    .entry(IdentityJson(target).lowercase_email())
                    .or_default()
                    .push(target);
            }
        }
        let mut unmatched_per_email: HashMap<String, usize> = HashMap::new();
        for identity in &unmatched {
            *unmatched_per_email
                .entry(IdentityJson(&identity.wire).lowercase_email())
                .or_default() += 1;
        }
        let mut creates = HashMap::new();
        for identity in unmatched {
            let email = IdentityJson(&identity.wire).lowercase_email();
            match free_targets.get(&email).map(Vec::as_slice) {
                Some([target]) if unmatched_per_email.get(&email) == Some(&1) => {
                    matched.push(identity.local);
                    self.plan_refresh(
                        identity,
                        target,
                        NameSync::Send,
                        state,
                        &mut pending,
                        counts,
                    )?;
                }
                _ => {
                    creates.insert(identity.local, identity.wire);
                }
            }
        }

        if !self.is_dry_run() {
            state
                .clear_refusals(IDENTITY, &matched)
                .map_err(Error::partial)?;
        }
        let mut plan = Plan::default();
        self.create_identities(creates, counts, &mut plan)?;
        self.refresh_identities(pending, state, counts)?;
        Ok(plan)
    }

    fn plan_refresh(
        &self,
        identity: LocalIdentity,
        target: &Value,
        names: NameSync,
        state: ExportState<'_>,
        pending: &mut HashMap<String, Pending>,
        counts: &mut TypeCounts,
    ) -> Result<(), Error> {
        let Some(id) = TargetJson(target).id() else {
            counts.skipped += 1;
            return Ok(());
        };
        let digest = IdentityJson(&identity.wire).digest()?;
        let name = DigestName::Identity(identity.key);
        if state.digest(name).map_err(Error::partial)? == Some(digest) {
            counts.skipped += 1;
            return Ok(());
        }
        let patch = IdentityJson(&identity.wire).patch(target, names);
        if patch.is_empty() {
            if !self.is_dry_run() {
                state.set_digest(name, &digest).map_err(Error::partial)?;
            }
            counts.skipped += 1;
            return Ok(());
        }
        if self.is_dry_run() {
            counts.updated += 1;
            return Ok(());
        }
        pending.insert(
            id.to_owned(),
            Pending {
                key: identity.key,
                wire: identity.wire,
                patch,
            },
        );
        Ok(())
    }

    fn create_identities(
        &self,
        mut creates: HashMap<LocalId, Value>,
        counts: &mut TypeCounts,
        plan: &mut Plan,
    ) -> Result<(), Error> {
        if creates.is_empty() {
            return Ok(());
        }
        self.sweep_refusals(IDENTITY)?;
        for round in [Round::First, Round::Final] {
            if creates.is_empty() {
                break;
            }
            let batch = creates
                .iter()
                .map(|(local, wire)| (ClientId::object(*local), wire.clone()))
                .collect();
            let outcome = self.create(IDENTITY, batch)?;
            counts.created += outcome.created.len() as u64;
            let mut retry = HashMap::new();
            for (cid, err) in &outcome.not_created {
                let refused = TargetJson(err).refused_signatures();
                match ClientId::parse(cid).and_then(|local| Some((local, creates.remove(&local)?)))
                {
                    Some((local, mut wire)) if round == Round::First && !refused.is_empty() => {
                        for field in refused {
                            self.drop_signature(&mut wire, field);
                        }
                        retry.insert(local, wire);
                    }
                    Some((local, wire)) if TargetJson(err).not_owned() => {
                        let name = wire["name"].as_str().unwrap_or_default();
                        let email = wire["email"].as_str().unwrap_or_default();
                        let space = if name.is_empty() { "" } else { " " };
                        counts.skipped += 1;
                        plan.not_copied.push(NotCopied::refused(
                            IDENTITY,
                            format!(
                                "Identity {name}{space}<{email}> was not created: the target account does not have this address; add {email} as an alias of the account, then copy the account again"
                            ),
                        ));
                        self.refuse(IDENTITY, local, RefusalReason::NotOwned, &err.to_string())?;
                    }
                    other => {
                        self.options
                            .logger
                            .warn(format_args!("{} {cid} not created: {err}", IDENTITY.noun()));
                        counts.failed += 1;
                        if let Some((local, _)) = other {
                            self.item_failed(IDENTITY, local)?;
                        }
                    }
                }
            }
            creates = retry;
        }
        Ok(())
    }

    fn refresh_identities(
        &self,
        mut pending: HashMap<String, Pending>,
        state: ExportState<'_>,
        counts: &mut TypeCounts,
    ) -> Result<(), Error> {
        for round in [Round::First, Round::Final] {
            if pending.is_empty() {
                break;
            }
            let Some(outcome) = self.send_identity_updates(&pending, counts)? else {
                return Ok(());
            };
            for id in &outcome.updated {
                if let Some(p) = pending.get(id) {
                    counts.updated += 1;
                    state
                        .set_digest(
                            DigestName::Identity(p.key),
                            &IdentityJson(&p.wire).digest()?,
                        )
                        .map_err(Error::partial)?;
                }
            }
            let mut retry = HashMap::new();
            for (id, err) in outcome.not_updated {
                let refused = TargetJson(&err).refused_signatures();
                match pending.remove(&id) {
                    Some(mut p) if round == Round::First && !refused.is_empty() => {
                        for field in refused {
                            self.drop_signature(&mut p.wire, field);
                            p.patch.remove(field);
                        }
                        retry.insert(id, p);
                    }
                    _ => {
                        self.options
                            .logger
                            .warn(format_args!("{} {id} not updated: {err}", IDENTITY.noun()));
                        counts.failed += 1;
                    }
                }
            }
            pending = retry;
        }
        Ok(())
    }

    fn send_identity_updates(
        &self,
        pending: &HashMap<String, Pending>,
        counts: &mut TypeCounts,
    ) -> Result<Option<SetOutcome>, Error> {
        let update: Map<String, Value> = pending
            .iter()
            .map(|(id, p)| (id.clone(), Value::Object(p.patch.clone())))
            .collect();
        match self.set(
            IDENTITY.jmap_name(),
            SetRequest {
                update: Some(Value::Object(update)),
                ..Default::default()
            },
        ) {
            Ok(outcome) => Ok(Some(outcome)),
            Err(
                e @ (JmapError::Cancelled(_)
                | JmapError::Auth(_)
                | JmapError::Connect(_)
                | JmapError::Sqlite(_)),
            ) => Err(e.into()),
            Err(e) => {
                self.options
                    .logger
                    .warn(format_args!("identities not updated: {e}"));
                counts.failed += pending.len() as u64;
                Ok(None)
            }
        }
    }

    fn drop_signature(&self, wire: &mut Value, field: &'static str) {
        let Some(removed) = wire.as_object_mut().and_then(|o| o.remove(field)) else {
            return;
        };
        self.options.logger.warn(format_args!(
            "identity {} <{}>: {field} of {} bytes is refused by the target and is not migrated",
            wire["name"].as_str().unwrap_or_default(),
            wire["email"].as_str().unwrap_or_default(),
            removed.as_str().map_or(0, str::len),
        ));
    }

    fn identity_locals(&self) -> Result<Vec<LocalIdentity>, Error> {
        let mut stmt = self
            .store
            .connection()
            .prepare(Identity::SELECT)
            .map_err(Error::partial)?;
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get::<_, LocalId>(0)?, Identity::from_row(row)))
            })
            .map_err(Error::partial)?;
        let rows: Vec<_> = rows.collect::<Result<_, _>>().map_err(Error::partial)?;
        let mut out = Vec::with_capacity(rows.len());
        for (local, wire) in rows {
            let wire = wire?;
            let key = Key32::identity(&wire.name, &wire.email);
            for (field, signature) in SIGNATURE_FIELDS
                .into_iter()
                .zip([&wire.text_signature, &wire.html_signature])
                .filter(|(_, s)| s.len() > MAX_SIGNATURE_BYTES)
            {
                self.options.logger.warn(format_args!(
                    "identity {} <{}>: {field} of {} bytes is over the target limit of {MAX_SIGNATURE_BYTES} bytes and is not migrated",
                    wire.name,
                    wire.email,
                    signature.len(),
                ));
            }
            let mut json = serde_json::to_value(&wire).map_err(Error::partial)?;
            if let Some(object) = json.as_object_mut() {
                object.retain(|field, value| {
                    !SIGNATURE_FIELDS.contains(&field.as_str())
                        || value
                            .as_str()
                            .is_none_or(|s| s.len() <= MAX_SIGNATURE_BYTES)
                });
            }
            out.push(LocalIdentity {
                local,
                key,
                wire: json,
            });
        }
        Ok(out)
    }
}

impl TargetJson<'_> {
    fn not_owned(self) -> bool {
        hashify::fnc_map!(self.error_type().unwrap_or_default().as_bytes(),
            "forbiddenFrom" => true,
            "invalidProperties" => matches!(
                self.0["properties"].as_array().map(Vec::as_slice),
                Some([p]) if p.as_str() == Some("email")
            ),
            _ => false,
        )
    }

    fn refused_signatures(self) -> Vec<&'static str> {
        let Some(properties) = self.0["properties"].as_array() else {
            return Vec::new();
        };
        SIGNATURE_FIELDS
            .into_iter()
            .filter(|field| properties.iter().any(|p| p.as_str() == Some(field)))
            .collect()
    }
}

#[derive(Clone, Copy)]
struct IdentityJson<'v>(&'v Value);

impl IdentityJson<'_> {
    fn lowercase_email(self) -> String {
        self.0["email"].as_str().unwrap_or_default().to_lowercase()
    }

    fn digest(self) -> Result<[u8; DIGEST_LEN], Error> {
        let mut hasher = blake3::Hasher::new();
        for field in ADDRESS_FIELDS.into_iter().chain(SIGNATURE_FIELDS) {
            serde_json::to_writer(&mut hasher, &self.0.get(field)).map_err(Error::partial)?;
            hasher.update(b"\x1f");
        }
        Ok(*hasher.finalize().as_bytes())
    }

    fn patch(self, target: &Value, names: NameSync) -> Map<String, Value> {
        let local = self.0;
        let name =
            (names == NameSync::Send).then(|| ("name", local.get("name").unwrap_or(&Value::Null)));
        let addresses = ADDRESS_FIELDS
            .into_iter()
            .map(|field| (field, local.get(field).unwrap_or(&Value::Null)));
        let signatures = SIGNATURE_FIELDS
            .into_iter()
            .filter_map(|field| Some((field, local.get(field)?)));
        name.into_iter()
            .chain(addresses)
            .chain(signatures)
            .filter(|(field, wanted)| target.get(field).unwrap_or(&Value::Null) != *wanted)
            .map(|(field, wanted)| (field.to_owned(), wanted.clone()))
            .collect()
    }
}
