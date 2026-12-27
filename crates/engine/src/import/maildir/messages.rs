/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use mail_parser::mailbox::maildir::Flag;
use rusqlite::params;

use crate::archive::rows::EmailRecord;
use crate::archive::{LocalId, SourceId, Store};
use crate::import::Progress;
use crate::import::imap::DeletedMessages;
use crate::logging::Grouped;
use crate::logging::Logger;
use crate::sync::TypeCounts;
use crate::sync::dates::{MissingDate, Rfc3339};
use crate::sync::emailmeta::EmailMeta;

use super::compression::{Compression, DecompressError};
use super::keywords::{MaildirFilename, Translation};
use super::tree::is_dir_or_error;

const PROGRESS_TICK: u64 = 1000;
const EMPTY_KEYWORDS: &str = "[]";

#[derive(Debug, Clone)]
pub(super) struct DiskEntry {
    pub unique_id: String,
    pub filename: String,
    pub path: PathBuf,
    pub flags: Vec<Flag>,
    pub mtime_unix: u64,
    pub size: u64,
}

#[derive(Debug, Clone, Default)]
pub(super) struct DiskListing {
    pub entries: Vec<DiskEntry>,
    pub io_failures: u64,
}

#[derive(Debug, Clone, Default)]
pub(super) struct FolderDiff {
    pub new: Vec<DiskEntry>,
    pub present: Vec<(DiskEntry, LocalId)>,
    pub vanished: Vec<(String, LocalId)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PresentOutcome {
    Unchanged,
    KeywordsUpdated,
    DeleteRequested,
}

#[derive(Debug, thiserror::Error)]
pub(super) enum InsertError {
    #[error("io: {0}")]
    Io(#[from] io::Error),
    #[error("decompress {0}: {1}")]
    Decompress(Compression, #[source] DecompressError),
    #[error("db: {0}")]
    Db(#[from] rusqlite::Error),
}

#[derive(Default)]
pub(super) struct StoredKeywords(HashMap<LocalId, String>);

#[derive(Clone, Copy)]
pub(super) struct FolderWriter<'a> {
    pub store: Store<'a>,
    pub source: SourceId,
    pub folder: &'a str,
    pub mailbox: LocalId,
    pub deleted: DeletedMessages,
}

impl DiskListing {
    pub fn read(folder_path: &Path) -> io::Result<DiskListing> {
        if !is_dir_or_error(folder_path)? {
            return Err(io::ErrorKind::NotFound.into());
        }
        let mut out = DiskListing::default();
        let mut seen: HashSet<String> = HashSet::new();
        for sub in ["cur", "new"] {
            let dir = folder_path.join(sub);
            if !is_dir_or_error(&dir)? {
                continue;
            }
            for entry in fs::read_dir(&dir)? {
                let Ok(entry) = entry else {
                    out.io_failures += 1;
                    continue;
                };
                let Ok(file_type) = entry.file_type() else {
                    out.io_failures += 1;
                    continue;
                };
                if !file_type.is_file() {
                    continue;
                }
                let path = entry.path();
                let Some(raw_name) = path.file_name() else {
                    continue;
                };
                let filename = raw_name.to_string_lossy().into_owned();
                if filename.starts_with('.') {
                    continue;
                }
                let name = MaildirFilename(&filename);
                let unique_id = name.unique_id();
                if unique_id.is_empty() || !seen.insert(unique_id.to_owned()) {
                    continue;
                }
                let metadata = entry.metadata().ok();
                let mtime_unix = metadata
                    .as_ref()
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map_or(0, |d| d.as_secs());
                let size = metadata.map_or(0, |m| m.len());
                out.entries.push(DiskEntry {
                    unique_id: unique_id.to_owned(),
                    flags: name.flags(),
                    filename,
                    path,
                    mtime_unix,
                    size,
                });
            }
        }
        out.entries
            .sort_unstable_by(|a, b| a.filename.cmp(&b.filename));
        Ok(out)
    }
}

impl DiskEntry {
    pub fn received_at(&self, date_header: Option<&str>) -> String {
        if let Some(secs) = MaildirFilename(&self.filename).delivery_time() {
            return Rfc3339::from_unix(secs);
        }
        if let Some(date) = date_header {
            return date.to_owned();
        }
        if self.mtime_unix > 0 {
            return Rfc3339::from_unix(self.mtime_unix);
        }
        MissingDate::Now.resolve()
    }
}

impl FolderDiff {
    pub fn compute(disk: Vec<DiskEntry>, local: &HashMap<String, LocalId>) -> FolderDiff {
        let on_disk: HashSet<&str> = disk.iter().map(|e| e.unique_id.as_str()).collect();
        let mut vanished: Vec<(String, LocalId)> = local
            .iter()
            .filter(|(uid, _)| !on_disk.contains(uid.as_str()))
            .map(|(uid, &id)| (uid.clone(), id))
            .collect();
        vanished.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        let mut diff = FolderDiff {
            vanished,
            ..FolderDiff::default()
        };
        for entry in disk {
            match local.get(&entry.unique_id) {
                None => diff.new.push(entry),
                Some(&id) => diff.present.push((entry, id)),
            }
        }
        diff
    }
}

impl StoredKeywords {
    pub fn load(
        store: Store<'_>,
        source: SourceId,
        folder: &str,
    ) -> rusqlite::Result<StoredKeywords> {
        let mut stmt = store.connection().prepare_cached(
            "SELECT e.id, e.keywords FROM emails e
             JOIN sync_id_maildir m ON m.local_id = e.id AND m.type_name = 'email'
             WHERE m.source_id = ?1 AND m.folder = ?2",
        )?;
        let rows = stmt.query_map(params![source, folder], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?;
        rows.collect::<rusqlite::Result<_>>().map(StoredKeywords)
    }

    pub fn get(&self, id: LocalId) -> &str {
        self.0.get(&id).map_or(EMPTY_KEYWORDS, String::as_str)
    }
}

impl FolderWriter<'_> {
    pub fn insert_new(&self, entry: &DiskEntry) -> Result<Option<LocalId>, InsertError> {
        let stored = fs::read(&entry.path)?;
        let translation = Translation::from_flags(&entry.flags, self.deleted);
        if translation.has_trashed_flag && self.deleted == DeletedMessages::Skip {
            return Ok(None);
        }
        let bytes = match Compression::detect(&stored) {
            Some(compression) => compression
                .decompress(&stored)
                .map_err(|e| InsertError::Decompress(compression, e))?,
            None => stored,
        };
        let EmailMeta {
            index,
            date: date_header,
        } = EmailMeta::from_blob(&bytes);
        let received_at = entry.received_at(date_header.as_deref());
        let blob = self.store.blobs().intern(&bytes)?;
        let message_match = index.to_json();
        let local = self.store.emails().insert(&EmailRecord {
            blob,
            received_at: &received_at,
            mailboxes: &[self.mailbox],
            keywords: &translation.keywords.to_json(),
            message_match: Some(&message_match),
        })?;
        self.store
            .maildir_ids(self.source)
            .insert_item(self.folder, &entry.unique_id, local)?;
        Ok(Some(local))
    }

    pub fn refresh_flags(
        &self,
        local: LocalId,
        entry: &DiskEntry,
        stored: &str,
    ) -> rusqlite::Result<PresentOutcome> {
        let translation = Translation::from_flags(&entry.flags, self.deleted);
        if translation.has_trashed_flag && self.deleted == DeletedMessages::Skip {
            return Ok(PresentOutcome::DeleteRequested);
        }
        let expected = translation.keywords.to_json();
        if stored == expected {
            return Ok(PresentOutcome::Unchanged);
        }
        self.store.emails().update_keywords(local, &expected)?;
        Ok(PresentOutcome::KeywordsUpdated)
    }

    pub fn delete(&self, unique_id: &str, local: LocalId) -> rusqlite::Result<()> {
        self.store.emails().delete(local)?;
        self.store
            .maildir_ids(self.source)
            .delete_item(self.folder, unique_id)
    }

    pub fn apply(
        &self,
        diff: &FolderDiff,
        stored: &StoredKeywords,
        counts: &mut TypeCounts,
        progress: &mut Progress,
        logger: &Logger,
    ) {
        let folder = self.folder;
        let total_new = diff.new.len();
        let mut inserted: u64 = 0;
        for entry in &diff.new {
            match self.insert_new(entry) {
                Ok(Some(_)) => {
                    counts.created += 1;
                    counts.fetched += 1;
                    inserted += 1;
                    if inserted.is_multiple_of(PROGRESS_TICK) {
                        logger.progress(format_args!(
                            "Folder \"{folder}\": {} / {} inserted",
                            Grouped(inserted),
                            Grouped(total_new as u64)
                        ));
                    }
                }
                Ok(None) => counts.skipped += 1,
                Err(e) => {
                    logger.warn(format_args!(
                        "cannot import \"{folder}/{}\": {e}",
                        entry.filename
                    ));
                    counts.failed += 1;
                }
            }
            progress.advance(logger, entry.size);
        }
        for (entry, local) in &diff.present {
            match self.refresh_flags(*local, entry, stored.get(*local)) {
                Ok(PresentOutcome::Unchanged) => {}
                Ok(PresentOutcome::KeywordsUpdated) => counts.updated += 1,
                Ok(PresentOutcome::DeleteRequested) => {
                    match self.delete(&entry.unique_id, *local) {
                        Ok(()) => counts.deleted += 1,
                        Err(e) => {
                            logger.warn(format_args!(
                                "cannot delete trashed message \"{folder}/{}\": {e}",
                                entry.filename
                            ));
                            counts.failed += 1;
                        }
                    }
                }
                Err(e) => {
                    logger.warn(format_args!(
                        "cannot update the flags of \"{folder}/{}\": {e}",
                        entry.filename
                    ));
                    counts.failed += 1;
                }
            }
        }
        for (unique_id, local) in &diff.vanished {
            match self.delete(unique_id, *local) {
                Ok(()) => counts.deleted += 1,
                Err(e) => {
                    logger.warn(format_args!(
                        "cannot delete vanished message \"{folder}/{unique_id}\": {e}"
                    ));
                    counts.failed += 1;
                }
            }
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/import/maildir/messages/tests.rs"]
mod tests;
