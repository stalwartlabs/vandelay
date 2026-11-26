/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::{HashMap, HashSet};
use std::mem;

use rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE;
use rusqlite::{Connection, params};

use crate::archive::rows::{FileNodeRecord, NodeType, Subscribed};
use crate::archive::{BlobId, LocalId, Store};
use crate::error::Error;
use crate::import::Upserted;
use crate::sync::TypeCounts;
use crate::sync::dates::Rfc3339;
use crate::sync::pool::{Pool, Weight};
use crate::sync::tree::{DanglingParent, ParentMap};
use crate::types::ObjectType;
use crate::zimbra::api::{Document, item_id};
use crate::zimbra::{ZimbraApi, ZimbraError};

use super::coordinator::{CHUNK_SIZE, ZimbraCoordinator};
use super::folders::Folders;

const WINDOW_PER_WORKER: usize = 2;
const MILLIS_PER_SECOND: u64 = 1000;
const PARKED: char = '/';
const SAVEPOINT: &str = "SAVEPOINT briefcase_names";
const RELEASE: &str = "RELEASE briefcase_names";
const ROLLBACK: &str = "ROLLBACK TO briefcase_names; RELEASE briefcase_names";
const PARK: &str = "UPDATE file_nodes SET name = ?2 WHERE id = ?1";
const STORED: &str = "SELECT id, parent_id, node_type, name, blob_id, modified FROM file_nodes";

pub(super) struct DocumentEntry {
    pub id: Box<str>,
    pub folder: usize,
    pub name: Box<str>,
    pub media_type: Option<Box<str>>,
    pub created: Box<str>,
    pub modified: Option<Box<str>>,
}

pub(super) struct Documents {
    pub entries: Vec<DocumentEntry>,
}

struct StoredNode {
    parent: Option<LocalId>,
    directory: bool,
    name: Box<str>,
    blob: Option<BlobId>,
    modified: Option<Box<str>>,
}

type Stored = HashMap<LocalId, StoredNode>;
type Pass<T> = Result<Option<(T, TypeCounts)>, Error>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Renames {
    Parked,
    InPlace,
}

#[derive(Default)]
struct ParkedName(String);

type Downloaded = (usize, Result<Vec<u8>, ZimbraError>);

fn weight(downloaded: &Downloaded) -> Weight {
    Weight::of(1, downloaded.1.as_ref().map_or(0, Vec::len))
}

fn conflicts(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::SqliteFailure(failure, _) if failure.extended_code == SQLITE_CONSTRAINT_UNIQUE
    )
}

impl Renames {
    fn settle<T: Default>(
        conn: &Connection,
        mut pass: impl FnMut(Renames) -> Result<Option<T>, Error>,
    ) -> Result<T, Error> {
        conn.execute_batch(SAVEPOINT)?;
        if let Some(done) = pass(Renames::Parked)? {
            conn.execute_batch(RELEASE)?;
            return Ok(done);
        }
        conn.execute_batch(ROLLBACK)?;
        Ok(pass(Renames::InPlace)?.unwrap_or_default())
    }
}

impl ParkedName {
    fn park(&mut self, conn: &Connection, id: LocalId, key: &str) -> rusqlite::Result<()> {
        self.0.clear();
        self.0.push(PARKED);
        self.0.push_str(key);
        conn.prepare_cached(PARK)?
            .execute(params![id, self.0.as_str()])
            .map(drop)
    }
}

impl DocumentEntry {
    fn new(document: Document, folder: usize) -> DocumentEntry {
        let modified = DocumentEntry::timestamp(document.modified_ms);
        let created = DocumentEntry::timestamp(document.created_ms)
            .or_else(|| modified.clone())
            .unwrap_or_else(|| Rfc3339::EPOCH.into());
        let name = if document.name.is_empty() {
            item_id(&document.id).into()
        } else {
            document.name
        };
        DocumentEntry {
            id: document.id,
            folder,
            name,
            media_type: document.media_type,
            created,
            modified,
        }
    }

    fn timestamp(ms: Option<i64>) -> Option<Box<str>> {
        ms.and_then(|ms| u64::try_from(ms).ok())
            .map(|ms| Rfc3339::from_unix(ms / MILLIS_PER_SECOND).into_boxed_str())
    }

