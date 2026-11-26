/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::HashSet;
use std::mem;
use std::sync::Arc;
use std::time::Duration;

use smallvec::{SmallVec, smallvec};

use crate::archive::rows::{EmailRecord, Write};
use crate::archive::state::imap::FolderState;
use crate::archive::{LocalId, SourceId, Store};
use crate::error::Error;
use crate::imap::command::{Command, UidSet};
use crate::imap::error::ImapError;
use crate::logging::{Counted, Grouped};
use crate::sync::TypeCounts;
use crate::sync::cancel::CancelLevel;
use crate::sync::dates::Rfc3339;
use crate::sync::diff::IdDiff;
use crate::sync::emailmeta::EmailMeta;
use crate::types::ObjectType;

use super::MimeKeywords;
use super::fetch::FetchAttrs;
use super::folders::ResolvedFolder;
use super::gmail::{self, Labels};
use super::internaldate::InternalDate;
use super::keywords::Translation;
use super::pool::{ChunkDone, FETCH_ITEMS, FetchJob, WorkerPool};
use super::run::{FolderScan, ImapRun, MessageOptions};

const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(45);
const FLAG_ITEMS: &[&str] = &["UID", "FLAGS"];

#[derive(Clone, Copy)]
enum Filing<'a> {
    Folder(LocalId),
    Labels(&'a Labels),
}

struct FetchTarget<'a> {
    folder: &'a str,
    uidvalidity: u32,
    filing: Filing<'a>,
}

