/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::borrow::Cow;
use std::fmt::Write;

use calcard::Entry;
use calcard::icalendar::ICalendar;
use calcard::vcard::VCard;
use serde_json::{Map, Value};

use crate::archive::rows::EventDataType;
use crate::sync::zones::{SourceZones, UndefinedZones};

const MAX_INVALID_LINE_CHARS: usize = 80;

#[derive(Debug, thiserror::Error)]
pub enum CalcardError {
    #[error("vcard parse failed: {0}")]
    VCardParse(String),
    #[error("icalendar parse failed: {0}")]
    ICalParse(String),
    #[error("jscontact serialisation: {0}")]
    Json(#[from] serde_json::Error),
    #[error("no parseable entries in iCalendar")]
    NoEntries,
    #[error("calcard output is not a JSON object")]
    NotAnObject,
}

#[derive(Debug)]
pub struct JsContact {
    pub uid: String,
    pub data: Value,
}

impl JsContact {
    pub fn from_vcard(text: &str, item_href: &str) -> Result<JsContact, CalcardError> {
        let vcard = VCard::parse(LineBreaks::normalize(text))
            .map_err(|e| CalcardError::VCardParse(CalcardError::describe(e)))?;
        let js = vcard.into_jscontact::<String, String>();
        let value: Value = serde_json::from_str(&js.to_string_pretty())?;
        let mut obj = match value {
            Value::Object(map) => map,
            _ => return Err(CalcardError::NotAnObject),
        };
        let uid = match obj.remove("uid") {
            Some(Value::String(uid)) if !uid.trim().is_empty() => {
                if uid.trim().len() == uid.len() {
                    uid
                } else {
                    uid.trim().to_owned()
                }
            }
            _ => SyntheticUid::derive(item_href),
        };
        Ok(JsContact {
            uid,
            data: Value::Object(obj),
        })
    }
}

pub struct SyntheticUid;

impl SyntheticUid {
    const PREFIX: &str = "vandelay-syn-";

    pub fn derive(seed: &str) -> String {
        let hash = blake3::hash(seed.as_bytes());
        format!("{}{}", SyntheticUid::PREFIX, hash.to_hex())
    }

    pub fn derive_held(uid: &str, source_key: &str) -> String {
        let hash = blake3::Hasher::new()
            .update(&(uid.len() as u64).to_le_bytes())
            .update(uid.as_bytes())
            .update(source_key.as_bytes())
            .finalize();
        format!("{}{}", SyntheticUid::PREFIX, hash.to_hex())
    }
}

#[derive(Debug)]
pub struct JsCalendarEntry {
    pub data: Value,
    pub data_type: EventDataType,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct ExtractedFields {
    pub is_draft: bool,
    pub use_default_alerts: bool,
    pub uid: Option<String>,
}

#[derive(Clone, Copy)]
enum EntryKind {
    Item(EventDataType),
    Group,
}

impl JsCalendarEntry {
    pub fn parse_all(
        text: &str,
        undefined: &mut UndefinedZones,
    ) -> Result<Vec<JsCalendarEntry>, CalcardError> {
        let mut ical = ICalendar::parse(LineBreaks::normalize(text))
            .map_err(|e| CalcardError::ICalParse(CalcardError::describe(e)))?;
        ical.adopt_iana_zones(undefined);
        let js = ical.into_jscalendar::<String, String>();
        let value: Value = serde_json::from_str(&js.to_string_pretty())?;
        let mut out = Vec::new();
        JsCalendarEntry::collect(value, &mut out);
        if out.is_empty() {
            return Err(CalcardError::NoEntries);
        }
        Ok(out)
    }

