/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use chrono::{DateTime, NaiveDate, Utc};
use chrono_tz::Tz;
use serde_json::{Map, Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::exchange::date::{AllDayKey, MIDNIGHT, WireDate};
use crate::exchange::ews::parse::{CalendarItemRaw, RawAttendee, RawOccurrence};
use crate::exchange::jscalendar::{OverridePointer, ParticipantMap, ResolvedAddress, Routing};
use crate::exchange::tz::ZoneId;
use crate::exchange::vocab::{DurationStyle, IsoDuration, Participation, Privacy};

const UTC_ZONE: &str = "Etc/UTC";
const SYNTHETIC_UID_PREFIX: &str = "vandelay-ews-event-";
const SMTP_ROUTING: &str = "SMTP";
const ORGANIZER: &str = "Organizer";
const LOCAL_FORMAT: &str = "%Y-%m-%dT%H:%M:%S";
const DATE_LEN: usize = 10;

pub struct EventValue {
    pub data: Value,
    pub is_draft: bool,
    pub use_default_alerts: bool,
}

impl RawOccurrence {
    fn read_in_full<'r>(&self, read: &'r [CalendarItemRaw]) -> Option<&'r CalendarItemRaw> {
        read.iter()
            .find(|full| !self.item_id.id.is_empty() && full.id.id == self.item_id.id)
    }
}

impl CalendarItemRaw {
    pub fn to_jscalendar(&self) -> EventValue {
        self.to_jscalendar_with_exceptions(&[], None)
    }

    pub fn to_jscalendar_with_exceptions(
        &self,
        modified_full: &[CalendarItemRaw],
        owner_smtp: Option<&str>,
    ) -> EventValue {
        let raw = self;
        let iana = raw.series_zone();
        let ctx = EventCtx {
            iana: iana.as_deref(),
            owner_smtp,
        };
        let mut event = raw.build_event_map(ctx);
        if let Some(overrides) = raw.build_recurrence_overrides(&event, modified_full, ctx) {
            event.insert("recurrenceOverrides".to_owned(), overrides);
        }
        EventValue {
            data: Value::Object(event),
            is_draft: false,
            use_default_alerts: false,
        }
    }

    pub fn keep_unread_overrides(
        &self,
        read: &[CalendarItemRaw],
        archived: &Value,
        event: &mut Value,
    ) {
        let Some(held) = archived
            .get("recurrenceOverrides")
            .and_then(Value::as_object)
        else {
            return;
        };
        let Some(overrides) = event
            .get_mut("recurrenceOverrides")
            .and_then(Value::as_object_mut)
        else {
            return;
        };
        let iana = self.series_zone();
        for occ in &self.modified_occurrences {
            if occ.read_in_full(read).is_some() {
                continue;
            }
            let Some(key) = self.override_key(occ, iana.as_deref()) else {
                continue;
            };
            let (Some(Value::Object(patch)), Some(Value::Object(kept))) =
                (overrides.get_mut(&key), held.get(&key))
            else {
                continue;
            };
            if patch.contains_key("excluded") {
                continue;
            }
            let retimed = patch.contains_key("start");
            for (name, value) in kept {
                if patch.contains_key(name) || name == "excluded" || (retimed && name == "timeZone")
                {
                    continue;
                }
                patch.insert(name.clone(), value.clone());
            }
        }
    }

    fn series_zone(&self) -> Option<String> {
        self.start_tz
            .as_deref()
            .map(|tz| ZoneId(tz).iana().unwrap_or_else(|| UTC_ZONE.to_owned()))
    }

    fn override_key(&self, occ: &RawOccurrence, iana: Option<&str>) -> Option<String> {
        occ.original_start
            .as_deref()
            .or(occ.start.as_deref())
            .map(|start| self.occurrence_key(start, iana))
    }

