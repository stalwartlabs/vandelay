/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;

use url::Url;

use crate::archive::rows::{MailboxRecord, MailboxRole, Subscribed};
use crate::archive::sources::{SourceKey, SourceKind};
use crate::archive::{Archive, LocalId, SourceId};
use crate::error::Error;
use crate::imap::automap::{Automap, FolderRole};
use crate::import::imap::DeletedMessages;
use crate::import::{Progress, Selection, Upserted};
use crate::logging::{Grouped, Logger, Phase};
use crate::net::http::RetryStats;
use crate::sync::run::{GcFailure, ImportRun, SourceClaim, SourceLabel};
use crate::sync::tree::FolderPath;
use crate::sync::vanish::{Children, OnRowError, RowFailure, VanishedSweep};
use crate::sync::{PlanCounts, RunOptions, RunOutcome, Summary, TypeCounts};
use crate::types::ObjectType;

use super::MaildirImport;
use super::messages::{DiskListing, FolderDiff, FolderWriter, StoredKeywords};
use super::tree::{DELIMITER, DiscoverError, Discovered, FolderFilters, ResolvedFolder};

#[derive(Default)]
struct Counts {
    mailbox: TypeCounts,
    email: TypeCounts,
}

struct MaildirRun {
    run: ImportRun,
    deleted: DeletedMessages,
    counts: Counts,
    progress: Progress,
}

impl MaildirImport {
    pub fn run(self, options: RunOptions) -> RunOutcome {
        let failed = |error: Error| RunOutcome {
            summary: Summary::default(),
            error: Some(error),
        };
        let logger = &options.logger.clone();
        if options.threads > 1 {
            logger.progress(format_args!(
                "Maildir import runs on one thread; --threads is ignored"
            ));
        }
        let MaildirImport {
            maildir,
            include,
            exclude,
            folder,
            automap,
            deleted,
            source_change,
        } = self;
        let canonical = match fs::canonicalize(&maildir) {
            Ok(canonical) => canonical,
            Err(e) => return failed(Error::Usage(format!("--maildir {maildir:?}: {e}"))),
        };
        MaildirImport::warn_if_subfolder(&canonical, logger);
        let filters = FolderFilters {
            include,
            exclude,
            explicit: folder,
        };
        let Discovered {
            folders: resolved,
            without_cur,
        } = match MaildirImport::resolve(&canonical, automap, &filters, logger) {
            Ok(discovered) => discovered,
            Err(e) => return failed(e),
        };
        let archive = match Archive::open(&options.archive) {
            Ok(archive) => archive,
            Err(e) => return failed(e.into()),
        };
        let session_url = match MaildirImport::source_url(&canonical) {
            Ok(url) => url,
            Err(e) => return failed(e),
        };
        let account_id = canonical.to_string_lossy();
        let key = SourceKey {
            kind: SourceKind::Maildir,
            url: &session_url,
            account_id: &account_id,
        };
        let label = SourceLabel {
            name: canonical.file_name().and_then(|n| n.to_str()),
            username: "",
        };
        let run = match ImportRun::start_on(archive, options, &key, label, source_change) {
            Ok(run) => run,
            Err(e) => return failed(e),
        };
        logger.progress(format_args!("Maildir source {session_url}"));
        let progress = Progress::new(ObjectType::Email, None, run.options());
        let mut maildir = MaildirRun {
            run,
            deleted,
            counts: Counts::default(),
            progress,
        };
        let result = maildir.execute(&resolved, &without_cur, &filters);
        maildir.finish(result)
    }

    fn resolve(
        canonical: &Path,
        automap: Automap,
        filters: &FolderFilters,
        logger: &Logger,
    ) -> Result<Discovered, Error> {
        let Discovered {
            folders: mut discovered,
            without_cur,
        } = ResolvedFolder::discover(canonical, automap).map_err(|e| {
            Error::Usage(match e {
                DiscoverError::NotFound(p) => format!("maildir path does not exist: {p:?}"),
                DiscoverError::NotADirectory(p) => format!("not a directory: {p:?}"),
                DiscoverError::NotAMaildir(p) => {
                    format!("not a Maildir: {p:?} (missing cur/ subdirectory)")
                }
                DiscoverError::NotMaildirPlus(name) => format!(
                    "only Maildir++ layout is supported; found non-prefixed subfolder {name:?} \
                     (subfolders must be named with a leading '.', e.g. '.{name}')"
                ),
                DiscoverError::Io(p, e) => format!("walking {p:?}: {e}"),
            })
        })?;
        if !filters.explicit.is_empty()
            && (!filters.include.is_empty() || !filters.exclude.is_empty())
        {
            return Err(Error::Usage(
                "--folder is mutually exclusive with --include/--exclude".to_owned(),
            ));
        }
        let ambiguous = FolderRole::settle(&mut discovered, &[], |f| &mut f.role);
        FolderRole::warn_ambiguous(logger, &ambiguous);
        let mut resolved = filters.apply(discovered);
        ResolvedFolder::restore_ephemeral_parents(&mut resolved, canonical);
        Ok(Discovered {
            folders: resolved,
            without_cur,
        })
    }

