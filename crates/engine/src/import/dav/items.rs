/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::{mem, slice, str};

use crate::archive::ids::dav::{DavItem, UidHolder};
use crate::archive::rows::{CalendarEventRecord, ContactCardRecord};
use crate::archive::{LocalId, SourceId, Store, Tx};
use crate::dav::client::{DavClient, DavHttpResponse, Members, MultiStatus};
use crate::dav::error::DavError;
use crate::dav::href::Href;
use crate::dav::parse::DavResponse;
use crate::dav::retry::DavOutcome;
use crate::dav::xml::{Multiget, Propfind};
use crate::error::Error;
use crate::import::Upserted;
use crate::logging::Grouped;
use crate::logging::Level;
use crate::net::http::LoggedUrl;
use crate::sync::calcard::{ExtractedFields, JsCalendarEntry, JsContact, SyntheticUid};
use crate::sync::pool::{Pool, Weight};
use crate::sync::vanish::{Children, OnRowError, VanishedSweep};
use crate::sync::zones::UndefinedZones;
use crate::sync::{RunOptions, TypeCounts};

use super::MAX_DAV_CONNECTIONS;
use super::collections::CollectionKind;
use super::local::FileItems;

const COMMIT_BATCH: usize = 64;
const METHOD_NOT_ALLOWED: u16 = 405;
const NOT_IMPLEMENTED: u16 = 501;
const SAVEPOINT: &str = "SAVEPOINT dav_item";
const RELEASE: &str = "RELEASE dav_item";
const ROLLBACK: &str = "ROLLBACK TO dav_item; RELEASE dav_item";

#[derive(Clone, Copy)]
pub(super) struct Server<'a> {
    pub(super) client: &'a DavClient,
    pub(super) base_url: &'a str,
    pub(super) multiget_batch: usize,
    pub(super) dav_connections: usize,
}

#[derive(Clone, Copy)]
pub(super) enum ItemOrigin<'a> {
    Server(Server<'a>),
    Files(&'a Path),
}

pub(super) struct ItemSync<'a> {
    pub(super) origin: ItemOrigin<'a>,
    pub(super) store: Store<'a>,
    pub(super) source: SourceId,
    pub(super) options: &'a RunOptions,
}

impl ItemSync<'_> {
    pub(super) fn reconcile(
        &self,
        kind: CollectionKind,
        collection_href: &str,
        container: LocalId,
        counts: &mut TypeCounts,
    ) -> Result<Vec<Deferred>, Error> {
        let mut local = self
            .store
            .dav_ids(self.source)
            .items_in(kind.item(), collection_href)
            .map_err(Error::partial)?;
        let url = self.url(collection_href)?;
        let logger = &self.options.logger;
        let server = match self.origin {
            ItemOrigin::Server(server) => self.listed(server, &url, &mut local, counts)?,
            ItemOrigin::Files(root) => {
                FileItems::list(root, collection_href, &mut local, logger, counts)?
            }
        };
        let collection = CollectionItems {
            sync: self,
            kind,
            href: collection_href,
            container,
            url,
            local,
            undefined_zones: RefCell::default(),
            pass: Pass::First,
        };
        collection.reconcile(server, counts)
    }

    fn url(&self, collection_href: &str) -> Result<String, Error> {
        match self.origin {
            ItemOrigin::Server(server) => {
                Href::join_absolute(server.base_url, collection_href).map_err(Error::partial)
            }
            ItemOrigin::Files(root) => Ok(FileItems::path(root, collection_href)
                .unwrap_or_else(|| root.to_path_buf())
                .display()
                .to_string()),
        }
    }

    fn listed(
        &self,
        server: Server<'_>,
        url: &str,
        local: &mut HashMap<String, DavItem>,
        counts: &mut TypeCounts,
    ) -> Result<Vec<ServerItem>, Error> {
        let members = Self::enumerate(server, url)?;
        for failed in &members.failed {
            let href = failed.href.as_str();
            self.options.logger.warn(format_args!(
                "{href} answered HTTP {} in the listing of {}; kept as archived",
                failed.status.unwrap_or_default(),
                LoggedUrl(url)
            ));
            local.remove(href);
            counts.failed += 1;
        }
        if members.anonymous {
            self.options.logger.warn(format_args!(
                "{} was listed without credentials after a redirect; archived items not in it are kept",
                LoggedUrl(url)
            ));
            let listed: HashSet<&str> = members.present.iter().map(|r| r.href.as_str()).collect();
            local.retain(|href, _| listed.contains(href.as_str()));
            counts.failed += 1;
        }
        Ok(members
            .present
            .into_iter()
            .filter(|r| !r.props.is_collection)
            .map(|r| ServerItem {
                href: r.href.into_string(),
                etag: r.props.etag.unwrap_or_default(),
                body: None,
            })
            .collect())
    }

    pub(super) fn settle(
        &self,
        kind: CollectionKind,
        collection_href: &str,
        container: LocalId,
        deferred: Vec<Deferred>,
        counts: &mut TypeCounts,
    ) -> Result<(), Error> {
        let url = self.url(collection_href)?;
        let collection = CollectionItems {
            sync: self,
            kind,
            href: collection_href,
            container,
            url,
            local: HashMap::new(),
            undefined_zones: RefCell::default(),
            pass: Pass::Settle,
        };
        collection.settle(deferred, counts)
    }

    fn enumerate(server: Server<'_>, url: &str) -> Result<Members, Error> {
        let self_href = Href::parse(url, "")
            .map(Href::into_string)
            .unwrap_or_default();
        server
            .client
            .propfind_responses(url, 1, Propfind::DavItems.body(), url)
            .and_then(|ms| ms.members(&[&self_href]))
            .map_err(|e| Error::Partial(format!("enumerate {}: {e}", LoggedUrl(url))))
    }
}