    fn build_event_map(&self, ctx: EventCtx<'_>) -> Map<String, Value> {
        let raw = self;
        let iana = ctx.iana;
        let mut event = Map::new();
        event.insert("@type".to_owned(), Value::String("Event".to_owned()));
        if let Some(uid) = raw.uid.as_ref() {
            event.insert("uid".to_owned(), Value::String(uid.clone()));
        } else {
            event.insert(
                "uid".to_owned(),
                Value::String(format!(
                    "{SYNTHETIC_UID_PREFIX}{}",
                    blake3::hash(raw.id.id.as_bytes()).to_hex()
                )),
            );
        }
        if let Some(subject) = raw.subject.as_ref() {
            event.insert("title".to_owned(), Value::String(subject.clone()));
        }
        if let Some(loc) = raw.location.as_ref() {
            event.insert(
                "locations".to_owned(),
                json!({"1": {"@type": "Location", "name": loc}}),
            );
        }
        if let Some(body) = raw.body_text.as_ref() {
            event.insert("description".to_owned(), Value::String(body.clone()));
        } else if let Some(body) = raw.body_html.as_ref() {
            event.insert("description".to_owned(), Value::String(body.clone()));
            event.insert(
                "descriptionContentType".to_owned(),
                Value::String("text/html".to_owned()),
            );
        }
        if let Some(created) = raw.created.as_ref() {
            event.insert(
                "created".to_owned(),
                Value::String(CalendarItemRaw::normalise_utc_datetime(created)),
            );
        }
        if let Some(updated) = raw.last_modified.as_ref().or(raw.created.as_ref()) {
            event.insert(
                "updated".to_owned(),
                Value::String(CalendarItemRaw::normalise_utc_datetime(updated)),
            );
        }
        if !raw.categories.is_empty() {
            let mut kw = Map::new();
            for c in &raw.categories {
                kw.insert(c.to_ascii_lowercase(), Value::Bool(true));
            }
            event.insert("keywords".to_owned(), Value::Object(kw));
        }
        if let Some(true) = raw.is_all_day_event {
            let start = raw
                .start
                .as_deref()
                .and_then(|s| WireDate(s).nearest_midnight(iana));
            if let Some(start) = start {
                event.insert(
                    "start".to_owned(),
                    Value::String(AllDayKey(start).to_string()),
                );
            }
            event.insert("showWithoutTime".to_owned(), Value::Bool(true));
            let days = CalendarItemRaw::all_day_span_days(start, raw.end.as_deref(), iana);
            event.insert("duration".to_owned(), Value::String(format!("P{days}D")));
        } else {
            if let Some(start) = raw.start.as_ref() {
                event.insert(
                    "start".to_owned(),
                    Value::String(CalendarItemRaw::to_local_datetime_in(start, iana)),
                );
            }
            if let (Some(start), Some(end)) = (raw.start.as_ref(), raw.end.as_ref())
                && let Some(dur) = CalendarItemRaw::duration_iso8601(start, end)
            {
                event.insert("duration".to_owned(), Value::String(dur));
            }
            if let Some(tz) = iana {
                event.insert("timeZone".to_owned(), Value::String(tz.to_owned()));
            }
        }
        if let Some(sensitivity) = raw.sensitivity.as_deref() {
            event.insert(
                "privacy".to_owned(),
                Value::from(Privacy::from_sensitivity(sensitivity).as_str()),
            );
        }
        if let Some(status) = raw.legacy_free_busy_status.as_ref() {
            let mapped = if status == "Free" { "free" } else { "busy" };
            event.insert(
                "freeBusyStatus".to_owned(),
                Value::String(mapped.to_owned()),
            );
        }
        let mut participants = Map::new();
        let mut next_id = 1;
        if let Some(ResolvedAddress {
            uri: cal_addr,
            email: smtp,
        }) = ResolvedAddress::resolve(
            raw.organizer_smtp.as_deref(),
            CalendarItemRaw::routing(raw.organizer_routing_type.as_deref()),
            raw.organizer_name.as_deref(),
        ) {
            let key = next_id.to_string();
            next_id += 1;
            event.insert(
                "organizerCalendarAddress".to_owned(),
                Value::String(cal_addr.clone()),
            );
            let mut p = Map::new();
            p.insert("@type".to_owned(), Value::String("Participant".to_owned()));
            p.insert("calendarAddress".to_owned(), Value::String(cal_addr));
            if let Some(email) = smtp {
                p.insert("email".to_owned(), Value::String(email));
            }
            let mut roles = Map::new();
            roles.insert("owner".to_owned(), Value::Bool(true));
            roles.insert("chair".to_owned(), Value::Bool(true));
            p.insert("roles".to_owned(), Value::Object(roles));
            if let Some(name) = raw.organizer_name.as_ref() {
                p.insert("name".to_owned(), Value::String(name.clone()));
            }
            participants.insert(key, Value::Object(p));
        }
        CalendarItemRaw::add_attendees(
            &mut participants,
            &mut next_id,
            &raw.required_attendees,
            AttendeeRole::Required,
        );
        CalendarItemRaw::add_attendees(
            &mut participants,
            &mut next_id,
            &raw.optional_attendees,
            AttendeeRole::Optional,
        );
        CalendarItemRaw::add_attendees(
            &mut participants,
            &mut next_id,
            &raw.resources,
            AttendeeRole::Resource,
        );
        if let Some(owner) = ctx.owner_smtp
            && let Some(status) = raw
                .my_response_type
                .as_deref()
                .filter(|r| *r != ORGANIZER)
                .and_then(Participation::from_ews)
        {
            for p in participants.values_mut().filter_map(Value::as_object_mut) {
                let is_owner = p
                    .get("email")
                    .and_then(Value::as_str)
                    .is_some_and(|email| email.eq_ignore_ascii_case(owner));
                if is_owner && p.contains_key("expectReply") {
                    p.insert(
                        "participationStatus".to_owned(),
                        Value::from(status.as_str()),
                    );
                }
            }
        }
        if !participants.is_empty() {
            if !event.contains_key("organizerCalendarAddress") {
                ParticipantMap(&mut participants).drop_calendar_address_dependents();
            }
            event.insert("participants".to_owned(), Value::Object(participants));
        }
        if let Some(rec) = raw.recurrence.as_ref()
            && let Some(rule) = rec.to_jscalendar()
        {
            event.insert("recurrenceRule".to_owned(), rule);
        }
        if raw.reminder_is_set == Some(true) {
            let minutes = raw.reminder_minutes_before_start.unwrap_or(0).max(0);
            let offset = if minutes == 0 {
                "PT0S".to_owned()
            } else {
                format!("-PT{minutes}M")
            };
            let alert = json!({
                "@type": "Alert",
                "trigger": {"@type": "OffsetTrigger", "offset": offset, "relativeTo": "start"},
                "action": "display",
            });
            event.insert("alerts".to_owned(), json!({ "1": alert }));
        }
        if let Some(url) = raw
            .join_online_meeting_url
            .as_deref()
            .or(raw.net_show_url.as_deref())
            .or(raw.meeting_workspace_url.as_deref())
            .filter(|s| !s.is_empty())
        {
            let mut vl = Map::new();
            vl.insert(
                "@type".to_owned(),
                Value::String("VirtualLocation".to_owned()),
            );
            vl.insert("uri".to_owned(), Value::String(url.to_owned()));
            if raw.is_online_meeting == Some(true) {
                vl.insert("features".to_owned(), json!({"video": true}));
            }
            event.insert("virtualLocations".to_owned(), json!({ "1": vl }));
        }
        event
    }

