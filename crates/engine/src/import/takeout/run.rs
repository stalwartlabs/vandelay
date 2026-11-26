/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use url::Url;

use crate::archive::sources::{SourceKey, SourceKind};
use crate::archive::{Archive, LocalId, SourceId};
use crate::error::Error;
use crate::imap::automap::Automap;
use crate::import::Progress;
use crate::logging::{Counted, Grouped, Logger, Phase};
use crate::net::http::RetryStats;
use crate::sync::run::{GcFailure, ImportRun, SourceClaim, SourceLabel};
use crate::sync::{RunOptions, RunOutcome, Summary, TypeCounts};
use crate::types::ObjectType;

use super::TakeoutImport;
use super::calendar::{CalendarFile, CalendarWriter};
use super::contacts::{ContactWriter, DEFAULT_ADDRESS_BOOK, VCardFile};
use super::labels::{LabelLanguage, LanguageMarkers, TRASH};
use super::mail::{MailWriter, RoleHolder};
use super::mbox::{HeaderIterator, MessageIterator};
use super::walk::{FileKind, WalkResult};

const HEADER_CHECKPOINT: u64 = 4096;
const RETENTION_ROLES: [&str; 2] = [TRASH, "junk"];

const TYPES: [ObjectType; 6] = [
    ObjectType::Mailbox,
    ObjectType::Email,
    ObjectType::Calendar,
    ObjectType::CalendarEvent,
    ObjectType::AddressBook,
    ObjectType::ContactCard,
];

#[derive(Default)]
struct Counts {
    mailbox: TypeCounts,
    email: TypeCounts,
    calendar: TypeCounts,
    event: TypeCounts,
    book: TypeCounts,
    card: TypeCounts,
}

impl Counts {
    fn add(&mut self, other: &Counts) {
        self.mailbox.add(&other.mailbox);
        self.email.add(&other.email);
        self.calendar.add(&other.calendar);
        self.event.add(&other.event);
        self.book.add(&other.book);
        self.card.add(&other.card);
    }
}

struct Progresses {
    email: Progress,
    event: Progress,
    card: Progress,
}

struct TakeoutRun {
    run: ImportRun,
    automap: Automap,
    counts: Counts,
    progress: Progresses,
}

impl TakeoutImport {
    pub fn run(self, options: RunOptions) -> RunOutcome {
        let failed = |error: Error| RunOutcome {
            summary: Summary::default(),
            error: Some(error),
        };
        let logger = &options.logger.clone();
        if options.threads > 1 {
            logger.progress(format_args!(
                "Takeout import runs on one thread; --threads is ignored"
            ));
        }
        let TakeoutImport {
            takeout_root,
            source_change,
            automap,
        } = self;
        let canonical = match TakeoutImport::scan_root(&takeout_root) {
            Ok(canonical) => canonical,
            Err(e) => return failed(e),
        };
        let walk = match WalkResult::scan(&canonical, logger) {
            Ok(walk) if walk.is_empty() => {
                return failed(Error::Usage(format!(
                    "{canonical:?}: no .mbox / .ics / .vcf files found under this path"
                )));
            }
            Ok(walk) => walk,
            Err(e) => return failed(Error::Usage(format!("walking {canonical:?}: {e}"))),
        };
        logger.progress(format_args!(
            "Found {} mbox, {} iCalendar and {} vCard files ({} unreadable, {} symlink cycles)",
            Grouped(walk.by_kind(FileKind::Mbox).count() as u64),
            Grouped(walk.by_kind(FileKind::Ics).count() as u64),
            Grouped(walk.by_kind(FileKind::Vcf).count() as u64),
            Grouped(walk.io_failures),
            Grouped(walk.symlink_cycles)
        ));
        let archive = match Archive::open(&options.archive) {
            Ok(archive) => archive,
            Err(e) => return failed(e.into()),
        };
        let session_url = match TakeoutImport::source_url(&canonical) {
            Ok(url) => url,
            Err(e) => return failed(e),
        };
        let account_id = canonical.to_string_lossy();
        let key = SourceKey {
            kind: SourceKind::Takeout,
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
        let progress = Progresses {
            email: Progress::new(ObjectType::Email, None, run.options()),
            event: Progress::new(ObjectType::CalendarEvent, None, run.options()),
            card: Progress::new(ObjectType::ContactCard, None, run.options()),
        };
        let mut takeout = TakeoutRun {
            run,
            automap,
            counts: Counts::default(),
            progress,
        };
        let result = takeout.execute(&walk);
        takeout.finish(result)
    }

    fn scan_root(root: &Path) -> Result<PathBuf, Error> {
        let canonical =
            fs::canonicalize(root).map_err(|e| Error::Usage(format!("--path {root:?}: {e}")))?;
        if !canonical.is_dir() {
            return Err(Error::Usage(format!("not a directory: {canonical:?}")));
        }
        Ok(canonical)
    }

    fn source_url(path: &Path) -> Result<String, Error> {
        Url::from_file_path(path).map(String::from).map_err(|_| {
            Error::Usage(format!(
                "cannot encode takeout path as file:// URL: {path:?}"
            ))
        })
    }
}

impl TakeoutRun {
    fn logger(&self) -> &Logger {
        &self.run.options().logger
    }

