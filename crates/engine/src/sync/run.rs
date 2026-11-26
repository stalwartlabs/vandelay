/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use crate::archive::sources::{SourceChange, SourceKey, SourceKind};
use crate::archive::{Archive, SourceId, Store};
use crate::error::Error;
use crate::net::http::{LoggedUrl, RetryStats};
use crate::sync::{RunMode, RunOptions, RunOutcome, Summary, SummaryType, TypeCounts};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceClaim {
    Registered(SourceId),
    DryRun(Option<SourceId>),
}

impl SourceClaim {
    pub fn id(&self) -> Option<SourceId> {
        match *self {
            SourceClaim::Registered(id) => Some(id),
            SourceClaim::DryRun(id) => id,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct SourceLabel<'a> {
    pub name: Option<&'a str>,
    pub username: &'a str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GcFailure {
    Abort,
    Warn,
    WarnAsPartial,
}

pub struct ImportRun {
    archive: Archive,
    claim: SourceClaim,
    options: RunOptions,
    summary: Summary,
}

impl ImportRun {
    pub fn start(
        options: RunOptions,
        key: &SourceKey<'_>,
        label: SourceLabel<'_>,
        change: SourceChange,
    ) -> Result<ImportRun, Error> {
        let archive = Archive::open(&options.archive)?;
        ImportRun::start_on(archive, options, key, label, change)
    }

    pub fn start_on(
        archive: Archive,
        options: RunOptions,
        key: &SourceKey<'_>,
        label: SourceLabel<'_>,
        change: SourceChange,
    ) -> Result<ImportRun, Error> {
        let sources = archive.store().sources();
        let sql_error = |e| ImportRun::source_sql_error(key.kind, e);
        if change == SourceChange::Reject {
            if let Some((url, account)) = sources.conflicting(key).map_err(sql_error)? {
                return Err(ImportRun::source_changed(key.kind, &url, &account));
            }
            for &rival in key.kind.rivals() {
                if let Some((url, account)) = sources.recorded(rival).map_err(sql_error)? {
                    return Err(ImportRun::rival_recorded(key.kind, rival, &url, &account));
                }
            }
        }
        let claim = match options.mode {
            RunMode::Apply => SourceClaim::Registered(
                sources
                    .upsert(key, label.name, label.username)
                    .map_err(sql_error)?,
            ),
            RunMode::DryRun => SourceClaim::DryRun(sources.find(key).map_err(sql_error)?),
        };
        Ok(ImportRun {
            archive,
            claim,
            options,
            summary: Summary::default(),
        })
    }

    #[cold]
    fn source_sql_error(kind: SourceKind, e: rusqlite::Error) -> Error {
        match kind {
            SourceKind::Jmap
            | SourceKind::CalDav
            | SourceKind::CardDav
            | SourceKind::WebDav
            | SourceKind::LocalDav => Error::partial(e),
            SourceKind::Imap
            | SourceKind::Maildir
            | SourceKind::ManageSieve
            | SourceKind::Takeout
            | SourceKind::ExchangeEws
            | SourceKind::ExchangeGraph
            | SourceKind::Gmail
            | SourceKind::Google
            | SourceKind::Settings
            | SourceKind::Zimbra
            | SourceKind::ZimbraFiles => Error::from(e),
        }
    }

    #[cold]
    fn source_changed(kind: SourceKind, url: &str, account: &str) -> Error {
        Error::SourceChange(match kind {
            SourceKind::Imap
            | SourceKind::Maildir
            | SourceKind::ManageSieve
            | SourceKind::Takeout
            | SourceKind::LocalDav => {
                format!(
                    "archive already records {kind} source {url} / {account}; \
                     re-run with --allow-source-change or use a fresh archive"
                )
            }
            SourceKind::CalDav | SourceKind::CardDav | SourceKind::WebDav => format!(
                "archive already records {kind} source ({url}, account {}); \
                 pass --allow-source-change to import a different account, \
                 or --replace-source to drop the recorded one",
                LoggedUrl(account)
            ),
            SourceKind::Jmap => format!(
                "archive already records JMAP source ({}, account {account}); \
                 pass --allow-source-change to import a different account",
                LoggedUrl(url)
            ),
            SourceKind::Gmail
            | SourceKind::Google
            | SourceKind::Settings
            | SourceKind::Zimbra
            | SourceKind::ZimbraFiles => {
                format!(
                    "archive already records {kind} source ({}, account {account}); \
                 pass --allow-source-change to import a different account",
                    LoggedUrl(url)
                )
            }
            SourceKind::ExchangeEws | SourceKind::ExchangeGraph => format!(
                "archive already records {kind} source ({url}, account {account}); \
                 pass --allow-source-change to import a different account"
            ),
        })
    }

    #[cold]
    fn rival_recorded(kind: SourceKind, rival: SourceKind, url: &str, account: &str) -> Error {
        Error::SourceChange(format!(
            "archive already records {} source ({}, account {account}); {} and {} imports \
             of one account cannot share an archive, so it would be imported twice; use a fresh archive",
            rival.label(),
            LoggedUrl(url),
            rival.label(),
            kind.label()
        ))
    }

    pub fn archive(&mut self) -> &mut Archive {
        &mut self.archive
    }

    pub fn store(&self) -> Store<'_> {
        self.archive.store()
    }

    pub fn claim(&self) -> &SourceClaim {
        &self.claim
    }

    pub fn options(&self) -> &RunOptions {
        &self.options
    }

    pub fn summary(&mut self) -> &mut Summary {
        &mut self.summary
    }

    pub fn counts(&mut self, ty: impl Into<SummaryType>) -> &mut TypeCounts {
        self.summary.counts(ty)
    }

    pub fn checkpoint(&self) -> Result<(), Error> {
        self.options.checkpoint(self.archive.store().connection())
    }

    pub fn finish(mut self, stats: RetryStats, gc: GcFailure) -> RunOutcome {
        if !self.options.cancel.is_running() {
            return self.abort(Error::Cancelled, stats);
        }
        self.summary.set_retry_stats(stats);
        let mut error = None;
        if self.options.mode == RunMode::Apply
            && !self.summary.any_failed()
            && let Err(e) = self.collect_garbage()
        {
            match gc {
                GcFailure::Abort => error = Some(Error::from(e)),
                GcFailure::Warn => self
                    .options
                    .logger
                    .warn(format_args!("blob GC skipped: {}", Error::from(e))),
                GcFailure::WarnAsPartial => self
                    .options
                    .logger
                    .warn(format_args!("blob GC skipped: {}", Error::partial(e))),
            }
        }
        RunOutcome {
            summary: self.summary,
            error,
        }
    }

    pub fn abort(mut self, error: Error, stats: RetryStats) -> RunOutcome {
        self.summary.set_retry_stats(stats);
        RunOutcome {
            summary: self.summary,
            error: Some(error),
        }
    }

    fn collect_garbage(&self) -> rusqlite::Result<usize> {
        let tx = self.archive.store().begin()?;
        let removed = tx.store().blobs().gc_orphans()?;
        tx.commit()?;
        Ok(removed)
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/sync/run/tests.rs"]
mod tests;
