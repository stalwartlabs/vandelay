/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use serde::Deserialize;
use serde_json::Value;

use super::blobs::{BlobRef, StoredBlobs};
use super::tree::TreeOrder;
use super::{JmapImporter, Listing};
use crate::archive::ids::jmap::CardUidHolder;
use crate::archive::rows::Write;
use crate::archive::{BlobId, LocalId, Store};
use crate::error::Error;
use crate::import::Upserted;
use crate::jmap::error::JmapError;
use crate::jmap::session::Lane;
use crate::jmap::wire::JmapId;
use crate::jmap::wire::address_book::AddressBook;
use crate::jmap::wire::calendar::Calendar;
use crate::jmap::wire::calendar_event::CalendarEvent;
use crate::jmap::wire::common::Lenient;
use crate::jmap::wire::contact_card::ContactCard;
use crate::jmap::wire::email::Email;
use crate::jmap::wire::file_node::{FileNode, FileProps, NodeKind};
use crate::jmap::wire::identity::Identity;
use crate::jmap::wire::mailbox::Mailbox;
use crate::jmap::wire::participant_identity::ParticipantIdentity;
use crate::jmap::wire::sieve_script::SieveScript;
use crate::logging::{Initial, Phase};
use crate::sync::TypeCounts;
use crate::sync::calcard::SyntheticUid;
use crate::sync::diff::IdDiff;
use crate::sync::pool::Pool;
use crate::sync::vanish::{Children, OnRowError, VanishedSweep};
use crate::types::ObjectType;

const WRITE_BATCH: usize = 200;
const MAIL_RULES_NOT_IMPORTED: &str = "mail rules are not imported over JMAP";

type Fetched = (u64, Result<Vec<Value>, JmapError>);

#[derive(Clone, Copy, PartialEq, Eq)]
enum FetchPhase {
    Sent,
    Pending,
}

enum Cursor {
    Stored(String),
    Fresh(Option<String>),
}

impl FileNode {
    fn file_blob(&self, blobs: &StoredBlobs) -> Result<Option<BlobId>, JmapError> {
        match &self.kind {
            NodeKind::File(FileProps {
                blob_id: Some(b), ..
            }) => Ok(Some(blobs.get(&b.0, "file")?.local_id)),
            _ => Ok(None),
        }
    }
}