    fn execute(&mut self, walk: &WalkResult) -> Result<(), Error> {
        let source = match *self.run.claim() {
            SourceClaim::DryRun(source) => {
                self.dry_run(source, walk);
                return Ok(());
            }
            SourceClaim::Registered(source) => source,
        };
        self.fetching(&[ObjectType::Mailbox, ObjectType::Email]);
        self.import_mail(source, walk)?;
        self.fetching(&[ObjectType::Calendar, ObjectType::CalendarEvent]);
        self.import_calendars(source, walk)?;
        self.fetching(&[ObjectType::AddressBook, ObjectType::ContactCard]);
        self.import_contacts(source, walk)
    }

    fn fetching(&self, types: &[ObjectType]) {
        for ty in types {
            self.logger().phase((*ty).into(), Phase::Fetching);
        }
    }

    fn finish(self, result: Result<(), Error>) -> RunOutcome {
        let TakeoutRun {
            mut run, counts, ..
        } = self;
        let Counts {
            mailbox,
            email,
            calendar,
            event,
            book,
            card,
        } = counts;
        let logger = run.options().logger.clone();
        for (ty, counts) in TYPES
            .into_iter()
            .zip([mailbox, email, calendar, event, book, card])
        {
            run.summary().record(&logger, ty, counts);
        }
        match result {
            Ok(()) => run.finish(RetryStats::default(), GcFailure::Abort),
            Err(error) => run.abort(error, RetryStats::default()),
        }
    }

    fn import_mail(&mut self, source: SourceId, walk: &WalkResult) -> Result<(), Error> {
        let logger = &self.logger().clone();
        let mut mailboxes = self
            .run
            .store()
            .takeout_ids(source)
            .all(ObjectType::Mailbox)?;
        let language = self.label_language(walk)?;
        self.release_retention_roles(language, &mailboxes)?;
        for file in walk.by_kind(FileKind::Mbox) {
            self.run.checkpoint()?;
            let fallback = MailWriter::fallback_mailbox(&file.path);
            logger.progress(format_args!(
                "Reading mail from {} (unlabelled messages go to \"{fallback}\")",
                FileName(&file.path)
            ));
            if let Err(e) = self.import_mbox(source, &file.path, fallback, language, &mut mailboxes)
            {
                if e.aborts_run() {
                    return Err(e);
                }
                logger.warn(format_args!("cannot import {}: {e}", file.path.display()));
                self.counts.email.failed += 1;
            }
        }
        Ok(())
    }

    fn import_mbox(
        &mut self,
        source: SourceId,
        path: &Path,
        fallback: &str,
        language: LabelLanguage,
        mailboxes: &mut HashMap<String, LocalId>,
    ) -> Result<(), Error> {
        let messages = MessageIterator::open(path)?;
        let logger = &self.logger().clone();
        let automap = self.automap;
        let mut staged = Counts::default();
        let tx = self.run.archive().transaction()?;
        let store = tx.store();
        MailWriter {
            store,
            ids: store.takeout_ids(source),
            automap,
            language,
            fallback,
            mailboxes,
            mailbox_counts: &mut staged.mailbox,
            email_counts: &mut staged.email,
            progress: &mut self.progress.email,
            logger,
        }
        .write_all(path, messages);
        tx.commit()?;
        self.counts.add(&staged);
        Ok(())
    }

    fn label_language(&mut self, walk: &WalkResult) -> Result<LabelLanguage, Error> {
        self.logger().progress(format_args!(
            "Reading mail headers to find the language of the Gmail system labels"
        ));
        let mut markers = LanguageMarkers::default();
        let mut scanned: u64 = 0;
        'scan: for file in walk.by_kind(FileKind::Mbox) {
            self.run.checkpoint()?;
            let Ok(mut headers) = HeaderIterator::open(&file.path) else {
                continue;
            };
            while let Ok(Some(header)) = headers.next_header() {
                markers.observe(header);
                scanned += 1;
                if markers.settled() {
                    break 'scan;
                }
                if scanned.is_multiple_of(HEADER_CHECKPOINT) {
                    self.run.checkpoint()?;
                }
            }
        }
        let language = markers.language();
        match language {
            LabelLanguage::Portuguese => self.logger().progress(format_args!(
                "Gmail system labels are in Portuguese (\"Caixa de entrada\")"
            )),
            LabelLanguage::Unrecognised if scanned > 0 => self.logger().note(format_args!(
                "the language of the Gmail system labels was not recognised, \
                 so no label becomes Trash, Junk, Sent, Drafts, Inbox or Archive"
            )),
            LabelLanguage::English | LabelLanguage::Unrecognised => {}
        }
        Ok(language)
    }

