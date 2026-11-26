/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

mod coordinator;
mod files;
pub mod folders;
mod messages;

use std::collections::HashMap;
use std::sync::Arc;

use regex::Regex;
use smallvec::{SmallVec, smallvec};

use crate::archive::sources::{SourceChange, SourceKey, SourceKind};
use crate::archive::{Archive, LocalId, SourceId};
use crate::error::Error;
use crate::jmap::session::SessionUrl;
use crate::logging::Phase;
use crate::net::token::Secret;
use crate::sync::diff::IdDiff;
use crate::sync::run::{GcFailure, ImportRun, SourceClaim, SourceLabel};
use crate::sync::{PlanCounts, RunOptions, RunOutcome, TypeCounts};
use crate::types::ObjectType;
use crate::zimbra::{Endpoints, ZimbraApi, ZimbraClient};

use self::coordinator::{Listing, ZimbraCoordinator};
use self::files::Documents;
use self::folders::Folders;

pub const MAX_CONNECTIONS: usize = 16;

type Plans = SmallVec<[(ObjectType, PlanCounts); 2]>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZimbraContent {
    Mail,
    Files,
}

impl ZimbraContent {
    pub const fn kind(self) -> SourceKind {
        match self {
            ZimbraContent::Mail => SourceKind::Zimbra,
            ZimbraContent::Files => SourceKind::ZimbraFiles,
        }
    }

    const fn first_type(self) -> ObjectType {
        match self {
            ZimbraContent::Mail => ObjectType::Mailbox,
            ZimbraContent::Files => ObjectType::FileNode,
        }
    }
}

pub struct ZimbraImport {
    pub endpoints: Endpoints,
    pub account: String,
    pub token: Arc<Secret>,
    pub content: ZimbraContent,
    pub include: Vec<Regex>,
    pub exclude: Vec<Regex>,
    pub exclude_special: Vec<String>,
    pub connections: usize,
    pub source_change: SourceChange,
}

impl ZimbraImport {
    pub fn run(self, options: RunOptions) -> RunOutcome {
        let logger = options.logger.clone();
        let account = self.account.to_lowercase();
        let archived = SessionUrl(self.endpoints.admin.as_str())
            .archived()
            .into_owned();
        let api = ZimbraApi::new(
            ZimbraClient::new(self.endpoints, self.token, options.client_options()),
            &account,
        );
        let tree = match api.folders() {
            Ok(tree) => tree,
            Err(err) => return RunOutcome::failed(err.into()),
        };
        let archive = match Archive::open(&options.archive) {
            Ok(archive) => archive,
            Err(err) => return RunOutcome::failed(err.into()),
        };
        let key = SourceKey {
            kind: self.content.kind(),
            url: &archived,
            account_id: &account,
        };
        let label = SourceLabel {
            name: Some(&self.account),
            username: &self.account,
        };
        let mut run = match ImportRun::start_on(archive, options, &key, label, self.source_change) {
            Ok(run) => run,
            Err(err) => return RunOutcome::failed(err),
        };
        logger.phase(self.content.first_type().into(), Phase::Enumerating);
        let filters = Folders::filters(self.include, self.exclude, self.exclude_special);
        let folders = match self.content {
            ZimbraContent::Mail => Folders::new(&tree, &filters),
            ZimbraContent::Files => Folders::documents(&tree),
        };
        let folders = match folders {
            Ok(folders) => folders,
            Err(err) => return run.abort(err.into(), api.client().stats()),
        };
        let source = match *run.claim() {
            SourceClaim::Registered(source) => source,
            SourceClaim::DryRun(source) => {
                let planned = ZimbraImport::dry_run(&run, &api, &folders, source, self.content);
                let stats = api.client().stats();
                return match planned {
                    Ok(plans) => {
                        for (ty, diff) in plans {
                            let counts = TypeCounts {
                                created: diff.new,
                                ..TypeCounts::default()
                            };
                            *run.summary().plan(ty) = diff;
                            run.summary().record(&logger, ty, counts);
                        }
                        run.finish(stats, GcFailure::Warn)
                    }
                    Err(err) => run.abort(err, stats),
                };
            }
        };
        let ctx = ZimbraCoordinator {
            store: run.store(),
            api: &api,
            source,
            options: run.options(),
            folders: &folders,
            filters: &filters,
            workers: self.connections.clamp(1, MAX_CONNECTIONS),
        };
        let result = match self.content {
            ZimbraContent::Mail => {
                let mut mailboxes = TypeCounts::default();
                let mut emails = TypeCounts::default();
                let result = ctx.reconcile_mail(&mut mailboxes, &mut emails);
                let summary = run.summary();
                summary.record(&logger, ObjectType::Mailbox, mailboxes);
                summary.record(&logger, ObjectType::Email, emails);
                result
            }
            ZimbraContent::Files => {
                let mut files = TypeCounts::default();
                let result = ctx.reconcile_documents(&mut files);
                run.summary().record(&logger, ObjectType::FileNode, files);
                result
            }
        };
        let stats = api.client().stats();
        match result {
            Ok(()) => run.finish(stats, GcFailure::Warn),
            Err(err) => run.abort(err, stats),
        }
    }