#[derive(Debug, Clone)]
pub(super) struct ServerItem {
    pub(super) href: String,
    pub(super) etag: String,
    pub(super) body: Option<String>,
}

struct MultigetJob {
    body: String,
    items: Vec<ServerItem>,
}

struct MultigetReply {
    items: Vec<ServerItem>,
    result: Result<MultiStatus, DavError>,
}

impl MultigetReply {
    fn weight(&self) -> Weight {
        self.result.as_ref().map_or(Weight::default(), |status| {
            status
                .responses
                .iter()
                .filter_map(|response| {
                    let props = &response.props;
                    props.calendar_data.as_ref().or(props.address_data.as_ref())
                })
                .fold(Weight::default(), |weight, data| Weight {
                    items: weight.items + 1,
                    bytes: weight.bytes + data.len() as u64,
                })
        })
    }
}

struct GetJob {
    url: String,
    item: ServerItem,
}

struct GetReply {
    item: ServerItem,
    result: Result<DavHttpResponse, DavError>,
}

impl GetReply {
    fn weight(&self) -> Weight {
        Weight {
            items: 1,
            bytes: self
                .result
                .as_ref()
                .map_or(0, |response| response.body.len() as u64),
        }
    }
}

pub(super) struct Deferred {
    item: ServerItem,
    holder: Holder,
}

enum Holder {
    Href,
    Uid,
}

enum Written {
    Stored(Upserted),
    UidTaken,
    UidForeign(String),
}

#[derive(Clone, Copy)]
enum Pass {
    First,
    Settle,
}

struct CollectionItems<'a> {
    sync: &'a ItemSync<'a>,
    kind: CollectionKind,
    href: &'a str,
    container: LocalId,
    url: String,
    local: HashMap<String, DavItem>,
    undefined_zones: RefCell<UndefinedZones>,
    pass: Pass,
}

