/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::archive::rows::{MailboxRecord, MailboxRole, Subscribed, Write};
use crate::archive::sources::{SourceKey, SourceKind};
use crate::archive::{Archive, LocalId, SourceId};
use crate::error::Error;
use crate::imap::automap::FolderRole;
use crate::imap::client::Capability;
use crate::imap::command::Command;
use crate::imap::session::{IMAP, ImapSession};
use crate::import::{Selection, Upserted};
use crate::logging::{Logger, Phase};
use crate::net::backoff::BackoffState;
use crate::net::stream::{Connector, Endpoint};
use crate::sync::run::{GcFailure, ImportRun, SourceClaim, SourceLabel};
use crate::sync::tree::FolderPath;
use crate::sync::vanish::{Children, OnRowError, RowFailure, VanishedSweep};
use crate::sync::{RunMode, RunOptions, RunOutcome, Summary, TypeCounts};
use crate::types::ObjectType;

use super::control::Control;
use super::folders::{
    DiscoveredFolder, FolderFilters, INBOX, NamespacePrefixes, Namespaces, Resolution,
    ResolvedFolder,
};
use super::gmail::{ARCHIVE_FOLDER, Enumeration, Labels, Listing};
use super::pool::{WorkerArgs, WorkerPool};
use super::{DeletedMessages, ImapImport, MimeKeywords};

const DEFAULT_DELIMITER: char = '/';

#[derive(Clone)]
pub(super) struct MessageOptions {
    pub fetch_batch: usize,
    pub deleted: DeletedMessages,
    pub mime_keywords: MimeKeywords,
    pub logger: Logger,
}

#[derive(Default)]
pub(super) struct Counts {
    pub mailbox: TypeCounts,
    pub email: TypeCounts,
}

pub(super) struct FolderScan<'l> {
    pub enumeration: Enumeration,
    pub labels: Option<&'l Labels>,
}

