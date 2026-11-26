/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::HashSet;
use std::fmt::{self, Display, Formatter};
use std::mem;

use encodify::base64::STANDARD;
use serde_json::{Map, Value, json};

use crate::archive::Store;
use crate::archive::rows::{CalendarEventRecord, EventDataType};
use crate::error::Error;
use crate::exchange::graph::api::{
    Endpoints, PREFER_BODY_HTML, PREFER_BODY_TEXT, PREFER_TIMEZONE_UTC,
};
use crate::exchange::graph::calendar_map::{ConvertedEvent, EventType, GraphEvent};
use crate::exchange::graph::client::{Accept, GraphClient};
use crate::exchange::graph::error::GraphError;
use crate::exchange::graph::types::EventBodyFormat;
use crate::import::{Enumerated, Upserted};
use crate::logging::{Counted, Grouped};
use crate::sync::TypeCounts;
use crate::sync::diff::IdDiff;
use crate::sync::pool::{Pool, Weight};
use crate::types::ObjectType;

use super::coordinator::{CHUNK_SIZE, EventAttachments, GraphCoordinator};
use super::folders::GraphFolder;
use super::series::ExceptionWindow;

const FILE_ATTACHMENT: &str = "#microsoft.graph.fileAttachment";
const ITEM_ATTACHMENT: &str = "#microsoft.graph.itemAttachment";
const VCALENDAR_BEGIN: &[u8] = b"BEGIN:VCALENDAR";
const VCARD_BEGIN: &[u8] = b"BEGIN:VCARD";
const TEXT_CALENDAR: &str = "text/calendar";
const TEXT_VCARD: &str = "text/vcard";
const MESSAGE_RFC822: &str = "message/rfc822";
const GRAPH_TYPE_PREFIX: &str = "#microsoft.graph.";
const UNKNOWN_ATTACHMENT_KIND: &str = "attachment of unknown type";
const DEFAULT_ATTACHMENT_NAME: &str = "attachment";
const OCTET_STREAM: &str = "application/octet-stream";

struct EventAttachment {
    name: String,
    content_type: String,
    bytes: Vec<u8>,
}

enum Unreadable {
    Kind(String),
    MissingContent,
    MalformedContent,
    ContentRefused(GraphError),
    ItemWithoutId,
    ItemRefused(GraphError),
    ItemEmpty,
}

impl Display for Unreadable {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Unreadable::Kind(kind) => f.write_str(kind),
            Unreadable::MissingContent => f.write_str("file attachment without contentBytes"),
            Unreadable::MalformedContent => {
                f.write_str("file attachment with unreadable contentBytes")
            }
            Unreadable::ContentRefused(error) => write!(
                f,
                "file attachment with empty contentBytes whose content read failed: {error}"
            ),
            Unreadable::ItemWithoutId => f.write_str("item attachment without an id"),
            Unreadable::ItemEmpty => f.write_str("item attachment with empty content"),
            Unreadable::ItemRefused(error) => {
                write!(f, "item attachment whose content read failed: {error}")
            }
        }
    }
}

struct LeftOut {
    name: String,
    kind: Unreadable,
}

#[derive(Default)]
struct ReadAttachments {
    files: Vec<EventAttachment>,
    left_out: Vec<LeftOut>,
}

