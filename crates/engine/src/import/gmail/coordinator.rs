/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::{HashMap, HashSet};
use std::mem;

use smallvec::SmallVec;

use crate::archive::ids::gmail::GmailIds;
use crate::archive::rows::{MailboxRecord, MailboxRole, Subscribed};
use crate::archive::{LocalId, SourceId, Store};
use crate::error::Error;
use crate::gmail::{GmailApi, GmailError};
use crate::import::imap::folders::FolderFilters;
use crate::import::{Selection, Upserted};
use crate::sync::keywords::Keywords;
use crate::sync::vanish::{Children, OnRowError, RowFailure, VanishedSweep};
use crate::sync::{RunOptions, TypeCounts};
use crate::types::ObjectType;

use super::labels::{Labels, Mailbox, Placement};

pub(super) const CHUNK_SIZE: usize = 100;

pub(super) struct Listing {
    pub ids: Vec<Box<str>>,
    pub labels: Vec<SmallVec<[u32; 4]>>,
}

pub(super) struct NewMessage {
    pub at: usize,
    pub mailboxes: SmallVec<[LocalId; 4]>,
    pub keywords: String,
}

pub(super) struct Refiled {
    pub known: HashMap<String, LocalId>,
    pub wanted: Vec<NewMessage>,
    pub chats: u64,
}

pub(super) struct Targets {
    local: Vec<LocalId>,
    archive: Option<LocalId>,
}

pub(super) struct GmailCoordinator<'a> {
    pub store: Store<'a>,
    pub api: &'a GmailApi,
    pub source: SourceId,
    pub options: &'a RunOptions,
    pub labels: &'a Labels,
    pub filters: &'a FolderFilters,
    pub workers: usize,
}

impl Listing {
    pub fn all_ids(api: &GmailApi, total: u64) -> Result<Vec<Box<str>>, GmailError> {
        let mut ids: Vec<Box<str>> = Vec::new();
        api.for_each_id(None, &mut |id| ids.push(id.into()))?;
        if ids.is_empty() && total > 0 {
            return Err(GmailError::Malformed(format!(
                "no message listed while the profile counts {total}"
            )));
        }
        ids.sort_unstable();
        ids.dedup();
        Ok(ids)
    }

    pub fn collect(api: &GmailApi, labels: &Labels, total: u64) -> Result<Listing, GmailError> {
        let ids = Listing::all_ids(api, total)?;
        let mut listing = Listing {
            labels: vec![SmallVec::new(); ids.len()],
            ids,
        };
        for (index, label) in (0u32..).zip(labels.listed()) {
            let Listing { ids, labels } = &mut listing;
            api.for_each_id(Some(label), &mut |id| {
                if let Ok(at) = ids.binary_search_by(|known| (**known).cmp(id))
                    && let Some(set) = labels.get_mut(at)
                    && !set.contains(&index)
                {
                    set.push(index);
                }
            })?;
        }
        Ok(listing)
    }
}

