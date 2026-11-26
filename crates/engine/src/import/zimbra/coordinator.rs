/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::{HashMap, HashSet};
use std::mem;

use smallvec::SmallVec;

use crate::archive::ids::zimbra::ZimbraIds;
use crate::archive::rows::{MailboxRecord, MailboxRole, Subscribed};
use crate::archive::{LocalId, SourceId, Store};
use crate::error::Error;
use crate::import::imap::folders::FolderFilters;
use crate::import::{Selection, Upserted};
use crate::sync::vanish::{Children, OnRowError, RowFailure, VanishedSweep};
use crate::sync::{RunOptions, TypeCounts};
use crate::types::ObjectType;
use crate::zimbra::{ZimbraApi, ZimbraError};

use super::folders::Folders;

pub(super) const CHUNK_SIZE: usize = 100;

pub(super) struct Entry {
    pub id: Box<str>,
    pub mailbox: usize,
    pub keywords: String,
    pub date_ms: Option<i64>,
}

pub(super) struct Listing {
    pub entries: Vec<Entry>,
}

pub(super) struct ZimbraCoordinator<'a> {
    pub store: Store<'a>,
    pub api: &'a ZimbraApi,
    pub source: SourceId,
    pub options: &'a RunOptions,
    pub folders: &'a Folders,
    pub filters: &'a FolderFilters,
    pub workers: usize,
}

impl Listing {
    pub fn collect(api: &ZimbraApi, folders: &Folders) -> Result<Listing, ZimbraError> {
        let mut entries: Vec<Entry> = Vec::new();
        let mut seen = 0usize;
        for (at, mailbox) in folders.mailboxes().iter().enumerate() {
            if !mailbox.listed {
                continue;
            }
            api.for_each_hit(&mailbox.key, &mut seen, &mut |hit| {
                let keywords = hit.keywords().to_json();
                entries.push(Entry {
                    id: hit.id,
                    mailbox: at,
                    keywords,
                    date_ms: hit.date_ms,
                });
            })?;
        }
        entries.sort_by(|a, b| a.id.cmp(&b.id));
        entries.dedup_by(|later, first| later.id == first.id);
        Ok(Listing { entries })
    }

    pub fn contains(&self, id: &str) -> bool {
        self.entries
            .binary_search_by(|entry| (*entry.id).cmp(id))
            .is_ok()
    }
}

