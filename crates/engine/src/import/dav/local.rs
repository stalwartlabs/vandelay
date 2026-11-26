/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::HashMap;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use serde::Deserialize;
use url::Url;

use crate::archive::Archive;
use crate::archive::ids::dav::DavItem;
use crate::archive::sources::{SourceChange, SourceKey, SourceKind};
use crate::dav::discover::{CollectionListing, DiscoveredCollection};
use crate::dav::href::Href;
use crate::dav::parse::ResourceProps;
use crate::error::Error;
use crate::logging::{Counted, Logger};
use crate::net::http::RetryStats;
use crate::sync::run::{GcFailure, ImportRun, SourceLabel};
use crate::sync::{RunMode, RunOptions, RunOutcome, Summary, TypeCounts};

use super::collections::CollectionKind;
use super::coordinator::{PhaseCounts, PhaseSync};
use super::items::{ItemOrigin, ServerItem};

const PROPS: &str = ".Radicale.props";
const HIDDEN: char = '.';
const MAX_ITEM_BYTES: u64 = 64 << 20;
const SYMLINK: &str = "a symbolic link is not followed";

pub struct LocalDavImport {
    pub root: PathBuf,
    pub source_change: SourceChange,
}

impl LocalDavImport {
    pub fn run(self, options: RunOptions) -> RunOutcome {
        let failed = |error: Error| RunOutcome {
            summary: Summary::default(),
            error: Some(error),
        };
        let canonical = match fs::canonicalize(&self.root) {
            Ok(path) => path,
            Err(e) => {
                return failed(Error::Usage(format!(
                    "calendar and contact directory {}: {e}",
                    self.root.display()
                )));
            }
        };
        let Ok(session_url) = Url::from_file_path(&canonical).map(String::from) else {
            return failed(Error::Usage(format!(
                "cannot encode {} as a file:// URL",
                canonical.display()
            )));
        };
        let listing = match Listing::discover(&canonical, &options.logger) {
            Ok(listing) => listing,
            Err(e) => return failed(e),
        };
        let archive = match Archive::open(&options.archive) {
            Ok(archive) => archive,
            Err(e) => return failed(e.into()),
        };
        let account_id = canonical.to_string_lossy();
        let key = SourceKey {
            kind: SourceKind::LocalDav,
            url: &session_url,
            account_id: &account_id,
        };
        let label = SourceLabel {
            name: canonical.file_name().and_then(|name| name.to_str()),
            username: "",
        };
        let logger = options.logger.clone();
        let started = ImportRun::start_on(archive, options, &key, label, self.source_change);
        let mut run = match started {
            Ok(run) => run,
            Err(e) => return failed(e),
        };
        logger.progress(format_args!(
            "Found {} under {}",
            Counted::new(
                (listing.calendars.len() + listing.books.len()) as u64,
                "collection",
                "collections"
            ),
            canonical.display()
        ));
        let result = match run.options().mode {
            RunMode::DryRun => {
                listing.plan(&mut run, &canonical);
                Ok(())
            }
            RunMode::Apply => listing.reconcile(&mut run, &canonical, &session_url),
        };
        run.summary().report_all(&logger);
        match result {
            Ok(()) => run.finish(RetryStats::default(), GcFailure::WarnAsPartial),
            Err(e) => run.abort(e, RetryStats::default()),
        }
    }
}

#[derive(Deserialize)]
struct Props {
    tag: Option<String>,
    #[serde(rename = "D:displayname")]
    displayname: Option<String>,
    #[serde(rename = "C:calendar-description")]
    calendar_description: Option<String>,
    #[serde(rename = "CR:addressbook-description")]
    addressbook_description: Option<String>,
    #[serde(rename = "ICAL:calendar-color")]
    calendar_color: Option<String>,
}

impl Props {
    fn kind(&self) -> Option<CollectionKind> {
        let tag = self.tag.as_deref()?;
        hashify::map!(
            tag.as_bytes(),
            CollectionKind,
            "VCALENDAR" => CollectionKind::Calendar,
            "VADDRESSBOOK" => CollectionKind::AddressBook,
        )
        .copied()
    }