    fn routing(routing_type: Option<&str>) -> Routing {
        if routing_type.is_none_or(|rt| rt.eq_ignore_ascii_case(SMTP_ROUTING)) {
            Routing::Smtp
        } else {
            Routing::Other
        }
    }

    fn add_attendees(
        out: &mut Map<String, Value>,
        next_id: &mut u32,
        attendees: &[RawAttendee],
        role: AttendeeRole,
    ) {
        for att in attendees {
            let key = next_id.to_string();
            *next_id += 1;
            let mut p = Map::new();
            p.insert("@type".to_owned(), Value::String("Participant".to_owned()));
            if let Some(name) = att.name.as_ref() {
                p.insert("name".to_owned(), Value::String(name.clone()));
            }
            let calendar_address = ResolvedAddress::resolve(
                att.email.as_deref(),
                CalendarItemRaw::routing(att.routing_type.as_deref()),
                att.name.as_deref(),
            );
            if let Some(ResolvedAddress {
                uri: addr,
                email: smtp,
            }) = calendar_address
            {
                p.insert("calendarAddress".to_owned(), Value::String(addr));
                if let Some(email) = smtp {
                    p.insert("email".to_owned(), Value::String(email));
                }
                let mut roles = Map::new();
                match role {
                    AttendeeRole::Required | AttendeeRole::Resource => {
                        roles.insert("required".to_owned(), Value::Bool(true));
                    }
                    AttendeeRole::Optional => {
                        roles.insert("optional".to_owned(), Value::Bool(true));
                    }
                }
                p.insert("roles".to_owned(), Value::Object(roles));
                if role == AttendeeRole::Resource {
                    p.insert("kind".to_owned(), Value::String("resource".to_owned()));
                } else {
                    p.insert("expectReply".to_owned(), Value::Bool(true));
                }
                if let Some(rt) = att.response_type.as_deref() {
                    let mapped = Participation::from_ews(rt).unwrap_or(Participation::NeedsAction);
                    p.insert(
                        "participationStatus".to_owned(),
                        Value::from(mapped.as_str()),
                    );
                }
            }
            out.insert(key, Value::Object(p));
        }
    }

