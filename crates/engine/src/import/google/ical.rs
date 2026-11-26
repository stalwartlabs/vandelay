/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::Write as _;
use std::str::FromStr;

use chrono::{DateTime, NaiveDate, Utc};
use chrono_tz::Tz;

use super::wire::{Attendee, EntryPoint, Event, Party, Reminder, When};

const CRLF: &str = "\r\n";
const LOCAL_FORMAT: &str = "%Y%m%dT%H%M%S";
const UTC_FORMAT: &str = "%Y%m%dT%H%M%SZ";
const DATE_FORMAT: &str = "%Y%m%d";

pub struct Series<'e> {
    pub master: &'e Event,
    pub overrides: Vec<&'e Event>,
    pub cancelled: Vec<&'e When>,
}

#[derive(Clone, Copy)]
enum Role {
    Master,
    Override,
}

pub struct Text<'a>(pub &'a str);

impl Text<'_> {
    pub fn write(self, out: &mut String) {
        for c in self.0.chars() {
            match c {
                '\\' => out.push_str("\\\\"),
                ';' => out.push_str("\\;"),
                ',' => out.push_str("\\,"),
                '\n' => out.push_str("\\n"),
                c if c.is_control() => {}
                c => out.push(c),
            }
        }
    }
}

pub struct Param<'a>(pub &'a str);

impl Param<'_> {
    pub fn write(self, out: &mut String) {
        let quoted = self.0.contains([':', ';', ',']);
        if quoted {
            out.push('"');
        }
        out.extend(self.0.chars().filter(|c| *c != '"' && !c.is_control()));
        if quoted {
            out.push('"');
        }
    }
}

pub struct Raw<'a>(pub &'a str);

impl Raw<'_> {
    pub fn write(self, out: &mut String) {
        out.extend(self.0.chars().filter(|c| !c.is_control()));
    }
}

impl Series<'_> {
    pub fn render(&self, out: &mut String) {
        out.push_str("BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//Stalwart Labs//vandelay//EN\r\n");
        let uid = self.uid();
        self.master.vevent(uid, Role::Master, &self.cancelled, out);
        for instance in &self.overrides {
            instance.vevent(uid, Role::Override, &[], out);
        }
        out.push_str("END:VCALENDAR\r\n");
    }

    pub fn uid(&self) -> &str {
        self.master.ical_uid.as_deref().unwrap_or(&self.master.id)
    }
}

impl Event {
    fn vevent(&self, uid: &str, role: Role, cancelled: &[&When], out: &mut String) {
        out.push_str("BEGIN:VEVENT\r\nUID:");
        Text(uid).write(out);
        out.push_str(CRLF);
        if let Some(stamp) = self.updated.as_deref().or(self.created.as_deref()) {
            Stamp::line("DTSTAMP", stamp, out);
            if self.updated.is_some() {
                Stamp::line("LAST-MODIFIED", stamp, out);
            }
        }
        if let Some(created) = &self.created {
            Stamp::line("CREATED", created, out);
        }
        if self.sequence > 0 {
            let _ = write!(out, "SEQUENCE:{}\r\n", self.sequence);
        }
        if let Some(start) = &self.start {
            start.line("DTSTART", out);
        }
        if let Some(end) = &self.end {
            end.line("DTEND", out);
        }
        match role {
            Role::Master => {
                for rule in &self.recurrence {
                    if !rule.is_empty() {
                        Raw(rule).write(out);
                        out.push_str(CRLF);
                    }
                }
                for when in cancelled {
                    when.line("EXDATE", out);
                }
                if self.recurring_event_id.is_some()
                    && let Some(original) = &self.original_start_time
                {
                    original.line("RECURRENCE-ID", out);
                }
            }
            Role::Override => {
                if let Some(original) = &self.original_start_time {
                    original.line("RECURRENCE-ID", out);
                }
            }
        }
        for (name, value) in [
            ("SUMMARY", &self.summary),
            ("DESCRIPTION", &self.description),
            ("LOCATION", &self.location),
        ] {
            if let Some(value) = value.as_deref().filter(|v| !v.is_empty()) {
                out.push_str(name);
                out.push(':');
                Text(value).write(out);
                out.push_str(CRLF);
            }
        }
        for (name, mapped) in [
            ("STATUS", self.status.as_deref().and_then(status)),
            ("TRANSP", self.transparency.as_deref().and_then(transp)),
            ("CLASS", self.visibility.as_deref().and_then(class)),
        ] {
            if let Some(mapped) = mapped {
                let _ = write!(out, "{name}:{mapped}\r\n");
            }
        }
        if let Some(organizer) = &self.organizer {
            organizer.line(out);
        }
        for attendee in &self.attendees {
            attendee.line(out);
        }
        if let Some(conference) = &self.conference_data {
            for entry in &conference.entry_points {
                entry.line(out);
            }
        }
        for attachment in &self.attachments {
            let Some(url) = attachment.file_url.as_deref() else {
                continue;
            };
            out.push_str("ATTACH");
            if let Some(mime) = &attachment.mime_type {
                out.push_str(";FMTTYPE=");
                Param(mime).write(out);
            }
            if let Some(title) = &attachment.title {
                out.push_str(";FILENAME=");
                Param(title).write(out);
            }
            out.push(':');
            Raw(url).write(out);
            out.push_str(CRLF);
        }
        if let Some(reminders) = &self.reminders {
            for reminder in &reminders.overrides {
                reminder.valarm(self.summary.as_deref(), out);
            }
        }
        out.push_str("END:VEVENT\r\n");
    }