    fn release_retention_roles(
        &mut self,
        language: LabelLanguage,
        mailboxes: &HashMap<String, LocalId>,
    ) -> Result<(), Error> {
        if language == LabelLanguage::Unrecognised {
            return Ok(());
        }
        for role in RETENTION_ROLES {
            let Some(held) = RoleHolder::find(self.run.store(), mailboxes, role)? else {
                continue;
            };
            let kept = language.role(held.path, Automap::Enabled, |label| {
                mailboxes.contains_key(label)
            });
            if kept == Some(role) {
                continue;
            }
            let tx = self.run.archive().transaction()?;
            held.clear(tx.store())?;
            tx.commit()?;
            held.report_cleared(&mut self.counts.mailbox, &self.run.options().logger);
        }
        Ok(())
    }

    fn import_calendars(&mut self, source: SourceId, walk: &WalkResult) -> Result<(), Error> {
        let logger = &self.logger().clone();
        let mut calendars = self
            .run
            .store()
            .takeout_ids(source)
            .all(ObjectType::Calendar)?;
        for file in walk.by_kind(FileKind::Ics) {
            self.run.checkpoint()?;
            logger.progress(format_args!("Reading events from {}", FileName(&file.path)));
            if let Err(e) = self.import_ics(source, &file.path, &mut calendars) {
                if e.aborts_run() {
                    return Err(e);
                }
                logger.warn(format_args!("cannot import {}: {e}", file.path.display()));
                self.counts.event.failed += 1;
            }
        }
        Ok(())
    }

    fn import_ics(
        &mut self,
        source: SourceId,
        path: &Path,
        calendars: &mut HashMap<String, LocalId>,
    ) -> Result<(), Error> {
        let logger = &self.logger().clone();
        let Some(file) = CalendarFile::load(path, &mut self.counts.event, logger) else {
            return Ok(());
        };
        let mut staged = Counts::default();
        let mut staged_calendars = HashMap::new();
        let tx = self.run.archive().transaction()?;
        let store = tx.store();
        CalendarWriter {
            store,
            ids: store.takeout_ids(source),
            calendars,
            staged: &mut staged_calendars,
            calendar_counts: &mut staged.calendar,
            event_counts: &mut staged.event,
            progress: &mut self.progress.event,
            logger,
        }
        .write(path, file)?;
        tx.commit()?;
        calendars.extend(staged_calendars);
        self.counts.add(&staged);
        Ok(())
    }

    fn import_contacts(&mut self, source: SourceId, walk: &WalkResult) -> Result<(), Error> {
        let logger = &self.logger().clone();
        let mut book = self
            .run
            .store()
            .takeout_ids(source)
            .local_id(ObjectType::AddressBook, DEFAULT_ADDRESS_BOOK)?;
        for file in walk.by_kind(FileKind::Vcf) {
            self.run.checkpoint()?;
            logger.progress(format_args!(
                "Reading contacts from {}",
                FileName(&file.path)
            ));
            if let Err(e) = self.import_vcf(source, &file.path, &mut book) {
                if e.aborts_run() {
                    return Err(e);
                }
                logger.warn(format_args!("cannot import {}: {e}", file.path.display()));
                self.counts.card.failed += 1;
            }
        }
        Ok(())
    }

    fn import_vcf(
        &mut self,
        source: SourceId,
        path: &Path,
        book: &mut Option<LocalId>,
    ) -> Result<(), Error> {
        let logger = &self.logger().clone();
        let chunks = VCardFile::load(path, &mut self.counts.card, logger);
        if chunks.is_empty() {
            return Ok(());
        }
        let mut staged = Counts::default();
        let tx = self.run.archive().transaction()?;
        let store = tx.store();
        ContactWriter {
            store,
            ids: store.takeout_ids(source),
            book,
            book_counts: &mut staged.book,
            card_counts: &mut staged.card,
            progress: &mut self.progress.card,
            logger,
        }
        .write(path, &chunks)?;
        tx.commit()?;
        self.counts.add(&staged);
        Ok(())
    }

    fn dry_run(&self, source: Option<SourceId>, walk: &WalkResult) {
        let ids = source.map(|source| self.run.store().takeout_ids(source));
        let existing = |ty: ObjectType| ids.map_or(0, |ids| ids.count(ty).unwrap_or(0));
        self.logger().note(format_args!(
            "a Takeout dry run does not parse files; found {} mbox, {} iCalendar and {} vCard files, \
             and the archive holds {}, {} and {}",
            Grouped(walk.by_kind(FileKind::Mbox).count() as u64),
            Grouped(walk.by_kind(FileKind::Ics).count() as u64),
            Grouped(walk.by_kind(FileKind::Vcf).count() as u64),
            Counted::new(existing(ObjectType::Email), "email", "emails"),
            Counted::new(
                existing(ObjectType::CalendarEvent),
                "calendar event",
                "calendar events"
            ),
            Counted::new(existing(ObjectType::ContactCard), "contact card", "contact cards")
        ));
    }
}

struct FileName<'p>(&'p Path);

impl fmt::Display for FileName<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0.file_name() {
            Some(name) => name.display().fmt(f),
            None => self.0.display().fmt(f),
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/import/takeout/run/tests.rs"]
mod tests;
