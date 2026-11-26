/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::HashMap;
use std::mem;

use serde_json::{Map, Value, json};

use super::mark::SET_TOO_LARGE;
use super::target::{ClientId, Maps, TargetJson};
use super::{Exporter, Plan};
use crate::archive::LocalId;
use crate::archive::state::export::{DIGEST_LEN, DigestName, RefusalReason};
use crate::error::Error;
use crate::jmap::error::JmapError;
use crate::jmap::request::SetRequest;
use crate::logging::Initial;
use crate::sync::TypeCounts;
use crate::types::ObjectType;

mod shape;

use shape::{JUNK, RuleError, RuleShape, TRASH};

const MAIL_RULE: ObjectType = ObjectType::MailRule;
const NAME: &str = "name";
const DUPLICATE_NAME: &str = "duplicateName";
const ROLE: &str = "role";

enum TargetRule<'t> {
    Unique(&'t str),
    Ambiguous,
}

struct Prepared<'l> {
    local: LocalId,
    name: &'l str,
    wire: Value,
    digest: [u8; DIGEST_LEN],
}

impl Exporter<'_> {
    pub(super) fn reconcile_mail_rules(
        &self,
        maps: &Maps,
        counts: &mut TypeCounts,
    ) -> Result<Plan, Error> {
        let locals = self.store.mail_rules().all().map_err(Error::partial)?;
        let targets = match self.get_all(MAIL_RULE) {
            Ok(list) => list,
            Err(JmapError::UnknownMethod) => {
                self.options.logger.warn(format_args!(
                    "the target does not support {}; skipping them",
                    Initial::Lower(MAIL_RULE.label())
                ));
                if let Some(collector) = self.collector {
                    collector.unsupported(MAIL_RULE);
                }
                return Ok(Plan::default());
            }
            Err(e) => return Err(e.into()),
        };
        let mut by_name: HashMap<&str, TargetRule<'_>> = HashMap::with_capacity(targets.len());
        for target in &targets {
            let json = TargetJson(target);
            if let (Some(name), Some(id)) = (json.text(NAME), json.id()) {
                by_name
                    .entry(name)
                    .and_modify(|rule| *rule = TargetRule::Ambiguous)
                    .or_insert(TargetRule::Unique(id));
            }
        }

        let state = self.store.export_state(self.target);
        let mut first: HashMap<&str, LocalId> = HashMap::with_capacity(locals.len());
        for stored in &locals {
            first
                .entry(stored.name.as_str())
                .and_modify(|local| *local = (*local).min(stored.id))
                .or_insert(stored.id);
        }
        let mut refused = self.refused(MAIL_RULE)?;
        let mailboxes = self.store.mailboxes();
        let mut shape = RuleShape::new(
            maps,
            mailboxes.with_role(TRASH).map_err(Error::partial)?,
            mailboxes.with_role(JUNK).map_err(Error::partial)?,
            |role: &'static str| {
                let filter = json!({ ROLE: role });
                match self
                    .account
                    .query_all_ids_filtered(ObjectType::Mailbox.jmap_name(), Some(&filter))
                {
                    Ok(ids) => Ok(ids.into_iter().next().map(|id| id.0)),
                    Err(e) => Err(match Error::from(e) {
                        Error::Partial(message) => Error::Partial(format!(
                            "looking up the target's {role} mailbox failed: {message}"
                        )),
                        aborts => aborts,
                    }),
                }
            },
        );
        let mut creates = Vec::new();
        let mut updates: HashMap<&str, Prepared<'_>> = HashMap::new();
        for stored in &locals {
            let name = stored.name.as_str();
            if first.get(name) != Some(&stored.id) {
                self.options.logger.warn(format_args!(
                    "{} \"{name}\" appears more than once in the archive; only the one with the lowest local id is exported",
                    MAIL_RULE.noun()
                ));
                counts.skipped += 1;
                self.refuse(
                    MAIL_RULE,
                    stored.id,
                    RefusalReason::ArchiveDefect,
                    &format!("{DUPLICATE_NAME} {name}"),
                )?;
                continue;
            }
            self.forget_refusal(MAIL_RULE, stored.id, &mut refused)?;
            let wire = match shape.wire(stored) {
                Ok(wire) => wire,
                Err(RuleError::Target(e)) => return Err(e),
                Err(e) => {
                    self.options.logger.warn(format_args!(
                        "{} \"{name}\" not exported: {e}",
                        MAIL_RULE.noun()
                    ));
                    counts.failed += 1;
                    self.item_failed(MAIL_RULE, stored.id)?;
                    continue;
                }
            };
            let digest =
                *blake3::hash(&serde_json::to_vec(&wire).map_err(Error::partial)?).as_bytes();
            let prepared = Prepared {
                local: stored.id,
                name,
                wire,
                digest,
            };
            match by_name.get(name) {
                None => creates.push(prepared),
                Some(TargetRule::Ambiguous) => {
                    self.options.logger.warn(format_args!(
                        "the target holds several {} named \"{name}\"; none is updated",
                        Initial::Lower(MAIL_RULE.label())
                    ));
                    counts.failed += 1;
                }
                Some(TargetRule::Unique(id)) => {
                    if state
                        .digest(DigestName::MailRule(name))
                        .map_err(Error::partial)?
                        == Some(digest)
                    {
                        counts.skipped += 1;
                    } else {
                        updates.insert(id, prepared);
                    }
                }
            }
        }

        let mut plan = Plan::default();
        for target in &targets {
            let json = TargetJson(target);
            if let (Some(name), Some(id)) = (json.text(NAME), json.id())
                && !first.contains_key(name)
                && matches!(by_name.get(name), Some(TargetRule::Unique(_)))
            {
                plan.prune_candidates.push(id.to_owned());
                plan.rule_names.insert(id.to_owned(), name.to_owned());
            }
        }
        plan.prune_candidates.sort_unstable();

        self.create_mail_rules(creates, counts)?;
        self.update_mail_rules(updates, counts)?;
        Ok(plan)
    }

    fn create_mail_rules(
        &self,
        creates: Vec<Prepared<'_>>,
        counts: &mut TypeCounts,
    ) -> Result<(), Error> {
        if creates.is_empty() {
            return Ok(());
        }
        let mut batch = Vec::with_capacity(creates.len());
        let mut pending = HashMap::with_capacity(creates.len());
        for prepared in creates {
            let cid = ClientId::object(prepared.local);
            pending.insert(cid.as_str().to_owned(), (prepared.name, prepared.digest));
            batch.push((cid, prepared.wire));
        }
        let outcome = self.create(MAIL_RULE, batch)?;
        let state = self.store.export_state(self.target);
        for (cid, _) in &outcome.created {
            let Some((name, digest)) = pending.get(cid.as_str()) else {
                continue;
            };
            counts.created += 1;
            if !self.is_dry_run() {
                state
                    .set_digest(DigestName::MailRule(name), digest)
                    .map_err(Error::partial)?;
            }
        }
        for (cid, err) in &outcome.not_created {
            self.options.logger.warn(format_args!(
                "{} {cid} not created: {err}",
                MAIL_RULE.noun()
            ));
            match ClientId::parse(cid) {
                Some(local) if TargetJson(err).error_type() == Some(SET_TOO_LARGE) => {
                    counts.skipped += 1;
                    self.refuse(MAIL_RULE, local, RefusalReason::OverSize, &err.to_string())?;
                }
                Some(local) => {
                    counts.failed += 1;
                    self.item_failed(MAIL_RULE, local)?;
                }
                None => counts.failed += 1,
            }
        }
        Ok(())
    }

    fn update_mail_rules(
        &self,
        mut updates: HashMap<&str, Prepared<'_>>,
        counts: &mut TypeCounts,
    ) -> Result<(), Error> {
        if updates.is_empty() {
            return Ok(());
        }
        if self.is_dry_run() {
            counts.updated += updates.len() as u64;
            return Ok(());
        }
        let update: Map<String, Value> = updates
            .iter_mut()
            .map(|(id, prepared)| ((*id).to_owned(), mem::take(&mut prepared.wire)))
            .collect();
        let outcome = self.set(
            MAIL_RULE.jmap_name(),
            SetRequest {
                update: Some(Value::Object(update)),
                ..Default::default()
            },
        )?;
        let state = self.store.export_state(self.target);
        for id in &outcome.updated {
            let Some(prepared) = updates.get(id.as_str()) else {
                continue;
            };
            counts.updated += 1;
            state
                .set_digest(DigestName::MailRule(prepared.name), &prepared.digest)
                .map_err(Error::partial)?;
        }
        for (id, err) in &outcome.not_updated {
            self.options
                .logger
                .warn(format_args!("{} {id} not updated: {err}", MAIL_RULE.noun()));
            counts.failed += 1;
        }
        Ok(())
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/export/mail_rule/tests.rs"]
mod tests;
