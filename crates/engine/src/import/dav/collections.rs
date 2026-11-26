/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::borrow::Cow;
use std::collections::HashSet;
use std::fmt;
use std::path::PathBuf;

use rusqlite::{OptionalExtension, params};
use url::Url;

use crate::archive::rows::{AddressBookRecord, CalendarRecord, Subscribed};
use crate::archive::{LocalId, SourceId, Store};
use crate::dav::discover::{CollectionListing, DiscoveredCollection};
use crate::dav::href::Href;
use crate::error::Error;
use crate::import::Upserted;
use crate::net::http::LoggedUrl;
use crate::sync::vanish::{Children, OnRowError, RowFailure, VanishedSweep};
use crate::sync::{RunOptions, TypeCounts};
use crate::types::ObjectType;

const DELETE_CALENDAR_MEMBERS: &str = "DELETE FROM calendar_events
     WHERE EXISTS (SELECT 1 FROM json_each(calendar_ids) WHERE value = ?1)";
const DELETE_ADDRESS_BOOK_MEMBERS: &str = "DELETE FROM contact_cards
     WHERE EXISTS (SELECT 1 FROM json_each(address_book_ids) WHERE value = ?1)";
const UNTITLED: &str = "Untitled";
const ALL_AVAILABILITY: &str = "all";
const FILE_SCHEME: &str = "file";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CollectionKind {
    Calendar,
    AddressBook,
}

impl CollectionKind {
    pub(super) const fn container(self) -> ObjectType {
        match self {
            CollectionKind::Calendar => ObjectType::Calendar,
            CollectionKind::AddressBook => ObjectType::AddressBook,
        }
    }

    pub(super) const fn item(self) -> ObjectType {
        match self {
            CollectionKind::Calendar => ObjectType::CalendarEvent,
            CollectionKind::AddressBook => ObjectType::ContactCard,
        }
    }

    fn upsert(
        self,
        store: Store<'_>,
        collection: CollectionMeta<'_>,
        existing: Option<LocalId>,
    ) -> rusqlite::Result<(LocalId, Upserted)> {
        let name = collection.name();
        let props = &collection.0.props;
        match self {
            CollectionKind::Calendar => {
                let kept = match existing {
                    Some(id) => StoredCollection(store).calendar(id)?,
                    None => None,
                }
                .unwrap_or_default();
                let record = CalendarRecord {
                    name: &name,
                    description: props.calendar_description.as_deref(),
                    color: props.calendar_color.as_deref(),
                    sort_order: props.calendar_order.unwrap_or(0).max(0),
                    subscribed: kept.subscribed,
                    is_visible: kept.is_visible,
                    is_default: kept.is_default,
                    include_in_availability: &kept.include_in_availability,
                    default_alerts_with_time: kept.default_alerts_with_time.as_deref(),
                    default_alerts_without_time: kept.default_alerts_without_time.as_deref(),
                    time_zone: collection.time_zone(),
                };
                let calendars = store.calendars();
                match existing {
                    Some(id) => calendars
                        .update(id, &record)
                        .map(|write| (id, write.into())),
                    None => calendars.insert(&record).map(|id| (id, Upserted::Created)),
                }
            }
            CollectionKind::AddressBook => {
                let kept = match existing {
                    Some(id) => StoredCollection(store).address_book(id)?,
                    None => None,
                }
                .unwrap_or_default();
                let record = AddressBookRecord {
                    name: &name,
                    description: props.addressbook_description.as_deref(),
                    sort_order: kept.sort_order,
                    is_default: kept.is_default,
                    subscribed: kept.subscribed,
                };
                let books = store.address_books();
                match existing {
                    Some(id) => books.update(id, &record).map(|write| (id, write.into())),
                    None => books.insert(&record).map(|id| (id, Upserted::Created)),
                }
            }
        }
    }

    fn delete_members(self, store: Store<'_>, container: LocalId) -> rusqlite::Result<()> {
        let sql = match self {
            CollectionKind::Calendar => DELETE_CALENDAR_MEMBERS,
            CollectionKind::AddressBook => DELETE_ADDRESS_BOOK_MEMBERS,
        };
        store.connection().execute(sql, params![container])?;
        Ok(())
    }
}