    fn is_override_excluded(key: &str) -> bool {
        OverridePointer(key).is_ignored() || hashify::set!(key.as_bytes(), "created", "updated")
    }

    fn build_recurrence_overrides(
        &self,
        base_event: &Map<String, Value>,
        modified_full: &[CalendarItemRaw],
        ctx: EventCtx<'_>,
    ) -> Option<Value> {
        let raw = self;
        let iana = ctx.iana;
        if raw.modified_occurrences.is_empty() && raw.deleted_occurrences.is_empty() {
            return None;
        }
        let mut map = Map::new();
        for occ in &raw.modified_occurrences {
            let Some(key) = raw.override_key(occ, iana) else {
                continue;
            };
            let full = occ.read_in_full(modified_full);
            let patch = match full {
                Some(full) => {
                    let occ_event = full.build_event_map(ctx);
                    CalendarItemRaw::override_patch(&occ_event, base_event, &key)
                }
                None => raw.time_only_patch(occ, iana),
            };
            map.insert(key, Value::Object(patch));
        }
        for occ in &raw.deleted_occurrences {
            let Some(key) = occ.start.as_deref().map(|s| raw.occurrence_key(s, iana)) else {
                continue;
            };
            map.insert(key, json!({"excluded": true}));
        }
        if map.is_empty() {
            None
        } else {
            Some(Value::Object(map))
        }
    }

    fn override_patch(
        occ_event: &Map<String, Value>,
        base_event: &Map<String, Value>,
        recurrence_id: &str,
    ) -> Map<String, Value> {
        let mut patch = Map::new();
        let inherited_start = Value::String(recurrence_id.to_owned());
        for (k, v) in occ_event {
            if CalendarItemRaw::is_override_excluded(k) {
                continue;
            }
            let baseline = if k == "start" {
                Some(&inherited_start)
            } else {
                base_event.get(k)
            };
            if baseline != Some(v) {
                patch.insert(k.clone(), v.clone());
            }
        }
        for k in base_event.keys() {
            if k == "start" || CalendarItemRaw::is_override_excluded(k) {
                continue;
            }
            if !occ_event.contains_key(k) {
                patch.insert(k.clone(), Value::Null);
            }
        }
        patch
    }