impl ImapRun {
    pub(super) fn reconcile_folder(
        &mut self,
        source: SourceId,
        pool: &WorkerPool,
        folder: &ResolvedFolder,
        opts: &MessageOptions,
        scan: &FolderScan<'_>,
    ) -> Result<(), Error> {
        let logger = &opts.logger;
        let labels = scan
            .labels
            .filter(|_| scan.enumeration.files_by_label(folder));
        let store = self.run.store();
        let options = self.run.options();
        let cancel = &options.cancel;
        let ids = store.imap_ids(source);
        let state = store.imap_folder_state(source);

        if let Some(status) = folder.status.as_ref()
            && status.messages == Some(0)
            && let Some(Ok(uidvalidity)) = status.uidvalidity.map(u32::try_from)
            && let Some(Ok(uidnext)) = status.uidnext.map(u32::try_from)
            && ids.items_in(&folder.name)?.is_empty()
        {
            state.upsert(
                &folder.name,
                &FolderState {
                    uidvalidity,
                    uidnext,
                    last_seen: Rfc3339::now(),
                },
            )?;
            logger.progress(format_args!(
                "Folder \"{}\" is empty (LIST-STATUS); skipped",
                folder.name
            ));
            return Ok(());
        }

        let selected = self.control.select(folder)?;
        let uidvalidity = selected.uidvalidity;
        if uidvalidity == 0 {
            return Err(Error::Partial(format!(
                "EXAMINE {:?}: server gave no UIDVALIDITY",
                folder.name
            )));
        }

        let mut count = selected.count;
        let server = self.control.uids(&mut count).map_err(|e| match e {
            ImapError::Cancelled(_) => Error::Cancelled,
            e => Error::Partial(format!("UID enum {:?}: {e}", folder.name)),
        })?;
        if let Some(short) = count.short_of(server.len()) {
            return Err(Error::Partial(format!(
                "UID enum {:?}: {short}; nothing is deleted",
                folder.name
            )));
        }

        let counts = &mut self.counts.email;
        if let Some(prev) = state.get(&folder.name)?
            && prev.uidvalidity != uidvalidity
        {
            logger.note(format_args!(
                "UIDVALIDITY of folder \"{}\" changed from {} to {}; its archived messages are replaced",
                folder.name, prev.uidvalidity, uidvalidity
            ));
            let tx = store.begin()?;
            let ids = tx.store().imap_ids(source);
            let rows = tx.store().emails();
            let mut deleted = 0;
            for local in ids.items_in(&folder.name)?.into_values() {
                rows.delete(local)?;
                deleted += 1;
            }
            ids.delete_items_in(&folder.name)?;
            tx.commit()?;
            counts.deleted += deleted;
        }

        let local = ids.items_at_validity(&folder.name, uidvalidity)?;
        let mut diff = IdDiff::compute(server, &local);
        diff.new.sort_unstable();
        diff.present.sort_unstable_by_key(|(uid, _)| *uid);

        logger.progress(format_args!(
            "Folder \"{}\": {} new, {} vanished, {} present",
            folder.name,
            Grouped(diff.new.len() as u64),
            Grouped(diff.vanished.len() as u64),
            Grouped(diff.present.len() as u64)
        ));

        if !diff.vanished.is_empty() {
            let tx = store.begin()?;
            let ids = tx.store().imap_ids(source);
            let rows = tx.store().emails();
            for &(uid, local) in &diff.vanished {
                rows.delete(local)?;
                ids.delete_item(&folder.name, uidvalidity, uid)?;
            }
            tx.commit()?;
            counts.deleted += diff.vanished.len() as u64;
        }

        let new = match labels {
            Some(labels) if !diff.new.is_empty() => labels.wanted(
                &mut self.control,
                mem::take(&mut diff.new),
                opts.fetch_batch,
                &mut counts.skipped,
            )?,
            _ => mem::take(&mut diff.new),
        };
        if !new.is_empty() {
            let (filing, items) = match labels {
                Some(labels) => (Filing::Labels(labels), gmail::FETCH_ITEMS),
                None => {
                    let mailbox = ids.folder_id(&folder.name)?.ok_or_else(|| {
                        Error::Partial(format!(
                            "mailbox {:?} missing from sync_id_imap",
                            folder.name
                        ))
                    })?;
                    (Filing::Folder(mailbox), FETCH_ITEMS)
                }
            };
            let folder_name: Arc<str> = Arc::from(folder.name.as_str());
            let wire_name: Arc<str> = Arc::from(folder.wire_name.as_str());
            let mut batches = 0usize;
            for batch in new.chunks(opts.fetch_batch) {
                pool.submit(FetchJob {
                    folder: folder_name.clone(),
                    wire_name: wire_name.clone(),
                    uidvalidity,
                    items,
                    uids: batch.to_vec(),
                });
                batches += 1;
            }
            let target = FetchTarget {
                folder: &folder.name,
                uidvalidity,
                filing,
            };
            let mut done = 0usize;
            let mut stale = None;
            let mut receive = || -> Result<(), Error> {
                let mut tx = store.begin()?;
                let mut stored = TypeCounts::default();
                while done < batches {
                    let chunk = pool.recv(&mut self.control, KEEPALIVE_INTERVAL, &mut |attrs| {
                        if cancel.level() == CancelLevel::Abort {
                            return Err(Error::Cancelled);
                        }
                        let weight = attrs
                            .uid
                            .and(attrs.body.as_ref())
                            .map(|body| body.len() as u64);
                        target.insert_message(tx.store(), source, attrs, opts, &mut stored)?;
                        if let Some(bytes) = weight
                            && cancel.is_running()
                        {
                            logger.progress_add(ObjectType::Email.into(), 1, bytes);
                        }
                        Ok(())
                    })?;
                    if cancel.level() == CancelLevel::Abort {
                        return Err(Error::Cancelled);
                    }
                    let Some(ChunkDone {
                        folder: chunk_folder,
                        unanswered,
                        outcome,
                    }) = chunk
                    else {
                        self.control.noop();
                        continue;
                    };
                    done += 1;
                    match outcome {
                        Ok(()) if unanswered > 0 => {
                            logger.note(format_args!(
                                "UID FETCH in folder \"{chunk_folder}\" answered OK without {}",
                                Counted::new(
                                    unanswered as u64,
                                    "requested message",
                                    "requested messages"
                                )
                            ));
                            counts.failed += unanswered as u64;
                        }
                        Ok(()) | Err(ImapError::Cancelled(_)) => {}
                        Err(e) => {
                            logger.note(format_args!(
                                "UID FETCH chunk failed in folder \"{chunk_folder}\": {e}"
                            ));
                            counts.failed += unanswered as u64;
                            if let ImapError::UidValidity { .. } = e {
                                stale.get_or_insert(e);
                            }
                        }
                    }
                    tx.commit()?;
                    options.serve_tap(store.connection());
                    counts.add(&mem::take(&mut stored));
                    tx = store.begin()?;
                }
                Ok(())
            };
            let received = receive();
            if let Err(e) = &received
                && !e.aborts_run()
            {
                done += pool.discard_queued();
                while done < batches {
                    match pool.recv(&mut self.control, KEEPALIVE_INTERVAL, &mut |_| Ok(())) {
                        Ok(Some(_)) => done += 1,
                        Ok(None) => self.control.noop(),
                        Err(_) => break,
                    }
                }
            }
            received?;
            cancel.check()?;
            if let Some(e) = stale {
                return Err(Error::Partial(format!("UID FETCH {:?}: {e}", folder.name)));
            }
        }

        if !diff.present.is_empty() {
            let mut uids: Vec<u32> = Vec::with_capacity(opts.fetch_batch);
            for batch in diff.present.chunks(opts.fetch_batch) {
                if !cancel.is_running() {
                    break;
                }
                uids.clear();
                uids.extend(batch.iter().map(|(uid, _)| *uid));
                let set = UidSet::from_sorted(&uids);
                let resp = self.control.run_collect(&Command::UidFetch {
                    set: &set,
                    items: labels.map_or(FLAG_ITEMS, |_| gmail::FLAG_ITEMS),
                })?;
                let tx = store.begin()?;
                let mut updated = 0;
                for u in resp.untagged {
                    let Some(attrs) = FetchAttrs::from_untagged(u) else {
                        continue;
                    };
                    let Some(&id) = attrs.uid.and_then(|uid| local.get(&uid)) else {
                        continue;
                    };
                    let refreshed = attrs.refresh_keywords(tx.store(), source, id, opts, labels)?;
                    if refreshed == Write::Changed {
                        updated += 1;
                    }
                }
                tx.commit()?;
                options.serve_tap(store.connection());
                counts.updated += updated;
            }
        }

        cancel.check()?;
        state.upsert(
            &folder.name,
            &FolderState {
                uidvalidity,
                uidnext: selected.uidnext,
                last_seen: Rfc3339::now(),
            },
        )?;
        Ok(())
    }
}