    fn record<'a>(
        &'a self,
        parent: LocalId,
        blob: Option<BlobId>,
        modified: Option<&'a str>,
    ) -> FileNodeRecord<'a> {
        FileNodeRecord {
            parent: Some(parent),
            node_type: NodeType::File,
            blob,
            target: None,
            name: &self.name,
            media_type: self.media_type.as_deref(),
            created: &self.created,
            modified,
            subscribed: Subscribed::Yes,
            role: None,
            executable: false,
        }
    }
}

impl Documents {
    pub fn collect(api: &ZimbraApi, folders: &Folders) -> Result<Documents, ZimbraError> {
        let mut entries: Vec<DocumentEntry> = Vec::new();
        let mut seen = 0usize;
        for (at, folder) in folders.mailboxes().iter().enumerate() {
            if !folder.listed {
                continue;
            }
            api.for_each_document(&folder.key, &mut seen, &mut |document| {
                entries.push(DocumentEntry::new(document, at));
            })?;
        }
        entries.sort_by(|a, b| a.id.cmp(&b.id));
        entries.dedup_by(|later, first| later.id == first.id);
        Ok(Documents { entries })
    }
}

impl ZimbraCoordinator<'_> {
    pub fn reconcile_files(
        &self,
        documents: &Documents,
        counts: &mut TypeCounts,
    ) -> Result<(), Error> {
        let known = self.ids_in(self.store).all(ObjectType::FileNode)?;
        let stored = self.stored_nodes()?;
        let present: HashSet<&str> = self
            .folders
            .mailboxes()
            .iter()
            .map(|folder| &*folder.key)
            .chain(documents.entries.iter().map(|entry| &*entry.id))
            .collect();
        let (mut folders, files): (Vec<_>, Vec<_>) = known
            .iter()
            .filter(|(key, _)| !present.contains(key.as_str()))
            .map(|(key, local)| (key.clone(), *local))
            .partition(|(_, local)| stored.get(local).is_some_and(|node| node.directory));
        self.sweep(ObjectType::FileNode, &files, counts)?;
        let targets = self.upsert_directories(&known, &stored, counts)?;
        let wanted = self.refile_documents(documents, &known, &stored, &targets, counts)?;
        self.fetch_documents(documents, &wanted, &targets, counts)?;
        if !folders.is_empty() {
            let mut parents = ParentMap::new(DanglingParent::Counts);
            for (&id, node) in &stored {
                parents.insert(id, node.parent);
            }
            parents.children_first(&mut folders, |(_, local)| local);
        }
        self.sweep(ObjectType::FileNode, &folders, counts)
    }

    fn stored_nodes(&self) -> Result<Stored, Error> {
        let mut stmt = self.store.connection().prepare(STORED)?;
        let mut rows = stmt.query([])?;
        let mut stored = HashMap::new();
        while let Some(row) = rows.next()? {
            stored.insert(
                row.get(0)?,
                StoredNode {
                    parent: row.get(1)?,
                    directory: row.get::<_, NodeType>(2)? == NodeType::Directory,
                    name: row.get::<_, String>(3)?.into_boxed_str(),
                    blob: row.get(4)?,
                    modified: row.get::<_, Option<String>>(5)?.map(String::into_boxed_str),
                },
            );
        }
        Ok(stored)
    }

    fn upsert_directories(
        &self,
        known: &HashMap<String, LocalId>,
        stored: &Stored,
        counts: &mut TypeCounts,
    ) -> Result<Vec<Option<LocalId>>, Error> {
        let tx = self.store.begin()?;
        let store = tx.store();
        let (local, staged) = Renames::settle(store.connection(), |renames| {
            self.write_directories(store, known, stored, renames)
        })?;
        tx.commit()?;
        counts.add(&staged);
        Ok(local)
    }

    fn write_directories(
        &self,
        store: Store<'_>,
        known: &HashMap<String, LocalId>,
        stored: &Stored,
        renames: Renames,
    ) -> Pass<Vec<Option<LocalId>>> {
        let wanted = self.folders.mailboxes();
        if renames == Renames::Parked {
            let mut parked = ParkedName::default();
            for folder in wanted {
                let Some(&id) = known.get(&*folder.key) else {
                    continue;
                };
                let Some(node) = stored.get(&id) else {
                    continue;
                };
                let moved = match folder.parent.and_then(|at| wanted.get(at)) {
                    None => node.parent.is_some(),
                    Some(parent) => known
                        .get(&*parent.key)
                        .is_none_or(|&parent| Some(parent) != node.parent),
                };
                if moved || node.name != folder.name {
                    parked.park(store.connection(), id, &folder.key)?;
                }
            }
        }
        let mut local: Vec<Option<LocalId>> = Vec::with_capacity(wanted.len());
        let mut staged = TypeCounts::default();
        let nodes = store.file_nodes();
        for folder in wanted {
            let parent = match folder.parent {
                None => None,
                Some(at) => match local.get(at).copied().flatten() {
                    Some(parent) => Some(parent),
                    None => {
                        staged.skipped += 1;
                        local.push(None);
                        continue;
                    }
                },
            };
            let record = FileNodeRecord {
                parent,
                node_type: NodeType::Directory,
                blob: None,
                target: None,
                name: &folder.name,
                media_type: None,
                created: Rfc3339::EPOCH,
                modified: None,
                subscribed: Subscribed::Yes,
                role: None,
                executable: false,
            };
            let written = match known.get(&*folder.key) {
                Some(&id) => nodes
                    .update(id, &record)
                    .map(|write| (id, Upserted::from(write))),
                None => nodes.insert(&record).and_then(|id| {
                    self.ids_in(store)
                        .insert(ObjectType::FileNode, &folder.key, id)
                        .map(|()| (id, Upserted::Created))
                }),
            };
            match written {
                Ok((id, upserted)) => {
                    upserted.count_listed(&mut staged);
                    local.push(Some(id));
                }
                Err(error) if conflicts(&error) => {
                    if renames == Renames::Parked {
                        return Ok(None);
                    }
                    staged.failed += 1;
                    self.options.logger.warn(format_args!(
                        "Briefcase folder {} could not be stored: {error}",
                        folder.name
                    ));
                    local.push(None);
                }
                Err(error) => return Err(error.into()),
            }
        }
        Ok(Some((local, staged)))
    }

    fn refile_documents(
        &self,
        documents: &Documents,
        known: &HashMap<String, LocalId>,
        stored: &Stored,
        targets: &[Option<LocalId>],
        counts: &mut TypeCounts,
    ) -> Result<Vec<usize>, Error> {
        let tx = self.store.begin()?;
        let store = tx.store();
        let (wanted, staged) = Renames::settle(store.connection(), |renames| {
            self.write_documents(store, documents, known, stored, targets, renames)
        })?;
        tx.commit()?;
        counts.add(&staged);
        self.options.checkpoint(self.store.connection())?;
        Ok(wanted)
    }

    fn write_documents(
        &self,
        store: Store<'_>,
        documents: &Documents,
        known: &HashMap<String, LocalId>,
        stored: &Stored,
        targets: &[Option<LocalId>],
        renames: Renames,
    ) -> Pass<Vec<usize>> {
        if renames == Renames::Parked {
            let mut parked = ParkedName::default();
            for entry in &documents.entries {
                let (Some(parent), Some(&local)) = (
                    targets.get(entry.folder).copied().flatten(),
                    known.get(&*entry.id),
                ) else {
                    continue;
                };
                if stored
                    .get(&local)
                    .is_some_and(|node| node.name != entry.name || node.parent != Some(parent))
                {
                    parked.park(store.connection(), local, &entry.id)?;
                }
            }
        }
        let mut wanted = Vec::new();
        let mut staged = TypeCounts::default();
        let nodes = store.file_nodes();
        for (at, entry) in documents.entries.iter().enumerate() {
            let Some(parent) = targets.get(entry.folder).copied().flatten() else {
                staged.failed += 1;
                continue;
            };
            let Some(&local) = known.get(&*entry.id) else {
                wanted.push(at);
                continue;
            };
            let node = stored.get(&local);
            let blob = node.and_then(|node| node.blob);
            let modified = node.map_or(entry.modified.as_deref(), |node| node.modified.as_deref());
            match nodes.update(local, &entry.record(parent, blob, modified)) {
                Ok(write) => Upserted::from(write).count_listed(&mut staged),
                Err(error) if conflicts(&error) => {
                    if renames == Renames::Parked {
                        return Ok(None);
                    }
                    staged.failed += 1;
                    self.options.logger.warn(format_args!(
                        "Briefcase file {} could not be moved: {error}",
                        entry.id
                    ));
                }
                Err(error) => return Err(error.into()),
            }
        }
        Ok(Some((wanted, staged)))
    }

    fn fetch_documents(
        &self,
        documents: &Documents,
        wanted: &[usize],
        targets: &[Option<LocalId>],
        counts: &mut TypeCounts,
    ) -> Result<(), Error> {
        if wanted.is_empty() {
            return Ok(());
        }
        let api = self.api.clone();
        let pool: Pool<(usize, Box<str>), Downloaded> = Pool::new(
            self.workers,
            self.api.client().cancel(),
            move |(at, id): (usize, Box<str>)| (at, api.raw(item_id(&id))),
        )
        .metered(&self.options.logger, ObjectType::FileNode.into(), weight);
        self.options.logger.progress_start(
            ObjectType::FileNode.into(),
            u64::try_from(wanted.len()).ok(),
        );
        let mut jobs = wanted.iter().filter_map(|&at| {
            documents
                .entries
                .get(at)
                .map(|entry| (at, entry.id.clone()))
        });
        let mut in_flight = 0usize;
        for job in jobs.by_ref().take(self.workers * WINDOW_PER_WORKER) {
            pool.submit(job);
            in_flight += 1;
        }
        let mut stop: Option<ZimbraError> = None;
        let mut batch = None;
        let mut staged = TypeCounts::default();
        let mut in_batch = 0usize;
        while in_flight > 0 {
            let Ok((at, result)) = pool.recv() else {
                break;
            };
            in_flight -= 1;
            if stop.is_none()
                && let Some(job) = jobs.next()
            {
                pool.submit(job);
                in_flight += 1;
            }
            let Some((entry, parent)) = documents
                .entries
                .get(at)
                .and_then(|entry| Some((entry, targets.get(entry.folder).copied().flatten()?)))
            else {
                continue;
            };
            let bytes = match result {
                Ok(bytes) => bytes,
                Err(err) if err.stops_fetch() => {
                    stop.get_or_insert(err);
                    continue;
                }
                Err(ZimbraError::NotFound) => {
                    counts.skipped += 1;
                    continue;
                }
                Err(err) => {
                    counts.failed += 1;
                    self.options.logger.warn(format_args!(
                        "Briefcase file {} fetch failed: {err}",
                        entry.id
                    ));
                    continue;
                }
            };
            let tx = match batch.take() {
                Some(tx) => tx,
                None => self.store.begin()?,
            };
            let store = tx.store();
            let blob = store.blobs().intern(&bytes)?;
            let record = entry.record(parent, Some(blob), entry.modified.as_deref());
            match store.file_nodes().insert(&record) {
                Ok(local) => {
                    self.ids_in(store)
                        .insert(ObjectType::FileNode, &entry.id, local)?;
                    Upserted::Created.count(&mut staged);
                }
                Err(error) if conflicts(&error) => {
                    staged.failed += 1;
                    self.options.logger.warn(format_args!(
                        "Briefcase file {} could not be stored: {error}",
                        entry.id
                    ));
                }
                Err(error) => return Err(error.into()),
            }
            in_batch += 1;
            if in_batch >= CHUNK_SIZE {
                tx.commit()?;
                self.options.serve_tap(self.store.connection());
                counts.add(&mem::take(&mut staged));
                in_batch = 0;
            } else {
                batch = Some(tx);
            }
        }
        if let Some(tx) = batch {
            tx.commit()?;
            self.options.serve_tap(self.store.connection());
            counts.add(&staged);
        }
        if let Some(err) = stop {
            return Err(err.into());
        }
        self.options.cancel.check()?;
        Ok(())
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/import/zimbra/files/tests.rs"]
mod tests;
