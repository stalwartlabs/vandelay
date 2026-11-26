/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

mod coordinator;
pub mod labels;
mod messages;

use std::collections::HashMap;

use regex::Regex;

use crate::archive::sources::{SourceChange, SourceKey, SourceKind};
use crate::archive::{Archive, SourceId};
use crate::error::Error;
use crate::gmail::{GmailApi, GmailClient};
use crate::imap::automap::Automap;
use crate::import::imap::folders::{FolderFilters, FolderScope, NamespacePrefixes, Namespaces};
use crate::jmap::session::SessionUrl;
use crate::logging::Phase;
use crate::net::token::TokenSource;
use crate::sync::diff::IdDiff;
use crate::sync::run::{GcFailure, ImportRun, SourceClaim, SourceLabel};
use crate::sync::{NotCopied, PlanCounts, RunOptions, RunOutcome, TypeCounts};
use crate::types::ObjectType;

use self::coordinator::{GmailCoordinator, Listing};
use self::labels::Labels;

pub const MAX_CONNECTIONS: usize = 16;

pub struct GmailImport {
    pub api_base: String,
    pub user: String,
    pub token: TokenSource,
    pub include: Vec<Regex>,
    pub exclude: Vec<Regex>,
    pub exclude_special: Vec<String>,
    pub connections: usize,
    pub source_change: SourceChange,
}

impl GmailImport {
    pub fn run(self, options: RunOptions) -> RunOutcome {
        let logger = options.logger.clone();
        let api_base = self.api_base.trim_end_matches('/');
        let account = self.user.to_lowercase();
        let api = GmailApi::new(
            GmailClient::new(self.token, options.client_options()),
            api_base,
            &account,
        );
        let total = match api.messages_total() {
            Ok(total) => total,
            Err(err) => return RunOutcome::failed(err.into()),
        };
        let archive = match Archive::open(&options.archive) {
            Ok(archive) => archive,
            Err(err) => return RunOutcome::failed(err.into()),
        };
        let archived = SessionUrl(api_base).archived();
        let key = SourceKey {
            kind: SourceKind::Gmail,
            url: &archived,
            account_id: &account,
        };
        let label = SourceLabel {
            name: Some(&self.user),
            username: &self.user,
        };
        let mut run = match ImportRun::start_on(archive, options, &key, label, self.source_change) {
            Ok(run) => run,
            Err(err) => return RunOutcome::failed(err),
        };
        logger.phase(ObjectType::Mailbox.into(), Phase::Enumerating);
        let filters = FolderFilters {
            include: self.include,
            exclude: self.exclude,
            exclude_special: self.exclude_special,
            explicit: Vec::new(),
            scope: FolderScope::All,
            automap: Automap::Enabled,
            namespaces: Namespaces::All,
            prefixes: NamespacePrefixes::default(),
        };
        let labels = match api.labels() {
            Ok(found) => Labels::new(&found, &filters),
            Err(err) => return run.abort(err.into(), api.client().stats()),
        };
        let source = match *run.claim() {
            SourceClaim::Registered(source) => source,
            SourceClaim::DryRun(source) => {
                let planned = GmailImport::dry_run(&run, &api, &labels, total, source);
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
        let ctx = GmailCoordinator {
            store: run.store(),
            api: &api,
            source,
            options: run.options(),
            labels: &labels,
            filters: &filters,
            workers: self.connections.clamp(1, MAX_CONNECTIONS),
        };
        let mut mailboxes = TypeCounts::default();
        let mut emails = TypeCounts::default();
        let result = ctx.reconcile_mail(total, &mut mailboxes, &mut emails);
        let summary = run.summary();
        summary.record(&logger, ObjectType::Mailbox, mailboxes);
        summary.record(&logger, ObjectType::Email, emails);
        if let Ok(1..) = result {
            summary.not_copied.push(NotCopied::note(format!(
                "Google Chat messages of {account} are not migrated"
            )));
        }
        let stats = api.client().stats();
        match result {
            Ok(_) => run.finish(stats, GcFailure::Warn),
            Err(err) => run.abort(err, stats),
        }
    }

    fn dry_run(
        run: &ImportRun,
        api: &GmailApi,
        labels: &Labels,
        total: u64,
        source: Option<SourceId>,
    ) -> Result<[(ObjectType, PlanCounts); 2], Error> {
        let ids = Listing::all_ids(api, total)?;
        let known = |ty: ObjectType| -> Result<HashMap<String, _>, Error> {
            match source {
                Some(source) => Ok(run.store().gmail_ids(source).all(ty)?),
                None => Ok(HashMap::new()),
            }
        };
        let plan = |diff: IdDiff<String>| PlanCounts {
            new: diff.new.len() as u64,
            present: diff.present.len() as u64,
            vanished: diff.vanished.len() as u64,
        };
        let mailboxes = labels.mailboxes().iter().map(|m| m.key.to_string());
        let emails = ids.iter().map(|id| id.to_string());
        Ok([
            (
                ObjectType::Mailbox,
                plan(IdDiff::compute(mailboxes, &known(ObjectType::Mailbox)?)),
            ),
            (
                ObjectType::Email,
                plan(IdDiff::compute(emails, &known(ObjectType::Email)?)),
            ),
        ])
    }
}

impl GmailCoordinator<'_> {
    fn reconcile_mail(
        &self,
        total: u64,
        mailboxes: &mut TypeCounts,
        emails: &mut TypeCounts,
    ) -> Result<u64, Error> {
        let listing = Listing::collect(self.api, self.labels, total)?;
        self.options.checkpoint(self.store.connection())?;
        let mut targets = self.upsert_mailboxes(mailboxes)?;
        let refiled = self.refile(&listing, &mut targets, mailboxes, emails)?;
        let logger = &self.options.logger;
        logger.phase(ObjectType::Email.into(), Phase::Fetching);
        logger.progress_start(ObjectType::Email.into(), None);
        self.fetch(&listing, &refiled.wanted, emails)?;
        self.sweep_emails(&listing, &refiled.known, &targets, emails)?;
        self.sweep_mailboxes(mailboxes)?;
        Ok(refiled.chats)
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/import/gmail/tests.rs"]
mod tests;