impl FetchTarget<'_> {
    fn insert_message(
        &self,
        store: Store<'_>,
        source: SourceId,
        attrs: FetchAttrs,
        opts: &MessageOptions,
        counts: &mut TypeCounts,
    ) -> Result<(), Error> {
        let Some(uid) = attrs.uid else {
            return Ok(());
        };
        let Some(body) = attrs.body.as_deref() else {
            opts.logger.note(format_args!(
                "message UID {uid} in folder \"{}\" was answered without its content",
                self.folder
            ));
            counts.failed += 1;
            return Ok(());
        };
        if let Some(declared) = attrs.size
            && u64::try_from(body.len()).ok() != Some(declared)
        {
            opts.logger.note(format_args!(
                "message UID {uid} in folder \"{}\" has {} but RFC822.SIZE says {}; importing the fetched literal",
                self.folder,
                Counted::new(body.len() as u64, "byte", "bytes"),
                Grouped(declared)
            ));
        }
        let translation = Translation::from_flags(&attrs.flags, opts.deleted);
        if translation.skips(opts.deleted) {
            counts.skipped += 1;
            return Ok(());
        }
        let mut keywords = translation.keywords;
        let mailboxes: SmallVec<[LocalId; 2]> = match self.filing {
            Filing::Folder(mailbox) => smallvec![mailbox],
            Filing::Labels(labels) => {
                let names = attrs.labels.as_deref().unwrap_or_default();
                let placement = labels.classify(names, &mut keywords);
                match labels.mailboxes(store, source, placement)? {
                    Some(mailboxes) => mailboxes,
                    None => {
                        counts.skipped += 1;
                        return Ok(());
                    }
                }
            }
        };
        let blob = store.blobs().intern(body)?;
        let meta = match opts.mime_keywords {
            MimeKeywords::Extract => EmailMeta::with_mime_keywords(body, &mut keywords),
            MimeKeywords::Skip => EmailMeta::from_blob(body),
        };
        let internaldate = attrs
            .internaldate
            .as_deref()
            .map(|date| InternalDate(date).to_rfc3339());
        let received_at = match internaldate {
            Some(Ok(date)) => Some(date),
            Some(Err(e)) => {
                let header = meta.date.as_deref().and_then(Rfc3339::normalise);
                let source = if header.is_some() {
                    "its Date header"
                } else {
                    "the epoch"
                };
                opts.logger.warn(format_args!(
                    "message UID {uid} in folder \"{}\": {e}; using {source} as the received date",
                    self.folder
                ));
                header
            }
            None => meta.date.as_deref().and_then(Rfc3339::normalise),
        };
        let message_match = meta.index.to_json();
        if let Filing::Labels(_) = self.filing {
            keywords.sort();
        }
        let keywords = keywords.to_json();
        let local = store.emails().insert(&EmailRecord {
            blob,
            received_at: received_at.as_deref().unwrap_or(Rfc3339::EPOCH),
            mailboxes: &mailboxes,
            keywords: &keywords,
            message_match: Some(&message_match),
        })?;
        store
            .imap_ids(source)
            .insert_item(self.folder, self.uidvalidity, uid, local)?;
        counts.created += 1;
        counts.fetched += 1;
        Ok(())
    }
}

impl FetchAttrs {
    fn refresh_keywords(
        &self,
        store: Store<'_>,
        source: SourceId,
        id: LocalId,
        opts: &MessageOptions,
        labels: Option<&Labels>,
    ) -> Result<Write, Error> {
        let translation = Translation::from_flags(&self.flags, opts.deleted);
        if translation.skips(opts.deleted) {
            return Ok(Write::Unchanged);
        }
        let rows = store.emails();
        let Some((blob, stored)) = rows.keywords(id)? else {
            return Ok(Write::Unchanged);
        };
        let stored: Vec<String> = serde_json::from_str(&stored).unwrap_or_default();
        let mut keywords = translation.keywords;
        if opts.mime_keywords == MimeKeywords::Extract
            && let Some(blob) = store.blobs().bytes(blob)?
        {
            EmailMeta::add_mime_keywords(&blob, &mut keywords);
        }
        if let Some(labels) = labels
            && let Some(names) = self.labels.as_deref()
        {
            let placement = labels.classify(names, &mut keywords);
            let Some(mailboxes) = labels.mailboxes(store, source, placement)? else {
                return Ok(Write::Unchanged);
            };
            keywords.sort();
            return Ok(rows.update_placement(id, &mailboxes, &keywords.to_json())?);
        }
        let unchanged = {
            let stored: HashSet<&str> = stored.iter().map(String::as_str).collect();
            let fresh: HashSet<&str> = keywords.iter().collect();
            stored == fresh
        };
        if unchanged {
            return Ok(Write::Unchanged);
        }
        Ok(rows.update_keywords(id, &keywords.to_json())?)
    }
}
