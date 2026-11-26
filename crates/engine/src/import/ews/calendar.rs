/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::HashSet;

use serde_json::{Map, Value};
use url::Url;

use crate::archive::rows::{CalendarEventRecord, EventDataType};
use crate::error::Error;
use crate::exchange::date::WireDate;
use crate::exchange::ews::error::EwsError;
use crate::exchange::ews::parse::{AttachmentElement, CalendarItemRaw};
use crate::exchange::ews::types::{CalendarItemType, ItemId, ResponseCode};
use crate::exchange::ews::xml::ItemShape;
use crate::import::Upserted;
use crate::sync::TypeCounts;
use crate::types::ObjectType;

use super::attachments::AttachmentBatch;
use super::coordinator::EwsCoordinator;
use super::folder_sync::{Detail, Placement};

const WEB_SCHEMES: [&str; 2] = ["https", "http"];

impl EwsCoordinator<'_> {
    pub fn import_event(
        &self,
        xml: &str,
        at: &Placement<'_>,
        counts: &mut TypeCounts,
    ) -> Result<(), Error> {
        let raw = CalendarItemRaw::parse(xml)
            .map_err(|e| Error::Partial(format!("unparsable item: {e}")))?;
        if raw.id.id.is_empty() {
            counts.failed += 1;
            return Ok(());
        }
        if matches!(
            raw.calendar_item_type,
            Some(CalendarItemType::Occurrence | CalendarItemType::Exception)
        ) || raw
            .start
            .as_deref()
            .is_some_and(|s| WireDate(s).is_outlook_no_date())
        {
            counts.skipped += 1;
            return Ok(());
        }
        let (modified, failure) = self.fetch_modified_occurrences(&raw);
        let mut exceptions = Detail::Whole;
        if let Some(e) = failure {
            exceptions = self.missing_detail(
                "GetItem (calendar exceptions)",
                "overrides keep archived details and time changes",
                e.into(),
            )?;
        }
        let mut built = raw.to_jscalendar_with_exceptions(&modified, self.items.owner_smtp);
        let links = self.attach_links(&raw, &mut built.data)?;
        let detail = exceptions.and(links);
        if detail == Detail::Missing
            && let Some(&id) = at.existing.get(&raw.id.id)
            && let Some(stored) = self
                .store
                .calendar_events()
                .data(id)
                .map_err(Error::partial)?
        {
            let archived: Value = serde_json::from_str(&stored).map_err(Error::partial)?;
            if exceptions == Detail::Missing {
                raw.keep_unread_overrides(&modified, &archived, &mut built.data);
            }
            if links == Detail::Missing {
                EwsCoordinator::keep_enclosures(&archived, &mut built.data);
            }
        }
        let calendars = [at.folder];
        let data = built.data.to_string();
        let record = CalendarEventRecord {
            calendars: &calendars,
            is_draft: built.is_draft,
            use_default_alerts: built.use_default_alerts,
            data_type: EventDataType::Event,
            data: &data,
        };

        let change_key = detail.change_key(&raw.id.change_key);
        let mut staged = TypeCounts::default();
        detail.count(&mut staged);
        let tx = self.store.begin().map_err(Error::partial)?;
        let store = tx.store();
        let ids = self.ids_in(store);
        match at.existing.get(&raw.id.id) {
            Some(&id) => {
                let write = store
                    .calendar_events()
                    .update(id, &record)
                    .map_err(Error::partial)?;
                ids.update_change_key(ObjectType::CalendarEvent, &raw.id.id, change_key)
                    .map_err(Error::partial)?;
                Upserted::from(write).count(&mut staged);
            }
            None => {
                let id = store
                    .calendar_events()
                    .insert(&record)
                    .map_err(Error::partial)?;
                ids.insert(
                    ObjectType::CalendarEvent,
                    at.folder_id,
                    &raw.id.id,
                    change_key,
                    id,
                )
                .map_err(Error::partial)?;
                Upserted::Created.count(&mut staged);
            }
        }
        tx.commit().map_err(Error::partial)?;
        counts.add(&staged);
        Ok(())
    }

    fn fetch_modified_occurrences(
        &self,
        raw: &CalendarItemRaw,
    ) -> (Vec<CalendarItemRaw>, Option<EwsError>) {
        let ids: Vec<ItemId> = raw
            .modified_occurrences
            .iter()
            .filter(|o| !o.item_id.id.is_empty())
            .map(|o| o.item_id.clone())
            .collect();
        if ids.is_empty() {
            return (Vec::new(), None);
        }
        let messages = match self.items.get_items(ItemShape::CalendarItem, &ids) {
            Ok(outcome) => outcome.messages,
            Err(e) => return (Vec::new(), Some(e)),
        };
        let mut failure = None;
        if messages.len() < ids.len() {
            failure = Some(match self.items.client.cancel().poll() {
                Ok(()) => EwsError::Malformed(format!(
                    "{} of {} occurrences were answered",
                    messages.len(),
                    ids.len()
                )),
                Err(cancelled) => cancelled.into(),
            });
        }
        let mut occurrences = Vec::with_capacity(messages.len());
        let mut absent = 0usize;
        for message in &messages {
            if let Some(error) = message.failure() {
                if message.response_code == ResponseCode::ItemNotFound {
                    absent += 1;
                } else {
                    failure.get_or_insert(error);
                }
                continue;
            }
            match CalendarItemRaw::parse(&message.inner_xml) {
                Ok(occurrence) if !occurrence.id.id.is_empty() => occurrences.push(occurrence),
                Ok(_) => {
                    failure.get_or_insert_with(|| {
                        EwsError::Malformed("an occurrence without an ItemId".to_owned())
                    });
                }
                Err(error) => {
                    failure.get_or_insert(error);
                }
            }
        }
        if failure.is_none() {
            let read: HashSet<&str> = occurrences.iter().map(|o| o.id.id.as_str()).collect();
            let unread = ids
                .iter()
                .filter(|id| !read.contains(id.id.as_str()))
                .count();
            if unread > absent {
                failure = Some(EwsError::Malformed(format!(
                    "{} of {} occurrences were not answered",
                    unread - absent,
                    ids.len()
                )));
            }
        }
        (occurrences, failure)
    }

    fn attach_links(&self, raw: &CalendarItemRaw, data: &mut Value) -> Result<Detail, Error> {
        let mut refs = Vec::with_capacity(raw.attachments.len());
        let mut hrefs = Vec::new();
        let mut unread = Vec::new();
        for att in &raw.attachments {
            match att.kind {
                AttachmentElement::File | AttachmentElement::Item
                    if !att.attachment_id.is_empty() =>
                {
                    refs.push(att);
                }
                AttachmentElement::Reference => match att.long_path.as_deref().map(Url::parse) {
                    Some(Ok(href)) if WEB_SCHEMES.contains(&href.scheme()) => {
                        hrefs.push((att, href));
                    }
                    _ => unread.push(att),
                },
                _ => unread.push(att),
            }
        }
        let mut detail = Detail::Whole;
        for att in unread {
            detail = detail.and(self.missing_detail(
                "calendar attachment read",
                "continuing with the enclosures read or archived",
                Error::Partial(format!(
                    "\"{}\" ({}) is an attachment kind that is not copied",
                    att.name.as_deref().unwrap_or_default(),
                    att.kind.label()
                )),
            )?);
        }
        if refs.is_empty() && hrefs.is_empty() {
            return Ok(detail);
        }
        let ids: Vec<&str> = refs.iter().map(|a| a.attachment_id.as_str()).collect();
        let AttachmentBatch { files, failure } = match self.items.fetch_attachments(&ids) {
            Ok(fetched) => fetched,
            Err(e) => AttachmentBatch {
                files: Vec::new(),
                failure: Some(e),
            },
        };
        if let Some(e) = failure {
            detail = detail.and(self.missing_detail(
                "calendar attachments fetch",
                "continuing with the enclosures read or archived",
                e.into(),
            )?);
        }
        let mut links = Map::new();
        let mut keys = 1u32..;
        for (idx, att) in keys.by_ref().zip(files) {
            let blob = self
                .store
                .blobs()
                .intern(&att.bytes)
                .map_err(Error::partial)?;
            let declared = refs.iter().find(|r| r.attachment_id == att.attachment_id);
            let content_type = declared
                .filter(|r| r.kind == AttachmentElement::File)
                .and_then(|r| r.content_type.as_deref())
                .filter(|s| !s.is_empty())
                .map_or(att.media_type, str::to_owned);
            let mut entry = Map::new();
            entry.insert("@type".to_owned(), Value::String("Link".to_owned()));
            entry.insert("@blob".to_owned(), Value::from(blob.get()));
            entry.insert("contentType".to_owned(), Value::String(content_type));
            if let Some(name) = declared.and_then(|r| r.name.clone()) {
                entry.insert("title".to_owned(), Value::String(name));
            }
            entry.insert("rel".to_owned(), Value::String("enclosure".to_owned()));
            links.insert(idx.to_string(), Value::Object(entry));
        }
        for (idx, (att, href)) in keys.zip(hrefs) {
            let mut entry = Map::new();
            entry.insert("@type".to_owned(), Value::String("Link".to_owned()));
            entry.insert("href".to_owned(), Value::String(href.into()));
            if let Some(content_type) = att.content_type.as_deref().filter(|s| !s.is_empty()) {
                entry.insert(
                    "contentType".to_owned(),
                    Value::String(content_type.to_owned()),
                );
            }
            if let Some(name) = &att.name {
                entry.insert("title".to_owned(), Value::String(name.clone()));
            }
            entry.insert("rel".to_owned(), Value::String("enclosure".to_owned()));
            links.insert(idx.to_string(), Value::Object(entry));
        }
        if links.is_empty() {
            return Ok(detail);
        }
        if let Some(obj) = data.as_object_mut() {
            match obj.get_mut("links").and_then(Value::as_object_mut) {
                Some(existing) => existing.extend(links),
                None => {
                    obj.insert("links".to_owned(), Value::Object(links));
                }
            }
        }
        Ok(detail)
    }

    fn keep_enclosures(archived: &Value, event: &mut Value) {
        let Some(held) = archived.get("links").and_then(Value::as_object) else {
            return;
        };
        let Some(links) = event.as_object_mut().and_then(|event| {
            event
                .entry("links")
                .or_insert_with(|| Value::Object(Map::new()))
                .as_object_mut()
        }) else {
            return;
        };
        let read: HashSet<i64> = links
            .values()
            .filter_map(|link| link.get("@blob")?.as_i64())
            .collect();
        let unread = held.values().filter(|link| {
            link.get("@blob")
                .and_then(Value::as_i64)
                .is_some_and(|blob| !read.contains(&blob))
        });
        for (key, link) in (links.len() + 1..).zip(unread) {
            links.insert(key.to_string(), link.clone());
        }
    }
}