    fn source_url(path: &Path) -> Result<String, Error> {
        Url::from_file_path(path).map(String::from).map_err(|_| {
            Error::Usage(format!(
                "cannot encode maildir path as a file:// URL: {path:?}"
            ))
        })
    }

    fn warn_if_subfolder(canonical: &Path, logger: &Logger) {
        let Some(basename) = canonical.file_name().and_then(|n| n.to_str()) else {
            return;
        };
        if !basename.starts_with('.') {
            return;
        }
        let Some(parent) = canonical.parent() else {
            return;
        };
        if !parent.join("cur").is_dir() {
            return;
        }
        logger.note(format_args!(
            "{} looks like a Maildir++ subfolder of {} (its name starts with '.' and the \
             parent has its own cur/); importing it anyway, but you may have meant the parent",
            canonical.display(),
            parent.display()
        ));
    }
}

impl MaildirRun {
    fn logger(&self) -> &Logger {
        &self.run.options().logger
    }

    fn execute(
        &mut self,
        resolved: &[ResolvedFolder],
        without_cur: &HashSet<String>,
        filters: &FolderFilters,
    ) -> Result<(), Error> {
        self.logger()
            .phase(ObjectType::Mailbox.into(), Phase::Enumerating);
        let source = match *self.run.claim() {
            SourceClaim::DryRun(source) => {
                return self.dry_run(source, resolved, without_cur, filters);
            }
            SourceClaim::Registered(source) => source,
        };
        let local = self.run.store().maildir_ids(source).folders()?;
        let mailboxes = self.upsert_mailboxes(source, resolved)?;
        self.sweep_vanished(source, local, resolved, without_cur, filters)?;
        let logger = &self.logger().clone();
        logger.phase(ObjectType::Email.into(), Phase::Fetching);
        for folder in resolved.iter().filter(|f| !f.is_ephemeral()) {
            self.run.checkpoint()?;
            let Some(&mailbox) = mailboxes.get(folder.name.as_str()) else {
                logger.note(format_args!(
                    "folder \"{}\" is missing from the mailbox id map",
                    folder.name
                ));
                self.counts.email.failed += 1;
                continue;
            };
            match self.reconcile_folder(source, folder, mailbox) {
                Ok(()) => {}
                Err(e) if e.aborts_run() => return Err(e),
                Err(e) => {
                    logger.note(format_args!("folder \"{}\" failed: {e}", folder.name));
                    self.counts.email.failed += 1;
                }
            }
        }
        Ok(())
    }

    fn finish(self, result: Result<(), Error>) -> RunOutcome {
        let MaildirRun {
            mut run, counts, ..
        } = self;
        let logger = run.options().logger.clone();
        let summary = run.summary();
        summary.record(&logger, ObjectType::Mailbox, counts.mailbox);
        summary.record(&logger, ObjectType::Email, counts.email);
        match result {
            Ok(()) => run.finish(RetryStats::default(), GcFailure::Abort),
            Err(error) => run.abort(error, RetryStats::default()),
        }
    }