#[derive(Clone, Copy)]
struct CollectionMeta<'c>(&'c DiscoveredCollection);

impl<'c> CollectionMeta<'c> {
    fn name(self) -> Cow<'c, str> {
        if let Some(name) = self.0.props.displayname.as_deref()
            && !name.trim().is_empty()
        {
            return Cow::Borrowed(name);
        }
        let component = self.0.href.last_component();
        if component.is_empty() {
            Cow::Borrowed(UNTITLED)
        } else {
            Cow::Owned(component)
        }
    }

    fn time_zone(self) -> Option<&'c str> {
        self.0
            .props
            .calendar_timezone
            .as_deref()?
            .lines()
            .filter_map(|line| line.trim().strip_prefix("TZID:"))
            .map(str::trim)
            .find(|tzid| !tzid.is_empty())
    }
}

enum ListedAt<'a> {
    Url(&'a str),
    Dir(PathBuf),
}

impl<'a> ListedAt<'a> {
    fn new(home_set_url: &'a str) -> Self {
        Url::parse(home_set_url)
            .ok()
            .filter(|url| url.scheme() == FILE_SCHEME)
            .and_then(|url| url.to_file_path().ok())
            .map_or(ListedAt::Url(home_set_url), ListedAt::Dir)
    }

    fn elsewhere(&self) -> &'static str {
        match self {
            ListedAt::Url(_) => " or came from another URL than --url",
            ListedAt::Dir(_) => "",
        }
    }
}

impl fmt::Display for ListedAt<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ListedAt::Url(url) => LoggedUrl(url).fmt(f),
            ListedAt::Dir(path) => path.display().fmt(f),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct CollectionSync<'a> {
    pub(super) store: Store<'a>,
    pub(super) source: SourceId,
    pub(super) options: &'a RunOptions,
}

impl CollectionSync<'_> {
    pub(super) fn reconcile<'d>(
        &self,
        kind: CollectionKind,
        discovered: &'d [DiscoveredCollection],
        (home_set_url, listing): (&str, CollectionListing),
        counts: &mut TypeCounts,
    ) -> Result<Vec<(&'d Href, LocalId)>, Error> {
        let container = kind.container();
        let mut existing = self
            .store
            .dav_ids(self.source)
            .all(container)
            .map_err(Error::partial)?;
        let mut upserted = Vec::with_capacity(discovered.len());
        for collection in discovered {
            let href = collection.href.as_str();
            let known = existing.get(href).copied();
            let tx = self.store.begin().map_err(Error::partial)?;
            match kind.upsert(tx.store(), CollectionMeta(collection), known) {
                Ok((local, write)) => {
                    if known.is_none() {
                        tx.store()
                            .dav_ids(self.source)
                            .insert(container, href, href, "", local)
                            .map_err(Error::partial)?;
                    }
                    tx.commit().map_err(Error::partial)?;
                    self.options.serve_tap(self.store.connection());
                    write.count_listed(counts);
                    upserted.push((&collection.href, local));
                    self.options
                        .logger
                        .progress(format_args!("Collection {href} stored as {local}"));
                }
                Err(e) => {
                    drop(tx);
                    self.options
                        .logger
                        .warn(format_args!("cannot store collection {href}: {e}"));
                    counts.failed += 1;
                }
            }
        }
        let server: HashSet<&str> = discovered.iter().map(|c| c.href.as_str()).collect();
        existing.retain(|href, _| !server.contains(href.as_str()));
        let home = Href::parse(home_set_url, "").map(Href::into_string);
        let held = existing
            .extract_if(|href, _| match (listing, &home) {
                (CollectionListing::Complete, _) => false,
                (CollectionListing::Fallback, Ok(home)) => {
                    !href.strip_prefix(home.as_str()).is_some_and(|rest| {
                        home.ends_with('/') || rest.is_empty() || rest.starts_with('/')
                    })
                }
                (CollectionListing::Fallback, Err(_)) | (CollectionListing::Incomplete, _) => true,
            })
            .count();
        match (held, listing) {
            (0, CollectionListing::Incomplete) => {
                self.options.logger.warn(format_args!(
                    "the listing of {} is incomplete; one failure counted",
                    ListedAt::new(home_set_url)
                ));
                counts.failed += 1;
            }
            (0, _) => {}
            (held, _) => {
                let listed = ListedAt::new(home_set_url);
                self.options.logger.warn(format_args!(
                    "{held} archived {} not in this listing kept: the listing of {listed} is incomplete{}",
                    kind.container().noun(),
                    listed.elsewhere()
                ));
                counts.failed += 1;
            }
        }
        let mut vanished: Vec<(String, LocalId)> = existing.into_iter().collect();
        vanished.sort_unstable();
        self.sweep(kind, &vanished, counts)?;
        Ok(upserted)
    }

    fn sweep(
        &self,
        kind: CollectionKind,
        vanished: &[(String, LocalId)],
        counts: &mut TypeCounts,
    ) -> Result<(), Error> {
        let source = self.source;
        let logger = &self.options.logger;
        TypeCounts::committed(counts, |swept| {
            VanishedSweep::new(self.store, OnRowError::Count, Children::Restrict).run(
                kind.container(),
                vanished,
                swept,
                |store, href, local| {
                    let ids = store.dav_ids(source);
                    ids.delete_collection(kind.item(), href)?;
                    ids.delete_collection(kind.container(), href)?;
                    kind.delete_members(store, local)
                },
                |href, _, failure| {
                    if let RowFailure::Sql(e) = failure {
                        logger.warn(format_args!(
                            "cannot delete vanished collection {href}: {e}"
                        ));
                    }
                },
            )
        })
        .map_err(Error::partial)
    }
}