impl EventAttachment {
    fn fetch_all(
        client: &GraphClient,
        endpoints: &Endpoints,
        event_id: &str,
    ) -> Result<ReadAttachments, GraphError> {
        let items = client
            .collect_all_values(&endpoints.event_attachments(event_id), &[])
            .map_err(|e| match e {
                GraphError::Vanished => {
                    GraphError::Malformed("the attachment listing was not found".to_owned())
                }
                e => e,
            })?;
        let mut out = ReadAttachments::default();
        for item in &items {
            let text = |key: &str| item.get(key).and_then(Value::as_str);
            let name = text("name").unwrap_or(DEFAULT_ATTACHMENT_NAME);
            let content = match text("@odata.type") {
                Some(FILE_ATTACHMENT) => {
                    let size = item.get("size").and_then(Value::as_u64);
                    match (item.get("contentBytes"), size) {
                        (Some(Value::String(content)), Some(1..)) if content.is_empty() => {
                            match text("id") {
                                Some(id) => Self::content(client, endpoints, event_id, id)?
                                    .map_err(Unreadable::ContentRefused),
                                None => Err(Unreadable::MissingContent),
                            }
                        }
                        (Some(Value::String(content)), _) => STANDARD
                            .decode(content)
                            .map_err(|_| Unreadable::MalformedContent),
                        (Some(Value::Null), None | Some(0)) | (None, Some(0)) => Ok(Vec::new()),
                        (Some(Value::Null) | None, _) => Err(Unreadable::MissingContent),
                        (Some(_), _) => Err(Unreadable::MalformedContent),
                    }
                    .map(|bytes| (bytes, text("contentType").unwrap_or(OCTET_STREAM)))
                }
                Some(ITEM_ATTACHMENT) => match text("id") {
                    Some(id) => Self::content(client, endpoints, event_id, id)?
                        .map_err(Unreadable::ItemRefused),
                    None => Err(Unreadable::ItemWithoutId),
                }
                .and_then(|bytes| {
                    if bytes.is_empty() {
                        return Err(Unreadable::ItemEmpty);
                    }
                    let content_type = Self::item_media_type(&bytes);
                    Ok((bytes, content_type))
                }),
                kind => {
                    let kind = kind.map_or(UNKNOWN_ATTACHMENT_KIND, |kind| {
                        kind.strip_prefix(GRAPH_TYPE_PREFIX).unwrap_or(kind)
                    });
                    Err(Unreadable::Kind(kind.to_owned()))
                }
            };
            let (bytes, content_type) = match content {
                Ok(content) => content,
                Err(kind) => {
                    out.left_out.push(LeftOut {
                        name: name.to_owned(),
                        kind,
                    });
                    continue;
                }
            };
            out.files.push(EventAttachment {
                name: name.to_owned(),
                content_type: content_type.to_owned(),
                bytes,
            });
        }
        Ok(out)
    }

    fn content(
        client: &GraphClient,
        endpoints: &Endpoints,
        event_id: &str,
        attachment_id: &str,
    ) -> Result<Result<Vec<u8>, GraphError>, GraphError> {
        match client.get(
            &endpoints.event_attachment_content(event_id, attachment_id),
            Accept::Binary,
        ) {
            Ok(response) => Ok(Ok(response.body)),
            Err(
                e @ (GraphError::Cancelled(_)
                | GraphError::Connect(_)
                | GraphError::OAuth(_)
                | GraphError::Transport(_)
                | GraphError::RetriesExhausted(_)),
            ) => Err(e),
            Err(e) if e.is_throttled_out() => Err(e),
            Err(e) => Ok(Err(e)),
        }
    }

    fn item_media_type(bytes: &[u8]) -> &'static str {
        let starts = |prefix: &[u8]| {
            bytes
                .get(..prefix.len())
                .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
        };
        if starts(VCALENDAR_BEGIN) {
            TEXT_CALENDAR
        } else if starts(VCARD_BEGIN) {
            TEXT_VCARD
        } else {
            MESSAGE_RFC822
        }
    }

    fn link_all(
        attachments: &[EventAttachment],
        store: Store<'_>,
        card: &mut Value,
    ) -> rusqlite::Result<()> {
        if attachments.is_empty() {
            return Ok(());
        }
        let blobs = store.blobs();
        let mut links = Map::with_capacity(attachments.len());
        for (index, attachment) in (1u32..).zip(attachments) {
            links.insert(
                index.to_string(),
                json!({
                    "@type": "Link",
                    "@blob": blobs.intern(&attachment.bytes)?.get(),
                    "contentType": attachment.content_type,
                    "title": attachment.name,
                    "rel": "enclosure",
                }),
            );
        }
        if let Some(map) = card.as_object_mut() {
            match map.get_mut("links").and_then(Value::as_object_mut) {
                Some(existing) => existing.extend(links),
                None => {
                    map.insert("links".to_owned(), Value::Object(links));
                }
            }
        }
        Ok(())
    }
}