    pub fn is_cancelled(&self) -> bool {
        self.status.as_deref() == Some("cancelled")
    }
}

fn status(value: &str) -> Option<&'static str> {
    hashify::map!(value.as_bytes(), &'static str,
        "confirmed" => "CONFIRMED",
        "tentative" => "TENTATIVE",
        "cancelled" => "CANCELLED",
    )
    .copied()
}

fn transp(value: &str) -> Option<&'static str> {
    hashify::map!(value.as_bytes(), &'static str,
        "opaque" => "OPAQUE",
        "transparent" => "TRANSPARENT",
    )
    .copied()
}

fn class(value: &str) -> Option<&'static str> {
    hashify::map!(value.as_bytes(), &'static str,
        "public" => "PUBLIC",
        "private" => "PRIVATE",
        "confidential" => "CONFIDENTIAL",
    )
    .copied()
}

struct Stamp;

impl Stamp {
    fn line(name: &str, value: &str, out: &mut String) {
        let Ok(at) = DateTime::parse_from_rfc3339(value) else {
            return;
        };
        let _ = write!(
            out,
            "{name}:{}\r\n",
            at.with_timezone(&Utc).format(UTC_FORMAT)
        );
    }
}

impl When {
    fn line(&self, name: &str, out: &mut String) {
        if let Some(date) = self.date.as_deref() {
            if let Ok(date) = NaiveDate::parse_from_str(date, "%Y-%m-%d") {
                let _ = write!(out, "{name};VALUE=DATE:{}\r\n", date.format(DATE_FORMAT));
            }
            return;
        }
        let Some(Ok(at)) = self.date_time.as_deref().map(DateTime::parse_from_rfc3339) else {
            return;
        };
        match self.time_zone.as_deref().map(Tz::from_str) {
            Some(Ok(zone)) => {
                out.push_str(name);
                out.push_str(";TZID=");
                Param(zone.name()).write(out);
                let _ = write!(out, ":{}\r\n", at.with_timezone(&zone).format(LOCAL_FORMAT));
            }
            _ => {
                let _ = write!(
                    out,
                    "{name}:{}\r\n",
                    at.with_timezone(&Utc).format(UTC_FORMAT)
                );
            }
        }
    }
}

impl Party {
    fn line(&self, out: &mut String) {
        let Some(email) = self.email.as_deref().filter(|e| !e.is_empty()) else {
            return;
        };
        out.push_str("ORGANIZER");
        if let Some(name) = self.display_name.as_deref() {
            out.push_str(";CN=");
            Param(name).write(out);
        }
        out.push_str(":mailto:");
        Raw(email).write(out);
        out.push_str(CRLF);
    }
}

impl Attendee {
    fn line(&self, out: &mut String) {
        let Some(email) = self.email.as_deref().filter(|e| !e.is_empty()) else {
            return;
        };
        out.push_str("ATTENDEE");
        if let Some(name) = self.display_name.as_deref() {
            out.push_str(";CN=");
            Param(name).write(out);
        }
        if let Some(partstat) = self.response_status.as_deref().and_then(|s| {
            hashify::map!(s.as_bytes(), &'static str,
                "needsAction" => "NEEDS-ACTION",
                "declined" => "DECLINED",
                "tentative" => "TENTATIVE",
                "accepted" => "ACCEPTED",
            )
        }) {
            out.push_str(";PARTSTAT=");
            out.push_str(partstat);
        }
        out.push_str(if self.optional {
            ";ROLE=OPT-PARTICIPANT"
        } else {
            ";ROLE=REQ-PARTICIPANT"
        });
        if self.resource {
            out.push_str(";CUTYPE=RESOURCE");
        }
        out.push_str(":mailto:");
        Raw(email).write(out);
        out.push_str(CRLF);
    }
}

impl EntryPoint {
    fn line(&self, out: &mut String) {
        let Some(uri) = self.uri.as_deref().filter(|u| !u.is_empty()) else {
            return;
        };
        let feature = self.entry_point_type.as_deref().and_then(|kind| {
            hashify::map!(kind.as_bytes(), &'static str,
                "video" => "VIDEO",
                "phone" => "PHONE",
                "sip" => "AUDIO",
            )
        });
        out.push_str("CONFERENCE;VALUE=URI");
        if let Some(feature) = feature {
            out.push_str(";FEATURE=");
            out.push_str(feature);
        }
        if let Some(label) = self.label.as_deref() {
            out.push_str(";LABEL=");
            Param(label).write(out);
        }
        out.push(':');
        Raw(uri).write(out);
        out.push_str(CRLF);
    }
}

impl Reminder {
    fn valarm(&self, summary: Option<&str>, out: &mut String) {
        out.push_str("BEGIN:VALARM\r\n");
        if &*self.method == "email" {
            out.push_str("ACTION:EMAIL\r\nSUMMARY:");
            Text(summary.unwrap_or_default()).write(out);
            out.push_str(CRLF);
        } else {
            out.push_str("ACTION:DISPLAY\r\n");
        }
        out.push_str("DESCRIPTION:");
        Text(summary.unwrap_or_default()).write(out);
        let _ = write!(out, "\r\nTRIGGER:-PT{}M\r\nEND:VALARM\r\n", self.minutes);
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/import/google/ical/tests.rs"]
mod tests;
