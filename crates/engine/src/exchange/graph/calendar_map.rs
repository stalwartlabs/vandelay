/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use chrono::{NaiveDate, NaiveDateTime, TimeZone};
use chrono_tz::Tz;
use memchr::memchr2_iter;
use serde_json::{Map, Value, json};

use crate::exchange::date::{AllDayKey, WireDate};
use crate::exchange::graph::error::GraphError;
use crate::exchange::graph::recurrence::GraphRecurrence;
use crate::exchange::jscalendar::{ParticipantMap, ResolvedAddress, Routing};
use crate::exchange::tz::ZoneId;
use crate::exchange::vocab::{DurationStyle, IsoDuration, Participation, Privacy};

const UTC_ZONE: &str = "Etc/UTC";
const LOCAL_FORMAT: &str = "%Y-%m-%dT%H:%M:%S";
const DEFAULT_START_TIME: &str = "00:00:00";
const SECONDS_PER_DAY: i64 = 86_400;
const SECONDS_PER_HOUR: i64 = 3_600;
const SECONDS_PER_MINUTE: i64 = 60;
const DEFAULT_PRIORITY: i64 = 5;
const ADDRESS_FIELDS: [&str; 5] = ["street", "city", "state", "postalCode", "countryOrRegion"];
const CID_SCHEME: &[u8] = b"cid:";
const GOID_CLASS_ID_HEX: &[u8] = b"040000008200E00074C5B7101A82E008";
const GOID_FIXED_FIELDS_HEX_LEN: usize = 40;
const GOID_VCAL_UID_MARKER: &[u8] = b"vCal-Uid\x01\x00\x00\x00";

type Hex = &'static str;
type Role = &'static str;

#[derive(Debug, Clone, Copy)]
pub struct CalendarColor<'a>(pub &'a str);

impl CalendarColor<'_> {
    pub fn hex(self) -> Option<&'static str> {
        hashify::map!(
            self.0.as_bytes(),
            Hex,
            "lightBlue" => "#A6CEE3",
            "lightGreen" => "#B2DF8A",
            "lightOrange" => "#FDBF6F",
            "lightGray" => "#CCCCCC",
            "lightYellow" => "#FFFF99",
            "lightTeal" => "#A0E7E5",
            "lightPink" => "#FB9A99",
            "lightBrown" => "#B15928",
            "lightRed" => "#FB9A99",
        )
        .copied()
    }
}

#[derive(Debug, Clone, Copy)]
struct GlobalObjectId<'a>(&'a str);

impl GlobalObjectId<'_> {
    fn external_uid(self) -> Option<String> {
        let (class_id, rest) = self
            .0
            .as_bytes()
            .split_at_checked(GOID_CLASS_ID_HEX.len())?;
        if !class_id.eq_ignore_ascii_case(GOID_CLASS_ID_HEX) {
            return None;
        }
        let (_, data) = rest.split_at_checked(GOID_FIXED_FIELDS_HEX_LEN)?;
        let (pairs, []) = data.as_chunks::<2>() else {
            return None;
        };
        let mut bytes = pairs.iter().map(|&[high, low]| {
            let high = char::from(high).to_digit(16)?;
            let low = char::from(low).to_digit(16)?;
            u8::try_from((high << 4) | low).ok()
        });
        let size = u32::from_le_bytes([
            bytes.next()??,
            bytes.next()??,
            bytes.next()??,
            bytes.next()??,
        ]);
        let uid_len = usize::try_from(size)
            .ok()?
            .checked_sub(GOID_VCAL_UID_MARKER.len())?;
        for &expected in GOID_VCAL_UID_MARKER {
            if bytes.next()?? != expected {
                return None;
            }
        }
        let uid = bytes
            .take(uid_len)
            .take_while(|byte| *byte != Some(0))
            .collect::<Option<Vec<u8>>>()?;
        String::from_utf8(uid).ok().filter(|uid| !uid.is_empty())
    }
}

#[derive(Debug, Clone, Copy)]
pub struct GraphEvent<'a>(pub &'a Value);