    fn dry_run(
        run: &ImportRun,
        api: &ZimbraApi,
        folders: &Folders,
        source: Option<SourceId>,
        content: ZimbraContent,
    ) -> Result<Plans, Error> {
        let known = |ty: ObjectType| -> Result<HashMap<String, _>, Error> {
            match source {
                Some(source) => Ok(run.store().zimbra_ids(source).all(ty)?),
                None => Ok(HashMap::new()),
            }
        };
        let plan = |diff: IdDiff<String>| PlanCounts {
            new: diff.new.len() as u64,
            present: diff.present.len() as u64,
            vanished: diff.vanished.len() as u64,
        };
        let keys = folders.mailboxes().iter().map(|m| m.key.to_string());
        Ok(match content {
            ZimbraContent::Mail => {
                let listing = Listing::collect(api, folders)?;
                let emails = listing.entries.iter().map(|entry| entry.id.to_string());
                smallvec![
                    (
                        ObjectType::Mailbox,
                        plan(IdDiff::compute(keys, &known(ObjectType::Mailbox)?)),
                    ),
                    (
                        ObjectType::Email,
                        plan(IdDiff::compute(emails, &known(ObjectType::Email)?)),
                    ),
                ]
            }
            ZimbraContent::Files => {
                let documents = Documents::collect(api, folders)?;
                let nodes = keys.chain(documents.entries.iter().map(|entry| entry.id.to_string()));
                smallvec![(
                    ObjectType::FileNode,
                    plan(IdDiff::compute(nodes, &known(ObjectType::FileNode)?)),
                )]
            }
        })
    }
}

impl ZimbraCoordinator<'_> {
    fn reconcile_mail(
        &self,
        mailboxes: &mut TypeCounts,
        emails: &mut TypeCounts,
    ) -> Result<(), Error> {
        let listing = Listing::collect(self.api, self.folders)?;
        self.options.checkpoint(self.store.connection())?;
        let targets: Vec<LocalId> = self.upsert_mailboxes(mailboxes)?;
        let (known, wanted) = self.refile(&listing, &targets, emails)?;
        let logger = &self.options.logger;
        logger.phase(ObjectType::Email.into(), Phase::Fetching);
        logger.progress_start(ObjectType::Email.into(), None);
        self.fetch(&listing, &wanted, &targets, emails)?;
        self.sweep_emails(&listing, &known, &targets, emails)?;
        self.sweep_mailboxes(mailboxes)
    }

    fn reconcile_documents(&self, files: &mut TypeCounts) -> Result<(), Error> {
        let documents = Documents::collect(self.api, self.folders)?;
        self.options.checkpoint(self.store.connection())?;
        self.options
            .logger
            .phase(ObjectType::FileNode.into(), Phase::Fetching);
        self.reconcile_files(&documents, files)
    }
}
