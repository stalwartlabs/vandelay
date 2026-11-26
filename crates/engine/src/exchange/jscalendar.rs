/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt;

use serde_json::{Map, Value};

use crate::exchange::address::SmtpAddress;

const MAILTO: &str = "mailto:";
const SYNTHETIC_ATTENDEE_PREFIX: &str = "urn:x-vandelay:attendee:";
const PARTICIPANTS: &str = "participants";
const CALENDAR_ADDRESS: &str = "calendarAddress";

const CALENDAR_ADDRESS_DEPENDENTS: &[&str] = &[
    "calendarAddress",
    "delegatedFrom",
    "delegatedTo",
    "email",
    "expectReply",
    "kind",
    "memberOf",
    "participationStatus",
    "progress",
    "roles",
    "sentBy",
];

#[derive(Debug, Clone, Copy)]
pub struct SyntheticAttendee<'a>(pub &'a str);

impl fmt::Display for SyntheticAttendee<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{SYNTHETIC_ATTENDEE_PREFIX}{}",
            blake3::hash(self.0.as_bytes()).to_hex()
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Routing {
    Smtp,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedAddress {
    pub uri: String,
    pub email: Option<String>,
}

impl ResolvedAddress {
    pub fn resolve(
        address: Option<&str>,
        routing: Routing,
        name: Option<&str>,
    ) -> Option<ResolvedAddress> {
        if let Some(addr) = address.filter(|a| !a.trim().is_empty()) {
            let smtp = match routing {
                Routing::Smtp => SmtpAddress::parse(addr),
                Routing::Other => SmtpAddress::extract(addr),
            };
            return Some(match smtp {
                Some(smtp) => ResolvedAddress {
                    uri: format!("{MAILTO}{}", smtp.as_str()),
                    email: Some(smtp.into_string()),
                },
                None => ResolvedAddress::synthetic(addr),
            });
        }
        name.filter(|n| !n.trim().is_empty())
            .map(ResolvedAddress::synthetic)
    }

    fn synthetic(identifier: &str) -> ResolvedAddress {
        ResolvedAddress {
            uri: SyntheticAttendee(identifier).to_string(),
            email: None,
        }
    }
}

pub struct ParticipantMap<'a>(pub &'a mut Map<String, Value>);

impl ParticipantMap<'_> {
    pub fn drop_calendar_address_dependents(self) {
        for object in self.0.values_mut().filter_map(Value::as_object_mut) {
            for key in CALENDAR_ADDRESS_DEPENDENTS {
                object.remove(*key);
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct OverridePointer<'a>(pub &'a str);

impl OverridePointer<'_> {
    pub fn is_ignored(self) -> bool {
        let pointer = self.0;
        if hashify::set!(
            pointer.as_bytes(),
            "@type",
            "method",
            "organizerCalendarAddress",
            "privacy",
            "prodId",
            "recurrenceId",
            "recurrenceIdTimeZone",
            "sentBy",
            "uid",
        ) || self.is_participant_calendar_address()
        {
            return true;
        }
        let first = pointer.split('/').next().unwrap_or(pointer);
        hashify::set!(
            first.as_bytes(),
            "recurrenceOverrides",
            "recurrenceRule",
            "relatedTo",
        )
    }

    fn is_participant_calendar_address(self) -> bool {
        let mut tokens = self.0.split('/');
        tokens.next() == Some(PARTICIPANTS)
            && tokens.next().is_some()
            && tokens.next() == Some(CALENDAR_ADDRESS)
            && tokens.next().is_none()
    }
}

pub struct OverridePatch;

impl OverridePatch {
    pub fn from_event(event: &Value) -> Value {
        let Some(object) = event.as_object() else {
            return event.clone();
        };
        Value::Object(
            object
                .iter()
                .filter(|(key, _)| !OverridePointer(key).is_ignored())
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
        )
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/exchange/jscalendar/tests.rs"]
mod tests;