impl GraphEvent<'_> {
    pub fn event_type(self) -> EventType {
        self.0
            .get("type")
            .and_then(Value::as_str)
            .and_then(|t| {
                hashify::map!(
                    t.as_bytes(),
                    EventType,
                    "seriesMaster" => EventType::SeriesMaster,
                    "occurrence" => EventType::Occurrence,
                    "exception" => EventType::Exception,
                )
            })
            .copied()
            .unwrap_or(EventType::SingleInstance)
    }

    pub fn starts_on_outlook_no_date(self) -> bool {
        self.0
            .get("start")
            .and_then(|s| s.get("dateTime"))
            .and_then(Value::as_str)
            .is_some_and(|s| WireDate(s).is_outlook_no_date())
    }

    pub fn may_have_attachments(self) -> bool {
        self.0.get("hasAttachments").and_then(Value::as_bool) == Some(true)
            || self
                .0
                .get("body")
                .and_then(|body| body.get("content"))
                .and_then(Value::as_str)
                .is_some_and(|content| {
                    let bytes = content.as_bytes();
                    memchr2_iter(b'c', b'C', bytes).any(|at| {
                        bytes
                            .get(at..at + CID_SCHEME.len())
                            .is_some_and(|scheme| scheme.eq_ignore_ascii_case(CID_SCHEME))
                    })
                })
    }

    pub fn convert(self, fallback_calendar_tz: Option<&str>) -> Result<ConvertedEvent, GraphError> {
        let graph_event = self.0;
        let ical_uid = graph_event.get("iCalUId").and_then(Value::as_str);
        let uid = match ical_uid.and_then(|id| GlobalObjectId(id).external_uid()) {
            Some(uid) => uid,
            None => ical_uid
                .or_else(|| graph_event.get("id").and_then(Value::as_str))
                .ok_or_else(|| {
                    GraphError::Malformed("event has neither iCalUId nor id".to_owned())
                })?
                .to_owned(),
        };

        let event_type = self.event_type();
        let series_master_id = graph_event
            .get("seriesMasterId")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let original_start = graph_event
            .get("originalStart")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let is_draft = graph_event
            .get("isDraft")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let mut card = Map::new();
        card.insert("@type".to_owned(), Value::from("Event"));
        card.insert("uid".to_owned(), Value::from(uid.clone()));

        if let Some(subject) = graph_event.get("subject").and_then(Value::as_str)
            && !subject.is_empty()
        {
            card.insert("title".to_owned(), Value::from(subject.to_owned()));
        }

        if let Some(body) = graph_event.get("body").and_then(Value::as_object)
            && let Some(content) = body.get("content").and_then(Value::as_str)
            && !content.is_empty()
        {
            card.insert("description".to_owned(), Value::from(content.to_owned()));
        }

        let start_dt = GraphEvent::local_datetime(graph_event.get("start"));
        let end_dt = GraphEvent::local_datetime(graph_event.get("end"));

        let is_all_day = graph_event
            .get("isAllDay")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let display_tz = graph_event
            .get("originalStartTimeZone")
            .and_then(Value::as_str)
            .and_then(|z| ZoneId(z).iana())
            .or_else(|| {
                graph_event
                    .get("start")
                    .and_then(|s| s.get("timeZone"))
                    .and_then(Value::as_str)
                    .and_then(|z| ZoneId(z).iana())
            })
            .or_else(|| fallback_calendar_tz.and_then(|z| ZoneId(z).iana()))
            .filter(|z| z != UTC_ZONE);

        if is_all_day {
            let zone = display_tz.as_deref();
            let start = start_dt.as_deref().and_then(|s| WireDate(s).all_day(zone));
            if let Some(start) = start {
                card.insert(
                    "start".to_owned(),
                    Value::from(AllDayKey(start).to_string()),
                );
                let days = end_dt
                    .as_deref()
                    .and_then(|e| WireDate(e).all_day(zone))
                    .map_or(1, |end| (end - start).num_days().max(1));
                card.insert("duration".to_owned(), Value::from(format!("P{days}D")));
            }
            card.insert("showWithoutTime".to_owned(), Value::Bool(true));
        } else {
            if let Some(start) = start_dt.as_deref() {
                let value = display_tz
                    .as_deref()
                    .and_then(|tz| GraphEvent::utc_naive_to_local(start, tz))
                    .unwrap_or_else(|| start.to_owned());
                card.insert("start".to_owned(), Value::from(value));
            }
            if let (Some(start), Some(end)) = (start_dt.as_deref(), end_dt.as_deref())
                && let Some(dur) = GraphEvent::duration_iso8601(start, end)
            {
                card.insert("duration".to_owned(), Value::from(dur));
            }
            let label = display_tz.as_deref().unwrap_or(UTC_ZONE);
            card.insert("timeZone".to_owned(), Value::from(label));
        }

        if let Some(true) = graph_event.get("isCancelled").and_then(Value::as_bool) {
            card.insert("status".to_owned(), Value::from("cancelled"));
        } else {
            card.insert("status".to_owned(), Value::from("confirmed"));
        }

        if let Some(sens) = graph_event.get("sensitivity").and_then(Value::as_str) {
            card.insert(
                "privacy".to_owned(),
                Value::from(Privacy::from_sensitivity(sens).as_str()),
            );
        }

        if let Some(imp) = graph_event.get("importance").and_then(Value::as_str) {
            card.insert(
                "priority".to_owned(),
                Value::from(GraphEvent::priority(imp)),
            );
        }

        if let Some(show) = graph_event.get("showAs").and_then(Value::as_str) {
            card.insert(
                "freeBusyStatus".to_owned(),
                Value::from(GraphEvent::free_busy(show)),
            );
        }

        if let Some(cats) = graph_event.get("categories").and_then(Value::as_array)
            && !cats.is_empty()
        {
            let mut map = Map::new();
            for cat in cats.iter().filter_map(Value::as_str) {
                map.insert(cat.to_owned(), Value::Bool(true));
            }
            if !map.is_empty() {
                card.insert("keywords".to_owned(), Value::Object(map));
            }
        }

        if let Some(locs) = graph_event.get("locations").and_then(Value::as_array)
            && !locs.is_empty()
        {
            let mut locations = Map::new();
            let width = GraphEvent::pad_width(locs.len());
            for (i, loc) in locs.iter().enumerate() {
                let key = format!("loc-{:0width$}", i + 1, width = width);
                let mut object = Map::new();
                object.insert("@type".to_owned(), Value::from("Location"));
                let display_name = loc
                    .get("displayName")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty());
                let address_str = loc
                    .get("address")
                    .and_then(Value::as_object)
                    .map(GraphEvent::joined_address)
                    .filter(|s| !s.is_empty());
                let name = match (display_name, address_str.as_deref()) {
                    (Some(dn), Some(addr)) if dn != addr => Some(format!("{dn}, {addr}")),
                    (Some(dn), _) => Some(dn.to_owned()),
                    (None, Some(addr)) => Some(addr.to_owned()),
                    (None, None) => None,
                };
                if let Some(n) = name {
                    object.insert("name".to_owned(), Value::from(n));
                }
                locations.insert(key, Value::Object(object));
            }
            if !locations.is_empty() {
                card.insert("locations".to_owned(), Value::Object(locations));
            }
        }

        if let Some(recurrence) = graph_event.get("recurrence")
            && !recurrence.is_null()
        {
            let rule = GraphRecurrence(recurrence).to_rule_map()?;
            card.insert("recurrenceRule".to_owned(), Value::Object(rule));
        }

        let mut participants: Vec<(String, Value)> = Vec::new();
        if let Some(org) = graph_event
            .get("organizer")
            .and_then(|o| o.get("emailAddress"))
        {
            if let Some(resolved) = GraphEvent::resolve_calendar_address(org) {
                card.insert(
                    "organizerCalendarAddress".to_owned(),
                    Value::from(resolved.uri),
                );
            }
            let p = GraphEvent::build_participant(org, &["owner", "chair"], None, None);
            participants.push(("organizer".to_owned(), p));
        }
        if let Some(attendees) = graph_event.get("attendees").and_then(Value::as_array) {
            let width = GraphEvent::pad_width(attendees.len());
            for (i, att) in attendees.iter().enumerate() {
                let key = format!("att-{:0width$}", i + 1, width = width);
                let Some(email) = att.get("emailAddress") else {
                    continue;
                };
                let role = att
                    .get("type")
                    .and_then(Value::as_str)
                    .map(GraphEvent::attendee_role)
                    .unwrap_or("required");
                let status = att
                    .get("status")
                    .and_then(|s| s.get("response"))
                    .and_then(Value::as_str)
                    .and_then(Participation::from_graph);
                let p = GraphEvent::build_participant(email, &[role], status, Some(true));
                participants.push((key, p));
            }
        }
        if !participants.is_empty() {
            let mut map: Map<String, Value> = participants.into_iter().collect();
            if !card.contains_key("organizerCalendarAddress") {
                ParticipantMap(&mut map).drop_calendar_address_dependents();
            }
            card.insert("participants".to_owned(), Value::Object(map));
        }

        if let Some(created) = graph_event.get("createdDateTime").and_then(Value::as_str) {
            card.insert(
                "created".to_owned(),
                Value::from(WireDate(created).without_fraction()),
            );
        }
        if let Some(updated) = graph_event
            .get("lastModifiedDateTime")
            .and_then(Value::as_str)
        {
            card.insert(
                "updated".to_owned(),
                Value::from(WireDate(updated).without_fraction()),
            );
        }

        let use_default_alerts = false;
        if let Some(true) = graph_event.get("isReminderOn").and_then(Value::as_bool)
            && let Some(mins) = graph_event
                .get("reminderMinutesBeforeStart")
                .and_then(Value::as_i64)
        {
            let trigger = format!("-PT{}M", mins.unsigned_abs());
            let alert = json!({
                "@type": "Alert",
                "trigger": {
                    "@type": "OffsetTrigger",
                    "relativeTo": "start",
                    "offset": trigger
                }
            });
            let mut alerts = Map::new();
            alerts.insert("alert-1".to_owned(), alert);
            card.insert("alerts".to_owned(), Value::Object(alerts));
        }

        if let Some(cancels) = graph_event
            .get("cancelledOccurrences")
            .and_then(Value::as_array)
            && !cancels.is_empty()
        {
            let start_time = card
                .get("start")
                .and_then(Value::as_str)
                .and_then(|s| s.split_once('T').map(|(_, time)| time.to_owned()));
            let mut overrides = Map::new();
            for entry in cancels.iter().filter_map(Value::as_str) {
                if let Some(key) =
                    GraphEvent::cancelled_occurrence_key(entry, start_time.as_deref())
                {
                    overrides.insert(key, json!({"excluded": true}));
                }
            }
            if !overrides.is_empty() {
                card.insert("recurrenceOverrides".to_owned(), Value::Object(overrides));
            }
        }

        Ok(ConvertedEvent {
            uid,
            data: Value::Object(card),
            is_draft,
            use_default_alerts,
            series_master_id,
            event_type,
            original_start,
            zone: display_tz,
        })
    }

    fn utc_naive_to_local(utc_naive: &str, iana: &str) -> Option<String> {
        let tz: Tz = iana.parse().ok()?;
        let naive = NaiveDateTime::parse_from_str(utc_naive, LOCAL_FORMAT).ok()?;
        Some(
            tz.from_utc_datetime(&naive)
                .naive_local()
                .format(LOCAL_FORMAT)
                .to_string(),
        )
    }

    fn cancelled_occurrence_key(entry: &str, start_time: Option<&str>) -> Option<String> {
        let date = entry.rsplit('.').next()?;
        let [y0, y1, y2, y3, b'-', m0, m1, b'-', d0, d1] = date.as_bytes() else {
            return None;
        };
        if ![y0, y1, y2, y3, m0, m1, d0, d1]
            .into_iter()
            .all(u8::is_ascii_digit)
        {
            return None;
        }
        Some(format!(
            "{date}T{}",
            start_time.unwrap_or(DEFAULT_START_TIME)
        ))
    }

    fn local_datetime(slot: Option<&Value>) -> Option<String> {
        let dt = slot?.get("dateTime").and_then(Value::as_str)?;
        Some(dt.split_once('.').map_or(dt, |(base, _)| base).to_owned())
    }

    fn non_empty<'v>(email: &'v Value, key: &str) -> Option<&'v str> {
        email
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    fn resolve_calendar_address(email: &Value) -> Option<ResolvedAddress> {
        ResolvedAddress::resolve(
            GraphEvent::non_empty(email, "address"),
            Routing::Smtp,
            GraphEvent::non_empty(email, "name"),
        )
    }

    fn joined_address(addr: &Map<String, Value>) -> String {
        let mut out = String::new();
        for part in ADDRESS_FIELDS
            .iter()
            .filter_map(|f| addr.get(*f).and_then(Value::as_str))
            .filter(|s| !s.is_empty())
        {
            if !out.is_empty() {
                out.push_str(", ");
            }
            out.push_str(part);
        }
        out
    }

    fn build_participant(
        email: &Value,
        roles: &[&str],
        participation: Option<Participation>,
        expect_reply: Option<bool>,
    ) -> Value {
        let mut map = Map::new();
        map.insert("@type".to_owned(), Value::from("Participant"));
        if let Some(name) = GraphEvent::non_empty(email, "name") {
            map.insert("name".to_owned(), Value::from(name));
        }
        if let Some(resolved) = GraphEvent::resolve_calendar_address(email) {
            map.insert("calendarAddress".to_owned(), Value::from(resolved.uri));
            if let Some(addr) = resolved.email {
                map.insert("email".to_owned(), Value::from(addr));
            }
            let role_map: Map<String, Value> = roles
                .iter()
                .map(|r| ((*r).to_owned(), Value::Bool(true)))
                .collect();
            map.insert("roles".to_owned(), Value::Object(role_map));
            if let Some(status) = participation {
                map.insert(
                    "participationStatus".to_owned(),
                    Value::from(status.as_str()),
                );
            }
            if let Some(b) = expect_reply {
                map.insert("expectReply".to_owned(), Value::Bool(b));
            }
        }
        Value::Object(map)
    }

    fn attendee_role(attendee_type: &str) -> &'static str {
        hashify::map!(
            attendee_type.as_bytes(),
            Role,
            "optional" => "optional",
            "resource" => "informational",
        )
        .copied()
        .unwrap_or("required")
    }

    fn pad_width(n: usize) -> usize {
        n.checked_ilog10().map_or(1, |digits| digits as usize + 1)
    }

    fn priority(importance: &str) -> i64 {
        hashify::map!(
            importance.as_bytes(),
            i64,
            "high" => 1,
            "low" => 9,
        )
        .copied()
        .unwrap_or(DEFAULT_PRIORITY)
    }

    fn free_busy(show_as: &str) -> &'static str {
        if show_as == "free" { "free" } else { "busy" }
    }

    fn duration_iso8601(start: &str, end: &str) -> Option<String> {
        let s = GraphEvent::naive_seconds(start)?;
        let e = GraphEvent::naive_seconds(end)?;
        IsoDuration(e - s).format(DurationStyle::Graph)
    }

    fn naive_seconds(s: &str) -> Option<i64> {
        let (date, time) = s.split_once('T')?;
        let mut date_parts = date.split('-');
        let year: i32 = date_parts.next()?.parse().ok()?;
        let month: u32 = date_parts.next()?.parse().ok()?;
        let day: u32 = date_parts.next()?.parse().ok()?;
        let time = time.split('.').next()?.trim_end_matches('Z');
        let mut time_parts = time.split(':');
        let hh: i64 = time_parts.next()?.parse().ok()?;
        let mm: i64 = time_parts.next()?.parse().ok()?;
        let ss: i64 = time_parts.next().unwrap_or("0").parse().ok()?;
        let days = NaiveDate::from_ymd_opt(year, month, day)?
            .signed_duration_since(NaiveDate::default())
            .num_days();
        Some(days * SECONDS_PER_DAY + hh * SECONDS_PER_HOUR + mm * SECONDS_PER_MINUTE + ss)
    }
}

#[derive(Debug, Clone)]
pub struct ConvertedEvent {
    pub uid: String,
    pub data: Value,
    pub is_draft: bool,
    pub use_default_alerts: bool,
    pub series_master_id: Option<String>,
    pub event_type: EventType,
    pub original_start: Option<String>,
    pub zone: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventType {
    SingleInstance,
    SeriesMaster,
    Occurrence,
    Exception,
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/exchange/graph/calendar_map/tests.rs"]
mod tests;