struct KeptCalendar {
    subscribed: Subscribed,
    is_visible: bool,
    is_default: bool,
    include_in_availability: String,
    default_alerts_with_time: Option<String>,
    default_alerts_without_time: Option<String>,
}

impl Default for KeptCalendar {
    fn default() -> KeptCalendar {
        KeptCalendar {
            subscribed: Subscribed::Yes,
            is_visible: true,
            is_default: false,
            include_in_availability: ALL_AVAILABILITY.to_owned(),
            default_alerts_with_time: None,
            default_alerts_without_time: None,
        }
    }
}

struct KeptAddressBook {
    sort_order: i64,
    is_default: bool,
    subscribed: Subscribed,
}

impl Default for KeptAddressBook {
    fn default() -> KeptAddressBook {
        KeptAddressBook {
            sort_order: 0,
            is_default: false,
            subscribed: Subscribed::Yes,
        }
    }
}

#[derive(Clone, Copy)]
struct StoredCollection<'a>(Store<'a>);

impl StoredCollection<'_> {
    fn calendar(self, id: LocalId) -> rusqlite::Result<Option<KeptCalendar>> {
        self.0
            .connection()
            .prepare_cached(
                "SELECT is_subscribed, is_visible, is_default, include_in_availability,
                        default_alerts_with_time, default_alerts_without_time
                 FROM calendars WHERE id = ?1",
            )?
            .query_row([id], |row| {
                Ok(KeptCalendar {
                    subscribed: row.get(0)?,
                    is_visible: row.get(1)?,
                    is_default: row.get(2)?,
                    include_in_availability: row.get(3)?,
                    default_alerts_with_time: row.get(4)?,
                    default_alerts_without_time: row.get(5)?,
                })
            })
            .optional()
    }

    fn address_book(self, id: LocalId) -> rusqlite::Result<Option<KeptAddressBook>> {
        self.0
            .connection()
            .prepare_cached(
                "SELECT sort_order, is_default, is_subscribed FROM address_books WHERE id = ?1",
            )?
            .query_row([id], |row| {
                Ok(KeptAddressBook {
                    sort_order: row.get(0)?,
                    is_default: row.get(1)?,
                    subscribed: row.get(2)?,
                })
            })
            .optional()
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/import/dav/collections/tests.rs"]
mod tests;