    fn time_only_patch(&self, occ: &RawOccurrence, iana: Option<&str>) -> Map<String, Value> {
        let mut o = Map::new();
        if self.is_all_day_event == Some(true) {
            let start = occ
                .start
                .as_deref()
                .and_then(|s| WireDate(s).nearest_midnight(iana));
            if let Some(start) = start {
                o.insert(
                    "start".to_owned(),
                    Value::String(AllDayKey(start).to_string()),
                );
            }
            if occ.end.is_some() {
                let days = CalendarItemRaw::all_day_span_days(start, occ.end.as_deref(), iana);
                o.insert("duration".to_owned(), Value::String(format!("P{days}D")));
            }
            return o;
        }
        if let Some(s) = occ.start.as_ref() {
            o.insert(
                "start".to_owned(),
                Value::String(CalendarItemRaw::to_local_datetime_in(s, iana)),
            );
        }
        if let (Some(s), Some(e)) = (occ.start.as_ref(), occ.end.as_ref())
            && let Some(dur) = CalendarItemRaw::duration_iso8601(s, e)
        {
            o.insert("duration".to_owned(), Value::String(dur));
        }
        o
    }

    fn occurrence_key(&self, start: &str, iana: Option<&str>) -> String {
        if self.is_all_day_event == Some(true)
            && let Some(date) = WireDate(start).nearest_midnight(iana)
        {
            return AllDayKey(date).to_string();
        }
        CalendarItemRaw::to_local_datetime_in(start, iana)
    }

    fn split_offset(trimmed: &str) -> Option<&str> {
        trimmed.strip_suffix('Z').or_else(|| {
            trimmed
                .rsplit_once(['+', '-'])
                .map(|(base, _)| base)
                .filter(|base| base.len() >= DATE_LEN)
        })
    }

    fn date_and_clock(stripped: &str) -> Option<(&str, &str)> {
        let (date, time) = stripped.split_once('T')?;
        Some((date, time.split_once('.').map_or(time, |(clock, _)| clock)))
    }

    fn normalise_utc_datetime(s: &str) -> String {
        let trimmed = s.trim();
        let stripped = CalendarItemRaw::split_offset(trimmed).unwrap_or(trimmed);
        match CalendarItemRaw::date_and_clock(stripped) {
            Some((date, clock)) => format!("{date}T{clock}Z"),
            None => format!("{stripped}{MIDNIGHT}Z"),
        }
    }

    fn to_local_datetime_in(s: &str, iana: Option<&str>) -> String {
        let trimmed = s.trim();
        let anchored = CalendarItemRaw::split_offset(trimmed);
        if anchored.is_some()
            && let Some(tz) = iana
            && let Some(out) = CalendarItemRaw::convert_utc_to_local(trimmed, tz)
        {
            return out;
        }
        let stripped = anchored.unwrap_or(trimmed);
        match CalendarItemRaw::date_and_clock(stripped) {
            Some((date, clock)) => format!("{date}T{clock}"),
            None => format!("{stripped}{MIDNIGHT}"),
        }
    }

    fn convert_utc_to_local(s: &str, iana: &str) -> Option<String> {
        let utc = DateTime::parse_from_rfc3339(s).ok()?.with_timezone(&Utc);
        let tz: Tz = iana.parse().ok()?;
        Some(utc.with_timezone(&tz).format(LOCAL_FORMAT).to_string())
    }

    fn all_day_span_days(start: Option<NaiveDate>, end: Option<&str>, iana: Option<&str>) -> i64 {
        match (start, end.and_then(|e| WireDate(e).nearest_midnight(iana))) {
            (Some(start), Some(end)) => (end - start).num_days().max(1),
            _ => 1,
        }
    }

    fn duration_iso8601(start: &str, end: &str) -> Option<String> {
        let s = OffsetDateTime::parse(start, &Rfc3339).ok()?;
        let e = OffsetDateTime::parse(end, &Rfc3339).ok()?;
        IsoDuration((e - s).whole_seconds()).format(DurationStyle::Ews)
    }
}

#[derive(Clone, Copy)]
struct EventCtx<'a> {
    iana: Option<&'a str>,
    owner_smtp: Option<&'a str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AttendeeRole {
    Required,
    Optional,
    Resource,
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/exchange/ews/calendar_map/tests.rs"]
mod tests;