    fn collection(self, kind: CollectionKind, name: &str, path: &Path) -> DiscoveredCollection {
        let displayname = self
            .displayname
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| name.to_owned());
        DiscoveredCollection {
            url: path.display().to_string(),
            href: Href::from_normalised(format!("/{name}/")),
            props: ResourceProps {
                resourcetype_read: true,
                is_collection: true,
                is_calendar: kind == CollectionKind::Calendar,
                is_addressbook: kind == CollectionKind::AddressBook,
                displayname: Some(displayname),
                calendar_description: self.calendar_description,
                addressbook_description: self.addressbook_description,
                calendar_color: self.calendar_color,
                ..ResourceProps::default()
            },
        }
    }
}

struct Listing {
    calendars: Vec<DiscoveredCollection>,
    books: Vec<DiscoveredCollection>,
    listing: CollectionListing,
}

impl Listing {
    fn discover(root: &Path, logger: &Logger) -> Result<Listing, Error> {
        let entries = fs::read_dir(root)
            .map_err(|e| Error::Usage(format!("cannot list {}: {e}", root.display())))?;
        let mut out = Listing {
            calendars: Vec::new(),
            books: Vec::new(),
            listing: CollectionListing::Complete,
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) => {
                    out.unreadable(format_args!("{}: {e}", root.display()), logger);
                    continue;
                }
            };
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => {}
                Ok(kind)
                    if kind.is_symlink()
                        && !entry.file_name().as_encoded_bytes().starts_with(b".") =>
                {
                    out.unreadable(
                        format_args!("{}: {SYMLINK}", entry.path().display()),
                        logger,
                    );
                    continue;
                }
                Ok(_) => continue,
                Err(e) => {
                    out.unreadable(format_args!("{}: {e}", entry.path().display()), logger);
                    continue;
                }
            }
            let path = entry.path();
            let file_name = entry.file_name();
            let Some(name) = file_name.to_str() else {
                out.unreadable(
                    format_args!("{}: the name is not UTF-8", path.display()),
                    logger,
                );
                continue;
            };
            if name.starts_with(HIDDEN) {
                continue;
            }
            let props = match FileItems::read_capped(&path.join(PROPS)) {
                Ok(bytes) => bytes,
                Err(FileError::Io(e)) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => {
                    out.unreadable(format_args!("{}: {e}", path.display()), logger);
                    continue;
                }
            };
            let props: Props = match serde_json::from_slice(&props) {
                Ok(props) => props,
                Err(e) => {
                    out.unreadable(
                        format_args!(
                            "{}/{PROPS}: not valid at line {} column {}",
                            path.display(),
                            e.line(),
                            e.column()
                        ),
                        logger,
                    );
                    continue;
                }
            };
            match props.kind() {
                Some(kind) => {
                    let collection = props.collection(kind, name, &path);
                    match kind {
                        CollectionKind::Calendar => out.calendars.push(collection),
                        CollectionKind::AddressBook => out.books.push(collection),
                    }
                }
                None => logger.note(format_args!(
                    "{} is neither a calendar nor an address book; skipped",
                    path.display()
                )),
            }
        }
        for collections in [&mut out.calendars, &mut out.books] {
            collections.sort_unstable_by(|a, b| a.href.as_str().cmp(b.href.as_str()));
        }
        Ok(out)
    }

    fn unreadable(&mut self, what: fmt::Arguments<'_>, logger: &Logger) {
        logger.warn(format_args!(
            "cannot read {what}; archived collections not listed are kept"
        ));
        self.listing = CollectionListing::Incomplete;
    }

    fn phases(&self) -> [(CollectionKind, &[DiscoveredCollection]); 2] {
        [
            (CollectionKind::Calendar, &self.calendars),
            (CollectionKind::AddressBook, &self.books),
        ]
    }

    fn reconcile(&self, run: &mut ImportRun, root: &Path, home: &str) -> Result<(), Error> {
        run.checkpoint()?;
        let source = run
            .claim()
            .id()
            .ok_or_else(|| Error::partial("calendar and contact files are not registered"))?;
        for (kind, collections) in self.phases() {
            let mut counts = PhaseCounts::default();
            let result = PhaseSync {
                run,
                source,
                collections,
                home: (home, self.listing),
                origin: ItemOrigin::Files(root),
            }
            .reconcile(kind, &mut counts);
            *run.counts(kind.container()) = counts.container;
            *run.counts(kind.item()) = counts.items;
            result?;
        }
        Ok(())
    }

    fn plan(&self, run: &mut ImportRun, root: &Path) {
        run.options().logger.note(format_args!(
            "a dry run of calendar and contact files does not compare with the archive; \
             every item counts as new"
        ));
        for (kind, collections) in self.phases() {
            let items = collections
                .iter()
                .filter_map(|collection| FileItems::path(root, collection.href.as_str()))
                .filter_map(|path| fs::read_dir(path).ok())
                .flatten()
                .filter_map(Result::ok)
                .filter(|entry| {
                    entry.file_type().is_ok_and(|kind| kind.is_file())
                        && !entry.file_name().to_string_lossy().starts_with(HIDDEN)
                })
                .count() as u64;
            let summary = run.summary();
            summary.plan(kind.container()).new = collections.len() as u64;
            summary.plan(kind.item()).new = items;
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub(super) enum FileError {
    #[error("{0} does not name a file in a collection directory")]
    NotAnItem(String),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("larger than {MAX_ITEM_BYTES} bytes")]
    TooLarge,
    #[error("not UTF-8")]
    NotUtf8,
}

pub(super) struct FileItems;

impl FileItems {
    pub(super) fn path(root: &Path, href: &str) -> Option<PathBuf> {
        let (dir, file) = href.strip_prefix('/')?.split_once('/')?;
        let dir = root.join(Self::plain(dir)?);
        match file {
            "" => Some(dir),
            file => Some(dir.join(Self::plain(file)?)),
        }
    }

    fn plain(name: &str) -> Option<&str> {
        (!name.is_empty() && !name.starts_with(HIDDEN) && !name.contains('/')).then_some(name)
    }

    pub(super) fn list(
        root: &Path,
        collection_href: &str,
        local: &mut HashMap<String, DavItem>,
        logger: &Logger,
        counts: &mut TypeCounts,
    ) -> Result<Vec<ServerItem>, Error> {
        let dir = Self::path(root, collection_href).ok_or_else(|| {
            Error::Partial(FileError::NotAnItem(collection_href.to_owned()).to_string())
        })?;
        let listing_failed =
            |e: io::Error| Error::Partial(format!("cannot list {}: {e}", dir.display()));
        let mut items = Vec::new();
        for entry in fs::read_dir(&dir).map_err(listing_failed)? {
            let entry = entry.map_err(listing_failed)?;
            let kind = entry.file_type().map_err(listing_failed)?;
            if !kind.is_file() && !kind.is_symlink() {
                continue;
            }
            let file_name = entry.file_name();
            let Some(name) = file_name.to_str() else {
                logger.warn(format_args!(
                    "{}: a file whose name is not UTF-8 is skipped",
                    dir.display()
                ));
                counts.failed += 1;
                continue;
            };
            if name.starts_with(HIDDEN) {
                continue;
            }
            let href = format!("{collection_href}{name}");
            if kind.is_symlink() {
                logger.warn(format_args!("item {href}: {SYMLINK}; kept as archived"));
                local.remove(&href);
                counts.failed += 1;
                continue;
            }
            match Self::read_file(&entry.path()) {
                Ok((etag, raw)) => {
                    let body = match local.get(&href) {
                        Some(known) if known.etag == etag => None,
                        _ => Some(raw),
                    };
                    items.push(ServerItem { href, etag, body });
                }
                Err(e) => {
                    logger.warn(format_args!("item {href}: {e}; kept as archived"));
                    local.remove(&href);
                    counts.failed += 1;
                }
            }
        }
        items.sort_unstable_by(|a, b| a.href.cmp(&b.href));
        Ok(items)
    }

    pub(super) fn read(root: &Path, href: &str) -> Result<(String, String), FileError> {
        let path = Self::path(root, href).ok_or_else(|| FileError::NotAnItem(href.to_owned()))?;
        Self::read_file(&path)
    }

    fn read_capped(path: &Path) -> Result<Vec<u8>, FileError> {
        let mut bytes = Vec::new();
        File::open(path)?
            .take(MAX_ITEM_BYTES + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_ITEM_BYTES {
            return Err(FileError::TooLarge);
        }
        Ok(bytes)
    }

    fn read_file(path: &Path) -> Result<(String, String), FileError> {
        let bytes = Self::read_capped(path)?;
        let etag = blake3::hash(&bytes).to_hex().to_string();
        let raw = String::from_utf8(bytes).map_err(|_| FileError::NotUtf8)?;
        Ok((etag, raw))
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/import/dav/local/tests.rs"]
mod tests;