    fn upsert_mailboxes<'r>(
        &mut self,
        source: SourceId,
        folders: &'r [ResolvedFolder],
    ) -> Result<HashMap<&'r str, LocalId>, Error> {
        let tx = self.run.archive().transaction()?;
        let store = tx.store();
        let ids = store.maildir_ids(source);
        let mailboxes = store.mailboxes();
        let planned = folders
            .iter()
            .map(|folder| {
                Ok(match ids.folder_id(&folder.name)? {
                    Some(id) => {
                        let (role, released) =
                            FolderRole::existing_row(folder.role, &mailboxes, id, &[])?;
                        (Some((id, released)), role)
                    }
                    None => (None, folder.role.map(MailboxRole::from)),
                })
            })
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut local_ids: HashMap<&str, LocalId> = HashMap::with_capacity(folders.len());
        let mut stored = TypeCounts::default();
        let mut named_roles = Vec::new();
        for (folder, (existing, role)) in folders.iter().zip(planned) {
            let parent = match folder.parent_path.as_deref() {
                Some(p) => match local_ids.get(p) {
                    Some(&id) => Some(id),
                    None => ids.folder_id(p).ok().flatten(),
                },
                None => None,
            };
            let record = MailboxRecord {
                name: &folder.leaf,
                parent,
                role,
                sort_order: 0,
                subscribed: if folder.is_ephemeral() {
                    Subscribed::No
                } else {
                    Subscribed::Yes
                },
            };
            let id = match existing {
                Some((id, released)) => {
                    Upserted::from(released.or(mailboxes.update(id, &record)?))
                        .count_listed(&mut stored);
                    id
                }
                None => {
                    if let Some(role) = folder.role.and_then(FolderRole::name_role)
                        && mailboxes.unique_role(Some(role), None)?.is_some()
                    {
                        named_roles.push((Box::from(folder.decoded_name.as_str()), role));
                    }
                    let id = mailboxes.insert(&record)?;
                    ids.insert_folder(&folder.name, id)?;
                    Upserted::Created.count_listed(&mut stored);
                    id
                }
            };
            local_ids.insert(&folder.name, id);
        }
        tx.commit()?;
        self.counts.mailbox.add(&stored);
        self.run.summary().named_roles.extend(named_roles);
        Ok(local_ids)
    }

    fn sweep_vanished(
        &mut self,
        source: SourceId,
        local: HashMap<String, LocalId>,
        resolved: &[ResolvedFolder],
        without_cur: &HashSet<String>,
        filters: &FolderFilters,
    ) -> Result<(), Error> {
        let selection = filters.selection();
        let logger = &self.logger().clone();
        let on_disk: HashSet<&str> = resolved.iter().map(|f| f.name.as_str()).collect();
        let mut held = 0;
        let mut vanished: Vec<(String, LocalId)> = local
            .into_iter()
            .filter(|(name, _)| !on_disk.contains(name.as_str()))
            .filter(|(name, _)| selection == Selection::Whole || filters.selects_archived(name))
            .filter(|(name, _)| {
                if !without_cur.contains(name.as_str()) {
                    return true;
                }
                logger.warn(format_args!(
                    "folder \"{name}\" is still on disk without cur/; it and its messages are kept"
                ));
                held += 1;
                false
            })
            .collect();
        FolderPath::sort_children_first_by(&mut vanished, DELIMITER, |(name, _)| name);
        self.counts.mailbox.failed += held;
        let mut swept = TypeCounts::default();
        let mut emails_deleted = 0;
        VanishedSweep::new(
            self.run.store(),
            OnRowError::Abort,
            Children::RefuseSubfolders,
        )
        .run(
            ObjectType::Mailbox,
            &vanished,
            &mut swept,
            |store, name, _| {
                let ids = store.maildir_ids(source);
                let rows = store.emails();
                for local in ids.items_in(name)?.into_values() {
                    rows.delete(local)?;
                    emails_deleted += 1;
                }
                ids.delete_items_in(name)?;
                ids.delete_folder(name)
            },
            |name, _, failure| {
                if let RowFailure::LiveChildren = failure {
                    logger.note(format_args!(
                        "folder \"{name}\" vanished from disk but still has child mailboxes in \
                         the archive; not deleted"
                    ));
                }
            },
        )?;
        self.counts.mailbox.add(&swept);
        self.counts.email.deleted += emails_deleted;
        Ok(())
    }

    fn reconcile_folder(
        &mut self,
        source: SourceId,
        folder: &ResolvedFolder,
        mailbox: LocalId,
    ) -> Result<(), Error> {
        let listing = DiskListing::read(&folder.path)
            .map_err(|e| Error::Partial(format!("list {:?}: {e}", folder.path)))?;
        let counts = &mut self.counts.email;
        counts.failed += listing.io_failures;
        let store = self.run.store();
        let local = store.maildir_ids(source).items_in(&folder.name)?;
        let mut diff = FolderDiff::compute(listing.entries, &local);
        let logger = &self.run.options().logger.clone();
        if listing.io_failures != 0 {
            logger.note(format_args!(
                "folder \"{}\": {} entries could not be read; vanished messages are kept until a complete listing",
                folder.name, listing.io_failures
            ));
            diff.vanished.clear();
        }
        logger.progress(format_args!(
            "Folder \"{}\": {} new, {} vanished, {} present",
            folder.name,
            Grouped(diff.new.len() as u64),
            Grouped(diff.vanished.len() as u64),
            Grouped(diff.present.len() as u64)
        ));
        let stored = StoredKeywords::load(store, source, &folder.name).unwrap_or_default();
        let deleted = self.deleted;
        let mut written = TypeCounts::default();
        let tx = self.run.archive().transaction()?;
        FolderWriter {
            store: tx.store(),
            source,
            folder: &folder.name,
            mailbox,
            deleted,
        }
        .apply(&diff, &stored, &mut written, &mut self.progress, logger);
        tx.commit()?;
        self.counts.email.add(&written);
        Ok(())
    }

    fn dry_run(
        &mut self,
        source: Option<SourceId>,
        folders: &[ResolvedFolder],
        without_cur: &HashSet<String>,
        filters: &FolderFilters,
    ) -> Result<(), Error> {
        let selection = filters.selection();
        let logger = &self.logger().clone();
        let store = self.run.store();
        let ids = source.map(|source| store.maildir_ids(source));
        let local_mailboxes = match ids {
            Some(ids) => ids.folders()?,
            None => HashMap::new(),
        };
        let failed = &mut self.counts.email.failed;
        let mut mailbox = PlanCounts::default();
        let mut email = PlanCounts::default();
        let on_disk: HashSet<&str> = folders.iter().map(|f| f.name.as_str()).collect();
        let mailboxes = store.mailboxes();
        let mut released = Vec::new();
        for folder in folders {
            if let Some(&id) = local_mailboxes.get(&folder.name) {
                released.extend(FolderRole::released_role(folder.role, &mailboxes, id, &[])?);
            }
        }
        let mut named_roles = Vec::new();
        for folder in folders
            .iter()
            .filter(|f| !local_mailboxes.contains_key(&f.name))
        {
            mailbox.new += 1;
            if let Some(role) = folder.role.and_then(FolderRole::name_role)
                && (released.iter().any(|r| r == role)
                    || mailboxes.unique_role(Some(role), None)?.is_some())
            {
                named_roles.push((Box::from(folder.decoded_name.as_str()), role));
            }
        }
        mailbox.present = folders.len() as u64 - mailbox.new;
        for folder in folders.iter().filter(|f| !f.is_ephemeral()) {
            let listing = match DiskListing::read(&folder.path) {
                Ok(listing) => listing,
                Err(e) => {
                    logger.warn(format_args!("cannot list folder \"{}\": {e}", folder.name));
                    *failed += 1;
                    continue;
                }
            };
            *failed += listing.io_failures;
            let local = match ids {
                Some(ids) => ids.items_in(&folder.name)?,
                None => HashMap::new(),
            };
            let disk: HashSet<&str> = listing
                .entries
                .iter()
                .map(|e| e.unique_id.as_str())
                .collect();
            let present = disk.iter().filter(|u| local.contains_key(**u)).count() as u64;
            email.new += disk.len() as u64 - present;
            email.present += present;
            if listing.io_failures == 0 {
                email.vanished +=
                    local.keys().filter(|k| !disk.contains(k.as_str())).count() as u64;
            }
        }
        let held: Vec<&str> = local_mailboxes
            .keys()
            .map(String::as_str)
            .filter(|n| without_cur.contains(*n))
            .collect();
        for name in local_mailboxes
            .keys()
            .filter(|n| !on_disk.contains(n.as_str()))
            .filter(|n| selection == Selection::Whole || filters.selects_archived(n))
        {
            if without_cur.contains(name.as_str()) {
                logger.warn(format_args!(
                    "folder \"{name}\" is still on disk without cur/; it and its messages are kept"
                ));
                self.counts.mailbox.failed += 1;
                continue;
            }
            if held.iter().any(|h| {
                h.strip_prefix(name.as_str())
                    .is_some_and(|rest| rest.starts_with(DELIMITER))
            }) {
                logger.note(format_args!(
                    "folder \"{name}\" vanished from disk but still has child mailboxes in \
                     the archive; not deleted"
                ));
                self.counts.mailbox.failed += 1;
                continue;
            }
            mailbox.vanished += 1;
            if let Some(ids) = ids {
                email.vanished += ids.items_in(name)?.len() as u64;
            }
        }
        let summary = self.run.summary();
        *summary.plan(ObjectType::Mailbox) = mailbox;
        *summary.plan(ObjectType::Email) = email;
        summary.named_roles.extend(named_roles);
        Ok(())
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/import/maildir/run/tests.rs"]
mod tests;