impl<'a> ZimbraCoordinator<'a> {
    pub fn ids_in<'s>(&self, store: Store<'s>) -> ZimbraIds<'s> {
        store.zimbra_ids(self.source)
    }

    pub fn upsert_mailboxes(&self, counts: &mut TypeCounts) -> Result<Vec<LocalId>, Error> {
        let known = self.ids_in(self.store).all(ObjectType::Mailbox)?;
        let wanted = self.folders.mailboxes();
        let roles: SmallVec<[&str; 8]> = wanted.iter().filter_map(|mailbox| mailbox.role).collect();
        let wanted_keys: HashSet<&str> = wanted.iter().map(|mailbox| &*mailbox.key).collect();
        let mut staged = TypeCounts::default();
        let tx = self.store.begin()?;
        let store = tx.store();
        let mailboxes = store.mailboxes();
        for (key, id) in &known {
            if wanted_keys.contains(key.as_str()) {
                continue;
            }
            let held = mailboxes.facts(*id)?.and_then(|facts| facts.role);
            if held.is_some_and(|role| roles.contains(&role.as_str())) {
                mailboxes.clear_role(*id)?;
            }
        }
        let mut local: Vec<LocalId> = Vec::with_capacity(wanted.len());
        for mailbox in wanted {
            let record = MailboxRecord {
                name: &mailbox.name,
                parent: mailbox.parent.and_then(|at| local.get(at).copied()),
                role: mailbox.role.map(MailboxRole::source),
                sort_order: 0,
                subscribed: Subscribed::Yes,
            };
            let id = match known.get(&*mailbox.key) {
                Some(&id) => {
                    Upserted::from(mailboxes.update(id, &record)?).count_listed(&mut staged);
                    id
                }
                None => {
                    let id = mailboxes.insert(&record)?;
                    self.ids_in(store)
                        .insert(ObjectType::Mailbox, &mailbox.key, id)?;
                    Upserted::Created.count_listed(&mut staged);
                    id
                }
            };
            local.push(id);
        }
        tx.commit()?;
        counts.add(&staged);
        Ok(local)
    }

    pub fn refile(
        &self,
        listing: &Listing,
        targets: &[LocalId],
        counts: &mut TypeCounts,
    ) -> Result<(HashMap<String, LocalId>, Vec<usize>), Error> {
        let known = self.ids_in(self.store).all(ObjectType::Email)?;
        let mut wanted = Vec::new();
        let mut staged = TypeCounts::default();
        let mut batch = None;
        let mut in_batch = 0usize;
        for (at, entry) in listing.entries.iter().enumerate() {
            let Some(&mailbox) = targets.get(entry.mailbox) else {
                counts.skipped += 1;
                continue;
            };
            let Some(&local) = known.get(&*entry.id) else {
                wanted.push(at);
                continue;
            };
            let tx = match batch.take() {
                Some(tx) => tx,
                None => self.store.begin()?,
            };
            let write = tx
                .store()
                .emails()
                .update_placement(local, &[mailbox], &entry.keywords)?;
            Upserted::from(write).count_listed(&mut staged);
            in_batch += 1;
            if in_batch >= CHUNK_SIZE {
                tx.commit()?;
                counts.add(&mem::take(&mut staged));
                in_batch = 0;
                self.options.checkpoint(self.store.connection())?;
            } else {
                batch = Some(tx);
            }
        }
        if let Some(tx) = batch {
            tx.commit()?;
        }
        counts.add(&staged);
        Ok((known, wanted))
    }

    pub fn sweep_emails(
        &self,
        listing: &Listing,
        known: &HashMap<String, LocalId>,
        targets: &[LocalId],
        counts: &mut TypeCounts,
    ) -> Result<(), Error> {
        let selection = self.filters.selection();
        let covered = match selection {
            Selection::Whole => HashSet::new(),
            Selection::Narrowed => self.covered_mailboxes(targets)?,
        };
        let mut vanished: Vec<(String, LocalId)> = Vec::new();
        for (id, local) in known {
            if listing.contains(id) {
                continue;
            }
            if selection == Selection::Narrowed && !self.filed_in(*local, &covered)? {
                continue;
            }
            vanished.push((id.clone(), *local));
        }
        self.sweep(ObjectType::Email, &vanished, counts)
    }

    pub fn sweep_mailboxes(&self, counts: &mut TypeCounts) -> Result<(), Error> {
        let selection = self.filters.selection();
        let known = self.ids_in(self.store).all(ObjectType::Mailbox)?;
        let wanted: HashSet<&str> = self
            .folders
            .mailboxes()
            .iter()
            .map(|mailbox| &*mailbox.key)
            .collect();
        let mut vanished: Vec<(String, LocalId)> = Vec::new();
        for (key, local) in known {
            if wanted.contains(key.as_str()) {
                continue;
            }
            if selection == Selection::Narrowed && self.folders.is_present(&key) {
                continue;
            }
            if self.referenced(local)? {
                continue;
            }
            vanished.push((key, local));
        }
        self.sweep(ObjectType::Mailbox, &vanished, counts)
    }

    fn covered_mailboxes(&self, targets: &[LocalId]) -> Result<HashSet<LocalId>, Error> {
        let mut covered: HashSet<LocalId> = targets
            .iter()
            .zip(self.folders.mailboxes())
            .filter(|(_, mailbox)| mailbox.listed)
            .map(|(local, _)| *local)
            .collect();
        covered.extend(
            self.ids_in(self.store)
                .all(ObjectType::Mailbox)?
                .into_iter()
                .filter(|(key, _)| !self.folders.is_present(key))
                .map(|(_, local)| local),
        );
        Ok(covered)
    }

    fn filed_in(&self, email: LocalId, selected: &HashSet<LocalId>) -> Result<bool, Error> {
        let mut stmt = self.store.connection().prepare_cached(
            "SELECT j.value FROM emails e, json_each(e.mailbox_ids) j WHERE e.id = ?1",
        )?;
        let mut rows = stmt.query([email])?;
        while let Some(row) = rows.next()? {
            if selected.contains(&LocalId::from_raw(row.get(0)?)) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn referenced(&self, mailbox: LocalId) -> Result<bool, Error> {
        Ok(self.store.connection().query_row(
            "SELECT EXISTS(SELECT 1 FROM emails e, json_each(e.mailbox_ids) j WHERE j.value = ?1)",
            [mailbox],
            |row| row.get(0),
        )?)
    }

    pub(super) fn sweep(
        &self,
        ty: ObjectType,
        vanished: &[(String, LocalId)],
        counts: &mut TypeCounts,
    ) -> Result<(), Error> {
        let noun = ty.noun();
        let logger = &self.options.logger;
        let mut swept = TypeCounts::default();
        VanishedSweep::new(self.store, OnRowError::Count, Children::Restrict).run(
            ty,
            vanished,
            &mut swept,
            |store, key, _| self.ids_in(store).delete(ty, key),
            |key, local, failure| match failure {
                RowFailure::Sql(e) => logger.warn(format_args!(
                    "{noun} {key} (local id {local}) could not be deleted: {e}"
                )),
                RowFailure::LiveChildren => logger.warn(format_args!(
                    "{noun} {key} (local id {local}) could not be deleted (live children?)"
                )),
            },
        )?;
        counts.add(&swept);
        Ok(())
    }
}