    fn collect(value: Value, out: &mut Vec<JsCalendarEntry>) {
        match value {
            Value::Object(mut map) => {
                let kind = map
                    .get("@type")
                    .and_then(Value::as_str)
                    .and_then(|t| {
                        hashify::map!(t.as_bytes(), EntryKind,
                            "Event" => EntryKind::Item(EventDataType::Event),
                            "Task" => EntryKind::Item(EventDataType::Task),
                            "Note" => EntryKind::Item(EventDataType::Note),
                            "Group" => EntryKind::Group,
                        )
                    })
                    .copied();
                match kind {
                    Some(EntryKind::Item(data_type)) if JsCalendarEntry::has_uid(&map) => {
                        out.push(JsCalendarEntry {
                            data: Value::Object(map),
                            data_type,
                        })
                    }
                    Some(EntryKind::Group) => {
                        if let Some(Value::Array(entries)) = map.remove("entries") {
                            for entry in entries {
                                JsCalendarEntry::collect(entry, out);
                            }
                        }
                    }
                    _ => {}
                }
            }
            Value::Array(items) => {
                for item in items {
                    JsCalendarEntry::collect(item, out);
                }
            }
            _ => {}
        }
    }

    fn has_uid(map: &Map<String, Value>) -> bool {
        map.get("uid")
            .and_then(Value::as_str)
            .is_some_and(|u| !u.trim().is_empty())
    }

    pub fn take_extracted(&mut self) -> ExtractedFields {
        let Value::Object(map) = &mut self.data else {
            return ExtractedFields::default();
        };
        let is_draft = map
            .remove("isDraft")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let use_default_alerts = map
            .remove("useDefaultAlerts")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        for key in [
            "calendarIds",
            "method",
            "utcStart",
            "utcEnd",
            "isOrigin",
            "baseEventId",
        ] {
            map.remove(key);
        }
        let uid = map.get("uid").and_then(Value::as_str).map(str::to_owned);
        ExtractedFields {
            is_draft,
            use_default_alerts,
            uid,
        }
    }
}

struct LineBreaks;

impl LineBreaks {
    fn normalize(text: &str) -> Cow<'_, str> {
        let mut after_cr = text.split('\r').skip(1).peekable();
        let mut has_bare_cr = false;
        while let Some(rest) = after_cr.next() {
            if LineBreaks::is_bare_cr(rest, after_cr.peek().is_some()) {
                has_bare_cr = true;
                break;
            }
        }
        if !has_bare_cr {
            return Cow::Borrowed(text);
        }
        let mut parts = text.split('\r').peekable();
        let mut out = String::with_capacity(text.len());
        out.push_str(parts.next().unwrap_or_default());
        while let Some(rest) = parts.next() {
            if LineBreaks::is_bare_cr(rest, parts.peek().is_some()) {
                out.push('\n');
            }
            out.push_str(rest);
        }
        Cow::Owned(out)
    }

    fn is_bare_cr(rest: &str, more: bool) -> bool {
        let followed_by_cr = rest.is_empty() && more;
        !followed_by_cr && !rest.starts_with('\n')
    }
}

impl CalcardError {
    fn describe(entry: Entry) -> String {
        let mut out = String::new();
        match entry {
            Entry::InvalidLine(line) => {
                out.push_str("invalid line ");
                let mut chars = line.chars();
                let head: String = chars.by_ref().take(MAX_INVALID_LINE_CHARS).collect();
                let _ = write!(out, "{head:?}");
                if chars.next().is_some() {
                    out.push_str(" (truncated)");
                }
            }
            Entry::UnexpectedComponentEnd { expected, found } => {
                let _ = write!(
                    out,
                    "found END:{} where END:{} was expected",
                    found.as_str(),
                    expected.as_str()
                );
            }
            Entry::UnterminatedComponent(name) => {
                let _ = write!(out, "{name} is never closed");
            }
            Entry::TooManyComponents => out.push_str("too many components"),
            Entry::Eof => out.push_str("no BEGIN line found"),
            Entry::VCard(_) => out.push_str("found a vCard where an iCalendar was expected"),
            Entry::ICalendar(_) => out.push_str("found an iCalendar where a vCard was expected"),
            _ => out.push_str("unrecognised content"),
        }
        out
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/sync/calcard/tests.rs"]
mod tests;