enum Planned {
    Update(LocalId, Option<MailboxRole<'static>>, Write),
    Insert(Option<MailboxRole<'static>>),
    Skip,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ListShape {
    Empty,
    WithoutInbox,
    WithInbox,
}

struct Discovered {
    resolved: Vec<ResolvedFolder>,
    listing: Option<Listing>,
    listed: HashSet<String>,
    claimed: Vec<&'static str>,
    shape: ListShape,
}

pub(super) struct ImapRun {
    pub run: ImportRun,
    pub control: Control,
    pub counts: Counts,
}

impl ImapImport {
    pub fn run(self, options: RunOptions) -> RunOutcome {
        let failed = |error: Error| RunOutcome {
            summary: Summary::default(),
            error: Some(error),
        };
        let archive = match Archive::open(&options.archive) {
            Ok(archive) => archive,
            Err(e) => return failed(e.into()),
        };
        let ImapImport {
            url,
            auth,
            cleartext,
            compress,
            include,
            exclude,
            exclude_special,
            folder,
            scope,
            namespaces,
            automap,
            deleted,
            mime_keywords,
            fetch_batch,
            imap_connections,
            source_change,
        } = self;
        let session = match Endpoint::parse(&url, &IMAP).and_then(|endpoint| {
            let connector = Connector::new(&options.tls).map_err(Error::connection)?;
            let client_options = options.client_options();
            let auth = auth.sign_in(&client_options)?;
            Ok(ImapSession::new(
                connector,
                endpoint,
                cleartext,
                auth,
                compress,
                client_options,
            ))
        }) {
            Ok(session) => Arc::new(session),
            Err(e) => return failed(e),
        };
        let session_url = session.session_url();
        let (client, account_id) = match session.open() {
            Ok(opened) => opened,
            Err(e) => return failed(e),
        };
        let key = SourceKey {
            kind: SourceKind::Imap,
            url: &session_url,
            account_id: &account_id,
        };
        let label = SourceLabel {
            name: Some(&account_id),
            username: &account_id,
        };
        let max_retries = options.max_retries;
        let messages = MessageOptions {
            fetch_batch: fetch_batch.max(1),
            deleted,
            mime_keywords,
            logger: options.logger.clone(),
        };
        let run = match ImportRun::start_on(archive, options, &key, label, source_change) {
            Ok(run) => run,
            Err(e) => return failed(e),
        };
        let backoff = BackoffState::new(session.cancel());
        let mut imap = ImapRun {
            run,
            control: Control::new(client, session.clone(), max_retries, backoff.clone()),
            counts: Counts::default(),
        };
        let filters = FolderFilters {
            include,
            exclude,
            exclude_special,
            explicit: folder,
            scope,
            automap,
            namespaces,
            prefixes: NamespacePrefixes::default(),
        };
        let workers = WorkerArgs {
            session,
            max_retries,
            backoff,
        };
        let result = imap.execute(filters, messages, workers, imap_connections);
        imap.finish(result)
    }
}

impl ImapRun {
    fn logger(&self) -> &Logger {
        &self.run.options().logger
    }

    fn execute(
        &mut self,
        mut filters: FolderFilters,
        messages: MessageOptions,
        workers: WorkerArgs,
        connections: usize,
    ) -> Result<(), Error> {
        filters.prefixes = match (self.control.namespaces(), filters.namespaces) {
            (Ok(Some(prefixes)), _) => prefixes,
            (Ok(None), Namespaces::Personal) => {
                self.logger().warn(format_args!(
                    "the server does not support NAMESPACE; folders of other users and shared folders cannot be told apart and are imported"
                ));
                NamespacePrefixes::default()
            }
            (Ok(None), Namespaces::All) => NamespacePrefixes::default(),
            (Err(Error::Partial(e)), Namespaces::Personal) => {
                return Err(Error::Partial(format!(
                    "{e}; without NAMESPACE the folders of other users and shared folders cannot be told apart, so the account is not imported"
                )));
            }
            (Err(e), Namespaces::Personal) => return Err(e),
            (Err(Error::Cancelled), Namespaces::All) => return Err(Error::Cancelled),
            (Err(e), Namespaces::All) => {
                self.logger()
                    .progress(format_args!("NAMESPACE failed ({e}); using no prefix"));
                NamespacePrefixes::default()
            }
        };
        self.logger()
            .phase(ObjectType::Mailbox.into(), Phase::Enumerating);
        let Discovered {
            resolved,
            listing,
            listed,
            claimed,
            shape,
        } = self.discover(&filters)?;
        let enumeration = Enumeration::detect(&self.control, &resolved);
        let source = match *self.run.claim() {
            SourceClaim::DryRun(source) => {
                if let Some(source) = source {
                    self.refuse_short_list(source, shape)?;
                }
                return self.dry_run(source, &resolved, enumeration, &filters, &listed, &claimed);
            }
            SourceClaim::Registered(source) => source,
        };
        self.refuse_short_list(source, shape)?;
        self.run.checkpoint()?;
        self.sync_mailboxes(source, &resolved, enumeration, &filters, &listed, &claimed)?;
        let labels = match (enumeration, listing) {
            (Enumeration::AllMail, Some(listing)) => {
                Some(Labels::new(self.run.store(), source, &resolved, listing)?)
            }
            _ => None,
        };
        self.logger()
            .phase(ObjectType::Email.into(), Phase::Fetching);
        self.logger().progress_start(ObjectType::Email.into(), None);
        let mut pool = WorkerPool::start(workers, connections.max(1));
        if pool.workers() == 0 {
            self.logger().info(format_args!(
                "no free IMAP connection for fetch workers; fetching on the control connection"
            ));
        }
        let scan = FolderScan {
            enumeration,
            labels: labels.as_ref(),
        };
        let result = self.sync_folders(source, &mut pool, &resolved, &messages, &scan);
        pool.shutdown();
        if let Some(labels) = &labels {
            self.counts.mailbox.created += labels.created_mailboxes();
            self.counts.mailbox.fetched += labels.created_mailboxes();
        }
        result
    }

    fn finish(self, result: Result<(), Error>) -> RunOutcome {
        let ImapRun {
            mut run,
            mut control,
            counts,
        } = self;
        if run.options().mode == RunMode::Apply {
            control.logout();
        }
        let logger = run.options().logger.clone();
        let summary = run.summary();
        summary.record(&logger, ObjectType::Mailbox, counts.mailbox);
        summary.record(&logger, ObjectType::Email, counts.email);
        let stats = control.stats();
        match result {
            Ok(()) => run.finish(stats, GcFailure::Warn),
            Err(error) => run.abort(error, stats),
        }
    }

    fn discover(&mut self, filters: &FolderFilters) -> Result<Discovered, Error> {
        let client = self.control.client();
        let extended = client.has(Capability::ListExtended);
        let list_status = extended && client.has(Capability::ListStatus);
        let mut returns: Vec<&str> = Vec::with_capacity(4);
        if extended {
            if client.has(Capability::SpecialUse) {
                returns.push("SPECIAL-USE");
            }
            returns.push("SUBSCRIBED");
            if list_status {
                returns.push("CHILDREN");
                returns.push("STATUS (UIDVALIDITY UIDNEXT MESSAGES)");
            }
        }
        let mut untagged = self
            .control
            .run_collect(&Command::List {
                reference: "",
                patterns: &["*"],
                selection: &[],
                returns: &returns,
            })?
            .untagged;
        if !list_status
            && let Ok(lsub) = self.control.run_collect(&Command::Lsub {
                reference: "",
                pattern: "*",
            })
        {
            untagged.extend(lsub.untagged);
        }
        let discovered = DiscoveredFolder::collect(&untagged, self.control.name_encoding())
            .map_err(|e| Error::Partial(format!("LIST parse: {e}")))?;
        let shape = if discovered.iter().any(|f| f.name == INBOX) {
            ListShape::WithInbox
        } else if discovered.is_empty() {
            ListShape::Empty
        } else {
            ListShape::WithoutInbox
        };
        let listing = self
            .control
            .client()
            .has(Capability::GmailExt)
            .then(|| Listing::new(&discovered));
        let listed = match filters.selection() {
            Selection::Whole => HashSet::new(),
            Selection::Narrowed => discovered.iter().map(|f| f.name.clone()).collect(),
        };
        let Resolution {
            folders: mut resolved,
            ambiguous,
            claimed,
        } = filters.apply(discovered);
        FolderRole::warn_ambiguous(self.logger(), &ambiguous);
        ResolvedFolder::sort_parents_first(&mut resolved);
        Ok(Discovered {
            resolved,
            listing,
            listed,
            claimed,
            shape,
        })
    }

    fn refuse_short_list(&self, source: SourceId, shape: ListShape) -> Result<(), Error> {
        let ids = self.run.store().imap_ids(source);
        let missing = match shape {
            ListShape::Empty
                if !ids.folders()?.is_empty() || !ids.folders_with_items()?.is_empty() =>
            {
                "any folder"
            }
            ListShape::WithoutInbox
                if ids.folders()?.contains_key(INBOX)
                    || ids.folders_with_items()?.contains(INBOX) =>
            {
                INBOX
            }
            ListShape::Empty | ListShape::WithoutInbox | ListShape::WithInbox => return Ok(()),
        };
        Err(Error::Partial(format!(
            "LIST did not return {missing} although the archive holds it; nothing is deleted"
        )))
    }

    fn sync_mailboxes(
        &mut self,
        source: SourceId,
        resolved: &[ResolvedFolder],
        enumeration: Enumeration,
        filters: &FolderFilters,
        listed: &HashSet<String>,
        claimed: &[&'static str],
    ) -> Result<(), Error> {
        let selection = filters.selection();
        let ids = self.run.store().imap_ids(source);
        let local = ids.folders()?;
        let server: HashSet<&str> = resolved.iter().map(|f| f.name.as_str()).collect();
        let item_only: Vec<String> = ids
            .folders_with_items()?
            .into_iter()
            .filter(|name| !local.contains_key(name) && !server.contains(name.as_str()))
            .collect();
        self.upsert_mailboxes(source, resolved, enumeration, claimed)?;
        let delimiter = resolved
            .iter()
            .find_map(|f| f.delimiter)
            .unwrap_or(DEFAULT_DELIMITER);
        let mut vanished: Vec<(String, LocalId)> = local
            .into_iter()
            .filter(|(name, _)| name != ARCHIVE_FOLDER && !server.contains(name.as_str()))
            .collect();
        if selection == Selection::Narrowed {
            let mailboxes = self.run.store().mailboxes();
            let mut selected = Vec::with_capacity(vanished.len());
            for (name, id) in vanished {
                if !listed.contains(&name)
                    && filters.selects_archived(&name, mailboxes.facts(id)?.as_ref())
                {
                    selected.push((name, id));
                }
            }
            vanished = selected;
        }
        FolderPath::sort_children_first_by(&mut vanished, delimiter, |(name, _)| name);
        let logger = &self.logger().clone();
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
                let ids = store.imap_ids(source);
                let rows = store.emails();
                for local in ids.items_in(name)?.into_values() {
                    rows.delete(local)?;
                    emails_deleted += 1;
                }
                ids.delete_items_in(name)?;
                store.imap_folder_state(source).delete(name)?;
                ids.delete_folder(name)
            },
            |name, _, failure| {
                if let RowFailure::LiveChildren = failure {
                    logger.note(format_args!(
                        "folder \"{name}\" vanished from the server but still has child mailboxes in the archive; not deleted"
                    ));
                }
            },
        )?;
        self.counts.mailbox.add(&swept);
        self.counts.email.deleted += emails_deleted;
        for name in &item_only {
            let tx = self.run.store().begin()?;
            let store = tx.store();
            let ids = store.imap_ids(source);
            let rows = store.emails();
            let mut deleted = 0;
            for local in ids.items_in(name)?.into_values() {
                rows.delete(local)?;
                deleted += 1;
            }
            ids.delete_items_in(name)?;
            store.imap_folder_state(source).delete(name)?;
            tx.commit()?;
            self.counts.email.deleted += deleted;
        }
        Ok(())
    }

    fn upsert_mailboxes(
        &mut self,
        source: SourceId,
        folders: &[ResolvedFolder],
        enumeration: Enumeration,
        claimed: &[&'static str],
    ) -> Result<(), Error> {
        let logger = &self.logger().clone();
        let tx = self.run.store().begin()?;
        let store = tx.store();
        let ids = store.imap_ids(source);
        let mailboxes = store.mailboxes();
        let planned = folders
            .iter()
            .map(|folder| {
                Ok(match ids.folder_id(&folder.name)? {
                    Some(id) => {
                        let (role, released) =
                            FolderRole::existing_row(folder.role, &mailboxes, id, claimed)?;
                        Planned::Update(id, role, released)
                    }
                    None if enumeration.archives_mailbox(folder) => {
                        Planned::Insert(folder.role.map(MailboxRole::from))
                    }
                    None => Planned::Skip,
                })
            })
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut local_ids: HashMap<&str, LocalId> = HashMap::with_capacity(folders.len());
        let mut stored = TypeCounts::default();
        let mut named_roles = Vec::new();
        for (folder, plan) in folders.iter().zip(planned) {
            let (existing, role) = match plan {
                Planned::Update(id, role, released) => (Some((id, released)), role),
                Planned::Insert(role) => (None, role),
                Planned::Skip => continue,
            };
            let parent = match folder.parent_path.as_deref() {
                Some(path) => {
                    let found = match local_ids.get(path) {
                        Some(&id) => Some(id),
                        None => ids.folder_id(path)?,
                    };
                    if found.is_none() {
                        logger.note(format_args!(
                            "parent \"{path}\" of folder \"{}\" could not be resolved; stored at the top level",
                            folder.name
                        ));
                    }
                    found
                }
                None => None,
            };
            let record = MailboxRecord {
                name: &folder.leaf,
                parent,
                role,
                sort_order: 0,
                subscribed: if folder.subscribed {
                    Subscribed::Yes
                } else {
                    Subscribed::No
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
                        named_roles.push((Box::from(folder.name.as_str()), role));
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
        Ok(())
    }

    fn sync_folders(
        &mut self,
        source: SourceId,
        pool: &mut WorkerPool,
        resolved: &[ResolvedFolder],
        messages: &MessageOptions,
        scan: &FolderScan<'_>,
    ) -> Result<(), Error> {
        let folders = resolved.iter().filter(|f| scan.enumeration.includes(f));
        let mut labelled = false;
        for (i, folder) in folders.enumerate() {
            self.run.checkpoint()?;
            if i > 0 {
                self.control.noop();
                pool.grow();
            }
            let failed = self.counts.email.failed;
            match self.reconcile_folder(source, pool, folder, messages, scan) {
                Ok(()) => {
                    labelled |= scan.enumeration.files_by_label(folder)
                        && self.counts.email.failed == failed;
                }
                Err(e) if e.aborts_run() => return Err(e),
                Err(e) => {
                    messages
                        .logger
                        .note(format_args!("folder \"{}\" failed: {e}", folder.name));
                    self.counts.email.failed += 1;
                }
            }
        }
        if labelled {
            self.drop_unenumerated(source, resolved, scan.enumeration)?;
        }
        Ok(())
    }

    fn drop_unenumerated(
        &mut self,
        source: SourceId,
        resolved: &[ResolvedFolder],
        enumeration: Enumeration,
    ) -> Result<(), Error> {
        let tx = self.run.store().begin()?;
        let store = tx.store();
        let ids = store.imap_ids(source);
        let rows = store.emails();
        let mut deleted = 0;
        for folder in resolved.iter().filter(|f| !enumeration.includes(f)) {
            for local in ids.items_in(&folder.name)?.into_values() {
                rows.delete(local)?;
                deleted += 1;
            }
            ids.delete_items_in(&folder.name)?;
            store.imap_folder_state(source).delete(&folder.name)?;
        }
        tx.commit()?;
        self.counts.email.deleted += deleted;
        Ok(())
    }
}