impl CollectionItems<'_> {
    fn reconcile(
        &self,
        server: Vec<ServerItem>,
        counts: &mut TypeCounts,
    ) -> Result<Vec<Deferred>, Error> {
        let server_hrefs: HashSet<&str> = server.iter().map(|s| s.href.as_str()).collect();
        let mut vanished: Vec<(String, LocalId)> = self
            .local
            .iter()
            .filter(|(href, _)| !server_hrefs.contains(href.as_str()))
            .map(|(href, item)| (href.clone(), item.local))
            .collect();
        vanished.sort_unstable();
        drop(server_hrefs);
        self.sweep(&vanished, counts)?;
        let ids = self.sync.store.dav_ids(self.sync.source);
        let mut to_fetch = Vec::new();
        let mut deferred = Vec::new();
        for item in server {
            match self.local.get(&item.href) {
                Some(known) if !item.etag.is_empty() && item.etag == known.etag => {}
                Some(_) => to_fetch.push(item),
                None if ids
                    .collection_of(self.kind.item(), &item.href)
                    .map_err(Error::partial)?
                    .is_some() =>
                {
                    deferred.push(Deferred {
                        item,
                        holder: Holder::Href,
                    });
                }
                None => to_fetch.push(item),
            }
        }
        self.fetch(to_fetch, counts, &mut deferred)?;

        self.sync.options.logger.progress(format_args!(
            "Collection {}: {} fetched, {} deleted, {} failed",
            self.href,
            Grouped(counts.fetched),
            Grouped(counts.deleted),
            Grouped(counts.failed)
        ));
        Ok(deferred)
    }

    fn settle(&self, deferred: Vec<Deferred>, counts: &mut TypeCounts) -> Result<(), Error> {
        let ids = self.sync.store.dav_ids(self.sync.source);
        let mut to_fetch = Vec::new();
        for Deferred { item, holder } in deferred {
            match holder {
                Holder::Href => match ids
                    .collection_of(self.kind.item(), &item.href)
                    .map_err(Error::partial)?
                {
                    Some(owner) => {
                        self.sync.options.logger.warn(format_args!(
                            "item {} is listed by {owner} and {}; kept in {owner}",
                            item.href, self.href
                        ));
                        counts.skipped += 1;
                    }
                    None => to_fetch.push(item),
                },
                Holder::Uid => to_fetch.push(item),
            }
        }
        self.fetch(to_fetch, counts, &mut Vec::new())
    }

    fn fetch(
        &self,
        to_fetch: Vec<ServerItem>,
        counts: &mut TypeCounts,
        deferred: &mut Vec<Deferred>,
    ) -> Result<(), Error> {
        if to_fetch.is_empty() {
            return Ok(());
        }
        let fetched = self.fetch_items(to_fetch, counts, deferred);
        self.undefined_zones
            .take()
            .warn(&self.sync.options.logger, self.href);
        fetched
    }

    fn fetch_items(
        &self,
        to_fetch: Vec<ServerItem>,
        counts: &mut TypeCounts,
        deferred: &mut Vec<Deferred>,
    ) -> Result<(), Error> {
        let server = match self.sync.origin {
            ItemOrigin::Server(server) => server,
            ItemOrigin::Files(root) => return self.store_files(root, to_fetch, counts, deferred),
        };
        let fallback = self.multiget(server, to_fetch, counts, deferred)?;
        if !fallback.is_empty() {
            self.get_each(server, fallback, counts, deferred)?;
        }
        Ok(())
    }

    fn store_files(
        &self,
        root: &Path,
        to_fetch: Vec<ServerItem>,
        counts: &mut TypeCounts,
        deferred: &mut Vec<Deferred>,
    ) -> Result<(), Error> {
        let logger = &self.sync.options.logger;
        let mut tx = self.sync.store.begin().map_err(Error::partial)?;
        let mut staged = TypeCounts::default();
        let mut pending = 0usize;
        for ServerItem { href, etag, body } in to_fetch {
            let (etag, raw) = match body {
                Some(raw) => (etag, raw),
                None => match FileItems::read(root, &href) {
                    Ok(read) => read,
                    Err(e) => {
                        logger.warn(format_args!("item {href}: {e}"));
                        counts.failed += 1;
                        continue;
                    }
                },
            };
            match self.write(tx.store(), &href, &etag, &raw)? {
                Ok(written) => {
                    let item = || ServerItem {
                        href: href.clone(),
                        etag: etag.clone(),
                        body: None,
                    };
                    self.tally(written, item, &mut staged, deferred);
                }
                Err(e) => {
                    logger.warn(format_args!("item {href}: {e}"));
                    counts.failed += 1;
                    continue;
                }
            }
            pending += 1;
            if pending >= COMMIT_BATCH {
                tx.commit().map_err(Error::partial)?;
                self.sync.options.serve_tap(self.sync.store.connection());
                counts.add(&mem::take(&mut staged));
                self.sync.options.cancel.check()?;
                tx = self.sync.store.begin().map_err(Error::partial)?;
                pending = 0;
            }
        }
        tx.commit().map_err(Error::partial)?;
        self.sync.options.serve_tap(self.sync.store.connection());
        counts.add(&staged);
        self.sync.options.cancel.check()?;
        Ok(())
    }

    fn tally(
        &self,
        written: Written,
        item: impl FnOnce() -> ServerItem,
        staged: &mut TypeCounts,
        deferred: &mut Vec<Deferred>,
    ) {
        match written {
            Written::Stored(upserted) => upserted.count(staged),
            Written::UidTaken => deferred.push(Deferred {
                item: item(),
                holder: Holder::Uid,
            }),
            Written::UidForeign(uid) => {
                self.sync.options.logger.warn(format_args!(
                    "card {} in {}: UID {uid} is already stored from another source; kept there",
                    item().href,
                    self.href
                ));
                staged.skipped += 1;
            }
        }
    }

    fn workers(server: Server<'_>) -> usize {
        server.dav_connections.clamp(1, MAX_DAV_CONNECTIONS)
    }

    fn multiget(
        &self,
        server: Server<'_>,
        to_fetch: Vec<ServerItem>,
        counts: &mut TypeCounts,
        deferred: &mut Vec<Deferred>,
    ) -> Result<Vec<ServerItem>, Error> {
        let logger = &self.sync.options.logger;
        let url = LoggedUrl(&self.url);
        let batch_size = server.multiget_batch.max(1);
        let client = server.client.clone();
        let pool_url = self.url.clone();
        let pool: Pool<MultigetJob, MultigetReply> = Pool::new(
            Self::workers(server),
            server.client.cancel(),
            move |job: MultigetJob| {
                let result = client.report_responses(&pool_url, 1, &job.body, &pool_url);
                MultigetReply {
                    items: job.items,
                    result,
                }
            },
        )
        .metered(logger, self.kind.item().into(), MultigetReply::weight);
        let query = self.kind.multiget();
        let mut submitted = 0usize;
        let mut to_fetch = to_fetch.into_iter();
        loop {
            let items: Vec<ServerItem> = to_fetch.by_ref().take(batch_size).collect();
            if items.is_empty() {
                break;
            }
            pool.submit(MultigetJob {
                body: query.body(items.iter().map(|s| s.href.as_str())),
                items,
            });
            submitted += 1;
        }

        let mut fallback = Vec::new();
        for _ in 0..submitted {
            let Ok(reply) = pool.recv() else {
                break;
            };
            match reply.result {
                Err(DavError::HttpStatus { status, .. })
                    if status == METHOD_NOT_ALLOWED || status == NOT_IMPLEMENTED =>
                {
                    logger.warn(format_args!(
                        "multiget {url} returned {status}; the server may not implement multiget, falling back to per-item GET"
                    ));
                    fallback.extend(reply.items);
                }
                Err(DavError::Cancelled(_)) => {}
                Err(e) => {
                    logger.warn(format_args!(
                        "multiget {url}: {e}; falling back to per-item GET"
                    ));
                    fallback.extend(reply.items);
                }
                Ok(ms) if DavOutcome::is_error(ms.status) => {
                    logger.warn(format_args!(
                        "multiget {url} returned {}; chunk failed",
                        ms.status
                    ));
                    counts.failed += reply.items.len() as u64;
                }
                Ok(ms) => self.store_multiget(reply.items, ms, counts, &mut fallback, deferred)?,
            }
        }
        self.sync.options.cancel.check()?;
        Ok(fallback)
    }

    fn store_multiget(
        &self,
        requested: Vec<ServerItem>,
        ms: MultiStatus,
        counts: &mut TypeCounts,
        fallback: &mut Vec<ServerItem>,
        deferred: &mut Vec<Deferred>,
    ) -> Result<(), Error> {
        let mut unanswered: HashSet<&str> = requested.iter().map(|s| s.href.as_str()).collect();
        let mut tx = self.sync.store.begin().map_err(Error::partial)?;
        let mut staged = TypeCounts::default();
        let mut pending = 0usize;
        for response in &ms.responses {
            let href = response.href.as_str();
            if !unanswered.contains(href) {
                self.sync.options.logger.warn(format_args!(
                    "multiget {}: server returned unrequested or repeated href {href}; skipping",
                    LoggedUrl(&self.url)
                ));
                continue;
            }
            if response.status.is_some_and(DavOutcome::is_gone) {
                unanswered.remove(href);
                continue;
            }
            let Some(raw) = self.kind.payload(response) else {
                continue;
            };
            unanswered.remove(href);
            let etag = response.props.etag.as_deref().unwrap_or_default();
            let written = self
                .write(tx.store(), href, etag, raw)
                .inspect_err(|_| counts.failed += staged.failed)?;
            match written {
                Ok(written) => {
                    let item = || ServerItem {
                        href: href.to_owned(),
                        etag: etag.to_owned(),
                        body: None,
                    };
                    self.tally(written, item, &mut staged, deferred);
                }
                Err(e) => {
                    self.sync
                        .options
                        .logger
                        .warn(format_args!("item {href}: {e}"));
                    staged.failed += 1;
                }
            }
            pending += 1;
            if pending >= COMMIT_BATCH {
                self.commit_multiget(tx, mem::take(&mut staged), counts)?;
                tx = self.sync.store.begin().map_err(Error::partial)?;
                pending = 0;
            }
        }
        self.commit_multiget(tx, staged, counts)?;
        if unanswered.is_empty() {
            return Ok(());
        }
        self.sync.options.logger.warn(format_args!(
            "multiget {}: {} requested items missing from the reply or without {}; falling back to per-item GET",
            LoggedUrl(&self.url),
            unanswered.len(),
            self.kind.data_field()
        ));
        let missing: HashSet<String> = unanswered.into_iter().map(str::to_owned).collect();
        fallback.extend(requested.into_iter().filter(|s| missing.contains(&s.href)));
        Ok(())
    }

    fn commit_multiget(
        &self,
        tx: Tx<'_>,
        mut staged: TypeCounts,
        counts: &mut TypeCounts,
    ) -> Result<(), Error> {
        counts.failed += mem::take(&mut staged.failed);
        crate::failpoint_check!(self.sync.options.failpoints, "import.dav.multiget_commit");
        tx.commit().map_err(Error::partial)?;
        self.sync.options.serve_tap(self.sync.store.connection());
        counts.add(&staged);
        Ok(())
    }

    fn get_each(
        &self,
        server: Server<'_>,
        items: Vec<ServerItem>,
        counts: &mut TypeCounts,
        deferred: &mut Vec<Deferred>,
    ) -> Result<(), Error> {
        let logger = &self.sync.options.logger;
        let client = server.client.clone();
        let pool: Pool<GetJob, GetReply> = Pool::new(
            Self::workers(server),
            server.client.cancel(),
            move |job: GetJob| GetReply {
                result: client.get(&job.url),
                item: job.item,
            },
        )
        .metered(logger, self.kind.item().into(), GetReply::weight);

        let mut submitted = 0usize;
        for item in items {
            match Href::join_absolute(&self.url, &item.href) {
                Ok(url) => {
                    pool.submit(GetJob { url, item });
                    submitted += 1;
                }
                Err(e) => {
                    logger.warn(format_args!("bad item URL {}: {e}", item.href));
                    counts.failed += 1;
                }
            }
        }

        let mut tx = self.sync.store.begin().map_err(Error::partial)?;
        let mut staged = TypeCounts::default();
        let mut pending = 0usize;
        for _ in 0..submitted {
            let Ok(reply) = pool.recv() else {
                break;
            };
            let href = reply.item.href.as_str();
            let body = match reply.result {
                Err(DavError::Cancelled(_)) => continue,
                Err(e) => {
                    logger.warn(format_args!("GET {href}: {e}"));
                    counts.failed += 1;
                    continue;
                }
                Ok(body) if DavOutcome::is_gone(body.status) => continue,
                Ok(body) if DavOutcome::is_error(body.status) => {
                    logger.warn(format_args!("GET {href} returned HTTP {}", body.status));
                    counts.failed += 1;
                    continue;
                }
                Ok(body) => body,
            };
            let etag = body.etag.as_deref().unwrap_or(&reply.item.etag);
            let raw = match str::from_utf8(&body.body) {
                Ok(raw) => raw,
                Err(e) => {
                    logger.warn(format_args!(
                        "GET {href} returned a body that is not UTF-8: {e}"
                    ));
                    counts.failed += 1;
                    continue;
                }
            };
            match self.write(tx.store(), href, etag, raw)? {
                Ok(written) => {
                    let item = || ServerItem {
                        href: href.to_owned(),
                        etag: etag.to_owned(),
                        body: None,
                    };
                    self.tally(written, item, &mut staged, deferred);
                }
                Err(e) => {
                    logger.warn(format_args!("item {href}: {e}"));
                    counts.failed += 1;
                    continue;
                }
            }
            pending += 1;
            if pending >= COMMIT_BATCH {
                tx.commit().map_err(Error::partial)?;
                self.sync.options.serve_tap(self.sync.store.connection());
                counts.add(&mem::take(&mut staged));
                tx = self.sync.store.begin().map_err(Error::partial)?;
                pending = 0;
            }
        }
        tx.commit().map_err(Error::partial)?;
        self.sync.options.serve_tap(self.sync.store.connection());
        counts.add(&staged);
        self.sync.options.cancel.check()?;
        Ok(())
    }

    fn write(
        &self,
        store: Store<'_>,
        href: &str,
        etag: &str,
        raw: &str,
    ) -> Result<Result<Written, Error>, Error> {
        let conn = store.connection();
        conn.prepare_cached(SAVEPOINT)
            .and_then(|mut savepoint| savepoint.execute([]))
            .map_err(Error::partial)?;
        let written = self.write_item(store, href, etag, raw);
        match written {
            Ok(_) => conn
                .prepare_cached(RELEASE)
                .and_then(|mut release| release.execute([]))
                .map(drop),
            Err(_) => conn.execute_batch(ROLLBACK),
        }
        .map_err(Error::partial)?;
        Ok(written)
    }

    fn write_item(
        &self,
        store: Store<'_>,
        href: &str,
        etag: &str,
        raw: &str,
    ) -> Result<Written, Error> {
        let existing = self.local.get(href).map(|item| item.local);
        let (local, upserted) = match self.kind {
            CollectionKind::Calendar => self.write_event(store, existing, href, raw)?,
            CollectionKind::AddressBook => match self.write_card(store, existing, href, raw)? {
                Ok(written) => written,
                Err(taken) => return Ok(taken),
            },
        };
        let ids = store.dav_ids(self.sync.source);
        match existing {
            None => ids.insert(self.kind.item(), self.href, href, etag, local),
            Some(_) => ids.update_etag(self.kind.item(), href, etag),
        }
        .map_err(Error::partial)?;
        Ok(Written::Stored(upserted))
    }

    fn write_event(
        &self,
        store: Store<'_>,
        existing: Option<LocalId>,
        href: &str,
        raw: &str,
    ) -> Result<(LocalId, Upserted), Error> {
        let entries = JsCalendarEntry::parse_all(raw, &mut self.undefined_zones.borrow_mut())
            .map_err(|e| Error::Partial(format!("iCalendar parse: {e}")))?;
        let total = entries.len();
        let Some(mut first) = entries.into_iter().next() else {
            return Err(Error::Partial(
                "iCalendar contained no parseable entries".to_owned(),
            ));
        };
        let logger = &self.sync.options.logger;
        if total > 1 && logger.enabled(Level::Default) {
            logger.warn(format_args!(
                "{href}: iCalendar resource has {total} entries; storing the first ({}), \
                 others dropped (recurrence overrides on the master are preserved)",
                first.data_type.as_str(),
            ));
        }
        let ExtractedFields {
            is_draft,
            use_default_alerts,
            ..
        } = first.take_extracted();
        let data = first.data.to_string();
        let record = CalendarEventRecord {
            calendars: &[self.container],
            is_draft,
            use_default_alerts,
            data_type: first.data_type,
            data: &data,
        };
        let events = store.calendar_events();
        match existing {
            Some(id) => events.update(id, &record).map(|write| (id, write.into())),
            None => events.insert(&record).map(|id| (id, Upserted::Created)),
        }
        .map_err(Error::partial)
    }

    fn write_card(
        &self,
        store: Store<'_>,
        existing: Option<LocalId>,
        href: &str,
        raw: &str,
    ) -> Result<Result<(LocalId, Upserted), Written>, Error> {
        let card = JsContact::from_vcard(raw, href)
            .map_err(|e| Error::Partial(format!("vCard parse: {e}")))?;
        let uid = match self.card_uid(store, existing, href, card.uid)? {
            Ok(uid) => uid,
            Err(taken) => return Ok(Err(taken)),
        };
        let data = card.data.to_string();
        let record = ContactCardRecord {
            uid: &uid,
            address_books: &[self.container],
            data: &data,
        };
        let cards = store.contact_cards();
        match existing {
            Some(id) => cards
                .update(id, &record)
                .map(|write| Ok((id, write.into()))),
            None => cards.insert(&record).map(|id| Ok((id, Upserted::Created))),
        }
        .map_err(Error::partial)
    }

    fn card_uid(
        &self,
        store: Store<'_>,
        existing: Option<LocalId>,
        href: &str,
        uid: String,
    ) -> Result<Result<String, Written>, Error> {
        let derived = SyntheticUid::derive_held(&uid, href);
        if let Some(id) = existing
            && let Some(kept) = store
                .contact_cards()
                .kept_uid(id, &uid, &derived)
                .map_err(Error::partial)?
        {
            return Ok(Ok(kept));
        }
        let holder = store
            .dav_ids(self.sync.source)
            .card_uid_holder(&uid)
            .map_err(Error::partial)?;
        Ok(match (holder, existing, self.pass) {
            (None, ..) | (Some(UidHolder::Foreign), Some(_), _) => Ok(uid),
            (Some(UidHolder::Foreign), None, _) => Err(Written::UidForeign(uid)),
            (Some(UidHolder::Item { .. }), None, Pass::First) => Err(Written::UidTaken),
            (Some(UidHolder::Item { .. }), ..) => Ok(derived),
        })
    }

    fn sweep(&self, vanished: &[(String, LocalId)], counts: &mut TypeCounts) -> Result<(), Error> {
        let source = self.sync.source;
        let item = self.kind.item();
        let sweep = VanishedSweep::new(self.sync.store, OnRowError::Abort, Children::Restrict);
        for row in vanished {
            TypeCounts::committed(counts, |swept| {
                sweep.run(
                    item,
                    slice::from_ref(row),
                    swept,
                    |store, href, _| store.dav_ids(source).delete(item, href),
                    |_, _, _| {},
                )
            })
            .map_err(Error::partial)?;
        }
        Ok(())
    }
}

impl CollectionKind {
    fn multiget(self) -> Multiget {
        match self {
            CollectionKind::Calendar => Multiget::Calendar,
            CollectionKind::AddressBook => Multiget::Addressbook,
        }
    }

    fn payload(self, response: &DavResponse) -> Option<&str> {
        match self {
            CollectionKind::Calendar => response.props.calendar_data.as_deref(),
            CollectionKind::AddressBook => response.props.address_data.as_deref(),
        }
    }

    fn data_field(self) -> &'static str {
        match self {
            CollectionKind::Calendar => "calendar_data",
            CollectionKind::AddressBook => "address_data",
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/import/dav/items/tests.rs"]
mod tests;