impl<'a> GmailCoordinator<'a> {
    pub fn ids_in<'s>(&self, store: Store<'s>) -> GmailIds<'s> {
        store.gmail_ids(self.source)
    }

    pub fn upsert_mailboxes(&self, counts: &mut TypeCounts) -> Result<Targets, Error> {
        let known = self.ids_in(self.store).all(ObjectType::Mailbox)?;
        let wanted = self.labels.mailboxes();
        let archive = Mailbox::created_archive();
        let keep_archive = self.labels.uses_created_archive();
        let roles: SmallVec<[&str; 8]> = wanted
            .iter()
            .filter_map(|mailbox| mailbox.role)
            .chain(keep_archive.then_some(archive.role).flatten())
            .collect();
        let wanted_keys: HashSet<&str> = wanted.iter().map(|mailbox| &*mailbox.key).collect();
        let mut staged = TypeCounts::default();
        let tx = self.store.begin()?;
        let store = tx.store();
        let mailboxes = store.mailboxes();
        for (key, id) in &known {
            if wanted_keys.contains(key.as_str()) || (keep_archive && *key == *archive.key) {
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
        Ok(Targets {
            local,
            archive: known.get(&*archive.key).copied().filter(|_| keep_archive),
        })
    }

    fn resolve(
        &self,
        store: Store<'_>,
        targets: &mut Targets,
        placement: Placement,
        counts: &mut TypeCounts,
    ) -> Result<Option<SmallVec<[LocalId; 4]>>, Error> {
        match placement {
            Placement::Mailboxes(found) => {
                let mut ids: SmallVec<[LocalId; 4]> = found
                    .iter()
                    .filter_map(|at| targets.local.get(*at).copied())
                    .collect();
                ids.sort_unstable();
                Ok(Some(ids))
            }
            Placement::Archive => {
                if let Some(id) = targets.archive {
                    return Ok(Some(SmallVec::from_slice(&[id])));
                }
                let archive = Mailbox::created_archive();
                let id = store.mailboxes().insert(&MailboxRecord {
                    name: &archive.name,
                    parent: None,
                    role: archive.role.map(MailboxRole::source),
                    sort_order: 0,
                    subscribed: Subscribed::Yes,
                })?;
                self.ids_in(store)
                    .insert(ObjectType::Mailbox, &archive.key, id)?;
                Upserted::Created.count_listed(counts);
                targets.archive = Some(id);
                Ok(Some(SmallVec::from_slice(&[id])))
            }
            Placement::Excluded | Placement::Chat => Ok(None),
        }
    }

    pub fn refile(
        &self,
        listing: &Listing,
        targets: &mut Targets,
        mailbox_counts: &mut TypeCounts,
        counts: &mut TypeCounts,
    ) -> Result<Refiled, Error> {
        let known = self.ids_in(self.store).all(ObjectType::Email)?;
        let mut wanted = Vec::new();
        let mut staged = TypeCounts::default();
        let mut created = TypeCounts::default();
        let mut batch = None;
        let mut in_batch = 0usize;
        let mut chats = 0u64;
        for (at, (id, labels)) in listing.ids.iter().zip(&listing.labels).enumerate() {
            let mut keywords = Keywords::new();
            let placement = self.labels.classify(labels, &mut keywords);
            chats += u64::from(matches!(placement, Placement::Chat));
            let local = known.get(&**id).copied();
            let tx = match batch.take() {
                Some(tx) => tx,
                None => self.store.begin()?,
            };
            let store = tx.store();
            match (
                local,
                self.resolve(store, targets, placement, &mut created)?,
            ) {
                (Some(local), Some(mailboxes)) => {
                    let write =
                        store
                            .emails()
                            .update_placement(local, &mailboxes, &keywords.to_json())?;
                    Upserted::from(write).count_listed(&mut staged);
                }
                (None, Some(mailboxes)) => wanted.push(NewMessage {
                    at,
                    mailboxes,
                    keywords: keywords.to_json(),
                }),
                (None, None) => counts.skipped += 1,
                (Some(_), None) => {}
            }
            in_batch += 1;
            if in_batch >= CHUNK_SIZE {
                tx.commit()?;
                counts.add(&mem::take(&mut staged));
                mailbox_counts.add(&mem::take(&mut created));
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
        mailbox_counts.add(&created);
        if chats > 0 {
            self.options.logger.warn(format_args!(
                "{chats} Google Chat message(s) are not migrated; they are counted as skipped"
            ));
        }
        Ok(Refiled {
            known,
            wanted,
            chats,
        })
    }

    pub fn sweep_emails(
        &self,
        listing: &Listing,
        known: &HashMap<String, LocalId>,
        targets: &Targets,
        counts: &mut TypeCounts,
    ) -> Result<(), Error> {
        let selection = self.filters.selection();
        let selected: HashSet<LocalId> = targets
            .local
            .iter()
            .chain(&targets.archive)
            .copied()
            .collect();
        let mut vanished: Vec<(String, LocalId)> = Vec::new();
        for (id, local) in known {
            if listing
                .ids
                .binary_search_by(|listed| (**listed).cmp(id))
                .is_ok()
            {
                continue;
            }
            if selection == Selection::Narrowed && !self.filed_in(*local, &selected)? {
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
            .labels
            .mailboxes()
            .iter()
            .map(|mailbox| &*mailbox.key)
            .collect();
        let archive = Mailbox::created_archive();
        let mut vanished: Vec<(String, LocalId)> = Vec::new();
        for (key, local) in known {
            if wanted.contains(key.as_str())
                || (self.labels.uses_created_archive() && *key == *archive.key)
            {
                continue;
            }
            if selection == Selection::Narrowed && !Labels::selects_key(self.filters, &key) {
                continue;
            }
            if self.referenced(local)? {
                continue;
            }
            vanished.push((key, local));
        }
        self.sweep(ObjectType::Mailbox, &vanished, counts)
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

    fn sweep(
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