impl JmapImporter<'_> {
    pub(super) fn reconcile(&self, ty: ObjectType, counts: &mut TypeCounts) -> Result<(), Error> {
        let ids = self.store.jmap_ids(self.source);
        let local = ids.all(ty).map_err(Error::partial)?;
        let listing = Listing::fetch(self.account, ty)?;
        let diff = IdDiff::compute(listing.ids, &local);

        let stored = self
            .store
            .jmap_state(self.source)
            .get(ty)
            .map_err(Error::partial)?;
        let cursor = match stored {
            Some(since) if ty.supports_changes() => Cursor::Stored(since),
            _ if !ty.supports_changes() => Cursor::Fresh(None),
            _ if ty.is_queryless() => Cursor::Fresh(listing.state),
            None => Cursor::Fresh(self.account.state(ty.jmap_name())?),
            Some(_) => Cursor::Fresh(None),
        };

        let mut after_sweep = Vec::new();
        if !diff.new.is_empty() {
            self.options.logger.phase(ty.into(), Phase::Fetching);
            let objects = match listing.preloaded {
                Some(list) => {
                    let want: HashSet<&str> = diff.new.iter().map(String::as_str).collect();
                    list.into_iter()
                        .filter(|v| {
                            v.get("id")
                                .and_then(Value::as_str)
                                .is_some_and(|s| want.contains(s))
                        })
                        .collect()
                }
                None => {
                    let new: Vec<&str> = diff.new.iter().map(String::as_str).collect();
                    self.fetch(ty, &new, ty.get_props(), counts)
                }
            };
            let (objects, held) = self.held_by_vanished(ty, objects, &diff.vanished)?;
            after_sweep = held;
            self.insert_objects(ty, objects, &local, counts)?;
        }

        self.delete_vanished(ty, &diff.vanished)?;
        counts.deleted += diff.vanished.len() as u64;
        if !after_sweep.is_empty() {
            self.insert_objects(ty, after_sweep, &local, counts)?;
        }

        let phase = if diff.new.is_empty() {
            FetchPhase::Pending
        } else {
            FetchPhase::Sent
        };
        self.reconcile_updates(ty, &diff.present, cursor, phase, counts)?;

        self.options.logger.info(format_args!(
            "  {}: {} fetched, {} deleted, {} skipped, {} failed",
            ty.label(),
            counts.fetched,
            counts.deleted,
            counts.skipped,
            counts.failed
        ));
        Ok(())
    }

    fn fetch(
        &self,
        ty: ObjectType,
        ids: &[&str],
        props: Option<&'static [&'static str]>,
        counts: &mut TypeCounts,
    ) -> Vec<Value> {
        let chunk =
            usize::try_from(self.account.limits().max_objects_in_get.max(1)).unwrap_or(usize::MAX);
        let workers = self.account.limits().workers(self.threads, Lane::Api);
        let account = Arc::clone(self.account);
        let pool: Pool<Vec<JmapId>, Fetched> = Pool::new(
            workers,
            self.account.client().cancel(),
            move |ids: Vec<JmapId>| {
                let requested = ids.len() as u64;
                let got = account
                    .get::<Value>(ty.jmap_name(), &ids, props)
                    .map(|r| r.list);
                (requested, got)
            },
        );

        let mut batches = 0u64;
        for part in ids.chunks(chunk) {
            pool.submit(part.iter().map(|id| JmapId((*id).to_owned())).collect());
            batches += 1;
        }

        let mut out = Vec::with_capacity(ids.len());
        let mut done = 0u64;
        for (requested, result) in pool.finish() {
            match result {
                Ok(list) => out.extend(list),
                Err(JmapError::Cancelled(_)) => {}
                Err(e) => {
                    self.options
                        .logger
                        .warn(format_args!("{}/get chunk failed: {e}", ty.jmap_name()));
                    counts.failed += requested;
                }
            }
            done += 1;
        }
        self.options.logger.progress(format_args!(
            "  {}: {done} / {batches} chunks fetched",
            ty.label()
        ));
        out
    }

    fn insert_objects(
        &self,
        ty: ObjectType,
        objects: Vec<Value>,
        known: &HashMap<String, LocalId>,
        counts: &mut TypeCounts,
    ) -> Result<(), Error> {
        let (ordered, warnings) = TreeOrder::of_objects(ty, &objects, |p| known.contains_key(p));
        for w in &warnings {
            self.options.logger.warn(format_args!("{w}"));
        }
        self.options
            .logger
            .progress_start(ty.into(), Some(ordered.len() as u64));

        for batch in ordered.chunks(WRITE_BATCH) {
            let refs = BlobRef::collect(ty, batch.iter().filter_map(|&i| objects.get(i)));
            if !refs.is_empty() {
                self.options.cancel.check()?;
            }
            let blobs = self.download_blobs(ty, refs)?;
            let drained = !self.options.cancel.is_running();
            let tx = self.store.begin().map_err(Error::partial)?;
            let store = tx.store();
            let mut stored = TypeCounts::default();
            for obj in batch.iter().filter_map(|&i| objects.get(i)) {
                if drained && !blobs.holds_all(ty, obj) {
                    continue;
                }
                let Some(jmap_id) = obj.get("id").and_then(Value::as_str) else {
                    counts.failed += 1;
                    continue;
                };
                match self.insert_one(store, ty, jmap_id, obj, &blobs) {
                    Ok(local_id) => {
                        store
                            .jmap_ids(self.source)
                            .insert(ty, jmap_id, local_id)
                            .map_err(Error::partial)?;
                        Upserted::Created.count(&mut stored);
                    }
                    Err(e) => {
                        self.options
                            .logger
                            .warn(format_args!("{} {jmap_id} skipped: {e}", ty.noun()));
                        counts.failed += 1;
                    }
                }
            }
            tx.commit().map_err(Error::partial)?;
            counts.add(&stored);
            self.written(ty, batch.len());
            self.options.serve_tap(self.store.connection());
        }
        self.options.cancel.check()
    }

    fn written(&self, ty: ObjectType, objects: usize) {
        if self.options.cancel.is_running() {
            self.options
                .logger
                .progress_add(ty.into(), objects as u64, 0);
        }
    }

    fn insert_one(
        &self,
        store: Store<'_>,
        ty: ObjectType,
        jmap_id: &str,
        obj: &Value,
        blobs: &StoredBlobs,
    ) -> Result<LocalId, JmapError> {
        let ids = store.jmap_ids(self.source);
        let resolve = |ty: ObjectType, id: &str| ids.local_id(ty, id).ok().flatten();
        let mut intern = |id: &str| blobs.intern(id);
        match ty {
            ObjectType::Mailbox => Mailbox::deserialize(obj)?.insert(store, &resolve),
            ObjectType::Identity => Identity::deserialize(obj)?.insert(store),
            ObjectType::AddressBook => AddressBook::deserialize(obj)?.insert(store),
            ObjectType::Calendar => Calendar::deserialize(obj)?.insert(store),
            ObjectType::ParticipantIdentity => ParticipantIdentity::deserialize(obj)?.insert(store),
            ObjectType::Email => {
                let mut w = Email::deserialize(obj)?;
                let stored = blobs.get(&w.blob_id.0, "email")?;
                let meta = stored
                    .email
                    .as_ref()
                    .ok_or_else(|| JmapError::malformed("email blob missing"))?;
                if w.received_at.is_none() {
                    w.received_at = meta
                        .date_header
                        .as_deref()
                        .and_then(Lenient::parse_utc_date);
                    let id = obj.get("id").and_then(Value::as_str).unwrap_or("?");
                    let raw = obj
                        .get("receivedAt")
                        .and_then(Value::as_str)
                        .unwrap_or("<missing>");
                    self.options.logger.warn(format_args!(
                        "email {id}: unusable receivedAt {raw:?}; falling back to {}",
                        match &w.received_at {
                            Some(_) => "the Date header",
                            None => "1970-01-01T00:00:00Z",
                        }
                    ));
                }
                w.insert(store, stored.local_id, &meta.match_key, &resolve)
            }
            ObjectType::SieveScript => {
                let w = SieveScript::deserialize(obj)?;
                let blob = blobs.get(&w.blob_id.0, "sieve")?.local_id;
                w.insert(store, blob)
            }
            ObjectType::FileNode => {
                let w = FileNode::deserialize(obj)?;
                let blob = w.file_blob(blobs)?;
                w.insert(store, blob, &resolve)
            }
            ObjectType::ContactCard => {
                ContactCard::deserialize(obj)?.insert(store, &resolve, &mut intern, |uid| {
                    self.card_uid(store, None, jmap_id, uid)
                })
            }
            ObjectType::CalendarEvent => {
                CalendarEvent::deserialize(obj)?.insert(store, &resolve, &mut intern)
            }
            ObjectType::MailRule => Err(JmapError::malformed(MAIL_RULES_NOT_IMPORTED)),
        }
    }

    fn held_by_vanished(
        &self,
        ty: ObjectType,
        objects: Vec<Value>,
        vanished: &[(String, LocalId)],
    ) -> Result<(Vec<Value>, Vec<Value>), Error> {
        if ty != ObjectType::ContactCard || vanished.is_empty() {
            return Ok((objects, Vec::new()));
        }
        let gone: HashSet<LocalId> = vanished.iter().map(|(_, id)| *id).collect();
        let ids = self.store.jmap_ids(self.source);
        let mut now = Vec::with_capacity(objects.len());
        let mut later = Vec::new();
        for obj in objects {
            let holder = match obj.get("uid").and_then(Value::as_str) {
                Some(uid) => ids.card_uid_holder(uid).map_err(Error::partial)?,
                None => None,
            };
            match holder {
                Some(CardUidHolder::Source(holder)) if gone.contains(&holder) => later.push(obj),
                _ => now.push(obj),
            }
        }
        Ok((now, later))
    }

    fn card_uid(
        &self,
        store: Store<'_>,
        existing: Option<LocalId>,
        jmap_id: &str,
        uid: String,
    ) -> rusqlite::Result<String> {
        let derived = SyntheticUid::derive_held(&uid, jmap_id);
        if let Some(id) = existing
            && let Some(kept) = store.contact_cards().kept_uid(id, &uid, &derived)?
        {
            return Ok(kept);
        }
        Ok(match store.jmap_ids(self.source).card_uid_holder(&uid)? {
            Some(CardUidHolder::Source(_)) => derived,
            Some(CardUidHolder::Foreign) | None => uid,
        })
    }

    fn reconcile_updates(
        &self,
        ty: ObjectType,
        present: &[(String, LocalId)],
        cursor: Cursor,
        phase: FetchPhase,
        counts: &mut TypeCounts,
    ) -> Result<(), Error> {
        let in_order = || present.iter().map(|(id, _)| id.as_str());
        let by_id: HashMap<&str, LocalId> = present
            .iter()
            .map(|(id, local)| (id.as_str(), *local))
            .collect();
        let since = match cursor {
            Cursor::Stored(since) => since,
            Cursor::Fresh(run_state) => {
                let clean = self.fetch_and_update(ty, in_order(), &by_id, phase, counts)?;
                if let Some(state) = run_state {
                    self.advance_state(ty, &state, clean)?;
                }
                return Ok(());
            }
        };
        match self.account.changes(ty.jmap_name(), &since) {
            Ok(changes) => {
                let updated = changes
                    .updated
                    .iter()
                    .map(|j| j.0.as_str())
                    .filter(|j| by_id.contains_key(j));
                let clean = self.fetch_and_update(ty, updated, &by_id, phase, counts)?;
                self.advance_state(ty, &changes.new_state, clean)
            }
            Err(err @ (JmapError::CannotCalculateChanges | JmapError::UnknownMethod)) => {
                let reason = if matches!(err, JmapError::UnknownMethod) {
                    "server does not implement /changes"
                } else {
                    "server cannot calculate changes from stored state"
                };
                self.options.logger.warn(format_args!(
                    "{}: {reason}; refreshing every present one",
                    Initial::Lower(ty.label())
                ));
                let captured = self.account.state(ty.jmap_name())?;
                let clean = self.fetch_and_update(ty, in_order(), &by_id, phase, counts)?;
                match captured {
                    Some(state) => self.advance_state(ty, &state, clean),
                    None => Ok(()),
                }
            }
            Err(e) => Err(Error::from(e)),
        }
    }

    fn advance_state(&self, ty: ObjectType, state: &str, clean: bool) -> Result<(), Error> {
        if !clean {
            self.options.logger.warn(format_args!(
                "{}: holding the sync state; some updates failed and are retried on the next run",
                Initial::Lower(ty.label())
            ));
            return Ok(());
        }
        self.account.client().cancel().check()?;
        self.store
            .jmap_state(self.source)
            .upsert(ty, state)
            .map_err(Error::partial)
    }

    fn fetch_and_update<'i>(
        &self,
        ty: ObjectType,
        ids: impl Iterator<Item = &'i str>,
        present: &HashMap<&str, LocalId>,
        phase: FetchPhase,
        counts: &mut TypeCounts,
    ) -> Result<bool, Error> {
        let ids: Vec<&str> = ids.collect();
        if ids.is_empty() {
            return Ok(true);
        }
        if phase == FetchPhase::Pending {
            self.options.logger.phase(ty.into(), Phase::Fetching);
        }
        let failed_before = counts.failed;
        let objects = self.fetch(ty, &ids, ty.update_props(), counts);
        self.update_objects(ty, &objects, present, counts)?;
        Ok(counts.failed == failed_before)
    }

    fn update_objects(
        &self,
        ty: ObjectType,
        objects: &[Value],
        present: &HashMap<&str, LocalId>,
        counts: &mut TypeCounts,
    ) -> Result<(), Error> {
        self.options
            .logger
            .progress_start(ty.into(), Some(objects.len() as u64));
        for batch in objects.chunks(WRITE_BATCH) {
            let refs = BlobRef::collect(ty, batch.iter());
            if !refs.is_empty() {
                self.options.cancel.check()?;
            }
            let blobs = self.download_blobs(ty, refs)?;
            let drained = !self.options.cancel.is_running();
            let tx = self.store.begin().map_err(Error::partial)?;
            let store = tx.store();
            let mut stored = TypeCounts::default();
            for obj in batch {
                if drained && !blobs.holds_all(ty, obj) {
                    continue;
                }
                let Some(jmap_id) = obj.get("id").and_then(Value::as_str) else {
                    counts.failed += 1;
                    continue;
                };
                let Some(&local_id) = present.get(jmap_id) else {
                    continue;
                };
                match self.update_one(store, ty, jmap_id, local_id, obj, &blobs) {
                    Ok(write) => match ty {
                        ObjectType::Email
                        | ObjectType::Mailbox
                        | ObjectType::AddressBook
                        | ObjectType::Calendar => Upserted::from(write).count_listed(&mut stored),
                        _ => Upserted::from(write).count(&mut stored),
                    },
                    Err(e) => {
                        self.options
                            .logger
                            .warn(format_args!("{} {jmap_id} update skipped: {e}", ty.noun()));
                        counts.failed += 1;
                    }
                }
            }
            tx.commit().map_err(Error::partial)?;
            counts.add(&stored);
            self.written(ty, batch.len());
            self.options.serve_tap(self.store.connection());
        }
        self.options.cancel.check()
    }

    fn update_one(
        &self,
        store: Store<'_>,
        ty: ObjectType,
        jmap_id: &str,
        local_id: LocalId,
        obj: &Value,
        blobs: &StoredBlobs,
    ) -> Result<Write, JmapError> {
        let ids = store.jmap_ids(self.source);
        let resolve = |ty: ObjectType, id: &str| ids.local_id(ty, id).ok().flatten();
        let mut intern = |id: &str| blobs.intern(id);
        match ty {
            ObjectType::Mailbox => Mailbox::deserialize(obj)?.update(store, local_id, &resolve),
            ObjectType::Identity => Identity::deserialize(obj)?.update(store, local_id),
            ObjectType::AddressBook => AddressBook::deserialize(obj)?.update(store, local_id),
            ObjectType::Calendar => Calendar::deserialize(obj)?.update(store, local_id),
            ObjectType::ParticipantIdentity => {
                ParticipantIdentity::deserialize(obj)?.update(store, local_id)
            }
            ObjectType::Email => Email::update_placement(store, local_id, obj, &resolve),
            ObjectType::SieveScript => {
                let w = SieveScript::deserialize(obj)?;
                let blob = blobs.get(&w.blob_id.0, "sieve")?.local_id;
                w.update(store, local_id, blob)
            }
            ObjectType::FileNode => {
                let w = FileNode::deserialize(obj)?;
                let blob = w.file_blob(blobs)?;
                w.update(store, local_id, blob, &resolve)
            }
            ObjectType::ContactCard => ContactCard::deserialize(obj)?.update(
                store,
                local_id,
                &resolve,
                &mut intern,
                |uid| self.card_uid(store, Some(local_id), jmap_id, uid),
            ),
            ObjectType::CalendarEvent => {
                CalendarEvent::deserialize(obj)?.update(store, local_id, &resolve, &mut intern)
            }
            ObjectType::MailRule => Err(JmapError::malformed(MAIL_RULES_NOT_IMPORTED)),
        }
    }

    fn delete_vanished(&self, ty: ObjectType, vanished: &[(String, LocalId)]) -> Result<(), Error> {
        let children = if ty.is_tree() {
            Children::DetachSurvivors
        } else {
            Children::Restrict
        };
        let mut scratch = TypeCounts::default();
        VanishedSweep::new(self.store, OnRowError::Abort, children)
            .run_then(
                ty,
                vanished,
                &mut scratch,
                |store, jmap_id, _| store.jmap_ids(self.source).delete(ty, jmap_id),
                |_, _, _| {},
                |store| match ty.member_list() {
                    Some(list) => {
                        let removed: HashSet<LocalId> =
                            vanished.iter().map(|(_, id)| *id).collect();
                        store.prune_members(list, &removed)
                    }
                    None => Ok(()),
                },
            )
            .map_err(Error::partial)?;
        if vanished.is_empty() {
            return Ok(());
        }
        self.options.logger.progress(format_args!(
            "  {}: {} vanished from the source, deleted",
            ty.label(),
            vanished.len()
        ));
        Ok(())
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/import/jmap/reconcile/tests.rs"]
mod tests;