struct FetchedEvent {
    graph_id: String,
    event: Result<Value, GraphError>,
    attachments: ReadAttachments,
}

impl FetchedEvent {
    fn weight(&self) -> Weight {
        Weight {
            items: 1,
            bytes: self
                .attachments
                .files
                .iter()
                .map(|attachment| attachment.bytes.len() as u64)
                .sum(),
        }
    }
}

struct NewEvent {
    graph_id: String,
    converted: ConvertedEvent,
    attachments: Vec<EventAttachment>,
}

impl GraphCoordinator<'_> {
    pub fn reconcile_events(
        &self,
        calendars: &[GraphFolder],
        listed: Enumerated,
        counts: &mut TypeCounts,
    ) -> Result<(), Error> {
        let local = self.known(ObjectType::CalendarEvent)?;
        let windows = ExceptionWindow::around_today(self.exception_window_years);
        let mut server_total: HashSet<String> = HashSet::new();
        let mut any_failure = listed == Enumerated::Partial;

        for calendar in calendars {
            self.options.checkpoint(self.store.connection())?;
            let url = self
                .endpoints
                .calendar_events_ids(&calendar.graph_id, self.top);
            let stubs = match self.client.collect_all_values(&url, &[PREFER_TIMEZONE_UTC]) {
                Ok(stubs) => stubs,
                Err(GraphError::Cancelled(_)) => return Err(Error::Cancelled),
                Err(e) => {
                    self.options.logger.warn(format_args!(
                        "calendar {} stub fetch failed: {e}",
                        calendar.graph_id
                    ));
                    counts.failed += 1;
                    any_failure = true;
                    continue;
                }
            };
            let mut wanted = Vec::new();
            let mut occurrences = 0usize;
            let mut series_masters = Vec::new();
            for stub in &stubs {
                let event_type = GraphEvent(stub).event_type();
                if event_type == EventType::Occurrence {
                    occurrences += 1;
                    continue;
                }
                let Some(id) = stub.get("id").and_then(Value::as_str) else {
                    continue;
                };
                if event_type == EventType::SeriesMaster {
                    series_masters.push(id.to_owned());
                }
                if local.contains_key(id) {
                    server_total.insert(id.to_owned());
                } else if server_total.insert(id.to_owned()) {
                    wanted.push(id.to_owned());
                }
            }
            self.options.logger.progress(format_args!(
                "Calendar {}: {} listed, {} new, {} skipped",
                calendar.graph_id,
                Counted::new(stubs.len() as u64, "event", "events"),
                Grouped(wanted.len() as u64),
                Counted::new(occurrences as u64, "occurrence", "occurrences"),
            ));

            let mut converted = Vec::with_capacity(wanted.len());
            for fetched in self.fetch_events(wanted) {
                let graph_id = fetched.graph_id;
                match fetched.event {
                    Ok(raw) if GraphEvent(&raw).starts_on_outlook_no_date() => counts.skipped += 1,
                    Ok(raw) => match GraphEvent(&raw).convert(None) {
                        Ok(event) => {
                            let ReadAttachments { files, left_out } = fetched.attachments;
                            for LeftOut { name, kind } in &left_out {
                                self.options.logger.warn(format_args!(
                                    "calendar event {graph_id}: attachment \"{name}\" ({kind}) \
                                     cannot be read through Graph and is not migrated; the event \
                                     is archived without it and is not read again"
                                ));
                            }
                            if !left_out.is_empty() {
                                counts.failed += 1;
                            }
                            converted.push(NewEvent {
                                graph_id,
                                converted: event,
                                attachments: files,
                            });
                        }
                        Err(e) => {
                            counts.failed += 1;
                            self.options.logger.warn(format_args!(
                                "calendar event {graph_id} could not be converted: {e}"
                            ));
                        }
                    },
                    Err(GraphError::Vanished) => counts.skipped += 1,
                    Err(GraphError::Cancelled(_)) => {}
                    Err(e) => {
                        counts.failed += 1;
                        self.options
                            .logger
                            .warn(format_args!("calendar event {graph_id} fetch failed: {e}"));
                    }
                }
            }
            self.insert_events(calendar, converted, counts)?;

            if !series_masters.is_empty() {
                self.expand_series(
                    &calendar.graph_id,
                    &series_masters,
                    &local,
                    &windows,
                    counts,
                )?;
            }
        }

        if any_failure {
            self.options.logger.warn(format_args!(
                "vanished calendar events not removed: one or more calendars failed to enumerate; \
                 a clean re-run will reconcile deletions"
            ));
            return Ok(());
        }
        let vanished = IdDiff::compute(server_total, &local).vanished;
        self.sweep(ObjectType::CalendarEvent, &vanished, counts)
    }

    fn fetch_events(&self, ids: Vec<String>) -> Vec<FetchedEvent> {
        let client = self.client.clone();
        let endpoints = self.endpoints.clone();
        let prefer = [
            PREFER_TIMEZONE_UTC,
            match self.event_body_format {
                EventBodyFormat::Text => PREFER_BODY_TEXT,
                EventBodyFormat::Html => PREFER_BODY_HTML,
            },
        ];
        let want_attachments = self.event_attachments == EventAttachments::Fetch;
        let pool: Pool<String, FetchedEvent> =
            Pool::new(self.workers, self.client.cancel(), move |id: String| {
                let (event, attachments) =
                    match client.get_json_with_prefer(&endpoints.event(&id), &prefer) {
                        Ok(raw) if want_attachments && GraphEvent(&raw).may_have_attachments() => {
                            match EventAttachment::fetch_all(&client, &endpoints, &id) {
                                Ok(attachments) => (Ok(raw), attachments),
                                Err(e) => (Err(e), ReadAttachments::default()),
                            }
                        }
                        other => (other, ReadAttachments::default()),
                    };
                FetchedEvent {
                    graph_id: id,
                    event,
                    attachments,
                }
            })
            .metered(
                &self.options.logger,
                ObjectType::CalendarEvent.into(),
                FetchedEvent::weight,
            );
        let total = ids.len();
        for id in ids {
            pool.submit(id);
        }
        pool.iter().take(total).collect()
    }

    fn insert_events(
        &self,
        calendar: &GraphFolder,
        mut events: Vec<NewEvent>,
        counts: &mut TypeCounts,
    ) -> Result<(), Error> {
        let calendars = [calendar.local_id];
        for chunk in events.chunks_mut(CHUNK_SIZE) {
            let mut staged = TypeCounts::default();
            let tx = self.store.begin()?;
            let store = tx.store();
            for event in chunk {
                let mut card = mem::take(&mut event.converted.data);
                EventAttachment::link_all(&event.attachments, store, &mut card)?;
                let id = store.calendar_events().insert(&CalendarEventRecord {
                    calendars: &calendars,
                    is_draft: event.converted.is_draft,
                    use_default_alerts: event.converted.use_default_alerts,
                    data_type: EventDataType::Event,
                    data: &card.to_string(),
                })?;
                self.ids_in(store)
                    .insert(ObjectType::CalendarEvent, &event.graph_id, id)?;
                Upserted::Created.count(&mut staged);
            }
            tx.commit()?;
            self.options.serve_tap(self.store.connection());
            counts.add(&staged);
        }
        self.options.cancel.check()?;
        Ok(())
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/import/graph/calendar/tests.rs"]
mod tests;
